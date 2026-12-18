//! Per-invocation discovery paths for one leased library group.
use crate::BuildError::{self, Invalid};
use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

mod original;
use original::Mounts;

/// An explicitly authorized library group for a single invocation.
/// The caller authenticates the group under a lease before handing it over.
/// Never included in shell receipts.
pub struct DevShellLibraries {
    pub(crate) mounts: Mounts,
    pub(super) pkg_config: String,
    pub(super) cmake: String,
}

impl DevShellLibraries {
    /// Bind discovery to the same directory the caller leased and inspected.
    /// Search paths can name the group itself or directories below it.
    pub fn new(
        prefix: &Path,
        directory: File,
        pkg_config: &[PathBuf],
        cmake: &[PathBuf],
    ) -> Result<Self, BuildError> {
        let text = clean(prefix)?;
        if !prefix.is_absolute()
            || prefix.components().count() < 3
            || [
                "/bin",
                "/etc",
                "/dev",
                "/proc",
                "/sys",
                "/nix",
                "/build",
                "/workspace",
                "/mise-shell-hook",
            ]
            .iter()
            .any(|reserved| prefix.starts_with(reserved))
            || (pkg_config.is_empty() && cmake.is_empty())
        {
            return Err(Invalid(
                "expected a private library group with discovery paths".into(),
            ));
        }
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let pinned = openat2(CWD, text, flags, Mode::empty(), ResolveFlags::NO_SYMLINKS)
            .map_err(|err| Invalid(format!("opening library group: {err}")))?;
        let actual = File::from(pinned).metadata()?;
        let expected = directory.metadata()?;
        if actual.mode() & 0o077 != 0
            || actual.dev() != expected.dev()
            || actual.ino() != expected.ino()
        {
            return Err(Invalid("changed or non-private library group".into()));
        }
        let paths = |dirs: &[PathBuf]| {
            dirs.iter()
                .map(|dir| {
                    let path = clean(dir)?;
                    let child = dir
                        .strip_prefix(prefix)
                        .map_err(|_| Invalid("library path outside group".into()))?;
                    // The group itself is a valid CMake prefix. Its identity
                    // was checked above. openat2 cannot open an empty path.
                    if child.as_os_str().is_empty() {
                        return Ok(path.to_owned());
                    }
                    openat2(
                        &directory,
                        child,
                        flags,
                        Mode::empty(),
                        ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS | ResolveFlags::NO_XDEV,
                    )
                    .map_err(|err| Invalid(format!("opening library directory: {err}")))?;
                    Ok(path.to_owned())
                })
                .collect::<Result<Vec<_>, BuildError>>()
                .map(|paths| paths.join(":"))
        };
        Ok(Self {
            pkg_config: paths(pkg_config)?,
            cmake: paths(cmake)?,
            mounts: Mounts::Relocated {
                directory,
                prefix: prefix.to_owned(),
            },
        })
    }
}

fn clean(path: &Path) -> Result<&str, BuildError> {
    path.to_str()
        .filter(|s| {
            s.starts_with('/')
                && s[1..]
                    .split('/')
                    .all(|part| !matches!(part, "" | "." | ".."))
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/._-+".contains(&b))
        })
        .ok_or_else(|| Invalid("invalid library directory".into()))
}
