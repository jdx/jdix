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
    policy: RootPolicy,
}

impl TarballLimits {
    /// Check the canonical directory NAR and the same limits used for
    /// downloaded tarballs. Retain the digest with the bytes it covers.
    pub fn verify_nar(self, nar: Vec<u8>, nar_hash: &str) -> io::Result<PinnedArchive> {
        let max = self.nar_bytes.min(LargeSource::MAX_NAR);
        let digest = VerifiedSource::check_digest(&nar, nar_hash, max)?;
        self.checked_archive(nar, digest, RootPolicy::Directory)
    }

    /// Encode raw bytes as one non-executable regular NAR root and verify
    /// the hash of the whole NAR, including the header and padding.
    pub fn pin_file(self, bytes: &[u8], nar_hash: &str) -> io::Result<PinnedArchive> {
        let max = self.nar_bytes.min(super::super::MAX_NAR);
        if bytes.len() > max {
            return Err(nar::invalid("file exceeds NAR budget"));
        }
        let mut out = Vec::with_capacity(bytes.len() + 128);
        for part in [
            nar::MAGIC,
            b"(",
            b"type",
            b"regular",
            b"contents",
            bytes,
            b")",
        ] {
            nar::write_string(&mut out, part)?;
        }
        let digest = VerifiedSource::check_digest(&out, nar_hash, max)?;
        self.checked_archive(out, digest, RootPolicy::File)
    }

    fn checked_archive(
        self,
        nar: Vec<u8>,
        digest: [u8; 32],
        policy: RootPolicy,
    ) -> io::Result<PinnedArchive> {
        let entries = Scan::<false>::decode(&nar, nar.len(), policy)?.count;
        if entries > self.entries.min(nar::MAX_NODES) {
            return Err(nar::invalid("source archive exceeds entry limit"));
        }
        Ok(PinnedArchive {
            nar,
            digest,
            entries,
            policy,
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
        VerifiedSource::index(&self.nar, self.digest, MAX_LINK_BYTES, self.policy).map(LargeSource)
    }
}

#[cfg(test)]
mod file_tests {
    use super::*;
    use crate::source::{nar_from_files, nar_hash};
    #[test]
    fn file_pins_require_one_non_executable_root_and_charge_the_complete_nar() {
        let limits = TarballLimits::default();
        let hash = "sha256-nmmgzFQ32Jad9OstGKQiLskQ5FcrB7m4iPysE/TgdKY=";
        let data = br#"{"example":1}"#;
        let archive = limits.pin_file(data, hash).unwrap();
        assert_eq!(archive.entries(), 1);
        assert_eq!(archive.index().unwrap().file("").unwrap(), data);
        assert!(limits.read_nar(archive.nar(), hash).is_err());
        assert!(VerifiedSource::verify(archive.nar(), hash).is_err());
        for (nar_bytes, entries) in [(archive.nar().len() - 1, 1), (archive.nar().len(), 0)] {
            let small = TarballLimits { nar_bytes, entries };
            assert!(small.pin_file(data, hash).is_err());
            assert!(small.read_file_nar(archive.nar(), hash).is_err());
        }
        let mut executable = Vec::new();
        for part in [
            nar::MAGIC,
            b"(",
            b"type",
            b"regular",
            b"executable",
            b"",
            b"contents",
            data,
            b")",
        ] {
            nar::write_string(&mut executable, part).unwrap();
        }
        let dir = nar_from_files([("file", data.as_slice(), false)]).unwrap();
        let mut trailing = archive.nar().to_vec();
        trailing.push(0);
        for nar in [dir, executable, trailing] {
            let hash = nar_hash(&nar);
            assert!(limits.read_file_nar(nar.as_slice(), &hash).is_err());
            assert!(VerifiedSource::verify_file(&nar, &hash).is_err());
        }
    }
}
