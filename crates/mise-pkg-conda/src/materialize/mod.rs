mod archive;

/// Internal entry points for the cargo-fuzz targets in fuzz/. Not a stable API.
#[cfg(feature = "fuzzing")]
pub mod fuzzing {
    /// Decode a `.conda` or `.tar.bz2` archive in memory and index its files.
    pub fn parse_archive(filename: &str, bytes: &[u8]) -> Result<usize, super::MaterializeError> {
        Ok(super::archive::Archive::parse(filename, bytes)?
            .files()?
            .len())
    }
}

use crate::{GroupLock, LockedPackage};
use mise_pkg_core::{PackageEnvironment, PackageRequest};
use rattler_conda_types::{
    GenericVirtualPackage, RepoDataRecord, Subdir,
    package::{FileMode, IndexJson, PathType},
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use thiserror::Error;

type Result<T> = std::result::Result<T, MaterializeError>;

#[derive(Debug, Error)]
pub enum MaterializeError {
    #[error("invalid Conda lock")]
    Lock(#[from] crate::Error),
    #[error("Conda archive checksum mismatch for {0}")]
    Checksum(String),
    #[error("invalid Conda archive or file manifest")]
    Format,
    #[error("unsupported Conda package feature: {0}")]
    Unsupported(&'static str),
    #[error("Conda materialization size or entry limit exceeded")]
    Limit,
    #[error("invalid Conda package metadata")]
    Metadata(#[from] serde_json::Error),
    #[error("invalid Conda container")]
    Zip(#[from] zip::result::ZipError),
    #[error("Conda materialization I/O failed")]
    Io(#[from] io::Error),
}

/// Local paths for one completed group. The caller owns the prefix and cleanup.
#[derive(Debug)]
pub struct InstalledGroup {
    pub prefix: PathBuf,
    pub environment: PackageEnvironment,
}

impl GroupLock {
    /// Verify this lock against trusted channel metadata, then materialize all
    /// archives into a fresh private directory below an existing, caller-controlled
    /// parent. The caller must prevent concurrent modification of that tree.
    /// Only expose the returned path on success. Never move the resulting prefix
    /// since text files can contain its absolute path.
    ///
    /// Use a separate parent per attempt. Record that parent before starting
    /// and mark it live only after saving the successful result. After a crash,
    /// reclaim uncommitted parents once no writer is active. Never infer success
    /// or ownership from a directory name.
    ///
    /// The callback supplies bytes for a verified (subdir, filename, SHA-256).
    /// Archives are limited to 128 MiB compressed and 256 MiB expanded per package,
    /// with 1 GiB of installed files per group. Supports regular files with
    /// paths.json v1 in .conda and .tar.bz2, including text prefix replacement.
    /// Symlinks must name a regular sibling in the same archive. Other links,
    /// binary relocation, hook scripts and Python environments are rejected.
    /// The archive's dependency rules must match the lock exactly, so channel
    /// patches that change those rules are currently unsupported.
    pub fn materialize(
        &self,
        requests: &[PackageRequest],
        platform: Subdir,
        virtual_packages: &[GenericVirtualPackage],
        records: &[RepoDataRecord],
        parent: &Path,
        mut archive_bytes: impl FnMut(&LockedPackage) -> io::Result<Vec<u8>>,
    ) -> Result<InstalledGroup> {
        self.verify(requests, platform, virtual_packages, records)?;
        let prefix = tempfile::Builder::new()
            .prefix("conda-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent.canonicalize()?)?;
        let mut remaining = 1024 * 1024 * 1024;
        for package in &self.packages {
            if matches!(package.name.as_str(), "python" | "python_abi" | "pypy") {
                return Err(MaterializeError::Unsupported("Python environment"));
            }
            let bytes = archive_bytes(package)?;
            if bytes.len() > 128 * 1024 * 1024 {
                return Err(MaterializeError::Limit);
            }
            if hex::encode(Sha256::digest(&bytes)) != package.sha256 {
                return Err(MaterializeError::Checksum(package.name.clone()));
            }
            let archive = archive::Archive::parse(&package.filename, &bytes)?;
            install(package, archive.files()?, prefix.path(), &mut remaining)?;
        }
        let prefix = prefix.keep();
        let dirs = |names: &[&str]| {
            names
                .iter()
                .map(|name| prefix.join(name))
                .filter(|path| path.is_dir())
                .collect()
        };
        let environment = PackageEnvironment {
            // Runtime library search paths for rpath_args, like Homebrew's.
            runtime_dirs: dirs(&["lib", "lib64"]),
            include_dirs: dirs(&["include"]),
            library_dirs: dirs(&["lib", "lib64"]),
            pkg_config_dirs: dirs(&["lib/pkgconfig", "lib64/pkgconfig", "share/pkgconfig"]),
            cmake_prefixes: vec![prefix.clone()],
        };
        Ok(InstalledGroup {
            prefix,
            environment,
        })
    }
}

// Keep exact path spelling and require both the digest and size. Rattler's
// general PathsEntry also accepts legacy entries and normalizes paths.
#[derive(Deserialize)]
struct Manifest {
    paths_version: u64,
    paths: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "_path")]
    path: String,
    #[serde(default = "hardlink")]
    path_type: PathType,
    sha256: String,
    size_in_bytes: u64,
    #[serde(default)]
    prefix_placeholder: String,
    #[serde(default = "text_mode")]
    file_mode: FileMode,
}

// CEP 34 defaults. An empty placeholder means there is nothing to rewrite.
fn hardlink() -> PathType {
    PathType::HardLink
}
fn text_mode() -> FileMode {
    FileMode::Text
}

#[derive(Deserialize)]
struct Index {
    schema_version: Option<u64>,
    #[serde(flatten)]
    package: IndexJson,
}

fn check_policy(path: &str) -> Result<()> {
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or_default();
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    if lower.starts_with("etc/conda/")
        || lower.starts_with("conda-meta/")
        || lower.starts_with("menu/")
        || lower == "info/link.json"
        || ["pre-link", "post-link", "pre-unlink", "post-unlink"]
            .iter()
            .any(|hook| stem.ends_with(hook) || name.ends_with(hook))
    {
        return Err(MaterializeError::Unsupported("package hooks"));
    }
    Ok(())
}

fn install(
    package: &LockedPackage,
    mut files: archive::Files<'_>,
    prefix: &Path,
    remaining: &mut usize,
) -> Result<()> {
    let metadata = |name: &str| {
        files
            .get(name)
            .filter(|file| file.bytes.len() <= 16 * 1024 * 1024)
            .map(|file| file.bytes)
            .ok_or(MaterializeError::Format)
    };
    let Index {
        schema_version,
        package: index,
    } = serde_json::from_slice(metadata("info/index.json")?)?;
    // Older index.json files can omit the subdir. Its identity is still bound
    // by the verified channel record and the locked archive digest.
    match (schema_version.unwrap_or(1), index.subdir.as_deref()) {
        (1, None) => {}
        (1 | 2, Some(subdir)) if subdir == package.subdir => {}
        _ => return Err(MaterializeError::Format),
    }
    if index.noarch.is_python() || index.python_site_packages_path.is_some() {
        return Err(MaterializeError::Unsupported("Python environment"));
    }
    if index.name.as_normalized() != package.name
        || index.version.to_string() != package.version
        || index.build.as_str() != package.build
        || crate::dependencies_sha256(&index.depends, &index.constrains, &index.extra_depends)?
            != package.dependencies_sha256
    {
        return Err(MaterializeError::Format);
    }
    let manifest: Manifest = serde_json::from_slice(metadata("info/paths.json")?)?;
    // CEP 34 gives paths.json precedence over legacy info/has_prefix.
    files.retain(|name, _| !name.starts_with("info/"));
    if manifest.paths_version != 1 || manifest.paths.len() != files.len() {
        return Err(MaterializeError::Format);
    }
    // Only link to verified regular files from this package. Never resolve a
    // link through the filesystem or hash a large target again for each alias.
    let mut regular = std::collections::BTreeMap::new();
    let mut links = Vec::new();
    for entry in manifest.paths {
        let file = files.remove(&entry.path).ok_or(MaterializeError::Format)?;
        if let Some(target) = file.target {
            if entry.path_type != PathType::SoftLink || !entry.prefix_placeholder.is_empty() {
                return Err(MaterializeError::Format);
            }
            links.push((entry, target));
            continue;
        }
        if entry.path_type != PathType::HardLink
            || file.bytes.len() as u64 != entry.size_in_bytes
            || hex::encode(Sha256::digest(file.bytes)) != entry.sha256
        {
            return Err(MaterializeError::Format);
        }
        let path = prefix.join(&entry.path);
        if entry.prefix_placeholder.is_empty() {
            regular.insert(
                PathBuf::from(entry.path),
                (entry.size_in_bytes, entry.sha256),
            );
        }
        fs::create_dir_all(path.parent().ok_or(MaterializeError::Format)?)?;
        // Never follow or overwrite a previous package's output.
        let mut output = io::BufWriter::new(fs::File::create_new(path)?);
        let mut write = |data: &[u8]| -> Result<()> {
            *remaining = remaining
                .checked_sub(data.len())
                .ok_or(MaterializeError::Limit)?;
            output.write_all(data)?;
            Ok(())
        };
        match (entry.file_mode, entry.prefix_placeholder.as_str()) {
            (_, "") => write(file.bytes)?,
            (FileMode::Text, placeholder) => {
                let text = std::str::from_utf8(file.bytes).map_err(|_| MaterializeError::Format)?;
                let prefix = prefix.to_str().ok_or(MaterializeError::Format)?;
                if !text.contains(placeholder) {
                    return Err(MaterializeError::Format);
                }
                for (i, part) in text.split(placeholder).enumerate() {
                    if i != 0 {
                        write(prefix.as_bytes())?;
                    }
                    write(part.as_bytes())?;
                }
            }
            (FileMode::Binary, _) => {
                return Err(MaterializeError::Unsupported("binary relocation"));
            }
        }
        output.flush()?;
        output
            .get_ref()
            .set_permissions(fs::Permissions::from_mode(if file.executable {
                0o755
            } else {
                0o644
            }))?;
    }
    for (entry, target) in links {
        let path = Path::new(&entry.path);
        let sibling = path.with_file_name(&target);
        // CEP 34 (info/paths.json) requires both the digest and size of the
        // target file. A link-name length is not a valid substitute.
        if regular.get(&sibling) != Some(&(entry.size_in_bytes, entry.sha256)) {
            return Err(MaterializeError::Format);
        }
        std::os::unix::fs::symlink(target, prefix.join(path))?;
    }
    Ok(())
}
