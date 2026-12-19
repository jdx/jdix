//! Where jdix keeps its store, receipts and caches. Nothing here belongs to
//! an installed Nix: jdix never reads or writes /nix/var or ~/.nix-profile.
use super::{Error, Result};
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| Error::msg("HOME is not set"))
}

fn xdg(var: &str, fallback: &str) -> Result<PathBuf> {
    match std::env::var_os(var) {
        Some(dir) if Path::new(&dir).is_absolute() => Ok(PathBuf::from(dir)),
        _ => Ok(home()?.join(fallback)),
    }
}

/// Caches that can be deleted at any time: downloaded sources and lock
/// resolutions.
pub fn cache() -> Result<PathBuf> {
    Ok(xdg("XDG_CACHE_HOME", ".cache")?.join("jdix"))
}

/// jdix's own data, such as trusted flake settings.
pub fn data() -> Result<PathBuf> {
    Ok(xdg("XDG_DATA_HOME", ".local/share")?.join("jdix"))
}

/// The store root. Relocated store paths must fit within the byte budget of
/// `/nix/store/<hash>-<name>`, so the default is short: `~/.jdix`.
/// `JDIX_ROOT` selects another absolute directory.
pub fn root() -> Result<PathBuf> {
    let root = match std::env::var_os("JDIX_ROOT") {
        Some(root) if !root.is_empty() => {
            let root = PathBuf::from(root);
            if !root.is_absolute() || root.starts_with("/nix") {
                return Err(Error::msg(
                    "JDIX_ROOT must be an absolute directory outside /nix",
                ));
            }
            root
        }
        _ => home()?.canonicalize()?.join(".jdix"),
    };
    private_dir(&root)?;
    Ok(root.canonicalize()?)
}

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
