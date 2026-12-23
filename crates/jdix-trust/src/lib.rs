//! The trust and grant store that mise and jdix share.
//!
//! One store holds one shared answer for each project (see below), and grants of
//! five narrower kinds: `project`, `hook`,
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
//! - [canonical_root] gives the form of a project's path that all others need.
//! - [TrustStore] loads, allows, revokes, untrusts and shows a project.
//! - [TrustStore::answer] and [TrustStore::set_answer] read and record the one
//!   answer to whether the project is trusted (see below).
//! - [TrustStore::change] is for a command that depends on what is recorded: it
//!   looks and writes in one step.
//! - [check_owner] tells whether a project's files are the user's own, which
//!   they must be before a yes that nobody gave in so many words.
//! - [ProjectGrants] matches requests against a project's grants.
//! - [AllowRequest] and [Revoke] parse the `trust --allow` and `--revoke`
//!   arguments.
//! - [grants_digest] keys caches to the grants they were built under.
//!
//! The crate supports Linux, macOS, and Windows. On Windows the store lives
//! at `%LOCALAPPDATA%\jdix\state\trust` (overridable with `JDIX_TRUST_DIR`),
//! checks owner-SID ownership instead of Unix modes, and refuses reparse
//! points where Unix refuses symlinks.
//!
//! # The shared answer
//!
//! Beside the grants, the store holds one answer per project, which every tool
//! that uses this crate shares. This is its format. Read and write it through
//! this crate only: the rules below are part of it.
//!
//! | Answer | File under the trust directory | Content |
//! |---|---|---|
//! | [Answer::Trusted] | `v1/projects/<id>.json` | two entries with the same `granted` and `via`: `{"kind":"project"}` and `{"kind":"trust","answer":"trusted"}` |
//! | [Answer::ContentsOnly] | `v1/projects/<id>.json` | an entry `{"kind":"contents","flake","attribute","sha256"}` with `granted` and `via` for each approved digest, and one `project` entry before all of them |
//! | [Answer::Declined], [Answer::Revoked] | `v1/refusals/<id>.json` | `{"format":1,"root","answer","granted","via"}`, where `answer` is `declined` or `revoked` |
//!
//! The files are JSON with a trailing newline. `granted` is an RFC 3339 time in
//! UTC and `via` the tool and version, such as `jdix 1.4.0`.
//!
//! - **The exact directory.** An answer covers the project whose canonical root
//!   is `root`. [TrustStore] looks at no parent or child directory, and not at
//!   the project itself: it takes the path as text. So trust can be taken back
//!   when the directory is gone, by a caller that kept the canonical path.
//!   Whatever is at the same path later has the same answer, and a second path
//!   to one directory, as through a bind mount, has its own.
//! - **A no wins** over every yes, whichever tool holds it and whatever the
//!   times say. Beside a refusal, nothing in the project file counts. Only an
//!   explicit yes ends it, or for a revoked one [TrustStore::clear_revoked] and
//!   [Change::Allow].
//! - **A `project` entry alone is not a yes.** Releases up to 1.3.0 write it
//!   for a narrower permission.
//! - **A `trust` entry needs its partner.** Those releases keep the entry but
//!   don't know it, and can remove only the `project` entry. Without a partner
//!   with the same `granted` and `via`, the project is [Answer::Revoked]. What
//!   they add later has the `via` `jdix trust`, so no yes may have that.
//! - **`contents` entries need a partner too:** one `project` entry whose `via`
//!   isn't `jdix trust`, shared by all of them and standing before them. Without
//!   it none counts, and the project is [Answer::Revoked]. Entries are added at
//!   the end, so a later `project` entry can't become their partner.
//! - **What was taken back stays so.** Grants without a `project` entry count
//!   for nothing, and neither do those beside a `trust` or `contents` entry
//!   without its partner. A yes that finds such grants removes them, except
//!   entries of kinds it doesn't know, instead of bringing them back. So does
//!   [TrustStore::clear_revoked]. Beside an entry without its partner that goes
//!   for all grants, also with a `project` entry from later. Only these two end a [Answer::Revoked], and
//!   [Change::Allow], which starts anew with its one grant. [Change::Trust]
//!   keeps such grants if there is neither a no nor the trace of one. The one
//!   exception is `--untrust` of releases up to 1.3.0, which deletes the project
//!   file with the trace of a yes that was taken back in it.
//! - **What isn't understood is never a yes.** A refusal file that is damaged,
//!   too large or in an unknown format, or has an unknown field or answer, is
//!   [Answer::Revoked]. So is a `trust` entry with an unknown field or answer,
//!   more than one of them, or one in a file with an unknown top-level field.
//!   A damaged project file is an error. A file in which an object has a key
//!   twice is damaged.
//! - **A record that isn't understood may have been a lasting no.** Only an
//!   explicit yes ends it, never a typed command, CI or a question.
//!   [Answered::not_understood] and [Error::is_unreadable_record] tell.
//! - **For later versions:** an entry of a new kind can't limit a yes, since
//!   this version ignores it. A limit needs a new field in the entry or at the
//!   top level, or a new format.
//! - **Two files, one order.** Both change under `v1/lock`. A no writes the
//!   refusal and then deletes the project file, or the other way round where a
//!   refusal stands already. A yes, or a grant that ends a revoked answer,
//!   writes the project file and deletes the refusal last. Readers look at the
//!   refusal last. A crash, a race or a failed write between the two therefore
//!   never ends in a yes.
//! - **Grants stay separate.** Beside a standing `project` entry,
//!   [Answer::Trusted] leaves a `nix-config` grant alone. It never stands for
//!   one: caches and keys are a question of their
//!   own. The functions that read grants, such as [TrustStore::load], don't
//!   look at the refusal. Ask [TrustStore::answer] first.
//! - **An entry only one tool needs** has the kind `mise:<name>` or
//!   `jdix:<name>`. Don't store settings, environment values, tokens or cache
//!   keys.
//!
//! [TrustStore::refusal] reads only the refusal file and skips the owner and
//! mode checks, so it opens paths that another account may control. On Linux
//! and macOS it opens each component from the trust directory down relative to
//! its parent with `O_NOFOLLOW`, without blocking, and reads at most 64 KiB of
//! what `fstat` says is a regular file. On Windows it refuses reparse points on
//! the open handles, which are held so that no directory can be replaced
//! meanwhile. It opens them by path there, not relative to the parent, and
//! nothing keeps a file on a network drive from being slow. On every system,
//! links in the directories above the trust directory are followed.

#![cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]

mod answer;
mod change;
mod file;
mod grant;
mod json;
mod owner;
mod spec;
mod store;
#[cfg(test)]
mod tests;

pub use answer::{Answer, Answered};
pub use change::{Change, Changed, Outcome};
pub use file::{Contents, Entry, ProjectGrants};
pub use grant::{Grant, NixConfig, grants_digest};
pub use owner::{NotOwned, check_owner};
pub use spec::{AllowRequest, BareKind, Revoke};
pub use store::{TrustStore, canonical_root, project_id};

use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

/// How the reason starts when a component has another owner.
const FOREIGN_OWNER: &str = "owned by ";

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
    /// Whether this project's own record exists but can't be read or
    /// understood. The project is not trusted then, whatever else the caller
    /// knows.
    ///
    /// False for every other error, and then nothing follows about this
    /// project. See [Error::is_foreign_owner] for the one case in which records
    /// kept elsewhere may still count.
    pub fn is_unreadable_record(&self) -> bool {
        match self {
            Self::UnknownFormat { .. } | Self::Malformed { .. } => true,
            Self::Io { path, .. } | Self::Insecure { path, .. } => store::is_record_path(path),
            Self::Invalid(_) | Self::PinMismatch { .. } => false,
        }
    }

    /// Whether a directory of the store belongs to another account and nothing
    /// else is wrong, as for root under `sudo -E`.
    ///
    /// No yes comes from such a store. But a caller with records of its own may
    /// use those once [TrustStore::refusal] says, without an error, that there is
    /// no refusal. That holds only for a yes that was never in this store: for
    /// one that was, the store can't say here whether it still stands. For every
    /// other error the caller must not use its records: where a mode lets others
    /// write, they could have deleted a refusal.
    ///
    /// False for a wrong mode, a link or anything else that isn't what it should
    /// be, and an I/O error, also when the owner is wrong as well. False too when
    /// only the project's own record has another owner; that is an
    /// [Error::is_unreadable_record]. On Windows only the owner is checked, not
    /// whether others may write.
    pub fn is_foreign_owner(&self) -> bool {
        matches!(self, Self::Insecure { path, reason }
            if reason.starts_with(FOREIGN_OWNER) && !store::is_record_path(path))
    }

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
