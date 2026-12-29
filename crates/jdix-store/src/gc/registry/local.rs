//! Local outputs: store entries with no signed proof, such as an output
//! built and published here, or an input imported for a build that writes
//! in place.
//!
//! [crate::system::SystemStore::import_nar] records each one it publishes
//! into a store with a registry, at `local-v1/<hash>.local`: its NAR hash
//! and size, the inode of the entry it was recorded for, and the store
//! entries whose hash part appears anywhere in its file contents, entry
//! names or link targets, as Nix finds the references of what it builds. GC then treats it as an
//! object like any signed one: it keeps it while a root or another kept
//! object needs it, and otherwise rehashes it against the recorded NAR hash
//! and removes it.
//!
//! An entry is kept, never removed, with every object it names when it has
//! no record, its record is for an entry since replaced, or one of its
//! references is itself kept that way. Such an entry is scanned for what
//! it names on every pass. A scan can only keep more objects, never make
//! removing another one unsafe.
//!
//! A signed proof outlives its object. A local output with other contents
//! at the same path removes it, so that its own record counts. Up to 1.7.0
//! the proof stayed and the output got no record. GC finds those by their
//! contents and also keeps what they name.
use super::{
    RootKind, StoreLock, identity, invalid, inventory, is_pending, metadata, pending_record,
    read_private_record, store,
};
use crate::{Compression, Object, dirs};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

pub(super) const DIRECTORY: &str = "local-v1";
const HEADER: &str = "mise-pkg local v1\n";
const LEASE_HEADER: &str = "mise-pkg unrecorded lease v1\n";
/// A record names at most one reference per store entry.
const MAX_RECORD: u64 = 16 << 20;

/// Live lease on a store entry that currently has neither a signed proof nor
/// a current local record, protecting it if a concurrent warm import or signed
/// install records the entry while a consumer is still reading it.
#[must_use]
pub struct UnrecordedLease {
    _guard: StoreLock,
}

fn encode_unrecorded_lease(store_path: &str, nar_hash: &str) -> io::Result<(String, String)> {
    if metadata::path_hash(store_path).is_none() {
        return Err(invalid("invalid root path"));
    }
    if !nar_hash
        .strip_prefix("sha256:")
        .is_some_and(metadata::digest)
    {
        return Err(invalid("invalid root metadata"));
    }
    let record = format!("{LEASE_HEADER}{store_path}\n{nar_hash}\n");
    let name = unrecorded_lease_name(&record);
    Ok((name, record))
}

fn unrecorded_lease_name(record: &str) -> String {
    format!(
        "lease-{}",
        crate::identity::hex(&Sha256::digest(record.as_bytes()))
    )
}

pub(super) fn check_leases<'a>(
    registry: &Path,
    lookup: &mut impl FnMut(&str, RootKind) -> io::Result<Option<&'a Object>>,
) -> io::Result<()> {
    let directory = registry.join(DIRECTORY);
    match store::open_private(&directory) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if !entry.file_type()?.is_file() {
            return Err(invalid("unexpected local registry entry"));
        }
        if is_pending(&name) {
            read_private_record(&entry.path(), MAX_RECORD)?;
            continue;
        }
        let Some(name_str) = name.to_str() else {
            return Err(invalid("unexpected local registry entry"));
        };
        if let Some(stem) = name_str.strip_suffix(".local")
            && stem.len() == HASH
            && stem.bytes().all(is_hash_byte)
        {
            continue;
        }
        let (file, record) = read_private_record(&entry.path(), super::MAX_RECORD)?;
        if name_str != unrecorded_lease_name(&record) {
            return Err(invalid("invalid unrecorded lease record"));
        }
        let bad = || invalid("invalid unrecorded lease record");
        let mut lines = record
            .strip_prefix(LEASE_HEADER)
            .ok_or_else(bad)?
            .split('\n');
        let path = lines.next().ok_or_else(bad)?;
        let hash = lines.next().ok_or_else(bad)?;
        if !lines.next().is_some_and(str::is_empty)
            || lines.next().is_some()
            || metadata::path_hash(path).is_none()
            || !hash.strip_prefix("sha256:").is_some_and(metadata::digest)
        {
            return Err(bad());
        }
        match StoreLock::try_exclusive(file) {
            Ok(_idle) => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        if let Some(object) = lookup(path, RootKind::Lease)?
            && object.nar_hash != hash
        {
            let store = registry.parent().unwrap_or(registry);
            return Err(super::other_contents(store, "lease", path));
        }
    }
    Ok(())
}

/// The length of a store path's hash part.
const HASH: usize = 32;
const CHUNK: usize = 64 << 10;

type Hash = [u8; HASH];

fn is_hash_byte(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'a'..=b'd' | b'f'..=b'n' | b'p'..=b's' | b'v'..=b'z')
}

fn hash_of(path: &str) -> Option<Hash> {
    let name = path.strip_prefix(metadata::PREFIX)?;
    name.as_bytes().get(..HASH)?.try_into().ok()
}

fn key(path: &str) -> io::Result<String> {
    let hash = metadata::path_hash(path).ok_or_else(|| invalid("invalid local output path"))?;
    Ok(format!("{hash}.local"))
}

/// Add to `found` every hash of `known` in `bytes`. `carried` leading bytes
/// were already checked as part of an earlier buffer.
fn scan(bytes: &[u8], carried: usize, known: &HashSet<Hash>, found: &mut BTreeSet<Hash>) {
    let mut run = 0;
    for (end, &byte) in bytes.iter().enumerate() {
        run = if is_hash_byte(byte) { run + 1 } else { 0 };
        if run >= HASH && end >= carried {
            let window: Hash = bytes[end + 1 - HASH..=end].try_into().unwrap();
            if known.contains(&window) {
                found.insert(window);
            }
        }
    }
}

/// The hashes of `known` that the tree at `path` names in its files or
/// link targets. Links are read, never followed. With `on`, the mount the
/// tree is on, a directory or file on another one is an error, and so is
/// anything that no NAR can hold.
fn scan_tree(
    path: &Path,
    known: &HashSet<Hash>,
    on: Option<(bool, u64)>,
) -> io::Result<BTreeSet<Hash>> {
    let mut found = BTreeSet::new();
    let mut pending: Vec<PathBuf> = vec![path.to_owned()];
    let context = |path: &Path, error: io::Error| {
        io::Error::new(
            error.kind(),
            format!(
                "cannot read {} to find its references: {error}",
                path.display()
            ),
        )
    };
    let same_mount = |path: &Path, file: &File| match on {
        Some(on) if dirs::mount(file).map_err(|e| context(path, e))? != on => {
            Err(context(path, invalid("something is mounted there")))
        }
        _ => Ok(()),
    };
    while let Some(path) = pending.pop() {
        let meta = path.symlink_metadata().map_err(|e| context(&path, e))?;
        if meta.is_symlink() {
            let target = fs::read_link(&path).map_err(|e| context(&path, e))?;
            scan(target.as_os_str().as_encoded_bytes(), 0, known, &mut found);
        } else if meta.is_dir() {
            if on.is_some() {
                same_mount(&path, &File::open(&path).map_err(|e| context(&path, e))?)?;
            }
            for entry in fs::read_dir(&path).map_err(|e| context(&path, e))? {
                let entry = entry.map_err(|e| context(&path, e))?;
                // Entry names are in the NAR too.
                scan(entry.file_name().as_encoded_bytes(), 0, known, &mut found);
                pending.push(entry.path());
            }
        } else if meta.is_file() {
            let mut file = File::open(&path).map_err(|e| context(&path, e))?;
            same_mount(&path, &file)?;
            let mut buffer = vec![0; HASH - 1 + CHUNK];
            let mut carried = 0;
            loop {
                let read = file
                    .read(&mut buffer[carried..])
                    .map_err(|e| context(&path, e))?;
                if read == 0 {
                    break;
                }
                let filled = carried + read;
                scan(&buffer[..filled], carried, known, &mut found);
                let keep = filled.min(HASH - 1);
                buffer.copy_within(filled - keep..filled, 0);
                carried = keep;
            }
        } else if on.is_some() {
            let error = invalid("it is not a file, a directory or a link");
            return Err(context(&path, error));
        }
    }
    Ok(found)
}

/// The objects of `known` that the tree at `path` names.
pub(super) fn references<'a>(path: &Path, known: &[&'a Object]) -> io::Result<Vec<&'a Object>> {
    references_on(path, known, None)
}

/// [references], but an error if anything is mounted in the object `name` of
/// `store`, or on it.
pub(super) fn unmounted_references<'a>(
    store: &Path,
    name: &str,
    known: &[&'a Object],
) -> io::Result<Vec<&'a Object>> {
    let on = dirs::mount(store::open_private(store)?)?;
    references_on(&store.join(name), known, Some(on))
}

fn references_on<'a>(
    path: &Path,
    known: &[&'a Object],
    on: Option<(bool, u64)>,
) -> io::Result<Vec<&'a Object>> {
    let by_hash: HashMap<Hash, &Object> = known
        .iter()
        .filter_map(|object| Some((hash_of(&object.store_path)?, *object)))
        .collect();
    let hashes = by_hash.keys().copied().collect();
    Ok(scan_tree(path, &hashes, on)?
        .iter()
        .map(|hash| by_hash[hash])
        .collect())
}

/// Whether `store` may hold local outputs. Only the system store does, and a
/// store with records of them.
pub(super) fn possible(store: &Path) -> io::Result<bool> {
    if crate::system::is_system_store(store) {
        return Ok(true);
    }
    match store
        .join(super::DIRECTORY)
        .join(DIRECTORY)
        .symlink_metadata()
    {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// The full store paths of every entry in `store`, by hash part.
fn entries(store: &Path) -> io::Result<HashMap<Hash, String>> {
    let mut entries = HashMap::new();
    for entry in fs::read_dir(store)? {
        let name = entry?.file_name();
        let Some(name) = name.to_str() else { continue };
        let path = format!("{}{name}", metadata::PREFIX);
        if name.starts_with('.') || metadata::path_hash(&path).is_none() {
            continue;
        }
        if let Some(hash) = hash_of(&path) {
            entries.insert(hash, path);
        }
    }
    Ok(entries)
}

#[cfg(test)]
thread_local! {
    /// The inode number that every entry has on this thread, as if the
    /// system had given a new one the number of a deleted one.
    pub(crate) static INODE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn inode(entry: &fs::Metadata) -> u64 {
    #[cfg(test)]
    if let Some(inode) = INODE.get() {
        return inode;
    }
    entry.ino()
}

/// A recorded local output and the inode of the entry it was recorded for.
struct Record {
    object: Object,
    inode: u64,
}

fn encode(record: &Record) -> String {
    let object = &record.object;
    format!(
        "{HEADER}{}\n{}\n{}\n{}\n{}\n",
        object.store_path,
        object.nar_hash,
        object.nar_size,
        record.inode,
        object.references.join(" ")
    )
}

fn object(store_path: &str, nar_hash: &str, nar_size: u64, references: Vec<String>) -> Object {
    Object {
        store_path: store_path.to_owned(),
        nar_hash: nar_hash.to_owned(),
        nar_size,
        references,
        // As if served as an uncompressed NAR: there is no cache to fetch it
        // from again.
        url: String::new(),
        compression: Compression::None,
        file_hash: nar_hash.to_owned(),
        file_size: nar_size,
    }
}

fn parse(text: &str, path: &str) -> io::Result<Record> {
    let bad = || invalid("invalid local output record");
    let mut lines = text.strip_prefix(HEADER).ok_or_else(bad)?.split('\n');
    let mut next = || lines.next().ok_or_else(bad);
    let (store_path, nar_hash, size, inode, references) =
        (next()?, next()?, next()?, next()?, next()?);
    if store_path != path || !next()?.is_empty() || lines.next().is_some() {
        return Err(bad());
    }
    let references = references
        .split(' ')
        .filter(|reference| !reference.is_empty())
        .map(str::to_owned)
        .collect();
    let record = Record {
        object: object(
            store_path,
            nar_hash,
            size.parse().map_err(|_| bad())?,
            references,
        ),
        inode: inode.parse().map_err(|_| bad())?,
    };
    // Checks the hash, size and references.
    identity(&record.object)?;
    Ok(record)
}

fn read(registry: &Path, path: &str) -> io::Result<Option<Record>> {
    match read_private_record(&registry.join(DIRECTORY).join(key(path)?), MAX_RECORD) {
        Ok((_, text)) => parse(&text, path).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The recorded object for `path`, whatever entry is there now, as for a
/// tree detached for removal or a root being registered.
pub(super) fn recorded(registry: &Path, path: &str) -> io::Result<Option<Object>> {
    Ok(read(registry, path)?.map(|record| record.object))
}

/// The recorded object for the entry at `path`, whose metadata is `entry`,
/// if its record is for that entry and not one it replaced.
pub(super) fn current(
    registry: &Path,
    path: &str,
    entry: &fs::Metadata,
) -> io::Result<Option<Object>> {
    Ok(read(registry, path)?
        .filter(|record| record.inode == inode(entry))
        .map(|record| record.object))
}

/// Split recorded local outputs into those GC can treat as objects, every
/// reference of which is one too, and those it keeps as they are.
pub(super) fn resolve(signed: &[Object], mut locals: Vec<Object>) -> (Vec<Object>, Vec<Object>) {
    let mut known: HashSet<String> = signed
        .iter()
        .chain(&locals)
        .map(|object| object.store_path.clone())
        .collect();
    let mut kept = Vec::new();
    loop {
        let (sound, unsound): (Vec<_>, Vec<_>) = locals.into_iter().partition(|object| {
            object
                .references
                .iter()
                .all(|reference| known.contains(reference))
        });
        if unsound.is_empty() {
            return (sound, kept);
        }
        for object in &unsound {
            known.remove(&object.store_path);
        }
        kept.extend(unsound);
        locals = sound;
    }
}

/// Record the local output just published or found at `store_path` in
/// `store`, with NAR `(nar_size, nar_hash)`, if the store has a registry
/// and the path has no signed proof of these contents. Its references are
/// `references`, the complete set the caller authenticated, with every
/// store entry its files name too. One not in the store yet keeps the
/// output as if unrecorded until it is, so the order of imports never
/// matters. A record already current for the entry stays when it lists
/// every reference declared now, so a warm import never changes what roots
/// registered against it. Otherwise it is rewritten with them all: a root
/// registered against the old record then fails closed rather than let GC
/// remove a reference. The caller holds the store's shared lock, so no GC
/// pass runs until the record is in place. A crash before that leaves the
/// output unrecorded, so kept.
pub(crate) fn record(
    store: &Path,
    store_path: &str,
    (nar_size, nar_hash): (u64, &str),
    references: &[String],
) -> io::Result<()> {
    let registry = store.join(super::DIRECTORY);
    match store::open_private(&registry) {
        Ok(_) => {}
        // No registry, so no GC.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    if inventory::supersede(&registry, store_path, (nar_size, nar_hash), references)? {
        return Ok(());
    }
    let name = store_path
        .strip_prefix(metadata::PREFIX)
        .ok_or_else(|| invalid("invalid local output path"))?;
    let path = store.join(name);
    let meta = path.symlink_metadata()?;
    let inode = inode(&meta);
    let mut references: BTreeSet<_> = references.iter().cloned().collect();
    if let Some(current) = current(&registry, store_path, &meta)? {
        if references.iter().all(|r| current.references.contains(r)) {
            // An earlier attempt may have renamed it into place and failed
            // before syncing `local-v1` or its entry in the registry.
            super::sync_directory(&store::open_private(&registry)?)?;
            return super::sync_directory(&store::open_private(&registry.join(DIRECTORY))?);
        }
        references.extend(current.references);
    }
    let entries = entries(store)?;
    let hashes = entries.keys().copied().collect();
    references.extend(
        scan_tree(&path, &hashes, None)?
            .iter()
            .map(|hash| entries[hash].clone()),
    );
    let record = Record {
        object: object(
            store_path,
            nar_hash,
            nar_size,
            references.into_iter().collect(),
        ),
        inode,
    };
    identity(&record.object)?;
    // Never commit a record the reader refuses: that would stop GC.
    let encoded = encode(&record);
    if encoded.len() as u64 > MAX_RECORD {
        return Err(invalid("local output record too large"));
    }
    let directory = registry.join(DIRECTORY);
    match fs::DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    // Repeat on retry: an interrupted create may have left `local-v1` unsynced in the registry.
    super::sync_directory(&store::open_private(&registry)?)?;
    let dir = store::open_private(&directory)?;
    let mut file = pending_record(&directory)?;
    file.write_all(encoded.as_bytes())?;
    file.as_file().sync_all()?;
    // A record for an entry this one replaced is stale: replace it.
    renameat_with(
        CWD,
        file.path(),
        CWD,
        directory.join(key(store_path)?),
        RenameFlags::empty(),
    )?;
    file.disable_cleanup(true);
    super::sync_directory(&dir)
}

/// Remove the record for `path` if it describes the object `id`, as when
/// that object was removed. A record a reimport wrote since stays: one of
/// other bytes, or one for the entry at inode `live`, now at the name.
pub(super) fn forget(
    registry: &Path,
    path: &str,
    id: &[u8; 32],
    live: Option<u64>,
) -> io::Result<()> {
    let Some(record) = read(registry, path)? else {
        return Ok(());
    };
    if identity(&record.object)? != *id || live == Some(record.inode) {
        return Ok(());
    }
    let directory = registry.join(DIRECTORY);
    fs::remove_file(directory.join(key(path)?))?;
    super::sync_directory(&store::open_private(&directory)?)
}

/// Before publishing a local output at `store_path` in `store`, drop the
/// signed proof of an object that was there before, unless it has the NAR
/// size and hash `nar` of the output. [forget_missing] drops an old record.
/// The caller holds the name's publication lock, through writing the new
/// record.
pub(crate) fn clear(
    store: &Path,
    store_path: &str,
    nar: (u64, &str),
    references: &[String],
) -> io::Result<()> {
    let registry = store.join(super::DIRECTORY);
    let name = store_path
        .strip_prefix(metadata::PREFIX)
        .ok_or_else(|| invalid("invalid local output path"))?;
    match store.join(name).symlink_metadata() {
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    inventory::supersede(&registry, store_path, nar, references).map(drop)
}

/// Before publishing `names` in `store`, drop each record left for an entry
/// that is gone, as when somebody deleted it by hand. The system can give the
/// new entry the same inode number, and the record would then count as one of
/// the new entry: a signed install would be refused, and GC would not know
/// what the new entry needs. A crash before a new record is written leaves
/// the entry unrecorded, so kept. The caller holds the registry's exclusive
/// lock through the renames, so no concurrent import's record is dropped.
pub(crate) fn forget_missing<'a>(
    store: &Path,
    names: impl IntoIterator<Item = &'a str>,
) -> io::Result<()> {
    let directory = store.join(super::DIRECTORY).join(DIRECTORY);
    let dir = match store::open_private(&directory) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for name in names {
        match store.join(name).symlink_metadata() {
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let record = directory.join(key(&format!("{}{name}", metadata::PREFIX))?);
        match fs::remove_file(record) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    // Also if there was none: an earlier attempt may have stopped before
    // this sync, which costs next to nothing if there is nothing to write.
    super::sync_directory(&dir)
}

impl super::Registry {
    /// The recorded local output at `store_path`, as
    /// [Self::objects] lists it, to lease, pin or root while it is in use.
    /// None if nothing is there, or what is there has no record or one for
    /// an entry it replaced: GC keeps such an entry anyway.
    ///
    /// This takes no lock, so GC may remove the output once it returns.
    /// Register the lease or pin on the object it returns, then call this
    /// again and use the output only if it returns the same object, and
    /// hold the lease through the last use, as for any object.
    pub fn local(&self, store_path: &str) -> io::Result<Option<Object>> {
        key(store_path)?;
        let name = &store_path[metadata::PREFIX.len()..];
        let entry = match self.store.join(name).symlink_metadata() {
            Ok(entry) => entry,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let registry = self.store.join(super::DIRECTORY);
        if inventory::has_record(&registry, store_path)? {
            return Ok(None);
        }
        current(&registry, store_path, &entry)
    }

    /// Lease a verified store entry at `store_path` with `nar_hash` when it
    /// currently has neither a signed proof nor a current local record.
    ///
    /// Returns `Ok(None)` if the entry already has a signed proof or a local
    /// record for its current inode — lease that recorded [Object] with
    /// [Self::lease] instead. A stale local record for an earlier inode at the
    /// same path is ignored. If a concurrent warm import or signed install
    /// later records the entry while this guard is held, GC treats the live
    /// guard as a lease on the recorded object regardless of its declared
    /// references or NAR size, provided `nar_hash` matches.
    pub fn lease_unrecorded(
        &self,
        store_path: &str,
        nar_hash: &str,
    ) -> io::Result<Option<UnrecordedLease>> {
        let (name, record) = encode_unrecorded_lease(store_path, nar_hash)?;
        let _activity = StoreLock::shared(store::open_private(&self.store)?)?;
        crate::system::guard(&self.store)?;
        let registry = self.store.join(super::DIRECTORY);
        let registry_guard = StoreLock::shared(store::open_private(&registry)?)?;
        let entry = self
            .store
            .join(&store_path[metadata::PREFIX.len()..])
            .symlink_metadata()?;
        if !entry.is_file() && !entry.is_dir() && !entry.is_symlink() {
            return Err(invalid("unexpected store object type"));
        }
        if current(&registry, store_path, &entry)?.is_some()
            || inventory::has_record(&registry, store_path)?
        {
            return Ok(None);
        }
        let directory = registry.join(DIRECTORY);
        match fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        super::sync_directory(registry_guard.file())?;
        let dir = store::open_private(&directory)?;
        let path = directory.join(name);
        let mut pending = pending_record(&directory)?;
        pending.write_all(record.as_bytes())?;
        pending.as_file().sync_all()?;
        let file = match renameat_with(CWD, pending.path(), CWD, &path, RenameFlags::NOREPLACE) {
            Ok(()) => {
                pending.disable_cleanup(true);
                pending.into_file()
            }
            Err(Errno::EXIST) => {
                let (file, existing) = read_private_record(&path, super::MAX_RECORD)?;
                if existing != record {
                    return Err(invalid("conflicting unrecorded lease record"));
                }
                file
            }
            Err(e) => return Err(e.into()),
        };
        let guard = StoreLock::shared(file)?;
        super::sync_directory(&dir)?;
        Ok(Some(UnrecordedLease { _guard: guard }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hash_part_split_across_reads_is_found() {
        let hash = "0123456789abcdfghijklmnpqrsvwxyz";
        let object = object(&format!("/nix/store/{hash}-dep"), "", 1, vec![]);
        let temp = tempfile::tempdir().unwrap();
        let mut text = vec![b'.'; CHUNK - 10];
        text.extend_from_slice(format!("/nix/store/{hash}-dep/lib").as_bytes());
        fs::write(temp.path().join("file"), &text).unwrap();
        assert_eq!(references(temp.path(), &[&object]).unwrap(), [&object]);
        fs::write(temp.path().join("file"), "no reference here").unwrap();
        std::os::unix::fs::symlink(format!("../{hash}-dep/bin"), temp.path().join("link")).unwrap();
        assert_eq!(references(temp.path(), &[&object]).unwrap(), [&object]);
        fs::remove_file(temp.path().join("link")).unwrap();
        assert!(references(temp.path(), &[&object]).unwrap().is_empty());
    }

    #[test]
    fn only_the_system_store_can_hold_outputs_without_any_record() {
        assert!(possible(Path::new("/nix/store")).unwrap());
        let temp = tempfile::tempdir().unwrap();
        assert!(!possible(temp.path()).unwrap());
        fs::create_dir_all(temp.path().join(super::super::DIRECTORY).join(DIRECTORY)).unwrap();
        assert!(possible(temp.path()).unwrap());
    }
}
