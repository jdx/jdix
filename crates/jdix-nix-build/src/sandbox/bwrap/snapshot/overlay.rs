//! A bounded-descriptor lower tree for large development snapshots.
//! Only Bubblewrap's private tmpfs upper layer receives command writes.

use crate::sandbox::snapshot_links as links;
use jdix_core::FileLock;

use super::{BuildError, Command, Entry, LargeSource};
use jdix_store::source::ContentsReader;
use rustix::fs::{
    AtFlags, Mode, OFlags, ResolveFlags, fstatfs, mkdirat, openat, openat2, symlinkat, unlinkat,
};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

pub(in crate::sandbox::bwrap) fn overlay(
    source: &LargeSource<'_>,
    sandbox: &mut Command,
) -> Result<Lower, BuildError> {
    links::check(source)?;
    // Never use a caller-controlled TMPDIR or compete with unrelated
    // users for /dev/shm. Require a dedicated private runtime tmpfs.
    let uid = rustix::process::geteuid().as_raw();
    let base = PathBuf::from(format!("/run/user/{uid}"));
    let device = runtime_mount(&base, uid)?;
    let area = base.join(".mise-pkg-snapshots");
    let staging = lock_area(&area, device, uid)?;
    let stat = fstatfs(&staging).map_err(io::Error::from)?;
    const TMPFS_MAGIC: u64 = 0x0102_1994;
    if stat.f_type as u64 != TMPFS_MAGIC {
        return Err(BuildError::Unsupported(
            "large development snapshots require per-user tmpfs".into(),
        ));
    }
    // Subtract a fixed reserve from total capacity. Repeated admissions
    // against a fraction of free space alone could consume the entire mount.
    let block = stat.f_bsize as u64;
    let blocks: u64 = source
        .entries()
        .map(|(_, node)| match node {
            Entry::Regular { contents, .. } => (contents.len() as u64).div_ceil(block),
            _ => 1,
        })
        .sum();
    if !fits(blocks, stat.f_bavail, stat.f_blocks)
        || !fits(source.entries().count() as u64, stat.f_ffree, stat.f_files)
    {
        return Err(BuildError::Unsupported(
            "insufficient per-user tmpfs space for development snapshot".into(),
        ));
    }
    let temp = tempfile::Builder::new()
        .prefix("input-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(area)?;
    let root = File::open(temp.path())?;
    let mut contents = Contents {
        root,
        entries: Vec::new(),
    };
    contents.populate(source)?;
    drop(staging);
    let lower = Lower { contents, temp };
    sandbox
        .arg("--overlay-src")
        .arg(lower.temp.path())
        .args(["--tmp-overlay", "/workspace"]);
    Ok(lower)
}

/// The device of the user's private runtime directory, which is a mount of its
/// own. Containers often have none.
fn runtime_mount(base: &Path, uid: u32) -> Result<u64, BuildError> {
    let problem = match fs::symlink_metadata(base) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => "does not exist",
        Err(error) => return Err(error.into()),
        Ok(found)
            if found.is_dir()
                && found.uid() == uid
                && found.mode() & 0o077 == 0
                && found.dev() != fs::metadata(base.join(".."))?.dev() =>
        {
            return Ok(found.dev());
        }
        Ok(_) => "is not a private mount of this user",
    };
    let base = base.display();
    Err(BuildError::Unsupported(format!(
        "a writable copy of more than 512 files and directories is kept in {base}, which {problem}. \
         A login session has this directory; in a container, mount a tmpfs there, \
         such as with `--tmpfs {base}:uid={uid},mode=0700`"
    )))
}

fn fits(needed: u64, free: u64, total: u64) -> bool {
    needed <= free.saturating_sub(total.div_ceil(2))
}

// All supervisors on the same mount lock this one stable directory before
// measuring availability and keep it locked until their copy is accounted
// for by tmpfs. Cleanup can only increase available space. Never hold this
// lock during a command or remove the coordination directory on exit.
fn lock_area(area: &Path, device: u64, uid: u32) -> io::Result<FileLock> {
    match fs::DirBuilder::new().mode(0o700).create(area) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let directory = File::options()
        .read(true)
        .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits() as i32)
        .open(area)?;
    let metadata = directory.metadata()?;
    if metadata.dev() != device || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "expected a private snapshot staging directory",
        ));
    }
    rustix::io::retry_on_intr(|| {
        rustix::fs::flock(&directory, rustix::fs::FlockOperation::LockExclusive)
    })?;
    let directory = FileLock::held(directory);
    let current = fs::symlink_metadata(area)?;
    if current.dev() != device || current.ino() != metadata.ino() {
        return Err(io::Error::other("snapshot staging directory changed"));
    }
    Ok(directory)
}

pub(crate) struct Lower {
    // Drop contents before removing the directory on early return.
    contents: Contents,
    temp: TempDir,
}

impl Lower {
    pub(crate) fn path(&self) -> &Path {
        self.temp.path()
    }

    pub(crate) fn close(mut self) -> io::Result<()> {
        self.contents.clear()?;
        self.temp.close()
    }
}

struct Contents {
    root: File,
    entries: Vec<(PathBuf, AtFlags)>,
}

impl Contents {
    fn populate(&mut self, source: &LargeSource<'_>) -> io::Result<()> {
        let mut reader = ContentsReader::new();
        for (raw, node) in source.entries().skip(1) {
            let path = Path::new(OsStr::from_bytes(raw));
            let (dir, name) = parent(&self.root, path)?;
            let flags = match node {
                Entry::Directory => {
                    mkdirat(&dir, name, Mode::RWXU)?;
                    AtFlags::REMOVEDIR
                }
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
                        if executable {
                            Mode::RWXU
                        } else {
                            Mode::RUSR | Mode::WUSR
                        },
                    )?;
                    self.entries.push((path.to_owned(), AtFlags::empty()));
                    let mut file = File::from(fd);
                    reader.each(&contents, |bytes| file.write_all(bytes))?;
                    continue;
                }
                Entry::Symlink { target } => {
                    symlinkat(OsStr::from_bytes(target), &dir, name)?;
                    AtFlags::empty()
                }
            };
            self.entries.push((path.to_owned(), flags));
        }
        Ok(())
    }

    // Reverse parent-first creation. No recursion or descriptor per level,
    // including when preparation failed after writing only part of the tree.
    fn clear(&mut self) -> io::Result<()> {
        while let Some((path, flags)) = self.entries.last() {
            let (dir, name) = parent(&self.root, path)?;
            unlinkat(dir, name, *flags)?;
            self.entries.pop();
        }
        Ok(())
    }
}

impl Drop for Contents {
    fn drop(&mut self) {
        let _ = self.clear();
    }
}

fn parent<'a>(root: &File, path: &'a Path) -> io::Result<(OwnedFd, &'a OsStr)> {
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
    Ok((dir, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::TryLockError;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_missing_runtime_directory_is_named_with_a_way_out() {
        let tmp = tempfile::tempdir().unwrap();
        let uid = tmp.path().metadata().unwrap().uid();
        let base = tmp.path().join("1000");
        let message = |base: &Path| runtime_mount(base, uid).unwrap_err().to_string();
        let missing = message(&base);
        assert!(missing.starts_with("a writable copy"), "{missing}");
        assert!(
            missing.contains(&format!("{}, which does not exist", base.display())),
            "{missing}"
        );
        let option = format!("--tmpfs {}:uid={uid},mode=0700", base.display());
        assert!(missing.contains(&option), "{missing}");
        // A plain directory shares the device of its parent.
        fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
        let plain = message(&base);
        assert!(plain.contains("is not a private mount"), "{plain}");
    }

    #[test]
    fn overlapping_copies_cannot_spend_the_same_free_space() {
        let tmp = tempfile::tempdir().unwrap();
        let area = tmp.path().join("staging");
        let meta = tmp.path().metadata().unwrap();
        let first = lock_area(&area, meta.dev(), meta.uid()).unwrap();
        let second = File::open(&area).unwrap();
        assert!(matches!(second.try_lock(), Err(TryLockError::WouldBlock)));
        assert!(fits(40, 100, 100));
        drop(first);
        second.try_lock().unwrap();
        second.unlock().unwrap();
        assert!(!fits(40, 60, 100));
        assert!(fits(10, 60, 100));
        assert!(!fits(1, 49, 100));
        drop(second);
        let alias = tmp.path().join("link");
        symlink(&area, &alias).unwrap();
        assert!(lock_area(&alias, meta.dev(), meta.uid()).is_err());
    }
}
