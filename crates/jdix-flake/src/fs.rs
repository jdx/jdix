//! Private directories.
use crate::failure::Failure;
use crate::{Error, Result};
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;

/// Create `path` with mode 0700 if missing, then check that it is a private
/// directory owned by this user.
pub fn private_dir(path: &Path) -> Result<()> {
    Ok(make_private(path)?)
}

/// [private_dir] with an error that says what failed.
pub(crate) fn make_private(path: &Path) -> std::result::Result<(), Failure> {
    let named = |err: io::Error| {
        Failure::from(err).reworded(|err| Error::msg(format!("{}: {err}", path.display())))
    };
    match fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
    {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(named(err)),
    }
    let meta = path.symlink_metadata().map_err(named)?;
    if !is_private(&meta) {
        return Err(Error::msg(format!(
            "expected a private directory owned by the current user at {}",
            path.display()
        ))
        .into());
    }
    Ok(())
}

/// Whether this is a directory of this user that others can't use.
/// Whether something is at `path`. Only NotFound, also of a folder on the way, says that
/// nothing is.
pub(crate) fn is_there(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(err) => match err.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Ok(false),
            _ => Err(err),
        },
    }
}

pub(crate) fn is_private(meta: &fs::Metadata) -> bool {
    meta.is_dir() && meta.uid() == rustix_uid() && meta.mode() & 0o077 == 0
}

fn rustix_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}
