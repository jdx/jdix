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
/// resolutions, preferring an explicit `cache-dir` setting when given and
/// otherwise falling back to `$XDG_CACHE_HOME/jdix`.
pub fn cache_from(configured: Option<&Path>) -> Result<PathBuf> {
    if let Some(dir) = configured.filter(|p| !p.as_os_str().is_empty()) {
        if !dir.is_absolute() {
            return Err(Error::msg("cache-dir must be an absolute directory"));
        }
        return Ok(dir.to_path_buf());
    }
    if let Some(dir) = std::env::var_os("JDIX_CACHE_DIR").filter(|v| !v.is_empty()) {
        let dir = PathBuf::from(dir);
        if !dir.is_absolute() {
            return Err(Error::msg("JDIX_CACHE_DIR must be an absolute directory"));
        }
        return Ok(dir);
    }
    Ok(xdg("XDG_CACHE_HOME", ".cache")?.join("jdix"))
}

/// The store root. Relocated store paths must fit within the byte budget of
/// `/nix/store/<hash>-<name>`, so the default is short: `~/.jdix`.
/// Prefers an explicit `root` setting when given, then `$JDIX_ROOT`, then `~/.jdix`.
pub fn root_from(configured: Option<&Path>) -> Result<PathBuf> {
    let root = if let Some(root) = configured.filter(|p| !p.as_os_str().is_empty()) {
        if !root.is_absolute() || root.starts_with("/nix") {
            return Err(Error::msg(
                "JDIX_ROOT must be an absolute directory outside /nix",
            ));
        }
        root.to_path_buf()
    } else {
        match std::env::var_os("JDIX_ROOT") {
            Some(root) if !root.is_empty() => {
                let root = PathBuf::from(root);
                if !root.is_absolute() || root.starts_with("/nix") {
                    return Err(Error::msg(
                        "JDIX_ROOT must be an absolute directory outside /nix",
                    ));
                }
                root
            }
            _ => {
                let home = home()?;
                let resolved = home.canonicalize().map_err(|err| {
                    Error::msg(format!(
                        "cannot open HOME ({}), where jdix keeps its store in .jdix: {err}. Create that directory, or set HOME or JDIX_ROOT to another one",
                        home.display()
                    ))
                })?;
                resolved.join(".jdix")
            }
        }
    };
    private_dir(&root)?;
    root.canonicalize().map_err(|err| {
        Error::msg(format!(
            "cannot open the store root {}: {err}",
            root.display()
        ))
    })
}

pub use jdix_flake::fs::private_dir;
