//! The trust and grant store that mise and jdix share.
//!
//! One store holds five kinds of approval for a project: `project`, `hook`,
//! `nix-config`, `go-proxy` and `env:<VAR>` (see [Grant]). Each project has
//! one JSON file, `v1/projects/<id>.json` under the trust directory, where
//! `<id>` is the lowercase SHA-256 of the canonical project root.
//!
//! This crate holds the file format, matching, locking and revocation. It
//! prompts for nothing and prints nothing. Each CLI owns its prompts, its
//! `trust` command, and the check of a pin against the current artifact.
//! [trust_dir_from_env] is the one function that reads the environment, so
//! mise and jdix find the same store.
//!
//! Anything this crate cannot read safely is an error, and callers treat an
//! error as "no grant applies".
//!
//! - [trust_dir] and [trust_dir_from_env] resolve the directory.
//! - [TrustStore] loads, allows, revokes, untrusts and shows a project.
//! - [ProjectGrants] matches requests against a project's grants.
//! - [AllowRequest] and [Revoke] parse the `trust --allow` and `--revoke`
//!   arguments.
//! - [grants_digest] keys caches to the grants they were built under.
//!
//! The crate supports Linux, macOS, and Windows. On Windows the store lives
//! at `%LOCALAPPDATA%\jdix\state\trust` (overridable with `JDIX_TRUST_DIR`),
//! checks owner-SID ownership instead of Unix modes, and refuses reparse
//! points where Unix refuses symlinks.

#![cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]

mod file;
mod grant;
mod spec;
mod store;
#[cfg(test)]
mod tests;

pub use file::{Entry, ProjectGrants};
pub use grant::{Grant, NixConfig, grants_digest};
pub use spec::{AllowRequest, BareKind, Revoke};
pub use store::{TrustStore, project_id};

use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

/// A failure. Callers treat every error from a read as "untrusted".
#[derive(Debug)]
pub enum Error {
    /// A filesystem operation failed.
    Io { path: PathBuf, source: io::Error },
    /// A store directory or file failed the ownership, mode or symlink
    /// checks, so it might have been written by someone else.
    Insecure { path: PathBuf, reason: String },
    /// The project file has a `format` this version does not read.
    UnknownFormat {
        path: PathBuf,
        /// The `format` value as JSON text, or `missing`.
        format: String,
        /// The distinct `via` values of the file's grants, when readable:
        /// the tools that wrote it.
        written_by: Vec<String>,
    },
    /// The project file is not a valid format 1 file.
    Malformed { path: PathBuf, reason: String },
    /// A caller-supplied value was refused: a relative project root, a bad
    /// grant or a `trust` argument that does not parse.
    Invalid(String),
    /// A pin does not match the current artifact.
    PinMismatch { expected: String, actual: String },
}

impl Error {
    fn io(path: impl Into<PathBuf>, source: impl Into<io::Error>) -> Self {
        Self::Io {
            path: path.into(),
            source: source.into(),
        }
    }

    fn insecure(path: impl Into<PathBuf>, reason: impl Into<String>) -> Self {
        Self::Insecure {
            path: path.into(),
            reason: reason.into(),
        }
    }

    fn malformed(path: impl Into<PathBuf>, reason: impl Into<String>) -> Self {
        Self::Malformed {
            path: path.into(),
            reason: reason.into(),
        }
    }

    fn invalid(text: impl Into<String>) -> Self {
        Self::Invalid(text.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Insecure { path, reason } => {
                write!(f, "refusing trust store at {}: {reason}", path.display())
            }
            Self::UnknownFormat {
                path,
                format,
                written_by,
            } => {
                write!(
                    f,
                    "{} has trust file format {format}, but this version reads format 1",
                    path.display()
                )?;
                if !written_by.is_empty() {
                    write!(f, " (written by {})", written_by.join(", "))?;
                }
                Ok(())
            }
            Self::Malformed { path, reason } => {
                write!(
                    f,
                    "invalid trust file {}: {reason}; run trust --untrust to reset this project's grants",
                    path.display()
                )
            }
            Self::Invalid(text) => f.write_str(text),
            Self::PinMismatch { expected, actual } => write!(
                f,
                "pin sha256:{expected} does not match the current artifact, sha256:{actual}"
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Resolve the trust directory from explicit values:
///
/// 1. `jdix_trust_dir` (`$JDIX_TRUST_DIR`) when set and non-empty. It must
///    be absolute.
/// 2. `xdg_state_home` (`$XDG_STATE_HOME`) joined with `jdix/trust`, when
///    set and absolute. A relative value is ignored, as the XDG base
///    directory specification requires.
/// 3. `home` (`$HOME`) joined with `.local/state/jdix/trust`. It must be
///    absolute.
///
/// `MISE_STATE_DIR` deliberately plays no part, so mise and jdix always see
/// the same grants.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn trust_dir(
    jdix_trust_dir: Option<&OsStr>,
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf> {
    if let Some(dir) = non_empty_path(jdix_trust_dir) {
        if !dir.is_absolute() {
            return Err(Error::invalid(format!(
                "JDIX_TRUST_DIR must be an absolute path, got {}",
                dir.display()
            )));
        }
        return Ok(dir.to_path_buf());
    }
    if let Some(state) = non_empty_path(xdg_state_home).filter(|p| p.is_absolute()) {
        return Ok(state.join("jdix").join("trust"));
    }
    match non_empty_path(home) {
        Some(home) if home.is_absolute() => Ok(home.join(".local/state/jdix/trust")),
        Some(home) => Err(Error::invalid(format!(
            "HOME must be an absolute path, got {}",
            home.display()
        ))),
        None => Err(Error::invalid(
            "cannot locate the trust store: neither JDIX_TRUST_DIR, XDG_STATE_HOME nor HOME is set",
        )),
    }
}

/// Resolve the trust directory from explicit values on Windows:
///
/// 1. `jdix_trust_dir` (`%JDIX_TRUST_DIR%`) when set and non-empty. It must
///    be absolute.
/// 2. `local_app_data` (`%LOCALAPPDATA%`) joined with `jdix\state\trust`. It
///    must be absolute.
///
/// `MISE_STATE_DIR` deliberately plays no part, so mise and jdix always see
/// the same grants.
#[cfg(target_os = "windows")]
pub fn trust_dir(
    jdix_trust_dir: Option<&OsStr>,
    local_app_data: Option<&OsStr>,
) -> Result<PathBuf> {
    if let Some(dir) = non_empty_path(jdix_trust_dir) {
        if !dir.is_absolute() {
            return Err(Error::invalid(format!(
                "JDIX_TRUST_DIR must be an absolute path, got {}",
                dir.display()
            )));
        }
        return Ok(dir.to_path_buf());
    }
    match non_empty_path(local_app_data) {
        Some(local) if local.is_absolute() => Ok(local.join("jdix").join("state").join("trust")),
        Some(local) => Err(Error::invalid(format!(
            "LOCALAPPDATA must be an absolute path, got {}",
            local.display()
        ))),
        None => Err(Error::invalid(
            "cannot locate the trust store: neither JDIX_TRUST_DIR nor LOCALAPPDATA is set",
        )),
    }
}

fn non_empty_path(v: Option<&OsStr>) -> Option<&Path> {
    v.filter(|v| !v.is_empty()).map(Path::new)
}

/// [trust_dir] with the values of `$JDIX_TRUST_DIR`, `$XDG_STATE_HOME` and
/// `$HOME` (on Linux and macOS), or `%JDIX_TRUST_DIR%` and `%LOCALAPPDATA%`
/// (on Windows).
pub fn trust_dir_from_env() -> Result<PathBuf> {
    let jdix = std::env::var_os("JDIX_TRUST_DIR");
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let xdg = std::env::var_os("XDG_STATE_HOME");
        let home = std::env::var_os("HOME");
        trust_dir(jdix.as_deref(), xdg.as_deref(), home.as_deref())
    }
    #[cfg(target_os = "windows")]
    {
        let local = std::env::var_os("LOCALAPPDATA");
        trust_dir(jdix.as_deref(), local.as_deref())
    }
}

/// The lowercase hex SHA-256 of `bytes`: the pin for a hook's text (its
/// UTF-8 bytes) and for a `go.sum` file (its bytes as read).
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[usize::from(b >> 4)] as char);
        out.push(DIGITS[usize::from(b & 0xf)] as char);
    }
    out
}

/// Whether `s` is a lowercase hex SHA-256.
fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
