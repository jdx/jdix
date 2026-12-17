//! Copy an already verified and extracted closure into a private store.
//!
//! The caller owns verification, exclusive access to both trees, publication,
//! and cleanup on failure. No package code runs during relocation.
#![forbid(unsafe_code)]
#![cfg(unix)]

mod binary;
mod paths;
mod terminfo;
#[cfg(test)]
mod tests;
mod tree;

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

/// Internal entry points for the cargo-fuzz targets in fuzz/. Not a stable API.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing {
    use super::{Report, StoreObject, binary, paths::Paths};
    use std::io;
    use std::path::Path;

    /// Rewrite store references in one file's bytes in place, as relocation
    /// does, including the ELF and Mach-O checks. Returns whether to sign.
    pub fn rewrite(prefix: &Path, closure: &[StoreObject], bytes: &mut [u8]) -> io::Result<bool> {
        let paths = Paths::new(prefix, closure)?;
        binary::rewrite(bytes, &paths, &mut Report::default())
    }
}

/// Change when the naming scheme or transformation changes.
pub const TRANSFORM_VERSION: u32 = 5;

/// Original identity from verified cache metadata, independent of this host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreObject {
    /// Complete absolute path, including the output name.
    pub store_path: String,
    /// SHA-256 of the original NAR, in Nix's `sha256:<base32>` format.
    pub nar_hash: String,
}

/// A local receipt. Never put these host-specific paths into a portable lock.
#[derive(Debug, Eq, PartialEq)]
pub struct RelocatedObject {
    pub source: StoreObject,
    /// Absolute path after publication, also embedded in other objects.
    pub path: PathBuf,
    /// SHA-256 over the relocated tree, including names, executable bits,
    /// link targets and final file contents. This is not a NAR hash.
    pub tree_sha256: [u8; 32],
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Report {
    pub transform_version: u32,
    pub objects: Vec<RelocatedObject>,
    pub text_files_changed: usize,
    pub elf_files_changed: usize,
    pub terminfo_files_changed: usize,
    pub macho_files_signed: usize,
    pub links_changed: usize,
}

/// Copy each `extracted/<hash>-<name>` to `output/<local name>`, embedding
/// `prefix/<local name>` in files and symlinks. Pass the same directory for
/// `output` and `prefix` to install directly into an unpublished private tree.
/// For staged installs, publish the whole output at the reserved prefix only
/// on success. Discard the output on any error, as it may be partially written.
///
/// Both directories must already exist, be empty, private (0700), user-owned
/// and exclusively held by the caller. Use a short, stable absolute prefix
/// such as `$HOME/.p`. No fallback to shared locations is attempted.
///
/// Reserve a separate prefix for each complete closure. Every store path must
/// leave room for a slash and at least one alias byte after the prefix. When
/// fewer than 26 bytes remain for the alias, paths of that width are numbered
/// in store path order using base32 (up to 32 objects for one byte). These
/// names can change with closure membership. Use the full source identities
/// in the report for comparisons.
///
/// This version handles UTF-8 text, classic terminfo tabset paths,
/// little-endian ELF64 and little-endian
/// Mach-O 64, either thin or universal with arm64 and x86_64 slices. Changed
/// universal executables, dylibs and bundles must have identical entitlement
/// blobs in both slices. Changed Mach-O files require ad hoc signing on macOS.
/// Files are limited to 256 MiB.
/// Unrecognized binaries without store references are copied unchanged.
///
/// [ErrorKind::Unsupported] indicates a relocation limitation. Invalid inputs,
/// signing failures and I/O errors must stop the install.
pub fn relocate(
    extracted: &Path,
    output: &Path,
    prefix: &Path,
    closure: &[StoreObject],
) -> io::Result<Report> {
    let paths = paths::Paths::new(prefix, closure)?;
    tree::check_private(output)?;
    if output.as_os_str() != prefix.as_os_str() {
        tree::check_private(prefix)?;
    }
    let extracted = extracted.canonicalize()?;
    if output.starts_with(&extracted) || prefix.starts_with(&extracted) {
        return Err(invalid("relocation directories overlap the source tree"));
    }
    let mut report = Report {
        transform_version: TRANSFORM_VERSION,
        ..Report::default()
    };
    for source in closure {
        let path = &paths.by_source[&source.store_path];
        let input = extracted.join(source.store_path.trim_start_matches("/nix/store/"));
        let target = output.join(path.file_name().unwrap());
        let tree_sha256 = tree::copy(&input, &target, &paths, &mut report, 0)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", input.display())))?;
        report.objects.push(RelocatedObject {
            source: source.clone(),
            path: path.clone(),
            tree_sha256,
        });
    }
    Ok(report)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message.into())
}

fn unsupported(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::Unsupported, message.into())
}
