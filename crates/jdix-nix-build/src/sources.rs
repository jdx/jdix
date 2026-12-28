mod fetch;
mod inputs;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod nar;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod plan;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod retry;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod shallow;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use fetch::Accepted;
pub(crate) use fetch::GitDemands;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use fetch::check_downloaded_lock;
pub(crate) use fetch::{Checkout, check_fetchgit_rev, fetch_git_fixed};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use nar::SourceNar;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[cfg(test)]
pub(crate) use retry::MAX_IMPORTED_OUTPUTS;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use retry::{Narrow, Sources, realizing, retry};

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use fetch::{
    FetchedFlake, FlakeLocker, KeptSource, LockChange, LockOutcome, LockTarget, Prefetched,
    ReferenceCache, RemoteFlake, fetch_flake, fetch_flake_with, locked_flake_url, prefetch_flake,
    reference_parameters,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use fetch::{ShallowGitCache, ShallowGitPolicy, ShallowGitResolution};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use shallow::ShallowGitSources;

pub use fetch::{
    DamagedEntry, FetchedSources, GitSourceInfo, LockedFetchPolicy, LockedFetches, MissingPaths,
    Request, SourceCache,
};

use crate::BuildError;
use jdix_nix_eval::locked_inputs::{self, Graph, Source};
use jdix_store::source::{Entry, VerifiedSource};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io;

/// Check the size of a lock before it is read, and of a new one before it is
/// written, so that jdix can read every lock that it writes.
pub(crate) fn check_lock_size(bytes: usize) -> Result<(), BuildError> {
    let limit = locked_inputs::MAX_LOCK_BYTES;
    if bytes <= limit {
        return Ok(());
    }
    Err(BuildError::Invalid(format!(
        "flake.lock has {bytes} bytes and exceeds {} KiB ({limit} bytes), the largest that jdix reads",
        limit / 1024
    )))
}

/// Verified external inputs of one independently pinned v7 flake lock.
///
/// This read-only view borrows the lock and uncompressed archives. Verification
/// alone does not check the root flake or any declarations. Use
/// [Self::check_declarations] for that separate step.
pub struct FlakeSources<'a> {
    lock: &'a str,
    graph: Graph,
    sources: BTreeMap<String, BoundSource<'a>>,
}

impl<'a> FlakeSources<'a> {
    /// Supply a trusted SHA-256 of the exact lock text and one archive per
    /// non-root **node label**. Aliases share a label. Even identical pins on
    /// distinct labels require separate bindings, which may borrow one slice.
    ///
    /// Each full archive must match its node's `narHash` before selecting
    /// `dir`. The lock is limited to 256 KiB. Across all labels the limits
    /// are 64 MiB of NAR bytes, 100,000 entries and 8 MiB of indexed paths.
    /// Bound transfers independently before calling this function.
    pub fn verify(
        lock: &'a str,
        lock_sha256: [u8; 32],
        archives: &BTreeMap<String, &'a [u8]>,
    ) -> Result<Self, BuildError> {
        check_lock_size(lock.len())?;
        if Sha256::digest(lock)[..] != lock_sha256 {
            return Err(BuildError::Invalid("flake.lock digest mismatch".into()));
        }
        // Resolve only the authenticated bytes. A caller-supplied Graph has
        // public fields and may no longer describe the pinned lock.
        let graph = locked_inputs::resolve(lock)
            .map_err(|err| BuildError::Invalid(fetch::lock_message(lock, &err)))?;
        if archives.len() != graph.nodes.len() - 1 || graph.has_relative_inputs() {
            return Err(BuildError::Invalid(
                "expected one NAR per non-root node".into(),
            ));
        }
        // Reject oversized sets before hashing any archive, even when the
        // same slice has been supplied for multiple labels.
        archives
            .values()
            .try_fold(64usize << 20, |remaining, nar| {
                remaining
                    .checked_sub(nar.len())
                    .ok_or_else(|| BuildError::Invalid("source archives exceed 64 MiB".into()))
            })?;
        let mut sources = BTreeMap::new();
        let mut budget = IndexBudget::default();
        for (id, node) in &graph.nodes {
            let Some(pin) = &node.source else { continue };
            let nar = archives
                .get(id)
                .ok_or_else(|| BuildError::Invalid(format!("missing NAR for node {id:?}")))?;
            let source = BoundSource::verify(nar, pin, node.flake, &mut budget)
                .map_err(|err| BuildError::Invalid(format!("source node {id:?}: {err}")))?;
            sources.insert(id.clone(), source);
        }
        Ok(Self {
            lock,
            graph,
            sources,
        })
    }

    /// Retain original edges for declaration checks such as
    /// [jdix_nix_eval::locked_inputs::reconcile].
    pub fn lock(&self) -> &'a str {
        self.lock
    }

    /// Look up input names on each node to obtain resolved labels.
    pub fn graph(&self) -> &Graph {
        &self.graph
    }

    /// The root and unknown labels have no external source.
    pub fn source(&self, label: &str) -> Option<&BoundSource<'a>> {
        self.sources.get(label)
    }
}

/// A verified tree restricted to the node's selected directory.
pub struct BoundSource<'a> {
    tree: VerifiedSource<'a>,
    dir: String,
    flake: Option<&'a str>,
}

impl<'a> BoundSource<'a> {
    /// A regular UTF-8 `flake.nix` of at most 1 MiB, or `None` for a
    /// source-only input. Its syntax and declarations remain unchecked.
    pub fn flake_nix(&self) -> Option<&'a str> {
        self.flake
    }

    /// Read an exact relative regular file, without traversing symlinks.
    /// For a raw file input the only valid path is the empty string.
    pub fn file(&self, path: &str) -> io::Result<&'a [u8]> {
        if self.dir.is_empty() {
            return self.tree.file(path);
        }
        // Bound the allocation before the store validates the combined path.
        if path.len() > 4096 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.tree.file(&format!("{}/{path}", self.dir))
    }

    fn verify(
        nar: &'a [u8],
        pin: &Source,
        flake: bool,
        budget: &mut IndexBudget,
    ) -> io::Result<Self> {
        let file = pin.forge.is_file();
        let tree = if file {
            VerifiedSource::verify_file(nar, &pin.nar_hash)?
        } else {
            VerifiedSource::verify(nar, &pin.nar_hash)?
        };
        let dir = pin.directory();
        budget.check(&tree, &dir, file)?;
        let mut source = BoundSource {
            tree,
            dir,
            flake: None,
        };
        if flake {
            let bytes = source
                .file("flake.nix")
                .map_err(|_| io::Error::other("expected regular flake.nix"))?;
            if bytes.len() > 1 << 20 {
                return Err(io::Error::other("flake.nix exceeds 1 MiB"));
            }
            source.flake = Some(
                std::str::from_utf8(bytes)
                    .map_err(|_| io::Error::other("expected UTF-8 flake.nix"))?,
            );
        }
        Ok(source)
    }
}

// The store enforces limits for one NAR. Charge all retained indexes and
// validate the selected directory even for inputs without a flake.nix.
#[derive(Default)]
struct IndexBudget {
    entries: usize,
    paths: usize,
}

impl IndexBudget {
    fn check(&mut self, tree: &VerifiedSource<'_>, dir: &str, file: bool) -> io::Result<()> {
        let mut found = false;
        for (path, entry) in tree.entries() {
            self.entries += 1;
            self.paths += path.len();
            if self.entries > 100_000 || self.paths > 8 << 20 {
                return Err(io::Error::other("source indexes exceed limits"));
            }
            if path == dir.as_bytes()
                && (matches!(entry, Entry::Directory)
                    || file && path.is_empty() && matches!(entry, Entry::Regular { .. }))
            {
                found = true;
            }
        }
        if !found {
            return Err(io::Error::other("expected a source directory"));
        }
        Ok(())
    }
}
