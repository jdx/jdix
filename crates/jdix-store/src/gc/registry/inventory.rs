//! Retain authenticated object metadata independently of prefix ownership.
//! The store directory determines membership. A narinfo is never a live root.
use super::{
    Observation, Registry, StoreLock, identity, invalid, metadata, pending_record,
    read_private_record, store, sync_directory,
};
use crate::gc::{Entry, Inventory, Plan, Root};
use crate::{Client, Error, Installed, MAX_INFO, Object};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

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

/// The signed object whose proof is recorded for `path`, as the proof
/// records it, its signature unchecked, or None without one.
fn recorded(directory: &Path, path: &str) -> io::Result<Option<Object>> {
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
    /// objects nothing retains, the ones a caller may remove. A retained
    /// tree is hashed when a durable root is registered for it and on warm
    /// reuse, so damage inside it never blocks unrelated reclamation. A warm
    /// [Self::install] checks one retained tree. [Self::pin] checks it too,
    /// but then retains it and its dependencies permanently.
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

impl Observation<'_> {
    pub(super) fn with_plan<T>(
        &self,
        client: &Client,
        now: u64,
        grace: u64,
        roots: &[Root<'_>],
        verify: impl FnOnce(&Plan<'_>) -> io::Result<()>,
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
        let plan = self.observe(&inventory, now, grace, verify)?;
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
                    Err(e) => return Err(e),
                }
            }
            // A local output. One without a current record is left out, and
            // the snapshot keeps it and what it names. See [super::local].
            if let Some(local) =
                super::local::current(&registry, &path, &entry.path().symlink_metadata()?)?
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

impl Registry {
    // Only collect bounded narinfos, never buffer an archive. The installer's
    // normal per-closure limits apply. Persist the exact bytes it authenticated.
    pub(super) fn install_recorded<R: Read>(
        &self,
        client: &Client,
        root: &str,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Vec<Installed>, Error> {
        use store::InstallEvent;
        let infos = RefCell::new(HashMap::new());
        let registry = self.store.join(super::DIRECTORY);
        let directory = registry.join(DIRECTORY);
        let installed = client.install_roots(
            &[root],
            &self.store,
            |key| -> io::Result<Box<dyn Read + '_>> {
                let input = fetch(key)?;
                if !key.ends_with(".narinfo") {
                    return Ok(Box::new(input));
                }
                let mut data = Vec::new();
                input.take(MAX_INFO + 1).read_to_end(&mut data)?;
                infos.borrow_mut().insert(key.to_owned(), data.clone());
                Ok(Box::new(Cursor::new(data)))
            },
            false,
            |event| match event {
                InstallEvent::Selected(selection) => {
                    let guard = StoreLock::exclusive(store::open_private(&registry)?)?;
                    if let Err(err) = fs::DirBuilder::new().mode(0o700).create(&directory)
                        && err.kind() != io::ErrorKind::AlreadyExists
                    {
                        return Err(err);
                    }
                    // Persist any proofs left visible by a failed writer
                    // before allowing transport callbacks to take pins.
                    sync_directory(&store::open_private(&directory)?)?;
                    sync_directory(guard.file())?;
                    // Reject known conflicts before requesting any archive.
                    let objects: HashMap<_, _> = selection
                        .iter()
                        .map(|item| (item.object.store_path.as_str(), &item.object))
                        .collect();
                    self.check_roots(|path, _| Ok(objects.get(path).copied()))?;
                    for object in objects.into_values() {
                        has_proof(&directory, client, object)?;
                        super::links::recorded(&self.store, object)?;
                    }
                    Ok(())
                }
                InstallEvent::Publishing(object) => {
                    // Leases can start even for an absent tree. Check again
                    // under the rename lock, after the last transport call.
                    self.check_object(object)?;
                    has_proof(&directory, client, object)?;
                    Ok(())
                }
                InstallEvent::Verified(object, publication) => {
                    // A new tree is still locked. For warm reuse an earlier
                    // writer may have left a tree without evidence. Check
                    // its current owners before filling that gap.
                    let _warm = if publication.is_none() {
                        Some(StoreLock::exclusive(store::open_private(&registry)?)?)
                    } else {
                        None
                    };
                    if has_proof(&directory, client, object)? {
                        return Ok(());
                    }
                    if publication.is_none() {
                        self.check_object(object)?;
                    }
                    // A link record is a commitment too. Both are written
                    // under this registry lock, so neither can contradict
                    // the other.
                    super::links::recorded(&self.store, object)?;
                    let name = key(&object.store_path)?;
                    let bytes = infos
                        .borrow_mut()
                        .remove(&name)
                        .ok_or_else(|| invalid("missing narinfo"))?;
                    let mut file = pending_record(&directory)?;
                    file.write_all(header(object)?.as_bytes())?;
                    file.write_all(&bytes)?;
                    file.as_file().sync_all()?;
                    renameat_with(
                        CWD,
                        file.path(),
                        CWD,
                        directory.join(name),
                        RenameFlags::NOREPLACE,
                    )?;
                    file.disable_cleanup(true);
                    sync_directory(&store::open_private(&directory)?)
                }
            },
        )?;
        // Another writer can rename a proof after our initial check and
        // fail its directory sync. Reused proofs are immutable, so one
        // final sync after all reads covers every such handoff.
        store::open_private(&directory)
            .and_then(|dir| sync_directory(&dir))
            .map_err(|source| Error::Store {
                path: directory.display().to_string(),
                source,
            })?;
        Ok(installed)
    }

    pub(super) fn check_object(&self, object: &Object) -> io::Result<()> {
        self.check_roots(|path, _| Ok((path == object.store_path).then_some(object)))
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
