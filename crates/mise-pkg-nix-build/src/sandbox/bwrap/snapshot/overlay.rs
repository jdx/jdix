//! A bounded-descriptor lower tree for large development snapshots.
//! Only Bubblewrap's private tmpfs upper layer receives command writes.

use super::{BuildError, Command, Entry, LargeSource};
use rustix::fs::{Mode, OFlags, ResolveFlags, fstatfs, mkdirat, openat, openat2, symlinkat};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use tempfile::TempDir;

pub(in crate::sandbox::bwrap) fn overlay(
    source: &LargeSource<'_>,
    sandbox: &mut Command,
) -> Result<TempDir, BuildError> {
    // Do not accept a caller-controlled TMPDIR as an overlay mount option.
    // A root-owned sticky parent prevents replacement by other users.
    const BASE: &str = "/dev/shm";
    const TMPFS_MAGIC: u64 = 0x0102_1994;
    let parent = fs::symlink_metadata(BASE)?;
    if !parent.is_dir() || parent.uid() != 0 || parent.mode() & 0o1000 == 0 {
        return Err(BuildError::Unsupported(
            "expected a root-owned sticky /dev/shm".into(),
        ));
    }
    let lower = tempfile::Builder::new()
        .prefix("mise-develop-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(BASE)?;
    let root = File::open(lower.path())?;
    if fstatfs(&root).map_err(io::Error::from)?.f_type as u64 != TMPFS_MAGIC {
        return Err(BuildError::Unsupported(
            "large development snapshots require tmpfs on /dev/shm".into(),
        ));
    }
    populate(source, &root)?;
    sandbox
        .arg("--overlay-src")
        .arg(lower.path())
        .args(["--tmp-overlay", "/workspace"]);
    Ok(lower)
}

fn populate(source: &LargeSource<'_>, root: &File) -> io::Result<()> {
    // Parent-first canonical NAR paths. Confine every parent lookup to
    // our new directory, even if a symlink replaces a path component.
    let mut link_budget = 64usize << 20;
    for (raw, node) in source.entries().skip(1) {
        let path = Path::new(OsStr::from_bytes(raw));
        let name = path.file_name().expect("non-root NAR entry");
        let parent = path.parent().expect("non-root NAR entry");
        let dir = openat2(
            root,
            if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            },
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
        )?;
        match node {
            Entry::Directory => mkdirat(&dir, name, Mode::RWXU)?,
            Entry::Regular {
                contents,
                executable,
            } => {
                let fd = openat(
                    &dir,
                    name,
                    OFlags::WRONLY
                        | OFlags::CREATE
                        | OFlags::EXCL
                        | OFlags::CLOEXEC
                        | OFlags::NOFOLLOW,
                    if *executable {
                        Mode::RWXU
                    } else {
                        Mode::RUSR | Mode::WUSR
                    },
                )?;
                File::from(fd).write_all(contents)?;
            }
            Entry::Symlink { target } => {
                // Validate the entire chain in the archive. No host lookup
                // of the target, even for links that ultimately point back in.
                let name_str = path
                    .to_str()
                    .ok_or_else(|| io::Error::other("invalid snapshot link name"))?;
                source.resolve_metered(name_str, true, |cost| {
                    link_budget = link_budget.checked_sub(cost).ok_or_else(|| {
                        io::Error::other("snapshot link resolution limit exceeded")
                    })?;
                    Ok(())
                })?;
                symlinkat(OsStr::from_bytes(target), &dir, name)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mise_pkg_store::source::DirectorySnapshot;
    use std::os::unix::fs::symlink;

    #[test]
    fn escaping_or_cyclic_links_never_reach_the_lower_tree() {
        for target in ["/etc/passwd", "../../outside", "../indirect", "loop"] {
            let src = tempfile::tempdir().unwrap();
            let dest = tempfile::tempdir().unwrap();
            let sub = src.path().join("a");
            fs::create_dir(&sub).unwrap();
            symlink(target, sub.join("loop")).unwrap();
            symlink("../outside", src.path().join("indirect")).unwrap();
            let snapshot =
                DirectorySnapshot::capture(src.path(), |_| true, &Default::default()).unwrap();
            let root = File::open(dest.path()).unwrap();
            assert!(populate(&snapshot.index().unwrap(), &root).is_err());
            assert!(dest.path().join("a/loop").symlink_metadata().is_err());
        }
    }
}
