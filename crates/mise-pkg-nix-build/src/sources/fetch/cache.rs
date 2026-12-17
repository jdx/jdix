use crate::BuildError;
use mise_pkg_store::source::{PinnedArchive, TarballLimits};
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
) -> Result<(PinnedArchive, usize), BuildError> {
    let invalid =
        |message: &str| BuildError::Invalid(format!("cached source node {label:?}: {message}"));
    let mut nar = Vec::new();
    reader
        .take(limits.nar_bytes as u64 + 1)
        .read_to_end(&mut nar)?;
    if nar.len() > limits.nar_bytes {
        return Err(invalid("exceeds the remaining byte budget"));
    }
    let archive = limits
        .verify_nar(nar, hash)
        .map_err(|err| invalid(&err.to_string()))?;
    let count = archive.entries();
    Ok((archive, count))
}
