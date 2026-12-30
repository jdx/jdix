//! Objects renamed once into a store directory that several builds read.
//!
//! Each object is copied with its own closure alone, so its bytes don't depend on which
//! build needs it first.
use crate::fingerprint::{self, Alone, Made};
use crate::shared::{SharedObject, SharedObjects};
use crate::threads::{self, Job};
use crate::{StoreObject, canonical_object, check_overlap, copy_store, invalid, tree};
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

/// The inputs of one build in a store directory as long as `/nix/store`, as
/// [crate::relocate_store] writes them, with a record of each that shows later changes.
///
/// The builders that read the directory may write in it too, each under the names of its
/// own outputs. A process that one of them left running keeps that permission, and an
/// input can have such a name. So the objects are written and recorded in a directory
/// that no builder may write to, before they are renamed to their places, and compared
/// with their records before and after each use.
///
/// The rename changes the change time of the object's own entry, so nobody can tell if
/// something else did so too in that moment. In a directory, a change of anything
/// in it still shows. A file can have been opened for writing, and changes later
/// without a trace through memory that is mapped. So an object that is a file, and that
/// such a process may write to, must be added while the whole directory is out of its
/// reach, see [Self::held_at].
///
/// The caller authenticates the objects and their trees, as for [crate::relocate_trees],
/// and lets nobody remove or replace an object while a build uses it.
#[derive(Clone)]
pub struct StorePool {
    dir: PathBuf,
    /// Where the directory is now, if not at `dir`.
    held: Option<PathBuf>,
    records: PathBuf,
    objects: SharedObjects,
}

impl StorePool {
    /// `store` is what the files embed, and `dir` the canonical directory behind it,
    /// which need not exist yet. `records` is a private directory of the user's on the
    /// same file system, for the records alone. `objects` is a whole closure.
    pub fn new(
        store: &Path,
        dir: &Path,
        records: &Path,
        objects: Vec<SharedObject>,
    ) -> io::Result<Self> {
        tree::check_prefix(records)?;
        Ok(Self {
            dir: dir.to_owned(),
            held: None,
            records: records.to_owned(),
            objects: SharedObjects::in_store(store, dir, objects)?,
        })
    }

    /// The same objects while the directory is at `held`, from where the caller renames it
    /// to its place later. That changes nothing in it.
    pub fn held_at(&self, held: &Path) -> Self {
        Self {
            held: Some(held.to_owned()),
            ..self.clone()
        }
    }

    /// Whether `path` has an access control list, or one can't be read. On macOS a new
    /// file can get one from its directory, and with it others have access that its mode
    /// doesn't show.
    pub fn has_access_list(path: &Path) -> bool {
        fingerprint::has_acl(path)
    }

    /// The store paths of the objects that are not in the directory as they were
    /// recorded, by their metadata: missing ones and changed ones.
    pub fn missing(&self) -> io::Result<BTreeSet<String>> {
        self.failing(|object| object.unchanged())
    }

    /// [Self::missing] for the end of a build, which also reads each object that is a
    /// file: should the metadata ever miss a change of one, see [Self], its bytes show it.
    pub fn changed(&self) -> io::Result<BTreeSet<String>> {
        self.failing(|object| object.unchanged_with_file())
    }

    fn failing(&self, check: impl Fn(&Alone<'_>) -> bool + Sync) -> io::Result<BTreeSet<String>> {
        let objects: Vec<_> = self.objects.objects().map(|(object, _)| object).collect();
        let none = vec![Job::default(); objects.len()];
        let good = threads::each(&none, |at| Ok(check(&self.alone(objects[at]))))?;
        let failing = objects.iter().zip(good).filter(|(_, good)| !good);
        Ok(failing
            .map(|(object, _)| object.store_path.clone())
            .collect())
    }

    /// Write the `wanted` objects, by store path, into the empty private directory
    /// `stage` on the same file system, and rename them to their places. The caller lets
    /// nobody else add objects meanwhile. Returns those that could not be recorded,
    /// because something is at their place or changed them there.
    pub fn add(&self, wanted: &BTreeSet<String>, stage: &Path) -> io::Result<BTreeSet<String>> {
        let dir = self.held.as_ref().unwrap_or(&self.dir);
        tree::check_pool(dir)?;
        if fingerprint::has_acl(dir) {
            return Err(invalid("the store directory has an access control list"));
        }
        self.write(self.objects.sources(wanted)?, stage, Some(&self.objects))
    }

    /// Write all objects into the empty private directory `stage` and record them there,
    /// for a caller that then renames `stage` itself to the store directory. They are
    /// copied as one closure, exactly as [crate::relocate_store] does.
    pub fn fill(&self, stage: &Path) -> io::Result<()> {
        let all = self.objects.objects();
        let all = all.map(|(object, _)| object.store_path.clone()).collect();
        let failed = self.write(self.objects.sources(&all)?, stage, None)?;
        match failed.first() {
            Some(path) => Err(invalid(format!("{path} changed while it was recorded"))),
            None => Ok(()),
        }
    }

    fn write(
        &self,
        sources: Vec<(&StoreObject, PathBuf)>,
        stage: &Path,
        shared: Option<&SharedObjects>,
    ) -> io::Result<BTreeSet<String>> {
        tree::check_private(stage)?;
        let sources = (sources.into_iter())
            .map(|(object, tree)| {
                let tree = canonical_object(&tree)?;
                check_overlap(&tree, stage, &self.dir)?;
                Ok((object, tree))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let report = copy_store(&sources, self.objects.paths(), stage, shared)?;
        let written: Vec<_> = (sources.iter().zip(&report.objects))
            .map(|((object, _), relocated)| {
                let alone = self.alone(object);
                Made {
                    made: stage.join(alone.path.file_name().unwrap()),
                    alone,
                    tree_sha256: relocated.tree_sha256,
                }
            })
            .collect();
        let recorded = fingerprint::made(&self.records, &written, shared.is_some())?;
        let failed = sources.iter().zip(recorded).filter(|(_, good)| !good);
        Ok(failed
            .map(|((object, _), _)| object.store_path.clone())
            .collect())
    }

    /// The size of all files of the object whose record is at `record`, if this version
    /// wrote that. Files can share their space with others.
    pub fn recorded_size(record: &Path) -> Option<u64> {
        fingerprint::recorded_size(record)
    }

    fn alone<'a>(&self, object: &'a StoreObject) -> Alone<'a> {
        let name = &object.store_path[crate::paths::STORE.len()..];
        Alone {
            closure: None,
            object,
            path: self.dir.join(name),
            held: self.held.as_ref().map(|held| held.join(name)),
            manifest: self.records.join(name),
        }
    }
}
