//! Renaming directories sealed against their owner.
//!
//! Published store objects have mode 0555. macOS 15 refuses, with EACCES, to
//! rename a directory that its owner cannot write, even within one parent.
//! macOS 26 and Linux allow it. Where a rename is refused for that reason, the
//! owner gets write access for the length of the rename, under an exclusive
//! lock on the directory that [wait_until_sealed] waits on.
//!
//! The renames that refuse to replace exist only where the kernel has them:
//! Linux, Android and Apple systems.

use rustix::fd::{AsFd, BorrowedFd};
use rustix::fs::{CWD, FlockOperation, Mode, OFlags, fchmod, flock, fstat, fsync, openat};
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
use rustix::fs::{RenameFlags, renameat_with};
use std::io;
use std::path::Path;
use std::time::Duration;

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
/// Rename `from` to `to` unless something is there already, which is
/// AlreadyExists. A sealed directory keeps its mode at the new name.
/// An error can also follow the move, if the directory could not be sealed
/// again at the new name.
pub fn rename_noreplace(
    from_dir: impl AsFd,
    from: &Path,
    to_dir: impl AsFd,
    to: &Path,
) -> io::Result<()> {
    let (from_dir, to_dir) = (from_dir.as_fd(), to_dir.as_fd());
    retrying_unsealed(from_dir, from, || {
        renameat_with(from_dir, from, to_dir, to, RenameFlags::NOREPLACE).map_err(io::Error::from)
    })
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
/// [rename_noreplace] for two paths.
pub fn rename_path_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    rename_noreplace(CWD, from, CWD, to)
}

/// [std::fs::rename], where what moves may be a sealed directory.
pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    retrying_unsealed(CWD, from, || std::fs::rename(from, to))
}

/// Run `rename`, which moves `from` in `dir`. If it is refused and `from` is a
/// sealed directory, run it again with the directory opened up to its owner.
fn retrying_unsealed(
    dir: impl AsFd,
    from: &Path,
    rename: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    match rename() {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            unsealed(dir.as_fd(), from, rename).unwrap_or(Err(error))
        }
        result => result,
    }
}

/// Run `rename` with the sealed directory `name` opened up to its owner, and
/// seal it again wherever it ends up. None if it is not a sealed directory, so
/// opening it up cannot help.
fn unsealed(
    dir: BorrowedFd<'_>,
    name: &Path,
    rename: impl FnOnce() -> io::Result<()>,
) -> Option<io::Result<()>> {
    // The descriptor follows the directory through the rename.
    let opened = openat(dir, name, directory_flags(), Mode::empty()).ok()?;
    let mode = mode_of(&opened)?;
    if mode.contains(Mode::WUSR) {
        return None;
    }
    // Without the lock a verifier could read the mode while it is opened up,
    // so give up instead. A waiter holds its shared lock only for a moment.
    if !lock_within_a_second(&opened, FlockOperation::NonBlockingLockExclusive) {
        return None;
    }
    fchmod(&opened, mode | Mode::WUSR).ok()?;
    let renamed = rename();
    // A directory that cannot be sealed again is an error even if it moved:
    // no caller may take it for published.
    let sealed = fchmod(&opened, mode)
        .and_then(|()| fsync(&opened))
        .map_err(io::Error::from);
    Some(renamed.and(sealed))
}

/// Before reading the mode of a published directory, wait out a
/// [rename_noreplace] that may have it opened up. Returns at once unless the
/// directory is writable by its owner, and after a second in any case.
pub fn wait_until_sealed(path: &Path) {
    let Ok(opened) = openat(CWD, path, directory_flags(), Mode::empty()) else {
        return;
    };
    if !mode_of(&opened).is_some_and(|mode| mode.contains(Mode::WUSR)) {
        return;
    }
    lock_within_a_second(&opened, FlockOperation::NonBlockingLockShared);
}

/// Take the lock `operation` asks for, giving up after a second.
fn lock_within_a_second(file: impl AsFd, operation: FlockOperation) -> bool {
    for _ in 0..100 {
        match flock(&file, operation) {
            Err(rustix::io::Errno::WOULDBLOCK) => std::thread::sleep(Duration::from_millis(10)),
            taken => return taken.is_ok(),
        }
    }
    false
}

/// Seal `name` in `dir` again if it is a directory that a [rename_noreplace]
/// left opened up to its owner, as one does when its process dies before the
/// rename. Anything else, or nothing at the name, is left as it is.
pub fn reseal(dir: impl AsFd, name: &Path) -> io::Result<()> {
    let opened = match openat(dir, name, directory_flags(), Mode::empty()) {
        Ok(opened) => opened,
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP) => {
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    if mode_of(&opened) == Some(Mode::from_raw_mode(0o755)) {
        fchmod(&opened, Mode::from_raw_mode(0o555))?;
        fsync(&opened)?;
    }
    Ok(())
}

fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn mode_of(file: impl AsFd) -> Option<Mode> {
    let stat = fstat(file).ok()?;
    Some(Mode::from_raw_mode(stat.st_mode))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn sealed(path: &Path) {
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    #[test]
    fn a_sealed_directory_is_renamed_and_stays_sealed() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        sealed(&from);
        rename_path_noreplace(&from, &to).unwrap();
        assert!(!from.exists());
        assert_eq!(mode(&to), 0o555);
        wait_until_sealed(&to);
    }

    #[test]
    fn only_a_directory_left_opened_up_is_resealed() {
        let dir = tempfile::tempdir().unwrap();
        let held = fs::File::open(dir.path()).unwrap();
        for (name, before, after) in [("opened", 0o755, 0o555), ("private", 0o700, 0o700)] {
            let path = dir.path().join(name);
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(before)).unwrap();
            reseal(&held, Path::new(name)).unwrap();
            assert_eq!(mode(&path), after);
        }
        fs::write(dir.path().join("file"), "").unwrap();
        reseal(&held, Path::new("file")).unwrap();
        reseal(&held, Path::new("absent")).unwrap();
    }

    #[test]
    fn a_directory_someone_else_keeps_locked_is_not_opened_up() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sealed");
        sealed(&path);
        let holder = std::fs::File::open(&path).unwrap();
        flock(&holder, FlockOperation::LockShared).unwrap();
        let renamed = unsealed(CWD, &path, || unreachable!("renamed without the lock"));
        assert!(renamed.is_none());
        assert_eq!(mode(&path), 0o555);
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    #[test]
    fn an_occupied_name_leaves_both_directories_sealed() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        sealed(&from);
        sealed(&to);
        let error = rename_path_noreplace(&from, &to).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!((mode(&from), mode(&to)), (0o555, 0o555));
    }
}
