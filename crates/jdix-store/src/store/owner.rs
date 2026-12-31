//! Who owns an installed tree, decided by metadata alone before anything
//! checks its shape or hashes it. Another user could change a tree they
//! own after it is verified, so such a tree is refused or kept, never
//! trusted, moved or removed, whatever else is wrong with it. A directory
//! the walk cannot search hides what is below it, so the tree is
//! unverifiable rather than cleared.
use crate::dirs::{identity, reopen_parent};
use rustix::fs::fstat;
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, Stat, chmodat, openat, statat};
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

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
    ownership_with(path, restore, restore_directory)
}

fn ownership_with(
    path: &Path,
    restore: bool,
    mut restorer: impl FnMut(&File, &OsStr, &Stat) -> io::Result<()>,
) -> io::Result<Ownership> {
    let invalid = |message| io::Error::new(io::ErrorKind::InvalidData, message);
    let (parent, name) = match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => (parent, name),
        _ => return Err(invalid("invalid store path")),
    };
    let euid = rustix::process::geteuid().as_raw();
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    // Depth first, holding only the directory whose entries are examined:
    // each level keeps its identity and the entries still to examine.
    let mut parent = File::open(parent)?;
    let mut levels = vec![(
        identity(&fstat(&parent)?),
        vec![(name.to_owned(), path.to_owned())],
    )];
    let mut hidden = None;
    let mut remaining = crate::nar::MAX_SOURCE_NODES;
    while let Some((_, pending)) = levels.last_mut() {
        let Some((entry, path)) = pending.pop() else {
            levels.pop();
            if let Some((id, _)) = levels.last() {
                parent = reopen_parent(&parent, *id)?;
            }
            continue;
        };
        remaining = remaining
            .checked_sub(1)
            .ok_or_else(|| invalid("stored tree exceeds limits"))?;
        // Every refusal below is a node this user cannot examine, so the
        // tree is unverifiable, never cleared and never an error.
        let stat = match statat(&parent, &entry, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(e) if denied(e) => {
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
        // A refused restore (for example, an immutable directory) makes the
        // tree unverifiable even if this process can still traverse it.
        // Keep walking so a foreign node below still wins.
        if restore && let Err(e) = restorer(&parent, &entry, &stat) {
            if e.raw_os_error()
                .map(Errno::from_raw_os_error)
                .is_some_and(denied)
            {
                hidden.get_or_insert_with(|| path.clone());
            } else {
                return Err(e);
            }
        }
        let child = match openat(&parent, &entry, flags, Mode::empty()) {
            Ok(child) => File::from(child),
            Err(e) if denied(e) => {
                hidden.get_or_insert(path);
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        // Listing reopens the directory, which needs search as well as
        // read, so a directory at mode 0444 opens but cannot be listed.
        match entries(&child) {
            Ok(names) => {
                let names = names
                    .into_iter()
                    .map(|name| {
                        let path = path.join(&name);
                        (name, path)
                    })
                    .collect();
                levels.push((identity(&fstat(&child)?), names));
                parent = child;
            }
            Err(e) if denied(e) => {
                hidden.get_or_insert(path);
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(hidden.map_or(Ownership::Own, Ownership::Unverifiable))
}

// A refusal that only means this user cannot examine the node.
fn denied(error: Errno) -> bool {
    matches!(error, Errno::ACCESS | Errno::PERM)
}

// The names in an open directory, without `.` and `..`.
fn entries(directory: &File) -> Result<Vec<OsString>, Errno> {
    let mut names = Vec::new();
    for name in Dir::read_from(directory)? {
        let name = name?;
        let name = name.file_name().to_bytes();
        if !matches!(name, b"." | b"..") {
            names.push(OsStr::from_bytes(name).to_owned());
        }
    }
    Ok(names)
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

#[test]
fn walks_deep_trees_with_few_descriptors() {
    if !crate::dirs::with_descriptor_limit(64) {
        return;
    }
    let tmp = crate::temp::tempdir().unwrap();
    let top = tmp.path().join("object");
    let deepest = crate::dirs::nest(&top, 300);
    // Damaged at the bottom: repair restores owner read and search.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&deepest, std::fs::Permissions::from_mode(0o300)).unwrap();
    assert!(matches!(ownership(&top, true).unwrap(), Ownership::Own));
    let mode = std::fs::metadata(&deepest).unwrap().permissions().mode();
    assert_eq!(mode & 0o700, 0o700);
}

#[test]
fn refused_restore_marks_tree_unverifiable_even_when_traversable() {
    let tmp = crate::temp::tempdir().unwrap();
    let top = tmp.path().join("object");
    let sub = top.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    // Simulate a refused restore (e.g. EPERM on an immutable directory) on a
    // directory the process can still open and list.
    let result = ownership_with(&top, true, |_, name, _| {
        if name == OsStr::new("sub") {
            Err(io::Error::from_raw_os_error(Errno::PERM.raw_os_error()))
        } else {
            Ok(())
        }
    })
    .unwrap();
    assert_eq!(result, Ownership::Unverifiable(sub.clone()));
    // Non-denied restore errors still propagate immediately.
    let err = ownership_with(&top, true, |_, name, _| {
        if name == OsStr::new("sub") {
            Err(io::Error::from_raw_os_error(Errno::IO.raw_os_error()))
        } else {
            Ok(())
        }
    })
    .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(Errno::IO.raw_os_error()));
}
