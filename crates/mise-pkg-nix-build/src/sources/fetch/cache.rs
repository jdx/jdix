use crate::BuildError;
use mise_pkg_store::source::{PinnedArchive, ReadNarError, TarballLimits};
use std::io::{self, Read};

/// Optional storage for immutable, uncompressed flake input NARs. Keys are
/// SHA-256 SRI strings. Encode or hash them before use as file names (SRI
/// may contain slashes). Never use a URL or node label as the cache key.
pub trait SourceCache {
    /// Return None only for a miss. The caller bounds reads and independently
    /// authenticates the entire archive against the lock before use.
    fn open(&self, nar_hash: &str) -> io::Result<Option<Box<dyn Read + '_>>>;

    /// Publish a verified input atomically, tolerating concurrent writers.
    fn store(&self, nar_hash: &str, nar: &[u8]) -> io::Result<()>;

    /// The small JSON record [super::LockedFetches] stored under `key`: the
    /// NAR hash and time of a fetched tree. Hash the key before using it as
    /// a file name. Without records, every such fetch downloads again.
    fn open_record(&self, _key: &str) -> io::Result<Option<String>> {
        Ok(None)
    }

    /// Publish a record atomically, keeping any record already under `key`:
    /// the first one published wins, and concurrent fetches adopt it. A
    /// record maps a GitHub commit to a NAR hash, so the cache must be as
    /// trusted as the store.
    fn store_record(&self, _key: &str, _record: &str) -> io::Result<()> {
        Ok(())
    }
}

pub(super) struct Disabled;

impl SourceCache for Disabled {
    fn open(&self, _: &str) -> io::Result<Option<Box<dyn Read + '_>>> {
        Ok(None)
    }

    fn store(&self, _: &str, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn verify(
    reader: impl Read,
    hash: &str,
    limits: TarballLimits,
    label: &str,
    file: bool,
) -> Result<(PinnedArchive, usize), BuildError> {
    let archive = if file {
        limits.read_file_nar(reader, hash)
    } else {
        limits.read_nar(reader, hash)
    }
    .map_err(|err| source_error(label, err))?;
    let count = archive.entries();
    Ok((archive, count))
}

pub(super) fn source_error(label: &str, err: ReadNarError) -> BuildError {
    match err {
        ReadNarError::Read(err) => BuildError::Io(err),
        ReadNarError::Invalid(err) => {
            BuildError::Invalid(format!("cached source node {label:?}: {err}"))
        }
    }
}
