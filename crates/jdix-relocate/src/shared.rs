//! Objects relocated once into a directory that several prefixes refer to.
//!
//! The local name of an object there comes from a digest of its store path and
//! contents, and its files refer only to its own closure, in the same
//! directory. So its bytes are the same whichever prefix needs it first.
use crate::fingerprint::{self, Alone};
use crate::paths::{self, Paths};
use crate::{Closure, Report, StoreObject, canonical_object, check_overlap, copy_some, invalid};
use crate::{tree, unsupported};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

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
pub struct SharedObjects {
    dir: PathBuf,
    objects: BTreeMap<String, SharedObject>,
    paths: Paths,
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
            dir: dir.to_owned(),
            objects: found,
            paths,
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

    fn sources(&self, wanted: &BTreeSet<String>) -> io::Result<Vec<(&StoreObject, PathBuf)>> {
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

    /// [Self::check] of the `wanted` objects only, by store path.
    pub fn check_some(
        &self,
        wanted: BTreeSet<String>,
        manifests: &Path,
        every_byte: bool,
    ) -> io::Result<BTreeMap<String, io::Error>> {
        let existing = tree::Existing::within(&self.dir)?;
        for entry in std::fs::read_dir(&self.dir)? {
            // Dangling references point there.
            if paths::is_reserved(entry?.file_name().as_encoded_bytes()) {
                return Err(invalid("reserved name in the shared directory"));
            }
        }
        let mut different = BTreeMap::new();
        let mut unread = Vec::new();
        for (object, _) in self.sources(&wanted)? {
            let alone = self.alone(object, manifests);
            if let Err(error) = alone.path.symlink_metadata() {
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
                let mut different = BTreeMap::new();
                for Alone { object, .. } in &unread {
                    let mut state = tree::CopyState::default();
                    state.existing = Some(existing.clone());
                    let source = [(*object, self.objects[&object.store_path].tree.clone())];
                    let compared = copy_some(&source, &self.paths, &self.dir, state, Some(self));
                    match compared {
                        Ok(_) => {}
                        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                            return Err(error);
                        }
                        Err(error) => {
                            different.insert(object.store_path.clone(), error);
                        }
                    }
                }
                Ok(different)
            },
            |different, object| !different.contains_key(&object.store_path),
        )?;
        existing.finish()?;
        different.extend(compared);
        Ok(different)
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
        let alone = |(object, path): (&'a StoreObject, PathBuf)| Alone {
            object,
            manifest: manifests.join(path.file_name().unwrap_or_default()),
            path,
        };
        fingerprint::in_place(manifests, objects.into_iter().map(alone))
    }

    /// Record the fingerprints of the `wanted` objects, by store path, right after
    /// what [Self::relocate] wrote was renamed to its place, before
    /// anything can change it. One that can't be recorded is read again by the next
    /// [Self::check].
    pub fn record(&self, wanted: &BTreeSet<String>, manifests: &Path) -> io::Result<()> {
        let objects: Vec<_> = (self.sources(wanted)?.into_iter())
            .map(|(object, _)| self.alone(object, manifests))
            .collect();
        fingerprint::recording(manifests, &objects, || Ok(()), |(), _| true)
    }

    fn alone<'a>(&self, object: &'a StoreObject, manifests: &Path) -> Alone<'a> {
        let path = self.paths.by_source[&object.store_path].clone();
        let manifest = manifests.join(path.file_name().unwrap());
        Alone {
            object,
            path,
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
