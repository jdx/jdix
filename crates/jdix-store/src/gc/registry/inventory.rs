//! Retain authenticated object metadata independently of prefix ownership.
//! The store directory determines membership. A narinfo is never a live root.
use super::{
    Faults, Observation, Registry, StoreLock, identity, invalid, metadata, pending_record,
    read_private_record, store, sync_directory,
};
use crate::gc::{Entry, Inventory, Plan, Root};
use crate::{CachedObject, Client, Error, Installed, MAX_INFO, Object};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tempfile::{NamedTempFile, TempPath};

pub(super) const DIRECTORY: &str = "narinfo-v1";
const HEADER: u64 = 64 + 1; // hex identity and newline

fn key(path: &str) -> io::Result<String> {
    let hash = metadata::path_hash(path).ok_or_else(|| invalid("invalid inventory path"))?;
    Ok(format!("{hash}.narinfo"))
}

// Durable registrations do not take a Client. Keep a commitment to the
// signed identity alongside the proof so they can reject conflicts under
// the same registry lock. It is never a substitute for the signature.
fn header(object: &Object) -> io::Result<String> {
    Ok(format!("{}\n", crate::identity::hex(&identity(object)?)))
}

fn check_header(record: &str, object: &Object) -> io::Result<()> {
    let header = header(object)?;
    if !record.starts_with(&header) {
        return Err(invalid("conflicting signed inventory metadata"));
    }
    Ok(())
}

fn read_record(path: &Path) -> io::Result<String> {
    Ok(read_private_record(path, HEADER + MAX_INFO)?.1)
}

fn check_live_local(registry: &Path, store: &Path, object: &Object) -> io::Result<()> {
    let name = &object.store_path[metadata::PREFIX.len()..];
    let meta = match store.join(name).symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let Some(local) = super::local::current(registry, &object.store_path, &meta)? else {
        return Ok(());
    };
    if identity(&local)? != identity(object)? {
        return Err(invalid("conflicting local inventory metadata"));
    }
    Ok(())
}

// Return the directory of a matching proof so a durable claimant can
// sync its name under the same lock before making the root permanent.
pub(super) fn check_identity(registry: &Path, object: &Object) -> io::Result<Option<fs::File>> {
    let directory = registry.join(DIRECTORY);
    let check = || -> io::Result<fs::File> {
        let dir = store::open_private(&directory)?;
        let text = read_record(&directory.join(key(&object.store_path)?))?;
        check_header(&text, object)?;
        Ok(dir)
    };
    match check() {
        Ok(dir) => Ok(Some(dir)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // A recorded local output commits to its identity the same way.
            let Some(local) = super::local::recorded(registry, &object.store_path)? else {
                return Ok(None);
            };
            if identity(&local)? != identity(object)? {
                return Err(invalid("conflicting local inventory metadata"));
            }
            Ok(Some(store::open_private(
                &registry.join(super::local::DIRECTORY),
            )?))
        }
        Err(e) => Err(e),
    }
}

fn parse(record: &str, client: &Client, logical: &str) -> io::Result<Object> {
    let text = record
        .get(HEADER as usize..)
        .ok_or_else(|| invalid("truncated inventory metadata"))?;
    let object = client.parse(logical, text).map_err(invalid)?;
    check_header(record, &object)?;
    Ok(object)
}

/// Whether the store path has a recorded proof. One without is a local
/// output: see [super::local].
pub(super) fn has_record(registry: &Path, path: &str) -> io::Result<bool> {
    match registry.join(DIRECTORY).join(key(path)?).symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Remove the proof for `path` if it signs other contents than `nar`, the NAR
/// size and hash of the local output published there, whose references it
/// doesn't know. If a matching proof stays, every reference in `references`
/// must already be covered by it, or this fails closed so GC cannot drop a
/// dependency the caller relies on. Returns whether a proof is left. The
/// caller holds the registry's exclusive lock.
pub(super) fn supersede(
    registry: &Path,
    path: &str,
    nar: (u64, &str),
    references: &[String],
) -> io::Result<bool> {
    let directory = registry.join(DIRECTORY);
    match recorded(&directory, path) {
        Ok(None) => return Ok(false),
        Ok(Some(object)) if (object.nar_size, object.nar_hash.as_str()) == nar => {
            if !references.iter().all(|r| object.references.contains(r)) {
                return Err(invalid("conflicting signed inventory metadata"));
            }
            return Ok(true);
        }
        Ok(Some(_)) => {}
        // GC refuses a damaged proof, which only a repair may replace.
        Err(e) if e.kind() == io::ErrorKind::InvalidData => return Ok(true),
        Err(e) => return Err(e),
    }
    // The journal of an interrupted removal may need the proof to finish.
    // GC notices that the entry has other contents (see [Observation::superseded]),
    // which scans file contents for references, so if the caller also declared
    // explicit references we cannot safely drop them while the old proof stays.
    match registry.join(super::reclaim::DIRECTORY).symlink_metadata() {
        Ok(_) => {
            if !references.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "unfinished reclamation journal prevents recording local references over an existing signed proof",
                ));
            }
            return Ok(true);
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    fs::remove_file(directory.join(key(path)?))?;
    sync_directory(&store::open_private(&directory)?)?;
    Ok(false)
}

/// Remove proofs an interrupted install left under their temporary names,
/// which nothing reads. The caller holds the store's exclusive lock, so no
/// install is still writing one.
pub(super) fn clear_pending(registry: &Path) -> io::Result<()> {
    let directory = registry.join(DIRECTORY);
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        if super::is_pending(&entry.file_name()) && entry.file_type()?.is_file() {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// The signed object whose proof is recorded for `path`, as the proof
/// records it, its signature unchecked, or None without one.
pub(super) fn recorded(directory: &Path, path: &str) -> io::Result<Option<Object>> {
    let record = match read_record(&directory.join(key(path)?)) {
        Ok(record) => record,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let text = record
        .get(HEADER as usize..)
        .ok_or_else(|| invalid("truncated inventory metadata"))?;
    let object = Client::parse_recorded(path, text).map_err(invalid)?;
    check_header(&record, &object)?;
    Ok(Some(object))
}

pub(super) fn authenticated(directory: &Path, client: &Client, path: &str) -> io::Result<Object> {
    parse(&read_record(&directory.join(key(path)?))?, client, path)
}

impl Registry {
    /// The signed object installed at `store_path`, as its retained proof
    /// records it, to lease or pin while it is in use, like
    /// [Self::local] for a local output. None if nothing is there or it has
    /// no proof. The proof's signature is not checked: the object is fit
    /// only to register a root against, which retains it and authorizes
    /// nothing, and a root must match the identity recorded with the proof.
    /// Use [Self::objects] with the trusted key to authenticate it.
    ///
    /// This takes no lock, so GC may remove the object once it returns.
    /// Register the lease or pin on the object it returns, then call this
    /// again and use the object only if it returns the same one, and hold
    /// the lease through the last use.
    pub fn signed(&self, store_path: &str) -> io::Result<Option<Object>> {
        key(store_path)?;
        let name = &store_path[metadata::PREFIX.len()..];
        match self.store.join(name).symlink_metadata() {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
        let registry = self.store.join(super::DIRECTORY);
        store::open_private(&registry)?;
        recorded(&registry.join(DIRECTORY), store_path)
    }

    /// Read signed metadata for every installed object, including unowned
    /// dependencies. Uses no network, prefix metadata or live-root assumptions.
    /// Requires the same trusted signing key used by [Self::install].
    ///
    /// Pass these objects as entries with no timestamps to [Self::observe],
    /// accounting separately for all external roots. That step rechecks the
    /// store membership, reference graph and live registry, and the root
    /// metadata of every installed tree. It hashes the full contents only of
    /// objects nothing retains, the ones a caller may remove, and in a store
    /// with local outputs also those of signed objects that changed since they
    /// were last hashed. A retained tree is hashed when a durable root is
    /// registered for it and on warm reuse, so damage inside it never blocks
    /// unrelated reclamation. A warm [Self::install] checks one retained tree.
    /// [Self::pin] checks it too, but then retains it and its dependencies
    /// permanently.
    /// This list alone does not authorize use or deletion.
    ///
    /// Returns WouldBlock during publication. A local output, such as one
    /// built here, that [crate::system::SystemStore::import_nar] recorded is
    /// listed from its record, with an empty `url`. An entry with neither a
    /// proof nor a current record is left out: GC keeps it and every object
    /// its files or links name, see [crate::gc::RootKind::Local]. So is a
    /// recorded one that names such an entry. An interrupted install, a
    /// pre-registry store or a direct [Client::install] leave such entries
    /// too. Retry [Self::install] with authenticated narinfos to record
    /// their proofs on warm reuse, after which GC can remove them. Damaged or conflicting records require
    /// reconciliation with all writers stopped. Never treat an error as an
    /// empty inventory. Older registry readers reject the new metadata
    /// directory, so only use compatible readers and writers in this store.
    pub fn objects(&self, client: &Client) -> io::Result<Vec<Object>> {
        self.observation()?.objects(client)
    }
}

// Which object's references nobody can tell, so that nothing can be removed.
fn unread(path: &str, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("cannot read the record of {path}: {error}"),
    )
}

impl Observation<'_> {
    pub(super) fn with_plan<T>(
        &self,
        client: &Client,
        (now, grace): (u64, u64),
        roots: &[Root<'_>],
        select: impl for<'p> Fn(&Plan<'p>) -> Vec<&'p Object>,
        faults: &mut Faults,
        inspect: impl FnOnce(Plan<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        let objects = self.objects(client)?;
        let entries: Vec<_> = objects
            .iter()
            .map(|object| Entry {
                object,
                unreferenced_since: None,
            })
            .collect();
        let inventory = Inventory {
            complete: true,
            entries: &entries,
            roots,
        };
        let plan = self.observe(&inventory, now, grace, select, faults)?;
        inspect(plan)
    }

    pub(super) fn objects(&self, client: &Client) -> io::Result<Vec<Object>> {
        let registry = self.registry.store.join(super::DIRECTORY);
        store::open_private(&registry)?;
        let directory = registry.join(DIRECTORY);
        let mut objects = Vec::new();
        let mut locals = Vec::new();
        // Whether any proof was ever recorded, checked once.
        let mut proofs = None;
        let claimed = store::Claimed::read(&self.registry.store)?;
        for entry in fs::read_dir(&self.registry.store)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == super::DIRECTORY {
                continue;
            }
            let name = name.to_str().ok_or_else(|| invalid("invalid store name"))?;
            // A build writing this name in place has no proof to load yet,
            // and may have left anything there so far.
            claimed.refuse(&self.registry.store, name)?;
            let kind = entry.file_type()?;
            if !kind.is_dir() && !kind.is_file() && !kind.is_symlink() {
                return Err(invalid("unexpected store object type"));
            }
            let recorded = match proofs {
                Some(recorded) => recorded,
                None => {
                    let recorded = match store::open_private(&directory) {
                        Ok(_) => true,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                        Err(e) => return Err(e),
                    };
                    proofs = Some(recorded);
                    recorded
                }
            };
            let path = format!("{}{name}", metadata::PREFIX);
            if recorded {
                match authenticated(&directory, client, &path) {
                    Ok(object) => {
                        objects.push(object);
                        continue;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(unread(&path, e)),
                }
            }
            // A local output. One without a current record is left out, and
            // the snapshot keeps it and what it names. See [super::local].
            if let Some(local) =
                super::local::current(&registry, &path, &entry.path().symlink_metadata()?)
                    .map_err(|e| unread(&path, e))?
            {
                if kind.is_symlink() && !store::is_store_root_link(&entry.path())? {
                    return Err(invalid("unexpected store object type"));
                }
                locals.push(local);
            } else if kind.is_symlink() && !store::is_local_root_link(&entry.path())? {
                return Err(invalid("unexpected store object type"));
            }
        }
        let (locals, _kept) = super::local::resolve(&objects, locals);
        objects.extend(locals);
        objects.sort_unstable_by(|a, b| a.store_path.cmp(&b.store_path));
        Ok(objects)
    }
}

/// The exact narinfos an install fetched, by cache key, until each is written
/// as its object's proof. Only collects bounded narinfos, never an archive.
#[derive(Default)]
struct Infos(Mutex<HashMap<String, Vec<u8>>>);

enum Response<R> {
    Info(Cursor<Vec<u8>>),
    Archive(R),
}

impl<R: Read> Read for Response<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Info(input) => input.read(buf),
            Self::Archive(input) => input.read(buf),
        }
    }
}

impl Infos {
    fn keep<R: Read>(&self, key: &str, input: R) -> io::Result<Response<R>> {
        if !key.ends_with(".narinfo") {
            return Ok(Response::Archive(input));
        }
        let mut data = Vec::new();
        input.take(MAX_INFO + 1).read_to_end(&mut data)?;
        let mut infos = self.0.lock().unwrap_or_else(|e| e.into_inner());
        infos.insert(key.to_owned(), data.clone());
        Ok(Response::Info(Cursor::new(data)))
    }

    fn take(&self, key: &str) -> io::Result<Vec<u8>> {
        let mut infos = self.0.lock().unwrap_or_else(|e| e.into_inner());
        infos.remove(key).ok_or_else(|| invalid("missing narinfo"))
    }
}

/// Checks an install against the registry and records its proofs, as the
/// installer reports each step.
struct Recorder<'a> {
    registry: &'a Registry,
    client: &'a Client,
    infos: &'a Infos,
    /// Where the proofs go, and the registry above it.
    directory: PathBuf,
    parent: PathBuf,
    /// Proofs written before the flush of their batch, by name, which only
    /// need a rename once their object is published.
    prepared: HashMap<String, TempPath>,
}

impl<'a> Recorder<'a> {
    fn new(registry: &'a Registry, client: &'a Client, infos: &'a Infos) -> Self {
        let parent = registry.store.join(super::DIRECTORY);
        Self {
            registry,
            client,
            infos,
            directory: parent.join(DIRECTORY),
            parent,
            prepared: HashMap::new(),
        }
    }

    fn event(&mut self, event: store::InstallEvent<'_>) -> io::Result<()> {
        use store::InstallEvent;
        match event {
            InstallEvent::Selected(selection) => self.selected(selection),
            InstallEvent::Staged(objects) => self.staged(objects),
            InstallEvent::Publishing(objects) => {
                // Leases can start even for an absent tree. Check again
                // under the rename lock, after the last transport call.
                self.registry.check_objects(objects.iter().copied())?;
                for object in objects {
                    has_proof(&self.directory, self.client, object)?;
                }
                Ok(())
            }
            InstallEvent::Verified(object, publication) => self.verified(object, publication),
            InstallEvent::Reported => sync_directory(&store::open_private(&self.directory)?),
        }
    }

    fn selected(&self, selection: &[CachedObject]) -> io::Result<()> {
        let guard = StoreLock::exclusive(store::open_private(&self.parent)?)?;
        if let Err(err) = fs::DirBuilder::new().mode(0o700).create(&self.directory)
            && err.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(err);
        }
        // Persist any proofs left visible by a failed writer
        // before allowing transport callbacks to take pins.
        sync_directory(&store::open_private(&self.directory)?)?;
        sync_directory(guard.file())?;
        // Reject known conflicts before requesting any archive.
        let objects = selection.iter().map(|item| &item.object);
        self.registry.check_objects(objects.clone())?;
        for object in objects {
            if !has_proof(&self.directory, self.client, object)? {
                check_live_local(&self.parent, &self.registry.store, object)?;
            }
            super::links::recorded(&self.registry.store, object)?;
        }
        Ok(())
    }

    // The flush of the staged trees also makes these durable. Nothing reads
    // one under its temporary name, and an install that fails removes it.
    fn staged(&mut self, objects: &[&Object]) -> io::Result<()> {
        for object in objects {
            let name = key(&object.store_path)?;
            // A proof outlives a reclaimed tree. It is checked before the
            // tree is published again.
            if has_record(&self.parent, &object.store_path)? {
                continue;
            }
            let file = self.write(object, &name)?;
            self.prepared.insert(name, file.into_temp_path());
        }
        Ok(())
    }

    fn write(&self, object: &Object, name: &str) -> io::Result<NamedTempFile> {
        let mut file = pending_record(&self.directory)?;
        file.write_all(header(object)?.as_bytes())?;
        file.write_all(&self.infos.take(name)?)?;
        Ok(file)
    }

    fn verified(&mut self, object: &Object, publication: Option<&StoreLock>) -> io::Result<()> {
        // A new tree is still locked. For warm reuse an earlier
        // writer may have left a tree without evidence. Check
        // its current owners before filling that gap.
        let _warm = if publication.is_none() {
            Some(StoreLock::exclusive(store::open_private(&self.parent)?)?)
        } else {
            None
        };
        let name = key(&object.store_path)?;
        let prepared = self.prepared.remove(&name);
        if has_proof(&self.directory, self.client, object)? {
            return Ok(());
        }
        if publication.is_none() {
            self.registry.check_objects([object])?;
        }
        // A live recorded local output commits to its identity, including its
        // references. Never overwrite its retention edges with a conflicting
        // first signed proof.
        check_live_local(&self.parent, &self.registry.store, object)?;
        // A link record is a commitment too. Both are written
        // under this registry lock, so neither can contradict
        // the other.
        super::links::recorded(&self.registry.store, object)?;
        // The report of the whole batch syncs the names of its proofs.
        let batched = prepared.is_some() && publication.is_some();
        let mut file = match prepared {
            Some(file) => file,
            None => {
                let file = self.write(object, &name)?;
                file.as_file().sync_all()?;
                file.into_temp_path()
            }
        };
        renameat_with(
            CWD,
            &*file,
            CWD,
            self.directory.join(name),
            RenameFlags::NOREPLACE,
        )?;
        file.disable_cleanup(true);
        if batched {
            return Ok(());
        }
        sync_directory(&store::open_private(&self.directory)?)
    }

    // Another writer can rename a proof after our initial check and
    // fail its directory sync. Reused proofs are immutable, so one
    // final sync after all reads covers every such handoff.
    fn finish(self) -> Result<(), Error> {
        store::open_private(&self.directory)
            .and_then(|dir| sync_directory(&dir))
            .map_err(|source| Error::Store {
                path: self.directory.display().to_string(),
                source,
            })
    }
}

impl Registry {
    // The installer's normal per-closure limits apply. Persist the exact
    // bytes it authenticated.
    pub(super) fn install_recorded<R: Read>(
        &self,
        client: &Client,
        root: &str,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Vec<Installed>, Error> {
        let infos = Infos::default();
        let mut recorder = Recorder::new(self, client, &infos);
        let verbatim = crate::system::is_system_store(&self.store);
        let installed = client.install_roots(
            &[root],
            &self.store,
            |key| infos.keep(key, fetch(key)?),
            verbatim,
            |event| recorder.event(event),
        )?;
        recorder.finish()?;
        Ok(installed)
    }

    pub(super) fn install_recorded_concurrent<R: Read>(
        &self,
        client: &Client,
        root: &str,
        max_in_flight: usize,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
    ) -> Result<Vec<Installed>, Error> {
        let infos = Infos::default();
        let mut recorder = Recorder::new(self, client, &infos);
        let verbatim = crate::system::is_system_store(&self.store);
        let installed = client.install_concurrent(
            root,
            &self.store,
            max_in_flight,
            verbatim,
            |key| infos.keep(key, fetch(key)?),
            |event| recorder.event(event),
        )?;
        recorder.finish()?;
        Ok(installed)
    }

    /// Check every live and durable root that names one of `objects`.
    pub(super) fn check_objects<'o>(
        &self,
        objects: impl IntoIterator<Item = &'o Object>,
    ) -> io::Result<()> {
        let objects: HashMap<_, _> = objects
            .into_iter()
            .map(|object| (object.store_path.as_str(), object))
            .collect();
        self.check_roots(|path, _| Ok(objects.get(path).copied()))
    }
}

// Recompression or another mirror does not change the signed identity.
// Never silently replace signed edges.
fn has_proof(directory: &Path, client: &Client, object: &Object) -> io::Result<bool> {
    match read_record(&directory.join(key(&object.store_path)?)) {
        Ok(text) => {
            check_header(&text, object)?;
            parse(&text, client, &object.store_path)?;
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}
