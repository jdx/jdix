//! Renaming sealed store objects.
//!
//! Linux and macOS 26 rename a read-only directory within one parent. macOS
//! 15 refuses with EACCES unless the directory itself is writable. There the
//! root is made writable for the rename alone. A crash, or another process
//! that looks at that moment, can then find it at its final name in
//! [PUBLISHING] mode, which [reseal] turns back into the sealed one.
use rustix::fs::{
    AtFlags, CWD, FileType, Mode, OFlags, RawMode, RenameFlags, Stat, fchmod, fstat, openat,
    renameat_with, statat,
};
use rustix::io::Errno;
use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::path::Path;

const SEALED: RawMode = 0o555;

/// The mode of an object's root while macOS renames it. The sticky bit
/// tells it from a mode that somebody else set, which stays an error.
pub(crate) const PUBLISHING: RawMode = 0o1755;

/// Rename `from` in `from_dir` to `to` in `to_dir`, which must not exist.
/// `from` may be a sealed directory if both parents are the same.
pub(crate) fn rename_noreplace(
    from_dir: impl AsFd,
    from: &Path,
    to_dir: impl AsFd,
    to: &Path,
) -> io::Result<()> {
    let renamed = renameat_with(&from_dir, from, &to_dir, to, RenameFlags::NOREPLACE);
    if cfg!(target_os = "macos") && renamed == Err(Errno::ACCESS) {
        return rename_writable(from_dir, from, to_dir, to);
    }
    Ok(renamed?)
}

fn rename_writable(
    from_dir: impl AsFd,
    from: &Path,
    to_dir: impl AsFd,
    to: &Path,
) -> io::Result<()> {
    // Only a sealed directory is refused for its own mode.
    let root = open_directory(&from_dir, from, SEALED)?.ok_or(Errno::ACCESS)?;
    fchmod(&root, Mode::from_raw_mode(PUBLISHING))?;
    let renamed = renameat_with(&from_dir, from, &to_dir, to, RenameFlags::NOREPLACE);
    // The rename alone decides the result: an object that reached its name
    // is published. One left unsealed, here or by a crash, is resealed when
    // it is next verified.
    let _ = fchmod(&root, Mode::from_raw_mode(SEALED));
    Ok(renamed?)
}

/// Seal the root of the current user's object at `path` again if its rename
/// was interrupted. The caller still verifies the whole object.
pub(super) fn reseal(path: &Path) -> io::Result<()> {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    reseal_root(path)
}

fn reseal_root(path: &Path) -> io::Result<()> {
    if let Some(root) = open_directory(CWD, path, PUBLISHING)?
        && fstat(&root)?.st_uid == rustix::process::geteuid().as_raw()
    {
        fchmod(&root, Mode::from_raw_mode(SEALED))?;
    }
    Ok(())
}

// Pin the directory at `path` if it has exactly this mode. Never follow a
// link, or open anything else.
fn open_directory(parent: impl AsFd, path: &Path, mode: RawMode) -> io::Result<Option<File>> {
    let matches = |stat: &Stat| {
        FileType::from_raw_mode(stat.st_mode) == FileType::Directory
            && stat.st_mode & 0o7777 == mode
    };
    if !matches(&statat(&parent, path, AtFlags::SYMLINK_NOFOLLOW)?) {
        return Ok(None);
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let root = File::from(openat(&parent, path, flags, Mode::empty())?);
    Ok(matches(&fstat(&root)?).then_some(root))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn object(path: &Path, mode: u32) {
        fs::create_dir(path).unwrap();
        fs::write(path.join("file"), b"data").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    // Removing what a directory holds needs write access to it.
    fn remove(temp: tempfile::TempDir) {
        for entry in fs::read_dir(temp.path()).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        temp.close().unwrap();
    }

    fn mode(path: &Path) -> u32 {
        path.symlink_metadata().unwrap().mode() & 0o7777
    }

    #[test]
    fn renames_a_sealed_directory_and_leaves_it_sealed() {
        let temp = tempfile::tempdir().unwrap();
        let [from, to] = ["from", "to"].map(|name| temp.path().join(name));
        object(&from, 0o555);
        // The public entry point, then the macOS 15 fallback by itself.
        rename_noreplace(CWD, &from, CWD, &to).unwrap();
        assert_eq!(mode(&to), 0o555);
        rename_writable(CWD, &to, CWD, &from).unwrap();
        assert_eq!(mode(&from), 0o555);
        assert_eq!(fs::read(from.join("file")).unwrap(), b"data");
        assert!(!to.exists());
        remove(temp);
    }

    #[test]
    fn a_lost_rename_leaves_both_directories_sealed() {
        let temp = tempfile::tempdir().unwrap();
        let [from, to] = ["from", "to"].map(|name| temp.path().join(name));
        object(&from, 0o555);
        object(&to, 0o555);
        for rename in [rename_noreplace, rename_writable] {
            let error = rename(CWD, &from, CWD, &to).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!((mode(&from), mode(&to)), (0o555, 0o555));
        }
        remove(temp);
    }

    #[test]
    fn only_a_sealed_directory_is_made_writable() {
        let temp = tempfile::tempdir().unwrap();
        let [from, to, file, link] =
            ["from", "to", "file", "link"].map(|name| temp.path().join(name));
        object(&from, 0o500);
        fs::write(&file, b"").unwrap();
        std::os::unix::fs::symlink(&from, &link).unwrap();
        for path in [&from, &file, &link] {
            let error = rename_writable(CWD, path, CWD, &to).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }
        assert_eq!(mode(&from), 0o500);
        remove(temp);
    }

    #[test]
    fn reseals_only_an_interrupted_rename() {
        let temp = tempfile::tempdir().unwrap();
        let link = temp.path().join("link");
        for (name, before, after) in [
            ("interrupted", 0o1755, 0o555),
            ("sealed", 0o555, 0o555),
            ("changed", 0o755, 0o755),
        ] {
            let path = temp.path().join(name);
            object(&path, before);
            reseal_root(&path).unwrap();
            assert_eq!(mode(&path), after, "{name}");
        }
        let other = temp.path().join("other");
        object(&other, 0o1755);
        std::os::unix::fs::symlink(&other, &link).unwrap();
        reseal_root(&link).unwrap();
        assert_eq!(mode(&other), 0o1755);
        remove(temp);
    }
}
