//! All descent and deletion is relative to already opened directories. Never
//! reopen a path from the journal, follow a link, or cross a nested mount.
use super::invalid;
use crate::nar::{MAX_DEPTH, MAX_NODES};
use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, fchmod, fstat, readlinkat, statat, unlinkat,
};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::{collections::HashSet, fs::File, io};

type Stamp = [u8; 32];
type Nodes = HashSet<Stamp>;

pub(super) fn present(store: &File, name: &str) -> io::Result<bool> {
    match statat(store, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn capture(store: &File, name: &str, size: u64) -> io::Result<Nodes> {
    let mut scan = Walk {
        bytes: size,
        nodes: Nodes::new(),
        remove: false,
        remaining: MAX_NODES - 1,
    };
    scan.visit(store, OsStr::new(name), 0, [0; 32])?;
    Ok(scan.nodes)
}

pub(super) fn purge(store: &File, name: &str, size: u64, nodes: Nodes) -> io::Result<()> {
    let mut pass = Walk {
        bytes: size,
        nodes,
        remove: true,
        remaining: MAX_NODES - 1,
    };
    pass.visit(store, OsStr::new(name), 0, [0; 32])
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
        parent: &File,
        name: &OsStr,
        depth: usize,
        ancestry: Stamp,
    ) -> io::Result<()> {
        if depth > MAX_DEPTH {
            return Err(invalid("reclamation tree exceeds limits"));
        }
        let stat = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if stat.st_uid != rustix::process::geteuid().as_raw() {
            return Err(invalid("unexpected reclamation owner"));
        }
        #[cfg(target_os = "macos")]
        if stat.st_dev != fstat(parent)?.st_dev {
            return Err(invalid("unexpected reclamation device"));
        }
        let mut hash = Sha256::new_with_prefix(ancestry);
        // The root changes name on detach. Descendant names are raw bytes.
        if depth != 0 {
            hash.update((name.len() as u64).to_be_bytes());
            hash.update(name.as_bytes());
        }
        hash.update(stat.st_dev.to_be_bytes());
        hash.update(stat.st_ino.to_be_bytes());
        let kind = FileType::from_raw_mode(stat.st_mode);
        if kind != FileType::Directory && stat.st_nlink != 1 {
            return Err(invalid("hard link in detached tree"));
        }
        let mut directory = None;
        match kind {
            FileType::Directory => {
                // A previous interrupted purge may already have unsealed it.
                if !matches!(stat.st_mode & 0o7777, 0o555 | 0o700) {
                    return Err(invalid("unexpected directory permissions"));
                }
                hash.update(b"d");
                directory = Some(open_child(
                    parent,
                    name,
                    OFlags::RDONLY | OFlags::DIRECTORY,
                    &stat,
                )?);
            }
            FileType::RegularFile => {
                hash.update(b"f");
                hash.update(stat.st_mode.to_be_bytes());
                let file = open_child(parent, name, OFlags::RDONLY | OFlags::NONBLOCK, &stat)?;
                let bytes = io::copy(&mut file.take(self.bytes + 1), &mut hash)?;
                self.bytes = self
                    .bytes
                    .checked_sub(bytes)
                    .ok_or_else(|| invalid("oversized detached file"))?;
            }
            FileType::Symlink => {
                hash.update(b"l");
                #[cfg(target_os = "linux")]
                let target = {
                    let link = open_child(parent, name, OFlags::PATH, &stat)?;
                    readlinkat(&link, "", Vec::new())?
                };
                #[cfg(target_os = "macos")]
                let target = readlinkat(parent, name, Vec::new())?;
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
            self.children(&dir, depth, id)?;
            flags = AtFlags::REMOVEDIR;
        }
        if self.remove {
            let current = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if (stat.st_dev, stat.st_ino) != (current.st_dev, current.st_ino) {
                return Err(invalid("detached entry replaced before unlink"));
            }
            unlinkat(parent, name, flags)?;
            #[cfg(test)]
            super::INTERRUPT.get()("unlinked")?;
        }
        Ok(())
    }

    fn children(&mut self, dir: &File, depth: usize, id: Stamp) -> io::Result<()> {
        // Finish enumeration before unlinking any child of this directory.
        let mut names = Vec::new();
        for entry in Dir::read_from(dir)? {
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
