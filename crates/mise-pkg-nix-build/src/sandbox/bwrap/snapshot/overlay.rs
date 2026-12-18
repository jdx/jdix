//! A bounded-descriptor lower tree for large development snapshots.
//! Only Bubblewrap's private tmpfs upper layer receives command writes.

mod links;

use super::{BuildError, Command, Entry, LargeSource};
use rustix::fs::{
    AtFlags, Mode, OFlags, ResolveFlags, fstatfs, mkdirat, openat, openat2, symlinkat, unlinkat,
};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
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
    let parent = fs::symlink_metadata(&base)?;
    if !parent.is_dir()
        || parent.uid() != uid
        || parent.mode() & 0o077 != 0
        || parent.dev() == fs::metadata("/run/user")?.dev()
    {
        return Err(BuildError::Unsupported(
            "expected a private per-user runtime mount".into(),
        ));
    }
    let temp = tempfile::Builder::new()
        .prefix("mise-develop-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(base)?;
    let root = File::open(temp.path())?;
    let stat = fstatfs(&root).map_err(io::Error::from)?;
    const TMPFS_MAGIC: u64 = 0x0102_1994;
    if stat.f_type as u64 != TMPFS_MAGIC {
        return Err(BuildError::Unsupported(
            "large development snapshots require per-user tmpfs".into(),
        ));
    }
    // Leave headroom for the user's other processes. This is an admission
    // check, not a reservation. Concurrent changes can still fail staging.
    let block = stat.f_bsize as u64;
    let blocks: u64 = source
        .entries()
        .map(|(_, node)| match node {
            Entry::Regular { contents, .. } => (contents.len() as u64).div_ceil(block),
            _ => 1,
        })
        .sum();
    if blocks > stat.f_bavail / 2 || source.entries().count() as u64 > stat.f_ffree / 2 {
        return Err(BuildError::Unsupported(
            "insufficient per-user tmpfs space for development snapshot".into(),
        ));
    }
    let mut contents = Contents {
        root,
        entries: Vec::new(),
    };
    contents.populate(source)?;
    let lower = Lower { contents, temp };
    sandbox
        .arg("--overlay-src")
        .arg(lower.temp.path())
        .args(["--tmp-overlay", "/workspace"]);
    Ok(lower)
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
                        if *executable {
                            Mode::RWXU
                        } else {
                            Mode::RUSR | Mode::WUSR
                        },
                    )?;
                    self.entries.push((path.to_owned(), AtFlags::empty()));
                    File::from(fd).write_all(contents)?;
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
