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
    Observation, Registry, RootKind, StoreLock, identity, invalid, inventory, pending_record,
    read_private_record, store, sync_directory,
};
use crate::Object;
use crate::dirs::{self, reopen_parent};
use crate::metadata::PREFIX;
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, RenameFlags, fstat, openat, renameat_with, statat,
};
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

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

/// Which mount a descriptor's inode is on. Stat of a mount point already
/// reports the mounted filesystem, so a directory is compared with its
/// parent. Without mount IDs (before Linux 5.8, or off Linux) the device
/// number stands in, which misses a bind mount of the same filesystem.
fn mount(fd: impl AsFd) -> io::Result<(bool, u64)> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{StatxFlags, statx};
        let flags = AtFlags::EMPTY_PATH | AtFlags::SYMLINK_NOFOLLOW;
        match statx(&fd, "", flags, StatxFlags::MNT_ID) {
            Ok(stat)
                if StatxFlags::from_bits_retain(stat.stx_mask).contains(StatxFlags::MNT_ID) =>
            {
                return Ok((true, stat.stx_mnt_id));
            }
            Ok(_) | Err(Errno::NOSYS) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok((false, fstat(fd)?.st_dev as u64))
}

/// Whether any regular file in this installed tree has another link. Walks
/// without following links, crossing mounts or reading contents.
pub(crate) fn has_extra_links(store: &Path, object: &Object) -> io::Result<bool> {
    walk(store, object, |stat| {
        FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile && stat.st_nlink != 1
    })
}

// Walk an installed tree by metadata until `found` matches a node. Never
// follows links, crosses mounts or reads contents.
fn walk(
    store: &Path,
    object: &Object,
    found: impl Fn(&rustix::fs::Stat) -> bool,
) -> io::Result<bool> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    // Depth first, holding only the directory whose entries are examined:
    // each level keeps its identity, its mount and the entries still to
    // examine.
    let mut parent = store::open_private(store)?;
    let mut levels = vec![(
        dirs::identity(&fstat(&parent)?),
        mount(&parent)?,
        vec![OsString::from(name(object)?)],
    )];
    let mut remaining = crate::nar::MAX_NODES;
    while let Some((_, on, pending)) = levels.last_mut() {
        let on = *on;
        let Some(entry) = pending.pop() else {
            levels.pop();
            if let Some((id, ..)) = levels.last() {
                parent = reopen_parent(&parent, *id)?;
            }
            continue;
        };
        remaining = remaining
            .checked_sub(1)
            .ok_or_else(|| invalid("stored tree exceeds limits"))?;
        let stat = statat(&parent, &entry, AtFlags::SYMLINK_NOFOLLOW)?;
        if found(&stat) {
            return Ok(true);
        }
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            continue;
        }
        let child = File::from(openat(&parent, &entry, flags, Mode::empty())?);
        let mount = mount(&child)?;
        if mount != on {
            return Err(invalid("mount inside a linked tree"));
        }
        let mut names = Vec::new();
        for name in Dir::read_from(&child)? {
            let name = name?;
            let name = name.file_name().to_bytes();
            if !matches!(name, b"." | b"..") {
                names.push(OsStr::from_bytes(name).to_owned());
            }
        }
        levels.push((dirs::identity(&fstat(&child)?), mount, names));
        parent = child;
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
    ///
    /// Another cache can sign the same path and bytes with other references.
    /// Under the lock that arbitrates signed identities, an object whose
    /// proof, root record or link record names a different identity is not
    /// recorded, and the result is false for it: link only the objects with
    /// true and copy the rest. Proofs written later must match the records.
    pub fn record_links(&self, objects: &[&Object]) -> io::Result<Vec<bool>> {
        let registry = self.store.join(super::DIRECTORY);
        let _arbitration = StoreLock::exclusive(store::open_private(&registry)?)?;
        let directory = registry.join(DIRECTORY);
        let dir = store::open_private(&directory)?;
        let mut results = Vec::with_capacity(objects.len());
        for object in objects {
            let agrees = |result: io::Result<()>| match result {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == io::ErrorKind::InvalidData => Ok(false),
                Err(e) => Err(e),
            };
            let path = directory.join(name(object)?);
            if !(agrees(inventory::check_identity(&registry, object).map(drop))?
                && agrees(self.check_objects([*object]))?
                && agrees(recorded(&self.store, object).map(drop))?)
            {
                results.push(false);
                continue;
            }
            results.push(true);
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
        sync_directory(&dir)?;
        Ok(results)
    }

    /// Hash one installed object against its signed metadata and, if it no
    /// longer matches, move it out of the store into the registry's
    /// quarantine. Returns whether it moved. Invalid metadata, an invalid
    /// link record, a missing object or a failed read is an error that
    /// leaves the tree in place. Then reinstall the object
    /// before the next GC pass, which otherwise reports it missing, and
    /// republish the prefixes that linked it: they still share the damaged
    /// inodes. Holds the exclusive store lock and returns WouldBlock while
    /// installs or other GC work run, or while any lease is live, since its
    /// holder may be using this object. Either way it changes nothing, not
    /// even a directory mode. The quarantined tree is kept for
    /// inspection and never read again. Returns Unsupported, changing
    /// nothing, on a store without [Self::enable_links].
    pub fn repair(&self, object: &Object) -> io::Result<bool> {
        // Only a store that opted in may hold link records and quarantine.
        // Checked first, so the answer does not depend on the lock.
        if !self.links_enabled()? {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "repair needs a store with Registry::enable_links",
            ));
        }
        let observation = self.observation()?;
        observation.repair(object)
    }
}

impl Observation<'_> {
    // Whether any lease is live, as the collector sees them. Any consumer
    // may be using any object: the closure an install relocates can
    // differ from the one its proofs describe, so none is ruled out.
    fn any_lease(&self) -> io::Result<bool> {
        let mut leased = false;
        self.registry.check_roots(|_, kind| {
            leased |= kind == RootKind::Lease;
            Ok(None)
        })?;
        Ok(leased)
    }

    fn repair(&self, object: &Object) -> io::Result<bool> {
        let store = &self.registry.store;
        // Check the metadata before forming any path from it.
        identity(object)?;
        let name = name(object)?;
        // A bad record is not damage to the tree, so it is reported first.
        let shared = recorded(store, object)?;
        // A consumer that holds a lease may be using the tree right now, so
        // nothing in it changes, not even a directory mode, while one is
        // live.
        if self.any_lease()? {
            return Err(leased());
        }
        // Another user's tree is refused, never moved, wherever in it the
        // foreign node is and whatever damage comes before it. Directories
        // this user owns regain owner read and search on the way, so a
        // damaged mode hides nothing and the tree can still be repaired.
        store::ownership(store, object, true)?.require_own()?;
        match store::verify_inventory_tree(store, object, shared) {
            Ok(()) => return Ok(false),
            // Only a tree that no longer matches is moved. A name missing
            // below an existing root, such as a link retargeted to a missing
            // file, is damage too. So is a dependency the tree's links need
            // that is gone, which costs only a refetch.
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {}
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    && store.join(name).symlink_metadata().is_ok() => {}
            Err(e) => return Err(e),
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
        // needs write access. The damaged tree is never read as an object
        // again. A crash before the move leaves a root whose mode every
        // check refuses as damage, so the next repair moves it.
        // Give the owner write access so the tree can move to another
        // parent. Needs no read access, so a root at mode 000 is reached.
        store::set_directory_mode(self.activity.file(), name.as_ref(), Mode::RWXU)?;
        // A reinstall is a new tree. Restart its grace, as a new root would,
        // rather than let it inherit the age of the one moved aside.
        super::history::invalidate(&registry, object)?;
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
        sync_directory(self.activity.file())?;
        Ok(true)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::process::Command;

    const STORE: &str = "MISE_PKG_TEST_BIND_STORE";
    const NAME: &str = "00000000000000000000000000000000-example";

    fn object() -> Object {
        Object {
            store_path: format!("{PREFIX}{NAME}"),
            nar_hash: String::new(),
            nar_size: 0,
            references: vec![],
            url: String::new(),
            compression: crate::Compression::None,
            file_hash: String::new(),
            file_size: 0,
        }
    }

    // Runs inside the mount namespace that bwrap sets up.
    #[test]
    #[ignore = "run by a_mount_inside_a_linked_tree_is_refused"]
    fn mount_child() {
        let store = std::env::var_os(STORE).unwrap();
        let error = has_extra_links(Path::new(&store), &object()).unwrap_err();
        assert!(error.to_string().contains("mount inside"), "{error}");
    }

    // A bind mount of the same filesystem keeps its device number, so the
    // walk compares mount IDs. Without it the walk would count the mounted
    // file's links. Needs bwrap and user namespaces, and skips without them.
    #[test]
    fn a_mount_inside_a_linked_tree_is_refused() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let store = tmp.path().join("store");
        fs::DirBuilder::new().mode(0o700).create(&store)?;
        let target = store.join(NAME).join("lib");
        fs::create_dir_all(&target)?;
        let mounted = tmp.path().join("mounted");
        fs::create_dir(&mounted)?;
        fs::write(mounted.join("file"), b"data")?;
        fs::hard_link(mounted.join("file"), tmp.path().join("other"))?;
        assert!(!has_extra_links(&store, &object())?);

        let bwrap = |args: &[&OsStr]| {
            Command::new("bwrap")
                .args(["--dev-bind", "/", "/"])
                .args(args)
                .env(STORE, &store)
                .status()
        };
        if !bwrap(&["--".as_ref(), "true".as_ref()]).is_ok_and(|s| s.success()) {
            eprintln!("skipped: bwrap cannot create a mount namespace here");
            return Ok(());
        }
        let test = module_path!().split_once("::").unwrap().1;
        let exe = std::env::current_exe()?;
        let status = bwrap(&[
            "--bind".as_ref(),
            mounted.as_os_str(),
            target.as_os_str(),
            "--".as_ref(),
            exe.as_os_str(),
            "--exact".as_ref(),
            format!("{test}::mount_child").as_ref(),
            "--ignored".as_ref(),
            "--quiet".as_ref(),
        ])?;
        assert!(status.success());
        Ok(())
    }
}

fn leased() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "a lease is live in this store; retry repair after it is released",
    )
}

#[test]
fn walks_deep_trees_with_few_descriptors() {
    use std::os::unix::fs::PermissionsExt;
    if !crate::dirs::with_descriptor_limit(64) {
        return;
    }
    let store = tempfile::tempdir().unwrap();
    fs::set_permissions(store.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let name = "00000000000000000000000000000000-deep";
    let object = Object {
        store_path: format!("{PREFIX}{name}"),
        nar_hash: String::new(),
        nar_size: 0,
        references: vec![],
        url: String::new(),
        compression: crate::Compression::None,
        file_hash: String::new(),
        file_size: 0,
    };
    let deepest = crate::dirs::nest(&store.path().join(name), 300);
    assert!(!has_extra_links(store.path(), &object).unwrap());
    // Found at the bottom, so the walk got there.
    fs::hard_link(deepest.join("f"), deepest.join("g")).unwrap();
    assert!(has_extra_links(store.path(), &object).unwrap());
}
