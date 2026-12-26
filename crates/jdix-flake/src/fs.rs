//! Private directories.
use crate::{Error, Result};
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;

/// Create `path` with mode 0700 if missing, then check that it is a private
/// directory owned by this user.
pub fn private_dir(path: &Path) -> Result<()> {
    match fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
    {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(Error::msg(format!("{}: {err}", path.display()))),
    }
    let meta = path
        .symlink_metadata()
        .map_err(|err| Error::msg(format!("{}: {err}", path.display())))?;
    if !is_private(&meta) {
        return Err(Error::msg(format!(
            "expected a private directory owned by the current user at {}",
            path.display()
        )));
    }
    Ok(())
}

/// Whether this is a directory of this user that others can't use.
pub(crate) fn is_private(meta: &fs::Metadata) -> bool {
    meta.is_dir() && meta.uid() == rustix_uid() && meta.mode() & 0o077 == 0
}

fn rustix_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}
