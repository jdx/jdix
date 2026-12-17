//! Bind the local root and its lock to one immutable, in-memory snapshot.
use crate::{BuildError, FetchedSources};
use mise_pkg_nix_eval::verified::FlakeClosure;
use mise_pkg_store::source::{LargeSource, nar_from_directory, nar_hash};
use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::path::Path;

const EMPTY_LOCK: &str = r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{}}}}"#;

/// A local path flake. The snapshot owns the contents of selected files,
/// including the lock. It does not grant network or build permissions.
pub struct LocalFlake {
    nar: Vec<u8>,
    hash: String,
    lock: String,
}

impl LocalFlake {
    /// Snapshot a trusted local source. See [nar_from_directory] for path
    /// selection. An input-free flake can omit its lock, in which case no
    /// synthetic file is added to the source tree. A present lock must be
    /// readable inside that tree. No host paths are read during evaluation.
    pub fn snapshot(root: &Path, include: impl FnMut(&Path) -> bool) -> Result<Self, BuildError> {
        let nar = nar_from_directory(root, include)?;
        let hash = nar_hash(&nar);
        let source = LargeSource::verify(&nar, &hash)?;
        source
            .file("flake.nix")
            .map_err(|err| BuildError::Invalid(format!("local flake.nix: {err}")))?;
        let lock = if source.read_dir("")?.any(|(name, _)| name == b"flake.lock") {
            let bytes = source
                .file("flake.lock")
                .map_err(|err| BuildError::Invalid(format!("local flake.lock: {err}")))?;
            if bytes.len() > 256 * 1024 {
                return Err(BuildError::Invalid("flake lock exceeds 256 KiB".into()));
            }
            std::str::from_utf8(bytes)
                .map_err(|_| BuildError::Invalid("flake.lock is not UTF-8".into()))?
        } else {
            EMPTY_LOCK
        }
        .to_owned();
        Ok(Self { nar, hash, lock })
    }

    /// SHA-256 SRI of the root. Compare with any saved pin before fetching.
    pub fn nar_hash(&self) -> &str {
        &self.hash
    }

    /// Exact bytes for replay or source materialization.
    pub fn nar(&self) -> &[u8] {
        &self.nar
    }

    /// Resolve the snapshot's own lock. The caller must authorize the root
    /// and apply transport restrictions as described by [FetchedSources::fetch].
    pub fn fetch<R: Read>(
        &self,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<FetchedSources, BuildError> {
        FetchedSources::fetch(&self.lock, Sha256::digest(&self.lock).into(), fetch)
    }

    /// Resolve the lock using verified NARs in a shared cache. As for
    /// [Self::fetch], the caller must authorize this root first.
    pub fn fetch_cached<R: Read>(
        &self,
        cache: &dyn crate::SourceCache,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<FetchedSources, BuildError> {
        FetchedSources::fetch_cached(&self.lock, Sha256::digest(&self.lock).into(), cache, fetch)
    }

    /// Evaluate one package from this snapshot and its verified inputs.
    /// Multiple packages can reuse the same downloads.
    pub fn closure(
        &self,
        inputs: &FetchedSources,
        system: &str,
        package: &str,
    ) -> Result<FlakeClosure, BuildError> {
        if self.lock != inputs.lock() {
            return Err(BuildError::Invalid(
                "local flake lock does not match fetched inputs".into(),
            ));
        }
        inputs.closure(&self.nar, &self.hash, system, package)
    }
}
