//! Native dependency discovery for a single project or task.
//!
//! Pass only the packages visible in that scope. Apply the returned overrides
//! to both capability probes and the build so a private prefix is visible to
//! both. A missing `pkg-config` executable is distinct from an unsuccessful
//! `pkg-config --exists` probe. The caller runs and diagnoses those probes.
//! Activation itself never runs a command or changes the process environment.
#![forbid(unsafe_code)]

mod outputs;

pub use outputs::from_output_roots;

use mise_pkg_core::PackageEnvironment;
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

/// Compute overrides to apply on top of the caller's environment, e.g. with
/// [`std::process::Command::envs`]. Recompute from the original environment
/// when switching scopes. Only variables with package contributions are set.
///
/// Package directories come first in declaration order, followed by inherited
/// paths. Keep the first occurrence without accessing the filesystem. Reject
/// package paths that could inject extra entries or depend on the working directory.
pub fn activation(
    packages: &[PackageEnvironment],
    inherited: &BTreeMap<OsString, OsString>,
) -> io::Result<BTreeMap<OsString, OsString>> {
    let mut overrides = BTreeMap::new();
    for (name, dirs) in [
        (
            "PKG_CONFIG_PATH",
            directories(packages, |p| &p.pkg_config_dirs)?,
        ),
        (
            "CMAKE_PREFIX_PATH",
            directories(packages, |p| &p.cmake_prefixes)?,
        ),
    ] {
        if dirs.is_empty() {
            continue;
        }
        // CMake uses semicolons in lists even on Unix. Windows join_paths
        // quotes embedded semicolons, which discovery tools may still split.
        if (cfg!(windows) || name == "CMAKE_PREFIX_PATH")
            && let Some(dir) = dirs
                .iter()
                .find(|dir| dir.as_os_str().as_encoded_bytes().contains(&b';'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{name}: ambiguous semicolon in package directory {dir:?}"),
            ));
        }
        let key = OsStr::new(name);
        let entry = inherited.get_key_value(key).or_else(|| {
            if cfg!(windows) {
                inherited.iter().find(|(k, _)| k.eq_ignore_ascii_case(key))
            } else {
                None
            }
        });
        let user_paths: Vec<_> = entry
            .map(|(_, value)| value)
            .filter(|value| !value.is_empty())
            .into_iter()
            .flat_map(env::split_paths)
            .collect();
        let paths = unique(
            dirs.into_iter()
                .chain(user_paths.iter().map(PathBuf::as_path)),
        );
        let value = env::join_paths(paths)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, format!("{name}: {err}")))?;
        overrides.insert(entry.map_or(key, |(k, _)| k).to_owned(), value);
    }
    Ok(overrides)
}

/// Arguments for an explicit compiler or linker invocation. Pass them with
/// [`std::process::Command::args`] alongside the user's flags. Each entry is
/// one argument, including when the directory contains spaces.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct BuildFlags {
    pub cppflags: Vec<OsString>,
    pub ldflags: Vec<OsString>,
}

/// Generate search flags for a Unix-style compiler driver. Runtime loader
/// configuration is left to the installed package.
pub fn build_flags(packages: &[PackageEnvironment]) -> io::Result<BuildFlags> {
    fn flags(prefix: &str, paths: Vec<&Path>) -> Vec<OsString> {
        unique(paths)
            .map(|path| {
                let mut flag = OsString::from(prefix);
                flag.push(path);
                flag
            })
            .collect()
    }
    Ok(BuildFlags {
        cppflags: flags("-I", directories(packages, |p| &p.include_dirs)?),
        ldflags: flags("-L", directories(packages, |p| &p.library_dirs)?),
    })
}

/// Opt in to embedding absolute runtime library paths in a local executable.
///
/// Pass these arguments only to the final Unix compiler driver link command.
/// The installed outputs must stay in place for the lifetime of the executable.
/// Separate linker arguments preserve spaces and commas in directory names.
/// Reject paths that could add search entries or expand dynamic loader tokens.
#[cfg(unix)]
pub fn rpath_args(packages: &[PackageEnvironment]) -> io::Result<Vec<OsString>> {
    let mut args = Vec::new();
    for path in unique(directories(packages, |p| &p.runtime_dirs)?) {
        if path
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .any(|b| matches!(b, b':' | b'$'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("ambiguous runtime library directory {path:?}"),
            ));
        }
        args.extend([
            OsString::from("-Xlinker"),
            OsString::from("-rpath"),
            OsString::from("-Xlinker"),
            path.as_os_str().to_owned(),
        ]);
    }
    Ok(args)
}

fn directories(
    packages: &[PackageEnvironment],
    select: fn(&PackageEnvironment) -> &[PathBuf],
) -> io::Result<Vec<&Path>> {
    let mut dirs = Vec::new();
    for path in packages.iter().flat_map(select) {
        if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("expected an absolute package directory, got {path:?}"),
            ));
        }
        dirs.push(path.as_path());
    }
    Ok(dirs)
}

fn unique<'a>(paths: impl IntoIterator<Item = &'a Path>) -> impl Iterator<Item = &'a Path> {
    let mut seen = HashSet::new();
    paths.into_iter().filter(move |path| seen.insert(*path))
}
