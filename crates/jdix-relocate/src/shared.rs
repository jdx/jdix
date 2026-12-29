//! Objects relocated once into a directory that several prefixes refer to.
//!
//! The local name of an object there comes from a digest of its store path and
//! contents, and its files refer only to its own closure, in the same
//! directory. So its bytes are the same whichever prefix needs it first.
use crate::fingerprint::{self, Alone};
use crate::paths::{self, Paths};
use crate::{
    Closure, RefusedDifferent, Report, StoreObject, canonical_object, check_overlap, copy_some,
    invalid,
};
use crate::{tree, unsupported};
use jdix_core::checks;
use jdix_core::ordered::{self, Ordered};
use jdix_core::progress::Task;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// An object that prefixes can share.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SharedObject {
    pub object: StoreObject,
    /// Its own unrelocated tree, as for [crate::relocate_trees].
    pub tree: PathBuf,
    /// The store paths it references, with or without its own. Each of them is
    /// shared too.
    pub references: BTreeSet<String>,
}

impl SharedObject {
    pub fn new(object: StoreObject, tree: PathBuf, references: BTreeSet<String>) -> Self {
        Self {
            object,
            tree,
            references,
        }
    }
}

/// The objects of one closure that its prefix does not hold itself, but
/// finds in a directory that other prefixes use too.
///
/// The caller authenticates the objects and their trees, as for
/// [crate::relocate_trees], and keeps what is in the directory immutable while a
/// prefix uses it. This only reads the directory: publish what
/// [Self::relocate] wrote elsewhere by renaming it to its name there.
#[derive(Clone)]
pub struct SharedObjects {
    dir: Arc<Path>,
    objects: Arc<BTreeMap<String, SharedObject>>,
    paths: Arc<Paths>,
}

/// What [SharedObjects::compare] found, by store path. An object can be in both.
#[derive(Default)]
struct Compared {
    /// Why it is not what this version would write.
    different: BTreeMap<String, io::Error>,
    /// Why this version or the host refuses it.
    refused: BTreeMap<String, io::Error>,
}

impl Compared {
    fn first_refusal(&self) -> io::Result<()> {
        match self.refused.values().next() {
            Some(refusal) => Err(io::Error::new(refusal.kind(), refusal.to_string())),
            None => Ok(()),
        }
    }
}

impl SharedObjects {
    /// `dir` is a private directory (0700) of the user's, spelled canonically.
    /// `Unsupported` if its path is too long for names from digests, which
    /// need a path of at most 34 bytes, or if two objects would have
    /// the same name.
    pub fn new(dir: &Path, objects: Vec<SharedObject>) -> io::Result<Self> {
        tree::check_prefix(dir)?;
        let sources: Vec<_> = objects.iter().map(|shared| shared.object.clone()).collect();
        let paths = Paths::new(dir, &sources)?;
        if !paths.hashed() {
            return Err(unsupported(
                "the path of the shared directory is too long to name objects by digests",
            ));
        }
        Self::with(dir, objects, paths)
    }

    /// The objects under their own names in the store directory `store`, which leads to
    /// `dir`, see [Paths::store_at].
    pub(crate) fn in_store(
        store: &Path,
        dir: &Path,
        objects: Vec<SharedObject>,
    ) -> io::Result<Self> {
        let sources: Vec<_> = objects.iter().map(|shared| shared.object.clone()).collect();
        let paths = Paths::store_at(store, dir, &sources)?;
        Self::with(dir, objects, paths)
    }

    fn with(dir: &Path, objects: Vec<SharedObject>, paths: Paths) -> io::Result<Self> {
        let mut found = BTreeMap::new();
        for mut shared in objects {
            shared.tree = canonical_object(&shared.tree)?;
            check_overlap(&shared.tree, dir, dir)?;
            if shared.tree.starts_with(dir) {
                return Err(invalid("shared directory contains a source tree"));
            }
            found.insert(shared.object.store_path.clone(), shared);
        }
        let known = |path: &String| found.contains_key(path);
        if let Some(path) =
            (found.values().flat_map(|shared| &shared.references)).find(|p| !known(p))
        {
            return Err(invalid(format!("missing closure object {path}")));
        }
        Ok(Self {
            dir: dir.into(),
            objects: found.into(),
            paths: paths.into(),
        })
    }

    /// Each object with its place in the directory, in store path order.
    pub fn objects(&self) -> impl Iterator<Item = (&StoreObject, &Path)> {
        (self.objects.values()).map(|shared| {
            (
                &shared.object,
                &*self.paths.by_source[&shared.object.store_path],
            )
        })
    }

    pub(crate) fn closure(&self, source: &StoreObject) -> io::Result<Closure> {
        let mut closure = BTreeSet::new();
        let mut pending = vec![&source.store_path];
        while let Some(path) = pending.pop() {
            if closure.insert(path) {
                pending.extend(&self.objects[path].references);
            }
        }
        let roots = (closure.iter())
            .map(|path| ((*path).clone(), self.objects[*path].tree.clone()))
            .collect();
        Ok(Closure {
            paths: self.paths.only(closure.into_iter())?,
            roots: Arc::new(roots),
        })
    }

    pub(crate) fn paths(&self) -> &Paths {
        &self.paths
    }

    pub(crate) fn sources(
        &self,
        wanted: &BTreeSet<String>,
    ) -> io::Result<Vec<(&StoreObject, PathBuf)>> {
        (wanted.iter())
            .map(|path| {
                let shared = (self.objects.get(path))
                    .ok_or_else(|| invalid(format!("{path} is not a shared object")))?;
                Ok((&shared.object, shared.tree.clone()))
            })
            .collect()
    }

    /// Relocate the `wanted` objects, by store path, into the empty private
    /// directory `stage`, sealed and synced under the names that they have in the shared
    /// directory. They only work there.
    pub fn relocate(&self, wanted: &BTreeSet<String>, stage: &Path) -> io::Result<()> {
        tree::check_private(stage)?;
        let sources = self.sources(wanted)?;
        for (_, tree) in &sources {
            check_overlap(tree, stage, &self.dir)?;
        }
        let state = tree::CopyState::default();
        copy_some(&sources, &self.paths, stage, state, Some(self))?;
        // What the host adds to new files would fail every later check.
        tree::check_host(stage, &fingerprint::entries(stage)?)
    }

    /// Compare the objects in the shared directory with what this version
    /// would write there. Returns the store paths of those that are missing or
    /// different, with the reason, which is NotFound for a missing one.
    /// `Unsupported` where the host labels files, as for
    /// [crate::verify_relocated].
    ///
    /// `manifests` is a private directory on the same file system for the
    /// fingerprint of each object. Without `every_byte`, an object that did not change
    /// since its last comparison is not read, as for [crate::Check::Fingerprint].
    pub fn check(
        &self,
        manifests: &Path,
        every_byte: bool,
    ) -> io::Result<BTreeMap<String, io::Error>> {
        self.check_some(
            self.objects.keys().cloned().collect(),
            manifests,
            every_byte,
        )
    }

    /// [Self::check] of every byte, which leaves no fingerprint, for a process that
    /// must not write while another one does.
    pub fn check_only(&self) -> io::Result<BTreeMap<String, io::Error>> {
        let existing = tree::Existing::within(&self.dir)?;
        no_reserved_name(&self.dir)?;
        let mut different = BTreeMap::new();
        let mut unread = Vec::new();
        for shared in self.objects.values() {
            // Nothing is read from the manifest, or written to it.
            let alone = self.alone(&shared.object, Path::new(""));
            match alone.path.symlink_metadata() {
                Ok(_) => unread.push(alone),
                Err(error) => {
                    different.insert(shared.object.store_path.clone(), error);
                }
            }
        }
        let compared = self.compare(&existing, &unread)?;
        compared.first_refusal()?;
        different.extend(compared.different);
        existing.finish()?;
        Ok(different)
    }

    /// [Self::check] of the `wanted` objects only, by store path.
    pub fn check_some(
        &self,
        wanted: BTreeSet<String>,
        manifests: &Path,
        every_byte: bool,
    ) -> io::Result<BTreeMap<String, io::Error>> {
        let existing = tree::Existing::within(&self.dir)?;
        no_reserved_name(&self.dir)?;
        let mut different = BTreeMap::new();
        let mut unread = Vec::new();
        for (object, _) in self.sources(&wanted)? {
            let alone = self.alone(object, manifests);
            if let Err(error) = alone.path.symlink_metadata() {
                if error.kind() != io::ErrorKind::NotFound {
                    checks::judge(format_args!("shared {}", object.store_path), &error);
                }
                different.insert(object.store_path.clone(), error);
                continue;
            }
            if every_byte || !alone.unchanged() {
                unread.push(alone);
            }
        }
        let compared = fingerprint::recording(
            manifests,
            &unread,
            || {
                let compared = self.compare(&existing, &unread)?;
                // Whose fingerprints stay.
                let mut old = BTreeSet::new();
                for alone in &unread {
                    let path = &alone.object.store_path;
                    // Another version can write it differently. Whatever else is different
                    // was altered, also if the caller repairs it.
                    let refused = compared.refused.contains_key(path);
                    let Some(error) = compared.different.get(path) else {
                        if refused {
                            old.insert(path.clone());
                        }
                        continue;
                    };
                    if alone.unchanged() && self.is_old_start(alone)? {
                        // As jdix 1.8.1 or earlier wrote and checked it. That is still
                        // true if it can't be replaced now.
                        old.insert(path.clone());
                    } else if alone.unchanged() || !alone.unchanged_since_any() {
                        checks::refused(format_args!("shared {path}: {error}"));
                    } else if !compared.refused.is_empty() {
                        // Nothing here can be replaced then.
                        old.insert(path.clone());
                    }
                }
                Ok((compared, old))
            },
            |(compared, old), object| {
                let path = &object.store_path;
                (!old.contains(path)).then(|| !compared.different.contains_key(path))
            },
        )?;
        let compared = compared.0;
        // Only now, as it is no reason to keep quiet about an altered one.
        compared.first_refusal()?;
        existing.finish()?;
        different.extend(compared.different);
        Ok(different)
    }

    /// Whether the object is a start script of `buildFHSEnv` in which nothing but the two
    /// lines differs from what this version writes, see [crate::is_old_fhs_start].
    fn is_old_start(&self, alone: &Alone<'_>) -> io::Result<bool> {
        let source = &self.objects[&alone.object.store_path];
        let paths = self.closure(&source.object)?.paths;
        let is_object = |path: &str| paths.has_local(path);
        let old = crate::fhs::read(&alone.path);
        let Some(new) = old.and_then(|old| crate::fhs::adapted(&old, &is_object)) else {
            return Ok(false);
        };
        let Some(expected) = crate::fhs::read(&source.tree) else {
            return Ok(false);
        };
        let mut expected = expected.into_bytes();
        let report = &mut Report::default();
        crate::binary::rewrite_file(&mut expected, &paths, report, || Ok(None))?;
        Ok(expected == new.as_bytes())
    }

    /// Whether every one of `objects` is at its path in a shared directory, by a quick
    /// look that needs no source: the path itself has not changed since
    /// [Self::check] or [Self::record] left its fingerprint in `manifests`. An object
    /// that was deleted, replaced or made writable shows, and so does an entry added
    /// right in it. A change to a file inside does not: only [Self::check]
    /// finds that. Without a fingerprint, something at the path is enough.
    pub fn are_in_place<'a>(
        manifests: &Path,
        objects: impl IntoIterator<Item = (&'a StoreObject, PathBuf)>,
    ) -> bool {
        let objects = objects.into_iter().map(|at| alone_at(manifests, at));
        fingerprint::in_place(manifests, objects)
    }

    /// Whether every one of `objects` is at its path in the shared directory `dir` just
    /// as [Self::check] or [Self::record] of some version of jdix found or
    /// left it, by its fingerprint in `manifests`. This needs no source, so it can vouch for
    /// objects that this version would write differently.
    ///
    /// Unlike [Self::are_in_place], this looks at every file in them, and an object
    /// without a fingerprint fails, as nothing is known about it. See
    /// [crate::Check::Fingerprint] for what a fingerprint does not notice.
    pub fn are_unchanged<'a>(
        dir: &Path,
        manifests: &Path,
        objects: impl IntoIterator<Item = (&'a StoreObject, PathBuf)>,
    ) -> bool {
        let safe = || {
            let existing = tree::Existing::within(dir)?;
            no_reserved_name(dir)?;
            existing.finish()
        };
        let mut objects = objects.into_iter().map(|at| alone_at(manifests, at));
        safe().is_ok()
            && objects
                .all(|object| object.path.parent() == Some(dir) && object.unchanged_since_any())
    }

    /// Compare every byte of `unread`, several objects at once.
    fn compare(&self, existing: &tree::Existing, unread: &[Alone<'_>]) -> io::Result<Compared> {
        let sources = (unread.iter())
            .map(|alone| {
                let shared = &self.objects[&alone.object.store_path];
                (alone.object.clone(), shared.tree.clone())
            })
            .collect();
        let (shared, existing) = (self.clone(), existing.clone());
        compare_each(
            sources,
            "verifying store paths",
            move |source, mut state| {
                state.existing = Some(existing.clone());
                copy_some(&[source], &shared.paths, &shared.dir, state, Some(&shared))
            },
        )
    }

    /// Record the fingerprints of the `wanted` objects, by store path, right after
    /// what [Self::relocate] wrote was renamed to its place, before
    /// anything can change it. One that can't be recorded is read again by the next
    /// [Self::check].
    pub fn record(&self, wanted: &BTreeSet<String>, manifests: &Path) -> io::Result<()> {
        let objects: Vec<_> = (self.sources(wanted)?.into_iter())
            .map(|(object, _)| self.alone(object, manifests))
            .collect();
        fingerprint::recording(manifests, &objects, || Ok(()), |(), _| Some(true))
    }

    fn alone<'a>(&self, object: &'a StoreObject, manifests: &Path) -> Alone<'a> {
        let path = self.paths.by_source[&object.store_path].clone();
        let manifest = manifests.join(path.file_name().unwrap());
        Alone {
            object,
            path,
            held: None,
            manifest,
        }
    }

    /// Relocate the rest of the closure into the empty private `prefix`, so that
    /// it refers to the shared objects where they are. The report has the objects
    /// of the prefix alone.
    pub fn relocate_trees(
        &self,
        objects: &[(StoreObject, PathBuf)],
        prefix: &Path,
    ) -> io::Result<Report> {
        tree::check_private(prefix)?;
        self.rest(objects, prefix, tree::CopyState::default())
    }

    /// Compare every byte of a prefix that [Self::relocate_trees] wrote, as
    /// [crate::verify_relocated_trees] does. [Self::check] is for the shared ones.
    pub fn verify_trees(
        &self,
        objects: &[(StoreObject, PathBuf)],
        prefix: &Path,
    ) -> io::Result<Report> {
        let mut state = tree::CopyState::default();
        let existing = tree::Existing::open(prefix, &self.beside(prefix, objects)?)?;
        state.existing = Some(existing.clone());
        let report = self.rest(objects, prefix, state)?;
        existing.finish()?;
        Ok(report)
    }

    /// Check the prefix and its report again, as [Report::verify_at] does for
    /// one that holds its whole closure.
    pub fn verify_at(&self, report: &Report, prefix: &Path) -> io::Result<()> {
        let own: Vec<_> = (report.objects.iter())
            .map(|object| (object.source.clone(), PathBuf::new()))
            .collect();
        let paths = self.beside(prefix, &own)?;
        report.verify_with(prefix, &paths)
    }

    /// The names of a whole closure for the files in `prefix`.
    fn beside(&self, prefix: &Path, objects: &[(StoreObject, PathBuf)]) -> io::Result<Paths> {
        let shared = self.objects.values().map(|shared| &shared.object);
        let all: Vec<_> = objects
            .iter()
            .map(|(object, _)| object)
            .chain(shared)
            .cloned()
            .collect();
        Paths::new(prefix, &all)?.beside(&self.paths.by_source)
    }

    fn rest(
        &self,
        objects: &[(StoreObject, PathBuf)],
        prefix: &Path,
        mut state: tree::CopyState,
    ) -> io::Result<Report> {
        let paths = self.beside(prefix, objects)?;
        let mut sources = Vec::with_capacity(objects.len());
        for (source, tree) in objects {
            let tree = canonical_object(tree)?;
            check_overlap(&tree, prefix, prefix)?;
            if tree.starts_with(prefix) {
                return Err(invalid("relocation contains its source tree"));
            }
            sources.push((source, tree));
        }
        let shared = self
            .objects
            .values()
            .map(|shared| (&shared.object, shared.tree.clone()));
        state.roots = (sources.iter().cloned().chain(shared))
            .map(|(source, tree)| (source.store_path.clone(), tree))
            .collect::<BTreeMap<_, _>>()
            .into();
        copy_some(&sources, &paths, prefix, state, None)
    }
}

/// How much memory the comparison of each of `trees` with what is installed can take.
/// The originals decide: what is installed can be cut short, and is read in small
/// pieces. One that can't be told takes all there is.
fn memory(trees: &[&Path], threads: usize) -> Vec<usize> {
    let one = |tree: &&Path| match largest(tree, 0) {
        // A file, its relocated bytes and those of another being compared can be in
        // memory together.
        Ok(size) => {
            usize::try_from(size).map_or(UNKNOWN, |size| size.saturating_mul(3).min(UNKNOWN))
        }
        Err(_) => UNKNOWN,
    };
    let chunk = trees.len().div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        let parts: Vec<_> = (trees.chunks(chunk))
            .map(|trees| {
                let work = move || trees.iter().map(one).collect::<Vec<_>>();
                let thread = std::thread::Builder::new().spawn_scoped(scope, work);
                (trees.len(), thread)
            })
            .collect();
        let part = |(count, thread): (usize, io::Result<std::thread::ScopedJoinHandle<'_, _>>)| {
            let sizes = thread.ok().and_then(|thread| thread.join().ok());
            sizes.unwrap_or_else(|| vec![UNKNOWN; count])
        };
        parts.into_iter().flat_map(part).collect()
    })
}

/// Compare each of `sources` with what is there, several at once. `copy` does that for one.
fn compare_each(
    sources: Vec<(StoreObject, PathBuf)>,
    task: &'static str,
    copy: impl Fn((&StoreObject, PathBuf), tree::CopyState) -> io::Result<Report>
    + Send
    + Sync
    + 'static,
) -> io::Result<Compared> {
    if sources.is_empty() {
        return Ok(Compared::default());
    }
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let threads = cores.min(ordered::MOST_THREADS);
    let trees: Vec<_> = sources.iter().map(|(_, tree)| &**tree).collect();
    let needed = memory(&trees, threads);
    let mut jobs = Ordered::new(threads, "comparing a shared object");
    let task = Arc::new(Task::counted(task, sources.len() as u64));
    let found = Arc::new(Mutex::new(Compared::default()));
    let copy = Arc::new(copy);
    #[cfg(test)]
    let labeled = tree::LABELED.get();
    for ((object, tree), needed) in sources.into_iter().zip(needed) {
        let copy = Arc::clone(&copy);
        let (done, found) = (Arc::clone(&task), Arc::clone(&found));
        task.message(object.store_path.clone());
        let work = move |_| {
            #[cfg(test)]
            tree::LABELED.set(labeled);
            let compared = copy((&object, tree), tree::CopyState::default());
            done.advance(1);
            let Err(error) = compared else {
                return Ok(());
            };
            let path = object.store_path;
            let mut found = ordered::lock(&found);
            // The others are still compared: one of them can be altered.
            if error.kind() != io::ErrorKind::Unsupported {
                found.different.insert(path, error);
            } else {
                let refusal = match error.downcast::<RefusedDifferent>() {
                    Ok(both) => {
                        found.different.insert(path.clone(), both.difference);
                        both.refusal
                    }
                    Err(refusal) => refusal,
                };
                found.refused.insert(path, refusal);
            }
            Ok(())
        };
        if jobs.run(needed, 2 * threads, Box::new(work)).is_err() {
            break;
        }
    }
    // One that panicked. Then not all of them were compared.
    if let Some((_, error)) = jobs.finish() {
        return Err(error);
    }
    let found = std::mem::take(&mut *ordered::lock(&found));
    if let Some(task) = Arc::into_inner(task)
        && found.refused.is_empty()
    {
        task.finish();
    }
    Ok(found)
}

/// Which of `objects` [crate::relocate_trees] would refuse to relocate into the empty
/// `prefix`, by store path, with the reason. They are a whole closure, or several.
/// This does what a relocation does, but writes nothing, so it can run before a long
/// build that uses the objects.
///
/// The files that relocation reads in chunks are left out, which are larger than
/// 512 MiB, and so is what only shows with all objects together. An object
/// that is not in the result can still be refused.
pub fn refused_trees(
    objects: &[(StoreObject, PathBuf)],
    prefix: &Path,
) -> io::Result<BTreeMap<String, io::Error>> {
    let existing = tree::Existing::within(prefix)?;
    let closure: Vec<_> = objects.iter().map(|(object, _)| object.clone()).collect();
    let paths = Paths::new(prefix, &closure)?;
    let sources = (objects.iter())
        .map(|(object, tree)| {
            let tree = canonical_object(tree)?;
            check_overlap(&tree, prefix, prefix)?;
            Ok((object.clone(), tree))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let roots: BTreeMap<_, _> = (sources.iter())
        .map(|(object, tree)| (object.store_path.clone(), tree.clone()))
        .collect();
    let (roots, prefix) = (Arc::new(roots), prefix.to_owned());
    let compared = compare_each(sources, "checking store paths", move |source, mut state| {
        state.existing = Some(existing.clone());
        state.only_refusals = true;
        state.roots = Arc::clone(&roots);
        copy_some(&[source], &paths, &prefix, state, None)
    })?;
    Ok(compared.refused)
}

/// More than the budget, so nothing else runs beside it. Small enough to add to.
const UNKNOWN: usize = usize::MAX / 2;

/// The size of the largest file in `tree`.
fn largest(tree: &Path, depth: usize) -> io::Result<u64> {
    let meta = tree.symlink_metadata()?;
    if !meta.is_dir() {
        return Ok(meta.len());
    }
    if depth > fingerprint::MAX_DEPTH {
        return Err(unsupported("tree is too deep"));
    }
    let mut most = 0;
    for entry in tree.read_dir()? {
        most = most.max(largest(&entry?.path(), depth + 1)?);
    }
    Ok(most)
}

#[cfg(test)]
pub(crate) fn needed(shared: &SharedObjects, store_path: &str) -> usize {
    memory(&[&shared.objects[store_path].tree], 1)[0]
}

fn no_reserved_name(dir: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        // Dangling references point there.
        if paths::is_reserved(entry?.file_name().as_encoded_bytes()) {
            return Err(invalid("reserved name in the shared directory"));
        }
    }
    Ok(())
}

fn alone_at<'a>(manifests: &Path, (object, path): (&'a StoreObject, PathBuf)) -> Alone<'a> {
    Alone {
        object,
        held: None,
        manifest: manifests.join(path.file_name().unwrap_or_default()),
        path,
    }
}
