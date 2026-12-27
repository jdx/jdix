//! Downloads for fetches an evaluated expression locks itself, as pure Nix
//! allows: GitHub and Git commits, and HTTPS tarballs and files with a NAR
//! hash.
use super::failure::Failure;
use super::{Request, SourceCache, cache};
use crate::derivation::store::store_name;
use crate::{BuildError, FlakeClosure};
use jdix_nix_eval::verified::{FetchedArchive, LockedFetch, LockedFetcher};
use jdix_store::identity;
use jdix_store::source::{
    LargeSource, PinnedArchive, TarballLimits, nar_from_tarball, nar_from_unpinned_tarball,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::sync::{Mutex, OnceLock};

const MAX_FETCHES: usize = 512;
const RECORD: &str = "locked-fetch-v2";

/// Limits and authority for [LockedFetches].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockedFetchPolicy {
    /// Fetch a GitHub commit that has no `narHash`, as Nix does. Only HTTPS
    /// to github.com then authenticates the archive. Its hash and time are
    /// recorded in the cache, which later fetches of the commit trust.
    /// When false, such requests fail. A shallow Git commit needs no hash
    /// either way: its commit ID authenticates the tree.
    pub github_revisions: bool,
    /// At most this many fetch attempts, failed ones included, up to 512.
    pub fetches: usize,
    /// Uncompressed NAR bytes across all fetches. Each archive is further
    /// limited to 256 MiB and 100,000 entries.
    pub nar_bytes: usize,
    /// Entries across all fetches.
    pub entries: usize,
}

impl Default for LockedFetchPolicy {
    /// Nix's rules, 512 fetches, 4 GiB of NARs and 2,000,000 entries.
    fn default() -> Self {
        Self {
            github_revisions: true,
            fetches: MAX_FETCHES,
            nar_bytes: usize::try_from(4u64 << 30).unwrap_or(usize::MAX),
            entries: 2_000_000,
        }
    }
}

struct Fetched {
    request: LockedFetch,
    archive: PinnedArchive,
    nar_hash: String,
    flat_digest: Option<[u8; 32]>,
    last_modified: u64,
}

impl Fetched {
    // Downloads and cache streams are read into memory, never reopened.
    fn nar(&self) -> &[u8] {
        self.archive
            .resident_nar()
            .expect("locked fetches stay resident")
    }
}

struct Budget {
    fetches: usize,
    nar_bytes: usize,
    entries: usize,
    downloads: usize,
}

/// A [LockedFetcher] that reads a [SourceCache] and downloads misses with
/// the caller's transport. Supply it as
/// [jdix_nix_eval::verified::SourceOptions::fetcher], for example through
/// [crate::LocalFlake::resolve_installable_with_fetches].
///
/// Each request is fetched at most once and kept for later evaluations and
/// for [Self::plan_sources]. A failed attempt is not kept but spends one of
/// the policy's fetches. A tarball must match the request's `narHash`
/// before it is cached or returned, as must a file stored as a single-file
/// NAR, and the evaluator checks it again. Any
/// transport, unpacking, hash or cache error fails the evaluation.
///
/// The transport gets HTTPS requests with URLs the evaluated code chose:
/// one GET per GitHub, tarball or file download, and for a Git commit the smart
/// HTTP requests of [crate::FetchedSources::fetch_with], a GET of
/// `info/refs` and a POST to `git-upload-pack`. Send each request's headers
/// and body unchanged, decode any `Content-Encoding` and fail on a
/// non-success status. Send no credentials, set timeouts, restrict
/// redirects to HTTPS and refuse destinations the evaluated code must not
/// reach, such as private network services. Return an error from it to stay offline: cached
/// fetches still work.
pub struct LockedFetches<'a, F> {
    cache: &'a (dyn SourceCache + Sync),
    send: Mutex<F>,
    policy: LockedFetchPolicy,
    budget: Mutex<Budget>,
    slots: Box<[OnceLock<Fetched>]>,
}

impl<'a, F, R> LockedFetches<'a, F>
where
    F: FnMut(&Request<'_>) -> io::Result<R> + Send,
    R: Read,
{
    pub fn new(cache: &'a (dyn SourceCache + Sync), policy: LockedFetchPolicy, send: F) -> Self {
        let fetches = policy.fetches.min(MAX_FETCHES);
        Self {
            cache,
            send: Mutex::new(send),
            budget: Mutex::new(Budget {
                fetches,
                nar_bytes: policy.nar_bytes,
                entries: policy.entries,
                downloads: 0,
            }),
            policy,
            slots: (0..fetches).map(|_| OnceLock::new()).collect(),
        }
    }

    /// Distinct downloads so far, excluding cache hits.
    pub fn downloads(&self) -> usize {
        self.budget.lock().map_or(0, |budget| budget.downloads)
    }

    /// Every fetched request with its verified NAR, in fetch order.
    pub fn fetched(&self) -> impl Iterator<Item = (&LockedFetch, &[u8])> {
        self.slots
            .iter()
            .map_while(OnceLock::get)
            .map(|fetched| (&fetched.request, fetched.nar()))
    }

    /// The NARs of fetched trees that `closure` uses as sources, keyed by
    /// store path, for [crate::ClosureOptions::with_sources] next to the root's
    /// own sources. A whole tree copied under another name, as
    /// `builtins.path` may name it, is included. Subpath and filtered copies
    /// are exported in [FlakeClosure::generated_sources] and included by
    /// [crate::LocalFlake::plan].
    pub fn plan_sources(
        &self,
        closure: &FlakeClosure,
    ) -> Result<BTreeMap<String, &[u8]>, BuildError> {
        let digests: Vec<_> = self
            .slots
            .iter()
            .map_while(OnceLock::get)
            .map(|fetched| {
                let nar = fetched.nar();
                let digest: [u8; 32] = Sha256::digest(nar).into();
                (digest, fetched.flat_digest, nar)
            })
            .collect();
        let mut sources = BTreeMap::new();
        // A store path fixes both the name and the NAR (or flat file) digest,
        // so check each source by its own name.
        for path in &closure.sources {
            let name = &store_name(path)?[33..];
            for (digest, flat, nar) in &digests {
                if identity::nar(name, *digest, &[])? == *path
                    || flat.is_some_and(|f| identity::flat(name, f).is_ok_and(|p| p == *path))
                {
                    sources.insert(path.clone(), *nar);
                    break;
                }
            }
        }
        Ok(sources)
    }

    fn get(&self, request: &LockedFetch) -> Result<&Fetched, BuildError> {
        if let Some(found) = self
            .slots
            .iter()
            .map_while(OnceLock::get)
            .find(|fetched| fetched.request == *request)
        {
            return Ok(found);
        }
        if matches!(request, LockedFetch::GitHub { nar_hash: None, .. })
            && !self.policy.github_revisions
        {
            return Err(BuildError::Unsupported(
                "a GitHub commit without narHash is not allowed".into(),
            ));
        }
        // One fetch at a time keeps the budget and slot order consistent.
        let mut send = self.send.lock().map_err(|_| poisoned())?;
        let mut budget = self.budget.lock().map_err(|_| poisoned())?;
        let index = self
            .slots
            .iter()
            .take_while(|slot| slot.get().is_some())
            .count();
        // Another caller may have fetched it while this one waited.
        if let Some(found) = self.slots[..index]
            .iter()
            .filter_map(OnceLock::get)
            .find(|fetched| fetched.request == *request)
        {
            return Ok(found);
        }
        if budget.fetches == 0 || index >= self.slots.len() {
            return Err(BuildError::Unsupported("too many locked fetches".into()));
        }
        // An attempt spends the allowance even if it fails, so a reused
        // instance cannot retry a failing source without bound.
        budget.fetches -= 1;
        let limits = TarballLimits {
            nar_bytes: budget.nar_bytes.min(LargeSource::MAX_NAR),
            entries: budget.entries.min(TarballLimits::default().entries),
        };
        // Names the cached copy, if it is damaged.
        let mut damaged = None;
        let noted = |err: BuildError, damaged: &Option<String>| match damaged {
            Some(place) => {
                let err = Failure::from(err);
                let note = super::damaged_note(place, &err);
                err.with_note(&note).into()
            }
            None => err,
        };
        let fetched = match self.cached(request, limits, &mut damaged)? {
            Some(fetched) => fetched,
            None => {
                let mut fetched =
                    download(&mut *send, request, limits).map_err(|err| noted(err, &damaged))?;
                // Contents with another hash than the record's replace nothing.
                if damaged.is_some()
                    && let Some((nar_hash, _)) = self.record(request)?
                    && nar_hash != fetched.nar_hash
                {
                    return Err(noted(
                        BuildError::Invalid(format!(
                            "cached record for {request} names a different NAR"
                        )),
                        &damaged,
                    ));
                }
                self.cache
                    .store(&fetched.nar_hash, fetched.nar())
                    .map_err(|err| noted(err.into(), &damaged))?;
                let record = serde_json::json!({
                    "narHash": fetched.nar_hash,
                    "lastModified": fetched.last_modified,
                });
                self.cache
                    .store_record(&key(request), &record.to_string())?;
                // The first record under a key wins. Adopt it, so concurrent
                // fetches and later cache hits agree on the tree's time.
                // A cache without records keeps nothing to adopt.
                if let Some((nar_hash, last_modified)) = self.record(request)? {
                    if nar_hash != fetched.nar_hash {
                        return Err(BuildError::Invalid(format!(
                            "cached record for {request} names a different NAR"
                        )));
                    }
                    fetched.last_modified = last_modified;
                }
                budget.downloads += 1;
                fetched
            }
        };
        let exceeded = || BuildError::Unsupported("locked fetches exceed their budget".into());
        budget.nar_bytes = (budget.nar_bytes)
            .checked_sub(fetched.archive.nar_size())
            .ok_or_else(exceeded)?;
        budget.entries = (budget.entries)
            .checked_sub(fetched.archive.entries())
            .ok_or_else(exceeded)?;
        drop(budget);
        let slot = &self.slots[index];
        slot.set(fetched).map_err(|_| poisoned())?;
        slot.get().ok_or_else(poisoned)
    }

    // A hit needs both the record and the NAR it names. The record's hash
    // must equal the request's when the request has one.
    fn cached(
        &self,
        request: &LockedFetch,
        limits: TarballLimits,
        damaged: &mut Option<String>,
    ) -> Result<Option<Fetched>, BuildError> {
        let Some((nar_hash, last_modified)) = self.record(request)? else {
            return Ok(None);
        };
        let label = request.to_string();
        let verified = match self.cache.open(&nar_hash) {
            Ok(None) => return Ok(None),
            Ok(Some(reader)) => cache::verify(
                cache::Cached::Reader(reader),
                &nar_hash,
                limits,
                &label,
                matches!(request, LockedFetch::File { .. } | LockedFetch::Url { .. }),
            ),
            Err(err) if cache::is_damage(&err) => Err(cache::damage(&label, &err)),
            Err(err) => return Err(err.into()),
        };
        let archive = match verified {
            Ok((archive, _)) => archive,
            // The record stays, so the new download must have the same hash.
            Err(err) if err.is_damaged() => {
                let place = cache::place(self.cache, &nar_hash);
                cache::report(self.cache, &nar_hash, &label, &place, false);
                *damaged = Some(place);
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        let flat_digest = if let LockedFetch::Url { sha256, .. } = request {
            let nar = archive
                .resident_nar()
                .ok_or_else(|| BuildError::Invalid(format!("cached {request} is not resident")))?;
            let source = LargeSource::verify_file(nar, &nar_hash)
                .map_err(|err| BuildError::Invalid(format!("{request}: {err}")))?;
            let bytes = source
                .file("")
                .map_err(|err| BuildError::Invalid(format!("{request}: {err}")))?;
            let digest: [u8; 32] = Sha256::digest(bytes).into();
            let actual = jdix_store::derivation::FixedHash::Flat(digest)
                .encode("sri")
                .map_err(|_| BuildError::Invalid(format!("{request}: invalid SHA-256")))?;
            if actual != *sha256 {
                return Err(BuildError::Invalid(format!(
                    "cached record for {request} SHA-256 mismatch: expected {sha256}, got {actual}"
                )));
            }
            Some(digest)
        } else {
            None
        };
        Ok(Some(Fetched {
            request: request.clone(),
            archive,
            nar_hash,
            flat_digest,
            last_modified,
        }))
    }

    // The NAR hash and time recorded for `request`, which must agree with
    // the request's own hash.
    fn record(&self, request: &LockedFetch) -> Result<Option<(String, u64)>, BuildError> {
        let Some(record) = self.cache.open_record(&key(request))? else {
            return Ok(None);
        };
        let invalid = || BuildError::Invalid(format!("cached record for {request} is invalid"));
        let record: serde_json::Value = serde_json::from_str(&record).map_err(|_| invalid())?;
        let (Some(nar_hash), Some(last_modified)) =
            (record["narHash"].as_str(), record["lastModified"].as_u64())
        else {
            return Err(invalid());
        };
        if request.nar_hash().is_some_and(|hash| hash != nar_hash) {
            return Err(invalid());
        }
        Ok(Some((nar_hash.to_owned(), last_modified)))
    }
}

impl<F, R> LockedFetcher for LockedFetches<'_, F>
where
    F: FnMut(&Request<'_>) -> io::Result<R> + Send,
    R: Read,
{
    fn fetch(&self, request: &LockedFetch) -> Result<FetchedArchive<'_>, String> {
        let fetched = self.get(request).map_err(|err| err.to_string())?;
        Ok(FetchedArchive {
            nar: fetched.nar(),
            nar_hash: &fetched.nar_hash,
            last_modified: fetched.last_modified,
        })
    }
}

fn download<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    request: &LockedFetch,
    limits: TarballLimits,
) -> Result<Fetched, BuildError> {
    if let LockedFetch::Git {
        url,
        rev,
        nar_hash,
        submodules,
    } = request
    {
        let label = request.to_string();
        let nar_hash = nar_hash.as_deref();
        let (archive, nar_hash, last_modified) =
            super::git::snapshot(send, url, rev, *submodules, nar_hash, limits, &label)?;
        return Ok(Fetched {
            request: request.clone(),
            archive,
            nar_hash,
            flat_digest: None,
            last_modified,
        });
    }
    let url = request.url();
    // As for flake inputs: a quarter more than the NAR budget plus 1 MiB.
    let max = limits.nar_bytes + limits.nar_bytes / 4 + (1 << 20);
    let mut bytes = Vec::new();
    send(&Request {
        url: &url,
        headers: &[],
        body: None,
        final_url: None,
        link: None,
        hosts: None,
    })
    .and_then(|reader| reader.take(max as u64 + 1).read_to_end(&mut bytes))
    .map_err(|source| BuildError::fetch(&url, source))?;
    if bytes.len() > max {
        return Err(BuildError::Invalid(format!(
            "{request}: download exceeds the remaining budget"
        )));
    }
    let failed = |err: io::Error| {
        let message = format!("{request}: {err}");
        jdix_core::checks::judge(request, &err);
        match err.kind() {
            io::ErrorKind::Unsupported => BuildError::Unsupported(message),
            _ => BuildError::Invalid(message),
        }
    };
    // Nix stores a downloaded file as it is, non-executable, and reports
    // no time of its own.
    if let LockedFetch::File { nar_hash, .. } = request {
        let archive = limits.pin_file(&bytes, nar_hash).map_err(failed)?;
        return Ok(Fetched {
            request: request.clone(),
            archive,
            nar_hash: nar_hash.clone(),
            flat_digest: None,
            last_modified: 0,
        });
    }
    if let LockedFetch::Url { sha256, .. } = request {
        let (archive, nar_hash, flat_digest) =
            limits.pin_flat_file(&bytes, sha256).map_err(failed)?;
        return Ok(Fetched {
            request: request.clone(),
            archive,
            nar_hash,
            flat_digest: Some(flat_digest),
            last_modified: 0,
        });
    }
    let unpacked = match request.nar_hash() {
        Some(hash) => nar_from_tarball(&bytes, hash, limits).map(|nar| (nar, hash.to_owned())),
        None => nar_from_unpinned_tarball(&bytes, limits),
    };
    let (nar, nar_hash) = unpacked.map_err(failed)?;
    Ok(Fetched {
        request: request.clone(),
        archive: nar.archive,
        nar_hash,
        flat_digest: None,
        last_modified: nar.last_modified,
    })
}

// Keyed by the fetch, which names its kind, and the pinned hash, never by
// a label. A Git commit and a tarball at one URL never share a record.
// It has the whole URL, which the text of a request for messages has not. Hosts
// hash it, and the records of earlier releases stay valid only as it is.
fn key(request: &LockedFetch) -> String {
    let url = request.url();
    let whole = match request {
        LockedFetch::Tarball { .. } => url,
        LockedFetch::File { .. } => format!("file+{url}"),
        LockedFetch::Url { .. } => format!("url+{url}"),
        LockedFetch::Git {
            rev, submodules, ..
        } => {
            let submodules = if *submodules { "&submodules=1" } else { "" };
            format!("git+{url}?rev={rev}{submodules}")
        }
        // A commit on GitHub, which has no URL of its own.
        request => request.to_string(),
    };
    format!(
        "{RECORD} {whole} {}",
        request
            .nar_hash()
            .or_else(|| request.flat_hash())
            .unwrap_or("-")
    )
}

fn poisoned() -> BuildError {
    BuildError::Invalid("locked fetch state is inconsistent".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_name_the_kind_of_fetch() {
        let url = "https://example.com/a";
        let hash = "sha256-aaV2Kpry8ORXeD1WiQK3Qt6utxo+Nfc/s04ELY+PBa0=".to_owned();
        let git = |submodules| LockedFetch::Git {
            url: url.into(),
            rev: "86d69d58eb7b2ebb43f9bf98e972d91ca5b6d0a3".into(),
            nar_hash: Some(hash.clone()),
            submodules,
        };
        let tarball = LockedFetch::Tarball {
            url: url.into(),
            nar_hash: hash.clone(),
        };
        let file = LockedFetch::File {
            url: url.into(),
            nar_hash: hash.clone(),
        };
        let url_fetch = LockedFetch::Url {
            url: url.into(),
            sha256: hash.clone(),
        };
        assert_ne!(key(&git(false)), key(&tarball));
        assert_ne!(key(&git(false)), key(&git(true)));
        assert_ne!(key(&file), key(&tarball));
        assert_ne!(key(&url_fetch), key(&file));
        assert_ne!(key(&url_fetch), key(&tarball));
    }

    // Records of earlier releases have these keys.
    #[test]
    fn a_record_is_kept_under_the_whole_url() {
        let url = "https://u:SECRET@example.com/a?token=SECRET".to_owned();
        let (rev, hash) = ("86d69d58eb7b2ebb43f9bf98e972d91ca5b6d0a3", "sha256-x");
        let (owner, repo) = ("o".to_owned(), "r".to_owned());
        for (request, expected) in [
            (
                LockedFetch::GitHub {
                    owner,
                    repo,
                    rev: rev.into(),
                    nar_hash: None,
                },
                format!("{RECORD} github:o/r/{rev} -"),
            ),
            (
                LockedFetch::Tarball {
                    url: url.clone(),
                    nar_hash: hash.into(),
                },
                format!("{RECORD} {url} {hash}"),
            ),
            (
                LockedFetch::File {
                    url: url.clone(),
                    nar_hash: hash.into(),
                },
                format!("{RECORD} file+{url} {hash}"),
            ),
            (
                LockedFetch::Url {
                    url: url.clone(),
                    sha256: hash.into(),
                },
                format!("{RECORD} url+{url} {hash}"),
            ),
            (
                LockedFetch::Git {
                    url: url.clone(),
                    rev: rev.into(),
                    nar_hash: None,
                    submodules: true,
                },
                format!("{RECORD} git+{url}?rev={rev}&submodules=1 -"),
            ),
        ] {
            assert_eq!(key(&request), expected);
            let shown = format!("{request} {request:?}");
            assert!(!shown.contains("SECRET"), "{shown}");
        }
    }
}
