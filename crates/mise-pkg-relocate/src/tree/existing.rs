// Compare with the result of the regular relocation walk. Only the
// authenticated source determines which paths we descend into or how
// many names and bytes we will accept from an existing tree.
use crate::{invalid, paths::Paths, unsupported};
use rustix::fs::{Mode, OFlags, open};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

#[derive(Clone, Copy)]
pub(crate) struct Existing {
    device: u64,
}

impl Existing {
    pub(crate) fn open(prefix: &Path, paths: &Paths) -> io::Result<Self> {
        super::check_prefix(prefix)?;
        let target = Self {
            device: prefix.symlink_metadata()?.dev(),
        };
        target.directory(prefix)?;
        names(
            prefix,
            paths.by_source.values().map(|p| p.file_name().unwrap()),
        )?;
        Ok(target)
    }

    fn metadata(self, path: &Path) -> io::Result<fs::Metadata> {
        let meta = path.symlink_metadata()?;
        if meta.uid() != rustix::process::geteuid().as_raw()
            || meta.dev() != self.device
            || (!meta.is_dir() && meta.nlink() != 1)
        {
            return Err(mismatch(path));
        }
        check_attributes(path)?;
        Ok(meta)
    }

    pub(super) fn directory(self, path: &Path) -> io::Result<()> {
        let meta = self.metadata(path)?;
        if !meta.is_dir() || meta.mode() & 0o7777 != 0o700 {
            return Err(mismatch(path));
        }
        Ok(())
    }

    pub(super) fn link(self, path: &Path, target: &Path) -> io::Result<()> {
        if !self.metadata(path)?.is_symlink()
            || fs::read_link(path)?.as_os_str() != target.as_os_str()
        {
            return Err(mismatch(path));
        }
        Ok(())
    }

    pub(super) fn file(self, path: &Path, mode: u32, expected: &[u8]) -> io::Result<()> {
        let meta = self.metadata(path)?;
        if !meta.is_file() || meta.mode() & 0o7777 != mode || meta.len() != expected.len() as u64 {
            return Err(mismatch(path));
        }
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let mut file = File::from(open(path, flags, Mode::empty())?);
        let opened = file.metadata()?;
        if opened.dev() != meta.dev() || opened.ino() != meta.ino() {
            return Err(mismatch(path));
        }
        let mut buffer = [0; 16 * 1024];
        for chunk in expected.chunks(buffer.len()) {
            let bytes = &mut buffer[..chunk.len()];
            file.read_exact(bytes)?;
            if chunk != bytes {
                return Err(mismatch(path));
            }
        }
        if file.read(&mut buffer[..1])? != 0 {
            return Err(mismatch(path));
        }
        Ok(())
    }
}

pub(super) fn names<'a>(dir: &Path, expected: impl Iterator<Item = &'a OsStr>) -> io::Result<()> {
    let mut remaining = expected.collect::<BTreeSet<_>>();
    for entry in dir.read_dir()? {
        if !remaining.remove(entry?.file_name().as_os_str()) {
            return Err(mismatch(dir));
        }
    }
    if !remaining.is_empty() {
        return Err(mismatch(dir));
    }
    Ok(())
}

// Recreating the bytes alone does not authenticate capabilities or ACLs.
#[cfg(target_os = "linux")]
fn check_attributes(path: &Path) -> io::Result<()> {
    // A single byte suffices to distinguish an empty list from a
    // nonempty one without allocating based on candidate metadata.
    match rustix::fs::llistxattr(path, &mut [0; 1][..]) {
        Ok(0) => Ok(()),
        Ok(_) | Err(rustix::io::Errno::RANGE) => {
            Err(unsupported("cannot verify relocated extended attributes"))
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(not(target_os = "linux"))]
fn check_attributes(_: &Path) -> io::Result<()> {
    Err(unsupported(
        "cannot verify relocated metadata on this platform",
    ))
}

fn mismatch(path: &Path) -> io::Error {
    invalid(format!("relocation mismatch at {}", path.display()))
}
