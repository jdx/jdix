use super::{LargeSource, MAX_LINK_BYTES, VerifiedSource};
use crate::nar;
use crate::source::{RootPolicy, Scan, TarballLimits};
use std::io;

mod reader;
pub use reader::ReadNarError;

/// Immutable bytes verified against a caller-supplied pin. No digest or
/// index from a cache is trusted. Every load must authenticate its own bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedArchive {
    nar: Vec<u8>,
    digest: [u8; 32],
    entries: usize,
}

impl TarballLimits {
    /// Check the canonical directory NAR and the same limits used for
    /// downloaded tarballs. Retain the digest with the bytes it covers.
    pub fn verify_nar(self, nar: Vec<u8>, nar_hash: &str) -> io::Result<PinnedArchive> {
        let max = self.nar_bytes.min(LargeSource::MAX_NAR);
        let digest = VerifiedSource::check_digest(&nar, nar_hash, max)?;
        self.checked_archive(nar, digest)
    }

    fn checked_archive(self, nar: Vec<u8>, digest: [u8; 32]) -> io::Result<PinnedArchive> {
        let entries = Scan::<false>::decode(&nar, nar.len(), RootPolicy::Directory)?.count;
        if entries > self.entries.min(nar::MAX_NODES) {
            return Err(nar::invalid("source archive exceeds entry limit"));
        }
        Ok(PinnedArchive {
            nar,
            digest,
            entries,
        })
    }
}

impl PinnedArchive {
    /// Exact canonical bytes, for publication or sharing across labels.
    pub fn nar(&self) -> &[u8] {
        &self.nar
    }

    /// Number of nodes, including the root, to charge an aggregate input budget.
    pub fn entries(&self) -> usize {
        self.entries
    }

    /// Index for evaluation with the stricter aggregate link target limit.
    pub fn index(&self) -> io::Result<LargeSource<'_>> {
        VerifiedSource::index(
            &self.nar,
            self.digest,
            MAX_LINK_BYTES,
            RootPolicy::Directory,
        )
        .map(LargeSource)
    }
}
