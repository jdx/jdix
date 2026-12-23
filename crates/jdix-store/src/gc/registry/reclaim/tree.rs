//! All descent and deletion is relative to already opened directories. Never
//! reopen a path from the journal, follow a link, or cross a nested mount.
use super::invalid;
use crate::nar::{MAX_DEPTH, MAX_NODES};
use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, Stat, fchmod, fstat, readlinkat, statat, unlinkat,
};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::{collections::HashSet, fs::File, io};

type Stamp = [u8; 32];
type Nodes = HashSet<Stamp>;

struct HashWriter<'a>(&'a mut Sha256);

impl io::Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// Device numbers can change on remount. Keep device and mount checks
// local to each walk. The journal binds every node to its inode and
// ancestry starting at the private store directory, plus content below.
fn node_hash(ancestry: Stamp, name: Option<&OsStr>, stat: &Stat) -> Sha256 {
    let mut hash = Sha256::new_with_prefix(ancestry);
    if let Some(name) = name {
        hash.update((name.len() as u64).to_be_bytes());
        hash.update(name.as_bytes());
    }
    hash.update(stat.st_ino.to_be_bytes());
    hash
}

fn store_stamp(store: &File) -> io::Result<Stamp> {
    Ok(node_hash([0; 32], None, &fstat(store)?).finalize().into())
}

pub(super) fn present(store: &File, name: &str) -> io::Result<bool> {
    match statat(store, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Whether `name` is the tree `nodes` was captured from, with the root's owner
/// given write access. Its inode alone would not tell: a later directory can
/// be given the same one.
pub(super) fn opened_up_root(
    store: &File,
    name: &str,
    size: u64,
    nodes: &Nodes,
) -> io::Result<bool> {
    let stat = match statat(store, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(rustix::io::Errno::NOENT) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    // Only the root's inode can be the journaled tree. Anything else is left
    // alone without reading it.
    let mut root = node_hash(store_stamp(store)?, None, &stat);
    root.update(b"d");
    if stat.st_mode & 0o7777 != 0o755 || !nodes.contains::<Stamp>(&root.finalize().into()) {
        return Ok(false);
    }
    match capture(store, name, size) {
        Ok(live) => Ok(live == *nodes),
        // What a different tree gives. Any other error may pass, and leaves
        // the journal to try again.
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::InvalidData
                    | io::ErrorKind::NotFound
                    | io::ErrorKind::PermissionDenied
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

pub(super) fn capture(store: &File, name: &str, size: u64) -> io::Result<Nodes> {
    let mut scan = Walk {
        bytes: size,
        nodes: Nodes::new(),
        remove: false,
        remaining: MAX_NODES - 1,
    };
    scan.visit(
        &mut store.try_clone()?,
        OsStr::new(name),
        0,
        store_stamp(store)?,
    )?;
    Ok(scan.nodes)
}

pub(super) fn purge(store: &File, name: &str, size: u64, nodes: Nodes) -> io::Result<()> {
    let mut pass = Walk {
        bytes: size,
        nodes,
        remove: true,
        remaining: MAX_NODES - 1,
    };
    pass.visit(
        &mut store.try_clone()?,
        OsStr::new(name),
        0,
        store_stamp(store)?,
    )
}

fn open_child(
    parent: &File,
    name: &OsStr,
    flags: OFlags,
    stat: &rustix::fs::Stat,
) -> io::Result<File> {
    let flags = flags | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    // On Linux an overlay can report distinct devices within one mount.
    // NO_XDEV enforces the actual boundary, including same-device bind mounts.
    #[cfg(target_os = "linux")]
    let fd = rustix::fs::openat2(
        parent,
        name,
        flags,
        Mode::empty(),
        rustix::fs::ResolveFlags::NO_XDEV,
    )?;
    #[cfg(target_os = "macos")]
    let fd = rustix::fs::openat(parent, name, flags, Mode::empty())?;
    let opened = fstat(&fd)?;
    if (opened.st_dev, opened.st_ino) != (stat.st_dev, stat.st_ino) {
        return Err(invalid("replaced detached node"));
    }
    Ok(File::from(fd))
}

struct Walk {
    bytes: u64,
    nodes: Nodes,
    remove: bool,
    remaining: usize,
}

impl Walk {
    fn visit(
        &mut self,
        parent: &mut File,
        name: &OsStr,
        depth: usize,
        ancestry: Stamp,
    ) -> io::Result<()> {
        if depth > MAX_DEPTH {
            return Err(invalid("reclamation tree exceeds limits"));
        }
        let stat = statat(&*parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if stat.st_uid != rustix::process::geteuid().as_raw() {
            return Err(invalid("unexpected reclamation owner"));
        }
        #[cfg(target_os = "macos")]
        if stat.st_dev != fstat(&*parent)?.st_dev {
            return Err(io::Error::new(
                io::ErrorKind::CrossesDevices,
                "unexpected reclamation device",
            ));
        }
        // Only the root changes name on detach.
        let mut hash = node_hash(ancestry, (depth != 0).then_some(name), &stat);
        let kind = FileType::from_raw_mode(stat.st_mode);
        if kind != FileType::Directory && stat.st_nlink != 1 {
            return Err(invalid("hard link in detached tree"));
        }
        let mut directory = None;
        match kind {
            FileType::Directory => {
                // A previous interrupted purge may already have unsealed it,
                // or an interrupted detach may have left the root writable:
                // see [jdix_core::sealed].
                let mode = stat.st_mode & 0o7777;
                if !(matches!(mode, 0o555 | 0o700) || depth == 0 && mode == 0o755) {
                    return Err(invalid("unexpected directory permissions"));
                }
                hash.update(b"d");
                directory = Some(open_child(
                    &*parent,
                    name,
                    OFlags::RDONLY | OFlags::DIRECTORY,
                    &stat,
                )?);
            }
            FileType::RegularFile => {
                hash.update(b"f");
                hash.update(stat.st_mode.to_be_bytes());
                let file = open_child(&*parent, name, OFlags::RDONLY | OFlags::NONBLOCK, &stat)?;
                let bytes = io::copy(&mut file.take(self.bytes + 1), &mut HashWriter(&mut hash))?;
                self.bytes = self
                    .bytes
                    .checked_sub(bytes)
                    .ok_or_else(|| invalid("oversized detached file"))?;
            }
            FileType::Symlink => {
                hash.update(b"l");
                #[cfg(target_os = "linux")]
                let target = {
                    let link = open_child(&*parent, name, OFlags::PATH, &stat)?;
                    readlinkat(&link, "", Vec::new())?
                };
                #[cfg(target_os = "macos")]
                let target = readlinkat(&*parent, name, Vec::new())?;
                hash.update(target.as_bytes());
            }
            _ => return Err(invalid("unexpected detached node")),
        }
        let id = hash.finalize().into();
        if self.remove {
            if !self.nodes.remove(&id) {
                return Err(invalid("detached node changed"));
            }
        } else if !self.nodes.insert(id) {
            return Err(invalid("duplicate detached node"));
        }
        let mut flags = AtFlags::empty();
        if let Some(dir) = directory {
            if self.remove {
                fchmod(&dir, Mode::RWXU)?;
            }
            // Hold only the directory being walked, whatever the depth.
            crate::dirs::within(parent, dir, |dir| self.children(dir, depth, id))?;
            flags = AtFlags::REMOVEDIR;
        }
        if self.remove {
            let current = statat(&*parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if (stat.st_dev, stat.st_ino) != (current.st_dev, current.st_ino) {
                return Err(invalid("detached entry replaced before unlink"));
            }
            unlinkat(&*parent, name, flags)?;
            #[cfg(test)]
            super::INTERRUPT.get()("unlinked")?;
        }
        Ok(())
    }

    fn children(&mut self, dir: &mut File, depth: usize, id: Stamp) -> io::Result<()> {
        // Finish enumeration before unlinking any child of this directory.
        let mut names = Vec::new();
        for entry in Dir::read_from(&*dir)? {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            self.remaining = self
                .remaining
                .checked_sub(1)
                .ok_or_else(|| invalid("oversized detached tree"))?;
            names.push(OsStr::from_bytes(name).to_owned());
        }
        for name in names {
            self.visit(dir, &name, depth + 1, id)?;
        }
        Ok(())
    }
}

#[test]
fn remount_can_renumber_devices_but_not_replace_inodes() -> io::Result<()> {
    let file = tempfile::tempfile()?;
    let mut stat = fstat(&file)?;
    let stamp = |stat: &Stat| node_hash([0; 32], Some(OsStr::new("bin")), stat).finalize();
    let expected = stamp(&stat);
    stat.st_dev ^= 1;
    assert_eq!(stamp(&stat), expected);
    stat.st_ino ^= 1;
    assert_ne!(stamp(&stat), expected);
    Ok(())
}

#[test]
fn walks_deep_trees_with_few_descriptors() {
    // Detached trees are NAR trees, at most 64 levels deep. Fewer
    // descriptors than levels still suffice.
    if !crate::dirs::with_descriptor_limit(32) {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let store = tempfile::tempdir().unwrap();
    let mut dir = crate::dirs::nest(&store.path().join("x"), 60);
    // Stored directories are sealed, or unsealed by an interrupted purge.
    while dir != store.path() {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        dir.pop();
    }
    let held = File::open(store.path()).unwrap();
    let nodes = capture(&held, "x", 1 << 20).unwrap();
    purge(&held, "x", 1 << 20, nodes).unwrap();
    assert!(!store.path().join("x").exists());
}
