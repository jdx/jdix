//! Renaming directories sealed against their owner.
//!
//! Published store objects have mode 0555. macOS 15 refuses, with EACCES, to
//! rename a directory that its owner cannot write, even within one parent, as
//! its rename(2) page says under CONFORMANCE. macOS 26 and Linux allow it. Where
//! a rename is refused for that reason, the owner gets write access for the
//! length of the rename, under an exclusive lock on the directory that
//! [wait_until_sealed] waits on.
//!
//! The lock is a `flock(2)` lock, which conflicts with one that the same
//! process holds through another descriptor. A caller that has the directory
//! locked already passes its lock to [rename_path_noreplace_locked].
//!
//! Tests on systems that allow the rename set
//! `JDIX_TEST_REFUSE_SEALED_RENAMES` to have it refused here. Builds without
//! debug assertions, such as releases, do not contain that.
//!
//! The renames that refuse to replace exist only where the kernel has them:
//! Linux, Android and Apple systems.

use crate::FileLock;
use rustix::fd::{AsFd, BorrowedFd};
use rustix::fs::{CWD, FlockOperation, Mode, OFlags, fchmod, flock, fstat, fsync, openat};
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
use rustix::fs::{RenameFlags, renameat_with};
use std::fs::File;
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
    retrying_unsealed(from_dir, from, None, || {
        renameat_with(from_dir, from, to_dir, to, RenameFlags::NOREPLACE).map_err(io::Error::from)
    })
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
/// [rename_noreplace] for two paths.
pub fn rename_path_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    rename_noreplace(CWD, from, CWD, to)
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
/// [rename_path_noreplace] for a caller that holds `lock`, an exclusive lock
/// on the directory `from`. Without it, the caller's own lock would keep the
/// directory from being opened up. The lock is still held afterwards. If it is
/// on anything but `from`, the directory is not opened up, so a refused rename
/// stays refused.
///
/// A lock from [FileLock::shared] is not enough, and cannot be told apart
/// here: others could hold one too, and take the opened-up directory for a
/// damaged one.
pub fn rename_path_noreplace_locked(lock: &FileLock, from: &Path, to: &Path) -> io::Result<()> {
    retrying_unsealed(CWD, from, Some(lock), || {
        renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(io::Error::from)
    })
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
/// Swap `new` and `old` in one step, so that neither name is ever free. As for
/// [rename_path_noreplace_locked], the caller holds `lock` on `new`, which can
/// be a sealed directory and then stays one. If `old` is a directory, its owner
/// must be able to write in it.
///
/// Unsupported if the file system or the kernel can't do that, and then nothing
/// has moved. Another error can also follow the swap, if `new` could not be
/// sealed again.
pub fn exchange_paths_locked(lock: &FileLock, new: &Path, old: &Path) -> io::Result<()> {
    retrying_unsealed(CWD, new, Some(lock), || exchange_paths(new, old))
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
/// Swap `new` and `old` in one step, so that neither name is ever free. If either is a
/// directory, its owner must be able to write in it. After an error, which is Unsupported
/// if the file system or the kernel can't do that, nothing has moved.
pub fn exchange_paths(new: &Path, old: &Path) -> io::Result<()> {
    use rustix::io::Errno;
    renameat_with(CWD, new, CWD, old, RenameFlags::EXCHANGE).map_err(|error| match error {
        // Linux says INVAL of a file system without it.
        Errno::INVAL | Errno::NOSYS | Errno::NOTSUP => io::ErrorKind::Unsupported.into(),
        error => error.into(),
    })
}

/// [std::fs::rename], where what moves may be a sealed directory.
pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    retrying_unsealed(CWD, from, None, || std::fs::rename(from, to))
}

/// Run `rename`, which moves `from` in `dir`. If it is refused and `from` is a
/// sealed directory, run it again with the directory opened up to its owner,
/// under `held` if the caller has it locked.
fn retrying_unsealed(
    dir: impl AsFd,
    from: &Path,
    held: Option<&FileLock>,
    rename: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    let dir = dir.as_fd();
    let rename = || {
        #[cfg(debug_assertions)]
        if refused_in_tests(dir, from) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        rename()
    };
    match rename() {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            unsealed(dir, from, held, rename).unwrap_or(Err(error))
        }
        result => result,
    }
}

/// Whether to refuse renaming `name` in `dir` as macOS 15 would, which tests
/// ask for on every system.
#[cfg(debug_assertions)]
fn refused_in_tests(dir: BorrowedFd<'_>, name: &Path) -> bool {
    std::env::var_os("JDIX_TEST_REFUSE_SEALED_RENAMES").is_some()
        && rustix::fs::statat(dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|stat| {
            rustix::fs::FileType::from_raw_mode(stat.st_mode).is_dir()
                && !Mode::from_raw_mode(stat.st_mode).contains(Mode::WUSR)
        })
}

/// Run `rename` with the sealed directory `name` opened up to its owner, and
/// seal it again wherever it ends up. None if it is not a sealed directory, so
/// opening it up cannot help, or if it cannot be opened up under a lock.
fn unsealed(
    dir: BorrowedFd<'_>,
    name: &Path,
    held: Option<&FileLock>,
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
    let taken;
    let lock = match held {
        Some(held) if same(held, &opened)? => held,
        Some(_) => return None,
        None => {
            taken = lock_within_a_second(
                File::from(opened),
                FlockOperation::NonBlockingLockExclusive,
                |_| false,
            )?;
            &taken
        }
    };
    fchmod(lock, mode | Mode::WUSR).ok()?;
    let renamed = rename();
    // A directory that cannot be sealed again is an error even if it moved:
    // no caller may take it for published.
    let sealed = fchmod(lock, mode)
        .and_then(|()| fsync(lock))
        .map_err(io::Error::from);
    Some(renamed.and(sealed))
}

/// Whether two descriptors are open on the same directory.
fn same(one: impl AsFd, other: impl AsFd) -> Option<bool> {
    let (one, other) = (fstat(one).ok()?, fstat(other).ok()?);
    Some((one.st_dev, one.st_ino) == (other.st_dev, other.st_ino))
}

/// Before reading the mode of a published directory, wait out a
/// [rename_noreplace] that may have it opened up. Returns at once unless the
/// directory is writable by its owner, and after a second in any case.
pub fn wait_until_sealed(path: &Path) {
    let Ok(opened) = openat(CWD, path, directory_flags(), Mode::empty()) else {
        return;
    };
    let opened = File::from(opened);
    let writable = |file: &File| mode_of(file).is_some_and(|mode| mode.contains(Mode::WUSR));
    if !writable(&opened) {
        return;
    }
    // The publisher may keep its lock for a while after sealing it again.
    lock_within_a_second(opened, FlockOperation::NonBlockingLockShared, |opened| {
        !writable(opened)
    });
}

/// Take the lock `operation` asks for. None after a second, on an error, or
/// once `settled` says of the file that there is nothing left to wait for.
fn lock_within_a_second(
    file: File,
    operation: FlockOperation,
    settled: impl Fn(&File) -> bool,
) -> Option<FileLock> {
    for _ in 0..100 {
        match flock(&file, operation) {
            Ok(()) => return Some(FileLock::held(file)),
            Err(rustix::io::Errno::WOULDBLOCK) if !settled(&file) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
    None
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

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    #[test]
    fn a_sealed_directory_is_swapped_for_anything_and_stays_sealed() {
        let dir = tempfile::tempdir().unwrap();
        let (new, old) = (dir.path().join("new"), dir.path().join("old"));
        for file in [false, true] {
            sealed(&new);
            if file {
                fs::write(&old, "old").unwrap();
            } else {
                fs::create_dir(&old).unwrap();
                fs::write(old.join("old"), "").unwrap();
            }
            let lock = FileLock::try_exclusive(fs::File::open(&new).unwrap()).unwrap();
            exchange_paths_locked(&lock, &new, &old).unwrap();
            assert_eq!(mode(&old), 0o555);
            assert!(if file {
                new.is_file()
            } else {
                new.join("old").exists()
            });
            drop(lock);
            fs::remove_dir(&old).unwrap();
            let _ = fs::remove_dir_all(&new);
            let _ = fs::remove_file(&new);
        }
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
        let renamed = unsealed(CWD, &path, None, || {
            unreachable!("renamed without the lock")
        });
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

    // As when the holder is the caller itself, which staged the directory.
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    #[test]
    fn the_holder_of_the_lock_opens_up_renames_and_seals_under_it() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        sealed(&from);
        let lock = FileLock::try_exclusive(fs::File::open(&from).unwrap()).unwrap();
        let renamed = unsealed(CWD, &from, Some(&lock), || {
            assert_eq!(mode(&from), 0o755);
            // No one else can take the opened-up directory for settled.
            let other = fs::File::open(&from).unwrap();
            assert!(other.try_lock_shared().is_err());
            fs::rename(&from, &to)
        });
        renamed.unwrap().unwrap();
        assert_eq!(mode(&to), 0o555);
        let other = fs::File::open(&to).unwrap();
        assert!(other.try_lock_shared().is_err());
        drop(lock);
        other.try_lock_shared().unwrap();
    }

    #[test]
    fn a_lock_on_another_directory_does_not_open_one_up() {
        let dir = tempfile::tempdir().unwrap();
        let (from, other) = (dir.path().join("from"), dir.path().join("other"));
        sealed(&from);
        sealed(&other);
        let lock = FileLock::try_exclusive(fs::File::open(&other).unwrap()).unwrap();
        let renamed = unsealed(CWD, &from, Some(&lock), || unreachable!("wrong lock"));
        assert!(renamed.is_none());
        assert_eq!((mode(&from), mode(&other)), (0o555, 0o555));
    }

    #[test]
    fn a_waiter_goes_on_once_the_directory_is_sealed_even_if_locked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opened");
        fs::create_dir(&path).unwrap();
        let lock = FileLock::try_exclusive(fs::File::open(&path).unwrap()).unwrap();
        let start = std::time::Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                fs::set_permissions(&path, fs::Permissions::from_mode(0o555)).unwrap();
            });
            wait_until_sealed(&path);
            // Before the thread is joined, which would seal it in any case.
            assert_eq!(mode(&path), 0o555);
        });
        assert!(start.elapsed() < Duration::from_millis(900));
        drop(lock);
    }

    // `mise run test:sealed-renames` relies on this: in a build that ignores
    // the variable, it would pass without testing anything.
    #[test]
    fn tests_can_have_sealed_renames_refused() {
        if std::env::var_os("JDIX_TEST_REFUSE_SEALED_RENAMES").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sealed");
        sealed(&path);
        let holder = fs::File::open(&path).unwrap();
        holder.lock_shared().unwrap();
        let error = rename(&path, &dir.path().join("moved")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        holder.unlock().unwrap();
        rename(&path, &dir.path().join("moved")).unwrap();
    }
}
