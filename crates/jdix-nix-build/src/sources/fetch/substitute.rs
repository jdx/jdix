//! Fill the source cache with locked nixpkgs store paths from a binary cache.
use super::{Budget, Failure, Work, check_room, too_much};
use super::{FetchedSources, MAX_ENTRIES, MAX_NAR_BYTES, Received, SourceCache};
use super::{authenticated_pins, cache};
use crate::BuildError;
use jdix_nix_eval::locked_inputs::Location;
use jdix_store::source::{LargeSource, LimitExceeded, ReadNarError};
use jdix_store::{Client, derivation::FixedHash};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};

/// The locked store paths that [FetchedSources::substitute_available] could
/// not get, by node label.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct MissingPaths {
    /// Why each path is missing.
    pub reasons: BTreeMap<String, String>,
    /// The labels whose path the binary cache has, but over a limit.
    pub over_limit: BTreeSet<String>,
}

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
    /// [Self::fetch] for one input apply. Of an input with more than 400,000 entries,
    /// only 400,000 count here, and its bytes once, so the stored trees can be over the
    /// limits for all inputs. The fetch that follows enforces those.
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
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<usize, BuildError> {
        let budget = Budget::new(MAX_NAR_BYTES, MAX_ENTRIES);
        Ok(substitute(lock, lock_sha256, cache, client, budget, false, fetch)?.0)
    }

    /// Like [Self::substitute_paths], with the same limits, but keep going past a path that cannot
    /// be had: the binary cache lacks it, a transfer fails, or it is over a
    /// size or entry limit. Return the reason for each, by node label. A lock
    /// may also hold nodes that this crate does not support.
    ///
    /// Everything else is still an error: a narinfo that is itself too large,
    /// has no trusted signature or is for another tree, bytes that do not match
    /// the `narHash`, a conflict with a `git` node, a malformed lock and a cache failure.
    /// Nothing unverified is stored.
    ///
    /// Call this before [Self::fetch_available], which then finds no source
    /// for these labels either. [Self::explain] gives it their reasons.
    pub fn substitute_available<R: Read>(
        lock: &str,
        lock_sha256: [u8; 32],
        cache: &dyn SourceCache,
        client: &Client,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<MissingPaths, BuildError> {
        let budget = Budget::new(MAX_NAR_BYTES, MAX_ENTRIES);
        Ok(substitute(lock, lock_sha256, cache, client, budget, true, fetch)?.1)
    }

    /// Replace the reason of each input that is [unavailable](Self::unavailable)
    /// and has one in `missing`, as [Self::substitute_available] returns.
    /// Other labels are ignored, so this never makes an input unavailable.
    pub fn explain(&mut self, missing: MissingPaths) {
        for (label, reason) in missing.reasons {
            if let Some(known) = self.unavailable.get_mut(&label) {
                *known = reason;
                if missing.over_limit.contains(&label) {
                    self.unusable.insert(label);
                }
            }
        }
    }
}

// Store the missing paths. Return how many were stored and, with `set_aside`,
// why each other label has none. Else such a path is an error.
pub(super) fn substitute<R: Read>(
    lock: &str,
    lock_sha256: [u8; 32],
    cache: &dyn SourceCache,
    client: &Client,
    mut budget: Budget,
    set_aside: bool,
    mut fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<(usize, MissingPaths), BuildError> {
    let (pins, _) = authenticated_pins(lock, lock_sha256, set_aside.then_some((&[], false)))?;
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
        // The fetch verifies an existing entry, refuses a damaged one and tells the
        // cache, which then reports a miss here.
        match cache::open(cache, nar_hash, false, usize::MAX) {
            Ok(None) => {}
            Ok(Some(_)) => continue,
            Err(err) if cache::is_damage(&err) => continue,
            Err(err) => return Err(err.into()),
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
    let mut stored = 0;
    let mut unavailable = MissingPaths::default();
    // Bytes of the current path's responses.
    let received = Cell::new(0);
    // And what they decompressed to.
    let unpacked = Cell::new(0);
    // Whether a transfer broke off, to tell it from an archive that is
    // damaged. The decoders report damage with various error kinds.
    let broken = Cell::new(false);
    let mut fetch = |key: &str| {
        fetch(key).map(|inner| Transfer {
            inner: Received {
                inner,
                bytes: &received,
            },
            broken: &broken,
        })
    };
    for (nar_hash, labels) in missing {
        let label = labels[0];
        let invalid = |err: &dyn std::fmt::Display| {
            BuildError::Invalid(format!("substituted source node {label:?}: {err}"))
        };
        let digest = match FixedHash::parse_sha256(nar_hash, None, Some("recursive")) {
            Ok(FixedHash::Nar(digest)) => digest,
            _ => return Err(invalid(&"unexpected narHash")),
        };
        let limits = budget.limits(labels.len());
        received.set(0);
        unpacked.set(0);
        broken.set(false);
        let opened = check_room(limits, label).and_then(|()| {
            let max = limits.nar_bytes as u64;
            client
                .open_source_nar(digest, max, &mut fetch)
                .map_err(|err| match err {
                    // Nothing signed says that the tree is too large: the
                    // narinfo itself is, and nothing else was requested.
                    jdix_store::Error::Limit
                        if set_aside && received.get() as u64 > jdix_store::MAX_NARINFO_SIZE =>
                    {
                        invalid(&"narinfo exceeds the size limit").into()
                    }
                    err => BuildError::from(err).into(),
                })
        });
        let found = match opened {
            Ok(Some(inner)) => limits
                .read_nar(
                    Received {
                        inner,
                        bytes: &unpacked,
                    },
                    nar_hash,
                )
                .map_err(|err| match err {
                    // The archive has the wrong length or cannot be decompressed.
                    ReadNarError::Read(source) if source.kind() == io::ErrorKind::InvalidData => {
                        invalid(&source).into()
                    }
                    ReadNarError::Read(source) if set_aside && !broken.get() => {
                        invalid(&source).into()
                    }
                    ReadNarError::Read(source) => BuildError::Fetch {
                        url: format!("source node {label:?}"),
                        source,
                    }
                    .into(),
                    ReadNarError::Invalid(err) if LimitExceeded::is_in(&err) => {
                        Failure::limit(invalid(&err))
                    }
                    ReadNarError::Invalid(err) => invalid(&err).into(),
                }),
            Ok(None) => Err(Failure::from(BuildError::Unsupported(format!(
                "source node {label:?}: locked store path is not in the binary cache"
            )))),
            Err(err) => Err(err),
        };
        let found = found.and_then(|archive| {
            if budget.keep_stored(&archive, archive.entries(), labels.len()) {
                Ok(archive)
            } else {
                let most = LargeSource::MAX_NAR;
                Err(too_much(
                    &archive,
                    label,
                    "a substituted input",
                    (most, MAX_NAR_BYTES),
                    "",
                ))
            }
        });
        let archive = match found {
            Ok(archive) => archive,
            Err(err) => {
                let reason = match missing_reason(&err, label) {
                    Some(reason) if set_aside => reason,
                    _ => return Err(err.into()),
                };
                // As for a download. The signed size of a tree over the
                // limit is known before its transfer.
                let mut work = if err.is_limit() {
                    Work::all(limits)
                } else {
                    Work::default()
                };
                work.bytes = work.bytes.max(received.get()).max(unpacked.get());
                budget.waste(work);
                // A path that was never requested has no response to blame.
                let over_limit = received.get() > 0
                    && (err.is_limit()
                        || matches!(err.error(), BuildError::Cache(jdix_store::Error::Limit)));
                for label in labels {
                    if over_limit {
                        unavailable.over_limit.insert(label.to_owned());
                    }
                    unavailable.reasons.insert(label.to_owned(), reason.clone());
                }
                continue;
            }
        };
        cache.store(nar_hash, &archive.nar()?)?;
        stored += 1;
    }
    Ok((stored, unavailable))
}

// Why a path is only missing. `None` if something is wrong instead.
fn missing_reason(err: &Failure, label: &str) -> Option<String> {
    let broke_off = |source: &io::Error| source.kind() != io::ErrorKind::InvalidData;
    let reason = |cache: &jdix_store::Error| {
        jdix_core::printable::printable_text(&format!("source node {label:?}: {cache}"))
    };
    match err.error() {
        BuildError::Fetch { source, .. } if !broke_off(source) => None,
        BuildError::Cache(cache) => match cache {
            jdix_store::Error::Limit => Some(reason(cache)),
            jdix_store::Error::Fetch { source, .. } if broke_off(source) => Some(reason(cache)),
            _ => None,
        },
        _ => err.reason(),
    }
}

// Notes a failed read.
struct Transfer<'a, R> {
    inner: R,
    broken: &'a Cell<bool>,
}

impl<R: Read> Read for Transfer<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let result = self.inner.read(buf);
        if let Err(err) = &result {
            self.broken.set(err.kind() != io::ErrorKind::Interrupted);
        }
        result
    }
}
