use super::{LargeSource, MAX_LINK_BYTES, VerifiedSource};
use crate::source::nar_from_directory_with_empty_dirs;
use base64::prelude::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

/// Immutable local directory bytes and their SHA-256 identity. The identity
/// describes the selected working tree. It is not an external trust pin.
pub struct DirectorySnapshot {
    nar: Vec<u8>,
    digest: [u8; 32],
    hash: String,
}

impl DirectorySnapshot {
    /// Capture the same selection as [nar_from_directory_with_empty_dirs].
    /// Keep the digest with the exact bytes used to compute it. External
    /// archives must still use [LargeSource::verify] with a trusted pin.
    pub fn capture(
        root: &Path,
        include: impl FnMut(&Path) -> bool,
        empty_dirs: &BTreeSet<PathBuf>,
    ) -> io::Result<Self> {
        let nar = nar_from_directory_with_empty_dirs(root, include, empty_dirs)?;
        let digest = Sha256::digest(&nar).into();
        let hash = format!("sha256-{}", BASE64_STANDARD.encode(digest));
        Ok(Self { nar, digest, hash })
    }

    /// The exact canonical archive, independent of subsequent filesystem edits.
    pub fn nar(&self) -> &[u8] {
        &self.nar
    }

    /// Raw SHA-256 digest of the canonical archive, computed during capture.
    pub fn nar_digest(&self) -> &[u8; 32] {
        &self.digest
    }

    /// SHA-256 SRI of the complete local archive.
    pub fn nar_hash(&self) -> &str {
        &self.hash
    }

    /// Rebuild a bounded index borrowing the immutable snapshot. Capture
    /// already enforced the large archive byte limit and hashed these bytes.
    pub fn index(&self) -> io::Result<LargeSource<'_>> {
        VerifiedSource::index(&self.nar, self.digest, MAX_LINK_BYTES).map(LargeSource)
    }
}
