//! Fill the source cache with locked nixpkgs store paths from a binary cache.
use super::{FetchedSources, MAX_ENTRIES, MAX_NAR_BYTES, SourceCache};
use super::{authenticated_pins, cache, input_limits};
use crate::BuildError;
use jdix_nix_eval::locked_inputs::Location;
use jdix_store::source::ReadNarError;
use jdix_store::{Client, derivation::FixedHash};
use std::collections::BTreeMap;
use std::io::{self, Read};

impl FetchedSources {
    /// Substitute the lock's nixpkgs store path inputs that `cache` does not
    /// hold, and return how many were stored. A lock without such inputs
    /// makes no request.
    ///
    /// The lock names a `/nix/store/<hash>-source` path and no origin, so
    /// Nix takes the tree from a substituter when its store lacks the path.
    /// This does the same with the private cache in place of the store. The
    /// host's `/nix/store` is never read. `fetch` receives keys relative to
    /// a binary cache: return [io::ErrorKind::NotFound] for a definite miss.
    ///
    /// A tree is stored only if the locked path is the one its `narHash`
    /// gives, the narinfo for that path is signed by one of `client`'s keys
    /// with that NAR hash and without references, and the downloaded NAR has
    /// that hash. A path the binary cache lacks is an error. The limits of
    /// [Self::fetch] apply.
    ///
    /// A missing path is refused if a `git` node of the same lock has its
    /// `narHash` and a `lastModified` or `revCount`. The stored tree would
    /// be a cache hit for that node and skip the checks of those claims. This
    /// is checked for every missing path before the first request.
    ///
    /// [Self::fetch_cached] and [Self::fetch_with] never substitute. Call
    /// this first; they check the stored entry again.
    pub fn substitute_paths<R: Read>(
        lock: &str,
        lock_sha256: [u8; 32],
        cache: &dyn SourceCache,
        client: &Client,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<usize, BuildError> {
        let (pins, _) = authenticated_pins(lock, lock_sha256, false)?;
        let mut paths: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (label, pin) in &pins {
            // Reading the pins checked that the path is the narHash's.
            if matches!(pin.location, Location::CachedPath) {
                paths.entry(&pin.nar_hash).or_default().push(label);
            }
        }
        // Refuse every conflict before the first download.
        let mut missing = Vec::new();
        for (nar_hash, labels) in paths {
            // The fetch verifies an existing entry and refuses a damaged one.
            if cache::open(cache, nar_hash, false, false)?.is_some() {
                continue;
            }
            let label = labels[0];
            if let Some((git, _)) = pins
                .iter()
                .find(|(_, pin)| pin.nar_hash == nar_hash && super::claims_metadata(&pin.location))
            {
                return Err(BuildError::Unsupported(format!(
                    "source node {label:?}: substituting it would skip the lastModified and revCount checks of git node {git:?}"
                )));
            }
            missing.push((nar_hash, labels));
        }
        let (mut nar_bytes, mut entries) = (MAX_NAR_BYTES, MAX_ENTRIES);
        let mut stored = 0;
        for (nar_hash, labels) in missing {
            let label = labels[0];
            let invalid = |err: &dyn std::fmt::Display| {
                BuildError::Invalid(format!("substituted source node {label:?}: {err}"))
            };
            let digest = match FixedHash::parse_sha256(nar_hash, None, Some("recursive")) {
                Ok(FixedHash::Nar(digest)) => digest,
                _ => return Err(invalid(&"unexpected narHash")),
            };
            let limits = input_limits(nar_bytes, entries, labels.len());
            let nar = client
                .open_source_nar(digest, limits.nar_bytes as u64, &mut fetch)?
                .ok_or_else(|| {
                    BuildError::Unsupported(format!(
                        "source node {label:?}: locked store path is not in the binary cache"
                    ))
                })?;
            let archive = limits.read_nar(nar, nar_hash).map_err(|err| match err {
                // The archive has the wrong length or cannot be decompressed.
                ReadNarError::Read(source) if source.kind() == io::ErrorKind::InvalidData => {
                    invalid(&source)
                }
                ReadNarError::Read(source) => BuildError::Fetch {
                    url: format!("source node {label:?}"),
                    source,
                },
                ReadNarError::Invalid(err) => invalid(&err),
            })?;
            nar_bytes -= archive.nar_size() * labels.len();
            entries -= archive.entries() * labels.len();
            cache.store(nar_hash, &archive.nar()?)?;
            stored += 1;
        }
        Ok(stored)
    }
}
