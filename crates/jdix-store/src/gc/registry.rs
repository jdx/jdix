use super::{
    CandidateOrder, Error, Graph, Inventory, Object, Plan, Root, RootKind, decide, validate,
};
use crate::{
    Client, metadata,
    store::{self, StoreLock},
};
use faults::Faults;
use rustix::fs::{CWD, Mode, OFlags, RenameFlags, fsync, open, renameat_with};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

mod faults;
mod history;
mod install;
mod inventory;
mod links;
mod local;

#[cfg(test)]
pub(crate) use local::INODE;
pub use local::UnrecordedLease;
pub(crate) use local::{clear as clear_local, forget_missing, record as record_local};
mod reclaim;
pub use install::LeasedInstall;
pub(crate) use links::recorded as linked;
#[cfg(test)]
pub(crate) use reclaim::INTERRUPT;
pub use reclaim::{Collected, KeptObject, Reclaimed};

const DIRECTORY: &str = ".mise-pkg-roots-v1";
const PENDING: &str = ".pending-";
const RANDOM_LEN: usize = 16;
const MAX_RECORD: u64 = 512;

fn invalid(reason: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

// A pre-rename file sync cannot persist the directory entry. On macOS
// fsync alone does not ask the device to flush its volatile write cache.
fn sync_directory(dir: &File) -> io::Result<()> {
    fsync(dir)?;
    #[cfg(target_os = "macos")]
    rustix::fs::fcntl_fullfsync(dir)?;
    Ok(())
}

/// The references of the object `name` as its record has them, whose signature
/// isn't checked here, or None without a record. The record of a local output
/// that was replaced since doesn't count.
pub(crate) fn references(store: &Path, name: &str) -> io::Result<Option<Vec<String>>> {
    let registry = store.join(DIRECTORY);
    let path = format!("{}{name}", metadata::PREFIX);
    let object = match inventory::recorded(&registry.join(inventory::DIRECTORY), &path)? {
        Some(object) => Some(object),
        None => local::current(&registry, &path, &store.join(name).symlink_metadata()?)?,
    };
    Ok(object.map(|object| object.references))
}

// A cache key can identify only one name in a complete inventory. Compare
// directory entries byte-for-byte even on case-insensitive filesystems.
// Return absent names so callers can recognize later publication races.
pub(crate) fn missing_names<'a>(
    store: &Path,
    names: impl IntoIterator<Item = &'a str>,
) -> io::Result<HashSet<&'a str>> {
    let mut expected = HashMap::new();
    for name in names {
        let (key, _) = name
            .split_once('-')
            .ok_or_else(|| invalid("invalid store name"))?;
        if expected
            .insert(key, (name, false))
            .is_some_and(|(old, _)| old != name)
        {
            return Err(invalid(Error::Ambiguous(name.to_owned())));
        }
    }
    for entry in fs::read_dir(store)? {
        let entry = entry?;
        let filename = entry.file_name();
        let Some(name) = filename.to_str() else {
            continue;
        };
        let Some((key, _)) = name.split_once('-') else {
            continue;
        };
        if let Some((wanted, found)) = expected.get_mut(key) {
            if *wanted != name {
                return Err(invalid(Error::Ambiguous(name.to_owned())));
            }
            let kind = entry.file_type()?;
            if !kind.is_file() && !kind.is_dir() && !kind.is_symlink() {
                return Err(invalid("unexpected store object type"));
            }
            *found = true;
        }
    }
    Ok(expected
        .into_values()
        .filter_map(|(name, found)| (!found).then_some(name))
        .collect())
}

// The shared store lock held by installers excludes concurrent initialization.
fn open_registry(store: &Path) -> io::Result<Option<File>> {
    match store::open_private(&store.join(DIRECTORY)) {
        Ok(dir) => Ok(Some(dir)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

// Scan once before any dependency can be accepted or published. Published
// objects are never replaced, so only initially missing names can race.
pub(crate) fn preflight<'a>(
    store: &Path,
    names: impl IntoIterator<Item = &'a str>,
) -> io::Result<HashSet<&'a str>> {
    let Some(directory) = open_registry(store)? else {
        return Ok(HashSet::new());
    };
    let _guard = StoreLock::shared(directory)?;
    missing_names(store, names)
}

pub(crate) fn check_reuse(store: &Path, name: &str) -> io::Result<()> {
    if !preflight(store, [name])?.is_empty() {
        return Err(invalid("installed name differs from signed name"));
    }
    Ok(())
}

// Only opted-in stores need to serialize the name check and rename.
/// The lock [lock_publication] takes, for an import that found its object
/// published already and records it: it waits for a publishing import of
/// the same name to finish its record.
pub(crate) fn lock_reuse(store: &Path) -> io::Result<Option<StoreLock>> {
    lock_registry(store)
}

/// The same lock, for a caller that checks its names with [missing_names]
/// while it holds it.
pub(crate) fn lock_registry(store: &Path) -> io::Result<Option<StoreLock>> {
    let Some(directory) = open_registry(store)? else {
        return Ok(None);
    };
    StoreLock::exclusive(directory).map(Some)
}

pub(crate) fn lock_publication(store: &Path, name: &str) -> io::Result<Option<StoreLock>> {
    let guard = lock_registry(store)?;
    if guard.is_some() {
        missing_names(store, [name])?;
    }
    Ok(guard)
}

/// Persistent roots in a dedicated private [crate::Client::install] store.
/// Use a stable path under trusted parents and cooperating writers.
/// All cooperating processes must use the same registry format. Once the
/// first individual owner is recorded, earlier readers cannot plan and
/// earlier writers cannot arbitrate conflicting identities.
/// Pins and [Lease::record_receipt] are permanent. Installations and
/// applications can retire individual records. Only [Self::reclaim] removes objects.
/// A durable root commits to the signed metadata of the root object. Callers
/// still authenticate the full transitive inventory for every snapshot.
/// In an initialized store, publication checks the new name against existing
/// cache keys under the same lock used to register durable roots.
///
/// Use [Self::install] to extend protection beyond [crate::Client::install]
/// through relocation and the handoff to a receipt or another live root.
pub struct Registry {
    pub(super) store: PathBuf,
}

// Only this guard can read the signed inventory or checkpoint a snapshot.
// One acquisition must span both operations and the candidate inspection.
struct Observation<'a> {
    registry: &'a Registry,
    activity: StoreLock,
}

/// Keep this guard alive from before using an object through publication of
/// its receipt. Each holder has an independent shared lock. Process exit or
/// dropping the last guard ends protection without removing the record.
#[must_use]
pub struct Lease<'a> {
    registry: &'a Registry,
    object: &'a Object,
    _guard: StoreLock,
}

impl Lease<'_> {
    /// Verify the installed root and persist its receipt before publishing the
    /// relocated installation. If publication subsequently fails, the extra
    /// receipt conservatively retains the tree.
    pub fn record_receipt(&self) -> io::Result<()> {
        self.registry.register(self.object, RootKind::Receipt)?;
        Ok(())
    }
}

impl Registry {
    /// Bootstrap under a trusted, stable, already durable parent directory.
    /// Only the final store directory may be absent. Retry interrupted
    /// initialization without replacing records. Reserved staging directories are
    /// left for installer recovery and prevent a plan until then.
    /// Supply existing installations as external roots until reconciled.
    /// Use [Self::open] on restart so a missing registry never looks empty.
    /// Returns WouldBlock if another operation is using the store. Refuses
    /// unknown entries and ambiguous cache keys before enabling the registry.
    pub fn initialize(store: &Path) -> io::Result<Self> {
        let store = std::path::absolute(store.components().as_path())?;
        // Never create, or take over, a store under /nix.
        crate::system::guard(&store)?;
        let parent = store
            .parent()
            .ok_or_else(|| invalid("missing store parent"))?;
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let parent = File::from(open(parent, flags, Mode::empty())?);
        if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&store)
            && e.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(e);
        }
        let dir = StoreLock::try_exclusive(store::open_private(&store)?)?;
        crate::system::guard(&store)?;
        store::clear_temporary(&store)?;
        // A legacy store can contain two independent names with the same
        // cache key. Do not activate rules that would disable warm reuse.
        let mut keys = BTreeSet::new();
        let mut initialized = false;
        for entry in fs::read_dir(&store)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if !kind.is_file()
                && !kind.is_dir()
                && !(kind.is_symlink() && store::is_store_root_link(&entry.path())?)
            {
                return Err(invalid(Error::Incomplete));
            }
            let name = entry.file_name();
            if name == DIRECTORY {
                store::open_private(&entry.path())?;
                initialized = true;
                continue;
            }
            if kind.is_dir() && store::is_stage_name(&name) {
                continue;
            }
            let name = name.to_str().ok_or_else(|| invalid(Error::Incomplete))?;
            let path = format!("{}{name}", metadata::PREFIX);
            let key = metadata::path_hash(&path).ok_or_else(|| invalid(Error::Incomplete))?;
            if !keys.insert(key.to_owned()) {
                return Err(invalid(Error::Ambiguous(path)));
            }
        }
        // Persist the name of the store before exposing the registry.
        // Repeat on retry even if an interrupted mkdir left a directory.
        sync_directory(&parent)?;
        if !initialized {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(store.join(DIRECTORY))?;
        }
        sync_directory(dir.file())?;
        Ok(Self { store })
    }

    /// Open an existing registry without creating or cleaning anything.
    pub fn open(store: &Path) -> io::Result<Self> {
        let store = std::path::absolute(store.components().as_path())?;
        crate::system::guard(&store)?;
        store::open_private(&store)?;
        store::open_private(&store.join(DIRECTORY))?;
        Ok(Self { store })
    }

    /// The canonical store directory managed by this registry.
    #[must_use]
    pub fn store(&self) -> &Path {
        &self.store
    }

    /// Lease a verified identity before installation or use. A live lease
    /// for a still-missing object prevents a complete plan. If inventory
    /// evidence exists, the lease must match its signed identity. After
    /// reclamation a retained proof with no tree returns NotFound. Reinstall
    /// before retrying. A lease alone never verifies an installed tree.
    pub fn lease<'a>(&'a self, object: &'a Object) -> io::Result<Lease<'a>> {
        Ok(Lease {
            registry: self,
            object,
            _guard: self.register(object, RootKind::Lease)?,
        })
    }

    /// Permanently retain an authenticated offline pin and its dependencies.
    /// The root must match the installed tree and every direct reference
    /// must be installed under its exact signed name.
    pub fn pin(&self, object: &Object) -> io::Result<()> {
        self.register(object, RootKind::Pin)?;
        Ok(())
    }

    // After encode has validated paths, serialize all persistent claims
    // for a key with each other and the final publication of store objects.
    fn prepare_durable(
        &self,
        object: &Object,
        activity: &StoreLock,
        dir: File,
    ) -> io::Result<StoreLock> {
        let guard = StoreLock::exclusive(dir)?;
        let directory = self.store.join(DIRECTORY);
        // A link-free NAR can still declare dependencies.
        let names = std::iter::once(&object.store_path)
            .chain(&object.references)
            .map(|path| &path[metadata::PREFIX.len()..]);
        if !missing_names(&self.store, names)?.is_empty() {
            return Err(invalid("root or direct reference is not installed"));
        }
        store::verify_inventory_object(&self.store, object)?;
        // A concurrent installer can have renamed the tree but not yet
        // flushed the store. Persist its name before the record.
        sync_directory(activity.file())?;
        for kind in [RootKind::Receipt, RootKind::Pin] {
            let (name, expected) = encode(kind, object)?;
            match read_record(&directory.join(name)) {
                Ok((_, text)) if text == expected => {}
                Ok(_) => return Err(invalid("conflicting durable root")),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        owner::check_claims(&directory, object)?;
        if let Some(proofs) = inventory::check_identity(&directory, object)? {
            // A writer can fail after the proof rename but before syncing
            // it. A durable root must not outlive that identity commitment.
            sync_directory(&proofs)?;
        }
        Ok(guard)
    }

    fn register(&self, object: &Object, kind: RootKind) -> io::Result<StoreLock> {
        let activity = StoreLock::shared(store::open_private(&self.store)?)?;
        // The store may have become one that a fresh open refuses, as when
        // a Nix installation appeared beside the system store. Its records
        // follow the same admission decision.
        crate::system::guard(&self.store)?;
        let directory = self.store.join(DIRECTORY);
        let dir = store::open_private(&directory)?;
        let (name, record) = encode(kind, object)?;
        let path = directory.join(name);
        let dir = if kind == RootKind::Lease {
            let guard = StoreLock::shared(dir)?;
            // A concurrent inventory writer checks live leases under the
            // exclusive side of this lock. Check the reverse order here.
            if inventory::check_identity(&directory, object)?.is_some() {
                // The collector may have won the lock while this reader waited.
                self.store
                    .join(&object.store_path[metadata::PREFIX.len()..])
                    .symlink_metadata()?;
            }
            guard
        } else {
            self.prepare_durable(object, &activity, dir)?
        };
        history::invalidate(&directory, object)?;
        let mut pending = pending_record(&directory)?;
        pending.write_all(record.as_bytes())?;
        pending.as_file().sync_all()?;
        // Never replace a record. Other processes may hold leases on its inode.
        // A link/unlink fallback could leave two names after a crash, which
        // would violate the single-link check on every subsequent read.
        let file = match renameat_with(CWD, pending.path(), CWD, &path, RenameFlags::NOREPLACE) {
            Ok(()) => {
                pending.disable_cleanup(true);
                pending.into_file()
            }
            Err(Errno::EXIST) => {
                let (file, existing) = read_record(&path)?;
                if existing != record {
                    return Err(invalid("conflicting root record"));
                }
                file
            }
            Err(e) => return Err(e.into()),
        };
        let guard = StoreLock::shared(file)?;
        sync_directory(dir.file())?;
        Ok(guard)
    }

    fn observation(&self) -> io::Result<Observation<'_>> {
        let activity = StoreLock::try_exclusive(store::open_private(&self.store)?)?;
        // An observation may still read a store that a fresh open refuses, but
        // not change it. What stays is refused where it matters.
        if crate::system::guard(&self.store).is_ok() {
            let _ = store::clear_temporary(&self.store);
        }
        Ok(Observation {
            registry: self,
            activity,
        })
    }

    /// Inspect a fresh, dependency-ordered dry run for a regular signed store.
    /// Holds one exclusive store lock from before reading any proof through
    /// the return of `inspect`. Returns WouldBlock during publication. Existing
    /// leases, including applications, still protect their whole closures.
    ///
    /// `external_roots` must account for every additional owner, returning an
    /// error on uncertainty. Return an empty vector only if all use goes
    /// through this registry. Acquire any necessary host locks before calling
    /// this method and keep those roots stable until it returns.
    /// Follow [Self::observe]'s clock and writer requirements. The observation
    /// checkpoints grace before inspection, even if `inspect` then fails.
    ///
    /// Both callbacks run under the lock. Keep them brief, never modify the
    /// store or reenter it, and do not wait for a writer. As soon as this
    /// returns another lease can start. No result authorizes deletion.
    pub fn with_candidates<'a, T>(
        &self,
        client: &Client,
        now: u64,
        grace: u64,
        external_roots: impl FnOnce() -> io::Result<Vec<Root<'a>>>,
        inspect: impl FnOnce(&Plan<'_>, CandidateOrder<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        let observation = self.observation()?;
        let roots = external_roots()?;
        observation.with_plan(
            client,
            (now, grace),
            &roots,
            candidates,
            &mut Faults::end(),
            |plan| inspect(&plan, plan.candidate_order()),
        )
    }

    /// Dry run against caller-authenticated entries and all external roots.
    /// The caller must still attest completeness and discard uncertain grace
    /// history, including when a lease could have come and gone between scans.
    /// Returns WouldBlock during an install or root registration. Unknown
    /// files, unfinished object stages and inconsistent evidence fail closed.
    /// This validates the regular store layout, not verbatim build inputs.
    pub fn plan<'a>(
        &self,
        inventory: &Inventory<'a>,
        now: u64,
        grace: u64,
    ) -> io::Result<Plan<'a>> {
        let observation = self.observation()?;
        let faults = &mut Faults::end();
        let (graph, roots) = observation.snapshot(inventory, now, faults)?;
        observation.judge(graph, &roots, now, grace, candidates, faults)
    }
}

impl Observation<'_> {
    fn snapshot<'a>(
        &self,
        inventory: &Inventory<'a>,
        now: u64,
        faults: &mut Faults,
    ) -> io::Result<(Graph<'a>, Vec<Root<'a>>)> {
        if !inventory.complete {
            return Err(invalid(Error::Incomplete));
        }
        // New leases cannot start under this lock. Concurrent drops can
        // only over-retain objects until the next snapshot.
        let graph = validate(inventory.entries, now).map_err(invalid)?;
        let mut missing: BTreeSet<_> = graph.keys().copied().collect();
        let mut local = Vec::new();
        let claimed = store::Claimed::read(&self.registry.store)?;
        for entry in fs::read_dir(&self.registry.store)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == DIRECTORY {
                continue;
            }
            let name = name.to_str().ok_or_else(|| invalid(Error::Incomplete))?;
            // A build writing this name in place holds a claim on it. It
            // belongs to the build until released, even if the caller's
            // inventory names it and it verifies, so it is never a
            // candidate.
            claimed.refuse(&self.registry.store, name)?;
            let path = format!("{}{name}", metadata::PREFIX);
            if !missing.remove(path.as_str()) {
                // An entry with a proof that the inventory leaves out makes
                // it incomplete. One without is a local output.
                let directory = self.registry.store.join(DIRECTORY);
                if inventory::has_record(&directory, &path)? {
                    return Err(invalid(Error::Incomplete));
                }
                // A local output is a directory, a file, or a verified store
                // root symlink. Anything else at a store name fails closed.
                let kind = entry.file_type()?;
                let meta = entry.path().symlink_metadata()?;
                let record = local::current(&directory, &path, &meta)?;
                let valid_link = kind.is_symlink()
                    && if record.is_some() {
                        store::is_store_root_link(&entry.path())?
                    } else {
                        store::is_local_root_link(&entry.path())?
                    };
                if !kind.is_dir() && !kind.is_file() && !valid_link {
                    return Err(invalid(Error::Incomplete));
                }
                local.push((name.to_owned(), record));
            }
        }
        if !missing.is_empty() {
            return Err(invalid(Error::Incomplete));
        }
        // A local output the inventory leaves out is kept with what it
        // names below, whatever roots it. A root naming one, from the
        // caller or the registry, only keeps it. Only a root naming nothing
        // in the store is missing.
        let unlisted = |path: &str| {
            path.strip_prefix(metadata::PREFIX)
                .is_some_and(|name| local.iter().any(|(entry, _)| entry.as_str() == name))
        };
        let mut roots: Vec<_> = inventory
            .roots
            .iter()
            .filter(|root| graph.contains_key(root.store_path) || !unlisted(root.store_path))
            .cloned()
            .collect();
        self.registry.check_roots(|path, kind| {
            let Some(decision) = graph.get(path) else {
                if unlisted(path) {
                    return Ok(None);
                }
                return Err(invalid(Error::Missing(path.to_owned())));
            };
            let object = decision.object;
            roots.push(Root {
                kind,
                store_path: &object.store_path,
                nar_hash: &object.nar_hash,
            });
            Ok(Some(object))
        })?;
        // A local output left out of the inventory is kept, and so is what
        // it names. A recorded one keeps what its record names, whether it
        // was left out for naming an entry that is or by a caller's
        // inventory. Every other one has no record to go by, so what its
        // files and links name is kept, which can only keep more.
        let known: Vec<_> = graph.values().map(|decision| decision.object).collect();
        for (name, record) in &local {
            let named = match record {
                Some(record) => record
                    .references
                    .iter()
                    .filter_map(|reference| graph.get(reference.as_str()))
                    .map(|decision| decision.object)
                    .collect(),
                None => local::references(&self.registry.store.join(name), &known)?,
            };
            for object in named {
                roots.push(Root {
                    kind: RootKind::Local,
                    store_path: &object.store_path,
                    nar_hash: &object.nar_hash,
                });
            }
        }
        // Signed proofs, not installed bytes, supply every reference, so a
        // retained object's contents cannot make removing another object
        // unsafe. [Self::superseded] handles the one exception below. Check
        // each published root cheaply here and hash only the objects a
        // caller may remove: see [Self::judge].
        let store = &self.registry.store;
        let registry = store.join(DIRECTORY);
        for entry in inventory.entries {
            inventory::check_identity(&registry, entry.object)?;
            // Ownership decides before damage. Another user's tree, or one
            // that hides its contents, cannot be trusted or removed by this
            // one. Keep it and what it references rather than fail every
            // pass. Only a tree wholly this user's counts as damaged. A root
            // that passes is not walked here: nothing retained is checked
            // further, and every candidate is walked below.
            if let Err(error) = store::check_inventory_root(&self.registry.store, entry.object) {
                match owner_root(&self.registry.store, entry.object) {
                    Ok(Some(kind)) => roots.push(Root {
                        kind,
                        store_path: &entry.object.store_path,
                        nar_hash: &entry.object.nar_hash,
                    }),
                    Ok(None) => faults.found(store, &graph, entry.object, error)?,
                    Err(error) => faults.found(store, &graph, entry.object, error)?,
                }
            }
        }
        // A recorded object that a prefix still links is in use, and
        // removing it would free nothing. Only objects nothing else retains
        // are walked, by metadata alone. An unrecorded extra link fails
        // closed wherever a tree is checked.
        // Likewise a candidate not wholly this user's is kept and reported
        // rather than failing the pass when it is hashed.
        let provisional = decide(graph.clone(), &roots, now, 0).map_err(invalid)?;
        for decision in provisional.objects.iter().filter(|d| d.is_candidate()) {
            let object = decision.object;
            if faults.contains(object) {
                continue;
            }
            match found_root(&self.registry.store, object) {
                Ok(Some(kind)) => roots.push(Root {
                    kind,
                    store_path: &object.store_path,
                    nar_hash: &object.nar_hash,
                }),
                Ok(None) => {}
                Err(error) => faults.found(store, &graph, object, error)?,
            }
        }
        let named = self.superseded(&graph, &roots, inventory, now)?;
        roots.extend(named);
        Ok((graph, roots))
    }

    /// Roots for what is named by local outputs that an earlier version
    /// published where the proof of another object was left. That proof knows
    /// nothing of their references, and they have no record of their own.
    ///
    /// Only the contents tell such an output from the signed object, so every
    /// signed object is checked, but only if something would be removed, in a
    /// store that may hold local outputs, and without hashing it again if it
    /// is unchanged since it last matched. An edited signed object can't be
    /// told from an output, so what it names is kept too, and everything if
    /// that can't be read in another user's tree. The entry itself is
    /// left as it is: if nothing keeps it, it fails its check as a candidate.
    fn superseded<'a>(
        &self,
        graph: &Graph<'a>,
        roots: &[Root<'a>],
        inventory: &Inventory<'a>,
        now: u64,
    ) -> io::Result<Vec<Root<'a>>> {
        let store = &self.registry.store;
        let mut named = Vec::new();
        if !local::possible(store)? {
            return Ok(named);
        }
        let plan = decide(graph.clone(), roots, now, 0).map_err(invalid)?;
        let removable: Vec<_> = plan
            .objects
            .iter()
            .filter(|decision| decision.is_candidate())
            .map(|decision| decision.object)
            .collect();
        if removable.is_empty() {
            return Ok(named);
        }
        let registry = store.join(DIRECTORY);
        // Only a store that is still admitted gets new fingerprints.
        let admitted = crate::system::guard(store).is_ok();
        for entry in inventory.entries {
            let object = entry.object;
            if !inventory::has_record(&registry, &object.store_path)? {
                continue;
            }
            let checked = if admitted {
                store::verify_unchanged_object(store, object)
            } else {
                store::verify_inventory_object(store, object)
            };
            let Err(error) = checked else {
                continue;
            };
            // Ownership decides before the contents, as above.
            let unowned = owner_root(store, object)?;
            let path = store.join(&object.store_path[metadata::PREFIX.len()..]);
            let references = match (local::references(&path, &removable), unowned) {
                (Ok(references), Some(_)) => references,
                (Ok(references), None) if error.kind() == io::ErrorKind::InvalidData => references,
                (Ok(_), None) => return Err(error),
                // Another user's tree, or one that hides its contents, must not
                // fail every pass. But nobody knows what it needs.
                (Err(_), Some(kind)) => {
                    named.push(Root {
                        kind,
                        store_path: &object.store_path,
                        nar_hash: &object.nar_hash,
                    });
                    removable.clone()
                }
                (Err(error), None) => {
                    return Err(io::Error::new(
                        error.kind(),
                        format!(
                            "{error}. Nothing was removed, because the file could name \
                             something that is still needed. Make it readable for its owner, \
                             or delete {} and install the package again",
                            path.display()
                        ),
                    ));
                }
            };
            for reference in references {
                if reference.store_path != object.store_path {
                    named.push(Root {
                        kind: RootKind::Local,
                        store_path: &reference.store_path,
                        nar_hash: &reference.nar_hash,
                    });
                }
            }
        }
        Ok(named)
    }

    // Decide, and rehash the installed trees of the candidates that `select`
    // names against their signed NAR hashes before any is exposed or removed.
    // Damage ends the pass, or keeps the object with all it may need. The
    // rest is then decided and selected anew, until all selected are sound.
    fn judge<'a>(
        &self,
        graph: Graph<'a>,
        roots: &[Root<'a>],
        now: u64,
        grace: u64,
        select: impl for<'p> Fn(&Plan<'p>) -> Vec<&'p Object>,
        faults: &mut Faults,
    ) -> io::Result<Plan<'a>> {
        let mut sound = HashSet::new();
        loop {
            let mut all = roots.to_vec();
            all.extend(faults.roots(&graph));
            let mut plan = decide(graph.clone(), &all, now, grace).map_err(invalid)?;
            let before = faults.len();
            let unused = match before {
                0 => None,
                _ => Some(decide(graph.clone(), roots, now, grace).map_err(invalid)?),
            };
            let mut selected = select(&plan);
            // What only a fault keeps could be other than recorded as well,
            // and need more.
            for (kept, unused) in plan
                .objects
                .iter()
                .zip(unused.iter().flat_map(|p| &p.objects))
            {
                if unused.is_candidate() && !kept.is_candidate() && !faults.contains(kept.object) {
                    selected.push(kept.object);
                }
            }
            for object in selected {
                if sound.contains(object.store_path.as_str()) {
                    continue;
                }
                match store::verify_inventory_object(&self.registry.store, object) {
                    Ok(()) => _ = sound.insert(object.store_path.as_str()),
                    Err(error) => faults.found(&self.registry.store, &graph, object, error)?,
                }
            }
            if faults.len() > before {
                continue;
            }
            if let Some(unused) = unused {
                // Nothing uses what only a fault keeps. It goes on aging, so
                // every pass looks at the object again and names it.
                for (decision, unused) in plan.objects.iter_mut().zip(unused.objects) {
                    decision.unreferenced_since = unused.unreferenced_since;
                }
            }
            return Ok(plan);
        }
    }
}

impl Registry {
    // Hold either the exclusive store lock (complete scan) or the exclusive
    // registry lock (recording one closure). Only a partial scan may skip
    // unrelated roots. Both must account for live, non-durable leases.
    fn check_roots<'a>(
        &self,
        mut lookup: impl FnMut(&str, RootKind) -> io::Result<Option<&'a Object>>,
    ) -> io::Result<()> {
        let directory = self.store.join(DIRECTORY);
        store::open_private(&directory)?;
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == history::DIRECTORY
                || name == inventory::DIRECTORY
                || name == reclaim::DIRECTORY
                || name == links::DIRECTORY
                || name == links::QUARANTINE
                || name == local::DIRECTORY
            {
                store::open_private(&entry.path())?;
                continue;
            }
            if name == owner::RETIRED {
                // Only a successful retirement can move a record here. Validate
                // the directory, but leave history out of live-root scans.
                store::open_private(&entry.path())?;
                continue;
            }
            if !entry.file_type()?.is_file() {
                return Err(invalid("unexpected root registry entry"));
            }
            let (file, record) = read_record(&entry.path())?;
            if is_pending(&name) {
                // An interrupted write cannot commit a root. Only private,
                // regular staging files are eligible for this exception.
                continue;
            }
            let (record, owned) = match owner::parse(&name, &record)? {
                Some(owner::State::Finished) => continue,
                Some(owner::State::Active(root)) => (root, true),
                None => (record.as_str(), false),
            };
            let mut fields = record.split('\n');
            let kind = match fields.next() {
                Some("lease") => RootKind::Lease,
                Some("receipt") => RootKind::Receipt,
                Some("pin") => RootKind::Pin,
                _ => return Err(invalid("unknown root kind")),
            };
            let path = fields.next().unwrap_or_default();
            if kind == RootKind::Lease && !owned {
                if name != lease_name(record).as_str() {
                    return Err(invalid("invalid lease record"));
                }
                match StoreLock::try_exclusive(file) {
                    Ok(_idle) => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
            }
            let Some(object) = lookup(path, kind)? else {
                continue;
            };
            let (expected_name, expected) = encode(kind, object)?;
            if (!owned && name != expected_name.as_str()) || record != expected {
                let kind = match kind {
                    RootKind::Lease => "lease",
                    RootKind::Pin => "pin",
                    _ => "receipt",
                };
                return Err(other_contents(&self.store, kind, path));
            }
        }
        local::check_leases(&self.store.join(DIRECTORY), &mut lookup)?;
        Ok(())
    }
}

mod owner;
pub use owner::{ApplicationLease, ClaimError};

fn candidates<'a>(plan: &Plan<'a>) -> Vec<&'a Object> {
    plan.objects
        .iter()
        .filter(|decision| decision.is_candidate())
        .map(|decision| decision.object)
        .collect()
}

fn is_pending(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes()
        .strip_prefix(PENDING.as_bytes())
        .is_some_and(|suffix| {
            suffix.len() == RANDOM_LEN && suffix.iter().all(u8::is_ascii_alphanumeric)
        })
}

fn pending_record(directory: &Path) -> io::Result<tempfile::NamedTempFile> {
    tempfile::Builder::new()
        .prefix(PENDING)
        .rand_bytes(RANDOM_LEN)
        .tempfile_in(directory)
}

fn encode(kind: RootKind, object: &Object) -> io::Result<(String, String)> {
    let path = &object.store_path;
    let hash = &object.nar_hash;
    let key = metadata::path_hash(path).ok_or_else(|| invalid("invalid root path"))?;
    if !hash.strip_prefix("sha256:").is_some_and(metadata::digest)
        || !(1..=metadata::MAX_NAR_SIZE).contains(&object.nar_size)
        || object.references.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err(invalid("invalid root metadata"));
    }

    // NAR bytes alone do not commit to declared references. Bind the signed
    // size and ordered reference list too, without storing unbounded lists.
    let mut digest = Sha256::new_with_prefix(object.nar_size.to_be_bytes());
    for reference in &object.references {
        if metadata::path_hash(reference).is_none() {
            return Err(invalid("invalid root reference"));
        }
        digest.update(reference.as_bytes());
        digest.update([0]);
    }
    let tag = match kind {
        RootKind::Receipt => "receipt",
        RootKind::Pin => "pin",
        RootKind::Linked | RootKind::Foreign | RootKind::Unverifiable | RootKind::Local => {
            return Err(invalid("a found root has no root record"));
        }
        RootKind::Lease => "lease",
    };
    let record = format!(
        "{tag}\n{path}\n{hash}\n{}\n",
        crate::identity::hex(&digest.finalize())
    );
    let name = if kind == RootKind::Lease {
        lease_name(&record)
    } else {
        format!("{tag}-{key}")
    };
    Ok((name, record))
}

// Bind local records to all signed fields, including references, not just NAR bytes.
fn identity(object: &Object) -> io::Result<[u8; 32]> {
    let (_, record) = encode(RootKind::Lease, object)?;
    Ok(Sha256::digest(record).into())
}

fn lease_name(record: &str) -> String {
    format!(
        "lease-{}",
        crate::identity::hex(&Sha256::digest(record.as_bytes()))
    )
}

fn read_record(path: &Path) -> io::Result<(File, String)> {
    read_private_record(path, MAX_RECORD)
}

fn read_private_record(path: &Path, limit: u64) -> io::Result<(File, String)> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = File::from(open(path, flags, Mode::empty())?);
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
        || meta.len() > limit
    {
        return Err(invalid("unsafe root record"));
    }
    let mut text = String::new();
    (&file).take(limit + 1).read_to_string(&mut text)?;
    if text.len() as u64 > limit {
        return Err(invalid("oversized registry record"));
    }
    Ok((file, text))
}

// What keeps an object that no other root does.
fn found_root(store: &Path, object: &Object) -> io::Result<Option<RootKind>> {
    if let Some(kind) = owner_root(store, object)? {
        return Ok(Some(kind));
    }
    let linked = links::recorded(store, object)? && links::has_extra_links(store, object)?;
    Ok(linked.then_some(RootKind::Linked))
}

/// A registered `kind` of root names other contents or references for `path`
/// than the object that `store` has or gets there.
fn other_contents(store: &Path, kind: &str, path: &str) -> io::Error {
    let entry = store.join(path.strip_prefix(metadata::PREFIX).unwrap_or(path));
    let fix = match kind {
        "lease" => "End the program that holds the lease and try again".to_owned(),
        _ => format!(
            "Only if somebody deleted the package it was made for by hand: delete {} and \
             install that package again. Otherwise leave it as it is",
            entry.display()
        ),
    };
    invalid(format!(
        "registered root disagrees with signed metadata: a {kind} holds {path} with other \
         contents or references. {fix}"
    ))
}

// The root that keeps an installed object this user does not wholly own,
// decided by the owner walk alone.
fn owner_root(store: &Path, object: &Object) -> io::Result<Option<RootKind>> {
    Ok(match store::ownership(store, object, false)? {
        store::Ownership::Own => None,
        store::Ownership::Foreign(_) => Some(RootKind::Foreign),
        store::Ownership::Unverifiable(_) => Some(RootKind::Unverifiable),
    })
}
