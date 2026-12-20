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
    let meta = path.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != rustix_uid() || meta.mode() & 0o077 != 0 {
        return Err(Error::msg(format!(
            "expected a private directory owned by the current user at {}",
            path.display()
        )));
    }
    Ok(())
}

fn rustix_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}
