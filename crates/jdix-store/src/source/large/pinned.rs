use super::{LargeSource, MAX_LINK_BYTES, VerifiedSource};
use crate::nar;
use crate::source::{Backing, Node, RootPolicy, Scan, TarballLimits};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64_STANDARD};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::io;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod file;
mod reader;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use file::{Ahead, FileNar, Recorder};
pub use reader::ReadNarError;

/// Immutable bytes verified against a caller-supplied pin. No digest or
/// index from a cache is trusted. Every load must authenticate its own bytes.
///
/// The archive and its index are kept together. An archive read with
/// `TarballLimits::read_nar_file` keeps only the index, its link targets and
/// a digest of each 16 KiB block. It reads file bodies and copied subtrees
/// from the file on demand and checks every block against its digest.
pub struct PinnedArchive {
    data: Data,
    // Sorted by raw path, the root first.
    index: Vec<Node>,
    pub(in crate::source) digest: [u8; 32],
    nar_size: usize,
    // Total link target bytes, checked against the evaluation limit on use.
    link_bytes: usize,
    // Why it is in memory although there was a place for its file.
    pub(in crate::source) unspooled: Option<String>,
}

enum Data {
    Memory(Vec<u8>),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    File(FileNar),
}

enum NarReader<'a> {
    Memory(&'a [u8]),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    File(file::FileReader<'a>),
}

impl io::Read for NarReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Memory(nar) => nar.read(buf),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::File(file) => file.read(buf),
        }
    }
}

impl std::fmt::Debug for PinnedArchive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PinnedArchive")
            .field("nar_hash", &self.nar_hash())
            .field("nar_size", &self.nar_size)
            .field("entries", &self.index.len())
            .field("resident", &matches!(self.data, Data::Memory(_)))
            .finish()
    }
}

impl TarballLimits {
    /// Check the canonical directory NAR and the same limits used for
    /// downloaded tarballs. Retain the digest with the bytes it covers.
    pub fn verify_nar(self, nar: Vec<u8>, nar_hash: &str) -> io::Result<PinnedArchive> {
        let max = self.nar_bytes.min(LargeSource::MAX_NAR);
        let digest = VerifiedSource::check_digest(&nar, nar_hash, max)?;
        self.checked_archive(nar, digest, RootPolicy::Directory)
    }

    // Like [Self::verify_nar] with no pin to compare.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn hash_nar(self, nar: Vec<u8>) -> io::Result<PinnedArchive> {
        if nar.len() > self.nar_bytes.min(LargeSource::MAX_NAR) {
            return Err(nar::too_large("source NAR exceeds size limit"));
        }
        let digest = Sha256::digest(&nar).into();
        self.checked_archive(nar, digest, RootPolicy::Directory)
    }

    /// Encode raw bytes as one non-executable regular NAR root and verify
    /// the hash of the whole NAR, including the header and padding.
    pub fn pin_file(self, bytes: &[u8], nar_hash: &str) -> io::Result<PinnedArchive> {
        let max = self.nar_bytes.min(super::super::MAX_NAR);
        if bytes.len() > max {
            return Err(nar::too_large("file exceeds NAR budget"));
        }
        let out = encode_file_nar(bytes)?;
        let digest = VerifiedSource::check_digest(&out, nar_hash, max)?;
        self.checked_archive(out, digest, RootPolicy::File)
    }

    /// Verify raw bytes against a flat SHA-256 SRI hash (as `builtins.fetchurl`
    /// pins), then encode them as one non-executable regular NAR root.
    /// Returns the archive, its NAR SHA-256 SRI, and the flat SHA-256 digest.
    pub fn pin_flat_file(
        self,
        bytes: &[u8],
        sha256: &str,
    ) -> io::Result<(PinnedArchive, String, [u8; 32])> {
        let max = self.nar_bytes.min(super::super::MAX_NAR);
        if bytes.len() > max {
            return Err(nar::too_large("file exceeds NAR budget"));
        }
        let flat_digest: [u8; 32] = Sha256::digest(bytes).into();
        let actual = BASE64_STANDARD.encode(flat_digest);
        if sha256.strip_prefix("sha256-") != Some(&actual) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("file SHA-256 mismatch: got sha256-{actual}"),
            ));
        }
        let out = encode_file_nar(bytes)?;
        if out.len() > max {
            return Err(nar::too_large("file exceeds NAR budget"));
        }
        let nar_digest: [u8; 32] = Sha256::digest(&out).into();
        let nar_hash = format!("sha256-{}", BASE64_STANDARD.encode(nar_digest));
        let archive = self.checked_archive(out, nar_digest, RootPolicy::File)?;
        Ok((archive, nar_hash, flat_digest))
    }

    // Where to stop reading an archive that has too many entries for any use. One
    // over a smaller budget is refused after it was read.
    pub(super) fn max_nodes(self) -> usize {
        match self.entries <= nar::MAX_NODES {
            true => nar::MAX_NODES,
            false => nar::MAX_SOURCE_NODES,
        }
    }

    // The caller has checked the size against LargeSource::MAX_NAR.
    fn checked_archive(
        self,
        nar: Vec<u8>,
        digest: [u8; 32],
        policy: RootPolicy,
    ) -> io::Result<PinnedArchive> {
        let scan = Scan::decode(
            &mut io::Cursor::new(nar.as_slice()),
            nar.len(),
            policy,
            false,
            self.max_nodes(),
        )?;
        let nar_size = nar.len();
        self.pinned(Data::Memory(nar), scan, nar_size, digest)
    }

    fn pinned(
        self,
        data: Data,
        scan: Scan,
        nar_size: usize,
        digest: [u8; 32],
    ) -> io::Result<PinnedArchive> {
        if scan.entries.len() > self.entries.min(nar::MAX_SOURCE_NODES) {
            return Err(nar::too_large("source archive exceeds entry limit"));
        }
        Ok(PinnedArchive {
            data,
            index: scan.entries,
            digest,
            nar_size,
            link_bytes: scan.link_bytes_used,
            unspooled: None,
        })
    }
}

fn encode_file_nar(bytes: &[u8]) -> io::Result<Vec<u8>> {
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
    Ok(out)
}

impl PinnedArchive {
    /// Why [Self::capture] kept a large source in memory although it got a
    /// [Spool](crate::source::Spool), for a log.
    pub fn kept_in_memory(&self) -> Option<&str> {
        self.unspooled.as_deref()
    }

    /// Exact canonical bytes, for publication or sharing across labels.
    /// An archive read from a file is read again and checked block by block.
    pub fn nar(&self) -> io::Result<Cow<'_, [u8]>> {
        match &self.data {
            Data::Memory(nar) => Ok(Cow::Borrowed(nar)),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Data::File(file) => {
                let mut nar = Vec::with_capacity(self.nar_size);
                file.each(0, file.size(), |bytes| {
                    nar.extend_from_slice(bytes);
                    Ok(())
                })?;
                Ok(Cow::Owned(nar))
            }
        }
    }

    /// Consume the archive into its verified canonical NAR bytes, without
    /// copying when held in memory.
    pub fn into_nar(self) -> io::Result<Vec<u8>> {
        match self.data {
            Data::Memory(nar) => Ok(nar),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Data::File(file) => {
                let mut nar = Vec::with_capacity(self.nar_size);
                file.each(0, file.size(), |bytes| {
                    nar.extend_from_slice(bytes);
                    Ok(())
                })?;
                Ok(nar)
            }
        }
    }

    /// Read the exact canonical bytes in order, without loading them all. The
    /// bytes from a file are checked block by block before they are returned.
    pub fn reader(&self) -> impl io::Read + '_ {
        match &self.data {
            Data::Memory(nar) => NarReader::Memory(nar),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Data::File(file) => NarReader::File(file.reader()),
        }
    }

    pub(crate) fn digest(&self) -> [u8; 32] {
        self.digest
    }

    /// Whether the whole archive is held in memory.
    pub fn is_resident(&self) -> bool {
        matches!(self.data, Data::Memory(_))
    }

    /// The exact bytes of an archive held in memory, without copying.
    pub fn resident_nar(&self) -> Option<&[u8]> {
        match &self.data {
            Data::Memory(nar) => Some(nar),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Data::File(_) => None,
        }
    }

    /// The file with the exact bytes of an archive that is not in memory. Use
    /// positional reads. The archive reads it on demand, so never write to it.
    ///
    /// Nothing checks the bytes that you read from the file yourself. Compare all of
    /// them with [Self::nar_hash], or use [Self::reader], which checks each block.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn nar_file(&self) -> Option<&std::fs::File> {
        match &self.data {
            Data::Memory(_) => None,
            Data::File(file) => Some(file.file()),
        }
    }

    /// Uncompressed bytes charged to a caller's aggregate archive budget.
    pub fn nar_size(&self) -> usize {
        self.nar_size
    }

    /// SHA-256 SRI of the complete uncompressed NAR, as matched against the pin.
    pub fn nar_hash(&self) -> String {
        crate::source::sri(&self.digest)
    }

    /// Number of nodes, including the root, to charge an aggregate input budget.
    pub fn entries(&self) -> usize {
        self.index.len()
    }

    /// Index for evaluation with the stricter aggregate link target limit.
    /// The index is built once, when the archive is verified.
    pub fn index(&self) -> io::Result<LargeSource<'_>> {
        if self.link_bytes > MAX_LINK_BYTES {
            return Err(nar::invalid("source NAR link targets exceed limit"));
        }
        let backing = match &self.data {
            Data::Memory(nar) => Backing::Slice(nar),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Data::File(file) => Backing::File(file),
        };
        Ok(LargeSource::untraced(VerifiedSource::from_parts(
            self.digest,
            self.nar_size,
            Cow::Borrowed(&self.index),
            backing,
        )))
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
        assert!(limits.read_nar(&*archive.nar().unwrap(), hash).is_err());
        assert!(VerifiedSource::verify(&archive.nar().unwrap(), hash).is_err());
        for (nar_bytes, entries) in [(archive.nar_size() - 1, 1), (archive.nar_size(), 0)] {
            let small = TarballLimits { nar_bytes, entries };
            assert!(small.pin_file(data, hash).is_err());
            assert!(small.read_file_nar(&*archive.nar().unwrap(), hash).is_err());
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
        let mut trailing = archive.nar().unwrap().to_vec();
        trailing.push(0);
        for nar in [dir, executable, trailing] {
            let hash = nar_hash(&nar);
            assert!(limits.read_file_nar(nar.as_slice(), &hash).is_err());
            assert!(VerifiedSource::verify_file(&nar, &hash).is_err());
        }
    }
}
