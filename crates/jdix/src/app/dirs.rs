//! Where jdix keeps its store, receipts and caches. Nothing here belongs to
//! an installed Nix: jdix never reads or writes /nix/var or ~/.nix-profile.
use super::{Error, Result};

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

pub use mise_pkg_flake::fs::private_dir;
