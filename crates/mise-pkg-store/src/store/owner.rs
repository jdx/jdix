//! Who owns an installed tree, decided by metadata alone before anything
//! checks its shape or hashes it. Another user could change a tree they
//! own after it is verified, so such a tree is refused or kept, never
//! trusted, moved or removed, whatever else is wrong with it. A directory
//! the walk cannot search hides what is below it, so the tree is
//! unverifiable rather than cleared.
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, Stat, chmodat, openat, statat};
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ownership {
    /// Every node belongs to the current user.
    Own,
    /// This node belongs to another user.
    Foreign(PathBuf),
    /// No node seen belongs to another user, but this one could not be
    /// searched or examined.
    Unverifiable(PathBuf),
}

impl Ownership {
    /// Refuse a tree that is not wholly the current user's.
    pub(crate) fn require_own(self) -> io::Result<()> {
        match self {
            Ownership::Own => Ok(()),
            Ownership::Foreign(path) => Err(foreign(&path)),
            Ownership::Unverifiable(path) => Err(unverifiable(&path)),
        }
    }
}

pub(crate) fn foreign(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "{} is owned by another user, who could change it after it is verified. \
             Give the store to the current user with chown -R, or remove the \
             object and install it again",
            path.display()
        ),
    )
}

fn unverifiable(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "{} cannot be searched, so its contents cannot be checked for files \
             another user owns. Repair the object with Registry::repair, or \
             remove it and install it again",
            path.display()
        ),
    )
}

/// Walk the tree at `path` without following links or reading contents.
/// A foreign node anywhere wins over an unsearchable one. With `restore`,
/// the current user's directories regain owner read and search as the walk
/// reaches them, so a damaged mode hides nothing. Only repair, which moves
/// such a tree aside anyway, restores.
pub(crate) fn ownership(path: &Path, restore: bool) -> io::Result<Ownership> {
    let invalid = |message| io::Error::new(io::ErrorKind::InvalidData, message);
    let (parent, name) = match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => (parent, name),
        _ => return Err(invalid("invalid store path")),
    };
    let euid = rustix::process::geteuid().as_raw();
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let parent = Arc::new(File::open(parent)?);
    let mut pending = vec![(parent, name.to_owned(), path.to_owned())];
    let mut hidden = None;
    let mut remaining = crate::nar::MAX_NODES;
    while let Some((parent, entry, path)) = pending.pop() {
        remaining = remaining
            .checked_sub(1)
            .ok_or_else(|| invalid("stored tree exceeds limits"))?;
        // A directory readable but not searchable lists its entries but
        // cannot stat them.
        let stat = match statat(&*parent, &entry, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::ACCESS) => {
                hidden.get_or_insert(path);
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        if stat.st_uid != euid {
            return Ok(Ownership::Foreign(path));
        }
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            continue;
        }
        if restore {
            restore_directory(&parent, &entry, &stat)?;
        }
        let child = match openat(&*parent, &entry, flags, Mode::empty()) {
            Ok(child) => Arc::new(File::from(child)),
            Err(Errno::ACCESS) => {
                hidden.get_or_insert(path);
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        for name in Dir::read_from(&*child)? {
            let name = name?;
            let name = name.file_name().to_bytes();
            if !matches!(name, b"." | b"..") {
                let name = OsStr::from_bytes(name);
                pending.push((child.clone(), OsString::from(name), path.join(name)));
            }
        }
    }
    Ok(hidden.map_or(Ownership::Own, Ownership::Unverifiable))
}

// Give the current user's directory owner read and search. Other bits stay.
fn restore_directory(parent: &File, name: &OsStr, stat: &Stat) -> io::Result<()> {
    let mode = Mode::from_raw_mode(stat.st_mode);
    let owner = Mode::RUSR | Mode::XUSR;
    if mode.contains(owner) {
        return Ok(());
    }
    set_directory_mode(parent, name, mode | owner)
}

/// Set the mode of the current user's directory `name` in `parent`. Needs
/// no read or search on it. Never follows a link. Other types are left
/// alone.
#[cfg(target_os = "linux")]
pub(crate) fn set_directory_mode(parent: &File, name: &OsStr, mode: Mode) -> io::Result<()> {
    use rustix::fs::{CWD, fstat};
    use std::os::fd::AsRawFd;
    // An O_PATH descriptor pins the inode without read access. Its /proc
    // link resolves to exactly that inode.
    let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = openat(parent, name, flags, Mode::empty())?;
    if FileType::from_raw_mode(fstat(&fd)?.st_mode) != FileType::Directory {
        return Ok(());
    }
    let path = format!("/proc/self/fd/{}", fd.as_raw_fd());
    Ok(chmodat(CWD, path, mode, AtFlags::empty())?)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn set_directory_mode(parent: &File, name: &OsStr, mode: Mode) -> io::Result<()> {
    if FileType::from_raw_mode(statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode)
        != FileType::Directory
    {
        return Ok(());
    }
    // Without following, a directory replaced by a link changes only the link.
    Ok(chmodat(parent, name, mode, AtFlags::SYMLINK_NOFOLLOW)?)
}
