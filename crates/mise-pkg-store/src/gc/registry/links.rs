//! Hard links from private prefixes into store objects, for stores whose
//! owner opts in. Store files normally have exactly one link, and every
//! check that reads a store tree refuses more. A cooperating host can record
//! an object before linking its read-only files into a prefix it manages.
//! Only a recorded object may then have files with extra links, and its
//! contents are still hashed in full wherever they were before. An extra
//! link on any other object stays an error.
//!
//! A linked object shares its inodes with every prefix that links it, so
//! an edit through one prefix damages the store object too. Verification
//! still detects that, and [Registry::repair] moves the damaged tree aside
//! so the next install fetches a verified copy.
use super::{
    Observation, Registry, identity, invalid, pending_record, read_private_record, store,
    sync_directory,
};
use crate::Object;
use crate::metadata::PREFIX;
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, RenameFlags, fchmod, fstat, openat, renameat_with,
    statat,
};
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::Arc;

pub(super) const DIRECTORY: &str = "links-v1";
pub(super) const QUARANTINE: &str = "quarantine-v1";
const RECORD: u64 = 65; // hex identity and newline

fn record(object: &Object) -> io::Result<String> {
    Ok(format!("{}\n", crate::identity::hex(&identity(object)?)))
}

fn name(object: &Object) -> io::Result<&str> {
    object
        .store_path
        .strip_prefix(PREFIX)
        .filter(|name| !name.is_empty() && !name.contains('/'))
        .ok_or_else(|| invalid("invalid linked store path"))
}

/// Whether this object was recorded before its files were linked into a
/// prefix. A record for a different identity under the same name is an error.
pub(crate) fn recorded(store: &Path, object: &Object) -> io::Result<bool> {
    let path = store
        .join(super::DIRECTORY)
        .join(DIRECTORY)
        .join(name(object)?);
    match read_private_record(&path, RECORD) {
        Ok((_, text)) if text == record(object)? => Ok(true),
        Ok(_) => Err(invalid("conflicting link record")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether any regular file in this installed tree has another link. Walks
/// without following links, crossing mounts or reading contents.
pub(crate) fn has_extra_links(store: &Path, object: &Object) -> io::Result<bool> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let root = store::open_private(store)?;
    let mut pending = vec![(None::<Arc<File>>, OsString::from(name(object)?))];
    let mut remaining = crate::nar::MAX_NODES;
    while let Some((parent, entry)) = pending.pop() {
        remaining = remaining
            .checked_sub(1)
            .ok_or_else(|| invalid("linked tree exceeds limits"))?;
        let parent = parent.as_deref().unwrap_or(&root);
        let stat = statat(parent, &entry, AtFlags::SYMLINK_NOFOLLOW)?;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile if stat.st_nlink != 1 => return Ok(true),
            FileType::Directory => {
                let child = Arc::new(File::from(openat(parent, &entry, flags, Mode::empty())?));
                if fstat(&*child)?.st_dev != stat.st_dev {
                    return Err(invalid("mount inside a linked tree"));
                }
                for name in Dir::read_from(&*child)? {
                    let name = name?;
                    let name = name.file_name().to_bytes();
                    if !matches!(name, b"." | b"..") {
                        pending.push((Some(child.clone()), OsStr::from_bytes(name).to_owned()));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(false)
}

impl Registry {
    /// Opt this store in to prefixes that hard-link store files. Durable
    /// and idempotent. Older readers do not know the new directories.
    /// Use only where the host manages every prefix that may link into
    /// this store, publishes them read-only and removes them with their
    /// links. Hosts that never link need not call this.
    pub fn enable_links(&self) -> io::Result<()> {
        let registry = self.store.join(super::DIRECTORY);
        let parent = store::open_private(&registry)?;
        for name in [DIRECTORY, QUARANTINE] {
            if let Err(e) = fs::DirBuilder::new()
                .mode(0o700)
                .create(registry.join(name))
                && e.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(e);
            }
            store::open_private(&registry.join(name))?;
        }
        sync_directory(&parent)
    }

    /// Whether [Self::enable_links] has run for this store.
    pub fn links_enabled(&self) -> io::Result<bool> {
        match store::open_private(&self.store.join(super::DIRECTORY).join(DIRECTORY)) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Record that the files of these installed objects may be hard-linked
    /// into a managed prefix. Call after [Self::enable_links] and before the
    /// first link, while a lease or receipt keeps the whole closure live.
    /// Records are durable before this returns and are never removed, so a
    /// crash between recording and linking only permits links that never
    /// appeared. Fails if links are not enabled.
    pub fn record_links(&self, objects: &[&Object]) -> io::Result<()> {
        let directory = self.store.join(super::DIRECTORY).join(DIRECTORY);
        let dir = store::open_private(&directory)?;
        for object in objects {
            let path = directory.join(name(object)?);
            let text = record(object)?;
            let mut pending = pending_record(&directory)?;
            pending.write_all(text.as_bytes())?;
            pending.as_file().sync_all()?;
            match renameat_with(CWD, pending.path(), CWD, &path, RenameFlags::NOREPLACE) {
                Ok(()) => pending.disable_cleanup(true),
                Err(Errno::EXIST) => {
                    if read_private_record(&path, RECORD)?.1 != text {
                        return Err(invalid("conflicting link record"));
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        sync_directory(&dir)
    }

    /// Hash one installed object against its signed metadata and, if it no
    /// longer matches, move it out of the store into the registry's
    /// quarantine. Returns whether it moved. Then reinstall the object
    /// before the next GC pass, which otherwise reports it missing, and
    /// republish the prefixes that linked it: they still share the damaged
    /// inodes. Holds the exclusive store lock and returns WouldBlock while
    /// installs or other GC work run. The quarantined tree is kept for
    /// inspection and never read again.
    pub fn repair(&self, object: &Object) -> io::Result<bool> {
        let observation = self.observation()?;
        observation.repair(object)
    }
}

impl Observation<'_> {
    fn repair(&self, object: &Object) -> io::Result<bool> {
        let store = &self.registry.store;
        let name = name(object)?;
        match store::verify_inventory_object(store, object) {
            Ok(()) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound && !store.join(name).exists() => {
                return Err(e);
            }
            Err(_) => {}
        }
        let registry = store.join(super::DIRECTORY);
        let quarantine = registry.join(QUARANTINE);
        if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&quarantine)
            && e.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(e);
        }
        let held = store::open_private(&quarantine)?;
        sync_directory(&store::open_private(&registry)?)?;
        // Moving a directory to another parent updates its `..` entry, which
        // needs write access. The damaged tree is never read as an object again.
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        match openat(&self.activity.0, name, flags, Mode::empty()) {
            Ok(root) => fchmod(&root, Mode::RWXU)?,
            Err(Errno::NOTDIR | Errno::LOOP) => {}
            Err(e) => return Err(e.into()),
        }
        // Name the entry by hash part only, so it fits any name limit. Keep
        // it after the returned handle drops, which would otherwise unlink it.
        let hash = name.get(..32).unwrap_or(name);
        tempfile::Builder::new()
            .prefix(&format!("{hash}."))
            .rand_bytes(16)
            .disable_cleanup(true)
            .make_in(&quarantine, |target| {
                renameat_with(CWD, store.join(name), CWD, target, RenameFlags::NOREPLACE)
                    .map_err(io::Error::from)
            })?;
        sync_directory(&held)?;
        sync_directory(&self.activity.0)?;
        Ok(true)
    }
}
