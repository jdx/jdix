use jdix_core::PackageEnvironment;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Collect native search paths from explicitly selected installed prefixes.
///
/// Pass absolute, trusted, immutable output roots in search order. Include
/// separate development and library outputs as needed, without passing the
/// whole dependency closure. This inspects directory metadata only. It never
/// follows package references, adds executables, or runs a discovery tool.
///
/// Discovers `include`, `lib`, and `lib64`. Checks `lib`, `lib64`, and `share`
/// for `pkgconfig` and `cmake` directories. A CMake directory contributes its
/// installation prefix.
/// Library directories are candidates for both linking and opt-in runtime
/// lookup. Use [`crate::activation`] and [`crate::build_flags`] on the result.
///
/// Missing roots and directory links that resolve outside their output are
/// errors. Links to files and dangling links are ignored, as are the links to
/// `/usr` of nixpkgs' `buildFHSEnv` ([`jdix_core::is_fhs_link`]). Callers remain
/// responsible for verifying the installed contents.
pub fn from_output_roots(
    roots: impl IntoIterator<Item = impl AsRef<Path>>,
) -> io::Result<PackageEnvironment> {
    discover(roots, &[])
}

/// Like [`from_output_roots`], but a directory link may also resolve into
/// any listed object of the outputs' installed closure.
///
/// A Nix output can link, e.g., `lib` to a directory of a verified
/// dependency. Pass every object the installer verified and published, as
/// absolute paths. Directory links that resolve outside both their output
/// and these objects remain errors. Only the roots contribute CMake prefixes.
pub fn from_closure_roots(
    roots: impl IntoIterator<Item = impl AsRef<Path>>,
    closure: impl IntoIterator<Item = impl AsRef<Path>>,
) -> io::Result<PackageEnvironment> {
    let closure = closure
        .into_iter()
        .map(|object| {
            let object = object.as_ref();
            if !object.is_absolute() {
                return Err(invalid(object, "expected an absolute closure object"));
            }
            object.canonicalize()
        })
        .collect::<io::Result<Vec<_>>>()?;
    discover(roots, &closure)
}

fn discover(
    roots: impl IntoIterator<Item = impl AsRef<Path>>,
    closure: &[PathBuf],
) -> io::Result<PackageEnvironment> {
    let mut env = PackageEnvironment::default();
    let mut seen = HashSet::new();
    for root in roots {
        let root = root.as_ref();
        if !root.is_absolute() {
            return Err(invalid(root, "expected an absolute output root"));
        }
        let root = root.canonicalize()?;
        if !fs::metadata(&root)?.is_dir() {
            return Err(invalid(&root, "expected an output directory"));
        }
        if !seen.insert(root.clone()) {
            continue;
        }
        // Links to the user's `/usr/lib` and `/usr/lib64`: not the output's.
        let foreign = |name| jdix_core::is_fhs_directory_link(&root, name);
        if let Some(include) = directory(&root, closure, &root.join("include"))? {
            env.include_dirs.push(include);
        }
        let mut cmake = false;
        for name in ["lib", "lib64", "share"] {
            if foreign(name) {
                continue;
            }
            let Some(base) = directory(&root, closure, &root.join(name))? else {
                continue;
            };
            if name != "share" && !env.library_dirs.contains(&base) {
                env.library_dirs.push(base.clone());
            }
            if let Some(pc) = directory(&root, closure, &base.join("pkgconfig"))?
                && !env.pkg_config_dirs.contains(&pc)
            {
                env.pkg_config_dirs.push(pc);
            }
            cmake |= directory(&root, closure, &base.join("cmake"))?.is_some();
        }
        if cmake {
            env.cmake_prefixes.push(root);
        }
    }
    env.runtime_dirs.clone_from(&env.library_dirs);
    Ok(env)
}

fn invalid(path: &Path, reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("{reason}: {path:?}"))
}

fn directory(root: &Path, closure: &[PathBuf], path: &Path) -> io::Result<Option<PathBuf>> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
        Ok(metadata) if !metadata.is_symlink() => {
            return Ok(metadata.is_dir().then(|| path.to_owned()));
        }
        Ok(_) => {}
    }
    let target = match path.canonicalize() {
        // A dangling link names no directory to search.
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    // A link to a file is not a search directory, wherever it points.
    if !fs::metadata(&target)?.is_dir() {
        return Ok(None);
    }
    if !target.starts_with(root) && !closure.iter().any(|object| target.starts_with(object)) {
        return Err(invalid(path, "directory link escapes installed output"));
    }
    Ok(Some(target))
}
