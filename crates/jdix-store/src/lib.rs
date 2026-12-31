//! Verify a Nix binary cache closure rooted at an exact, independently pinned store path.
//!
//! The caller provides a reader for each relative cache key. For HTTPS, keep requests
//! (including redirects) on a trusted origin and set timeouts. Signatures authenticate
//! the store path, NAR digest and size, and references. Callers must independently
//! pin the package-to-path mapping. A transport may change compression or mirrors
//! without changing any of the signed fields.
//!
//! This client accepts zstd, xz and uncompressed archives with SHA-256 hashes. The
//! Linux and macOS installer stages unmodified files under the private store and
//! leaves all embedded Nix paths intact.
//!
//! ```no_run
//! use jdix_store::Client;
//! use std::{fs::File, path::Path};
//! # fn example(root: &str, cache: &Path, private_store: &Path) -> Result<(), jdix_store::Error> {
//! let client = Client::default();
//! let fetch = |key: &str| File::open(cache.join(key));
//! let objects = client.resolve(root, fetch)?;
//! assert_eq!(objects[0].store_path, root);
//! // install also resolves the closure, so the preceding inspection is optional.
//! # #[cfg(any(target_os = "linux", target_os = "macos"))]
//! let installed = client.install(root, private_store, fetch)?;
//! # Ok(())
//! # }
//! ```

mod decoded;
pub mod derivation;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod dirs;
pub mod gc;
pub mod identity;
mod metadata;
mod nar;
pub mod source;
mod source_nar;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod store;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod system;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod temp;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use store::{
    Installed, InstalledSource, MAX_TEXT, Present, Replaced, VerifiedGroup, VerifiedObjects,
    detach_object, forget_verbatim_fingerprints, install_fixed_nar, install_fixed_nar_verbatim,
    install_pinned_source_verbatim, install_pinned_source_verbatim_after, install_source,
    install_source_verbatim, install_text, remove_damaged, state_directory,
};

use ed25519_dalek::VerifyingKey;
use jdix_core::checks;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{self, Read};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::panic::{RefUnwindSafe, UnwindSafe};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::Arc;
use std::sync::{Condvar, Mutex};

// Restrict both binary substitutions and source downloads to 64 MiB windows.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const ZSTD_WINDOW_LOG: u32 = 26;

// Per-block decoder memory, including the 64 MiB dictionary of `xz -9`.
const XZ_MEMORY_KIB: u32 = 96 << 10;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid binary cache key")]
    InvalidKey,
    #[error("invalid store path")]
    InvalidPath,
    #[error("cache request {key} failed: {source}")]
    Fetch { key: String, source: io::Error },
    #[error("{path}: {reason}")]
    Metadata { path: String, reason: &'static str },
    #[error("binary cache closure exceeds limits")]
    Limit,
    #[error("private store {path}: {source}")]
    Store { path: String, source: io::Error },
}

/// Upstream identity and transfer information. Only the path, NAR hash, NAR
/// size and references are signed. Hashes use Nix base32 with a sha256: prefix.
/// Installation authenticates the decoded NAR and, as Nix does, accepts a
/// transfer that no longer matches the unsigned file hash and size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub store_path: String,
    pub nar_hash: String,
    pub nar_size: u64,
    /// Full store paths in fingerprint order, including self references.
    pub references: Vec<String>,
    pub url: String,
    pub compression: Compression,
    /// The hash of the transfer. Empty if the cache doesn't state one.
    pub file_hash: String,
    /// The size of the transfer. 0 if the cache doesn't state one.
    pub file_size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    Zstd,
    Xz,
    Bzip2,
    None,
}

/// One or more named Ed25519 trust anchors. Defaults to cache.nixos.org-1.
/// A narinfo is accepted when any one of the keys signed it.
#[derive(Clone)]
pub struct Client {
    keys: Vec<(String, VerifyingKey)>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    tree_check: Option<Arc<TreeCheck>>,
}

/// See [Client::with_tree_check].
#[cfg(any(target_os = "linux", target_os = "macos"))]
type TreeCheck = dyn Fn(&str, &Path) -> io::Result<()> + Send + Sync + UnwindSafe + RefUnwindSafe;

/// One binary cache transport paired with its independently trusted signing key.
/// The transport receives relative keys for this cache's origin.
pub struct CacheSource<'a, R> {
    client: &'a Client,
    fetch: &'a mut dyn FnMut(&str) -> io::Result<R>,
}

impl<'a, R> CacheSource<'a, R> {
    pub fn new(client: &'a Client, fetch: &'a mut dyn FnMut(&str) -> io::Result<R>) -> Self {
        Self { client, fetch }
    }
}

/// Default upper bound on in-flight cache requests for concurrent resolution
/// and archive downloads.
pub const DEFAULT_CONCURRENCY: usize = 16;
pub(crate) const MAX_CONCURRENCY: usize = 64;

/// One thread-safe binary cache transport paired with its independently trusted
/// signing key. The transport receives relative keys for this cache's origin
/// and may be invoked concurrently from bounded worker threads.
pub struct SharedCacheSource<'a, R> {
    client: &'a Client,
    fetch: &'a (dyn Fn(&str) -> io::Result<R> + Sync),
}

impl<'a, R> SharedCacheSource<'a, R> {
    pub fn new(client: &'a Client, fetch: &'a (dyn Fn(&str) -> io::Result<R> + Sync)) -> Self {
        Self { client, fetch }
    }
}

/// A verified narinfo and the index of its source in the caller's cache list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedObject {
    pub object: Object,
    pub cache_index: usize,
}

impl Default for Client {
    fn default() -> Self {
        Self::new("cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=")
            .expect("built-in cache signing key")
    }
}

impl Client {
    /// Verify every reachable narinfo once, returning the root first in breadth-first
    /// order. The graph may contain cycles. Limits are 4096 paths, 64 KiB per
    /// narinfo and 16 MiB of metadata. A signed NAR may be up to 4 GiB,
    /// compressed or not. Its transfer may be up to 1 GiB, or 1/64 larger
    /// than the NAR if that is more. Signed NAR sizes are limited to 16 GiB per
    /// closure. The unsigned FileSize total is only an estimate checked
    /// against the same 16 GiB here, and an object whose cache doesn't state its
    /// size counts as 0: installation counts the bytes actually
    /// transferred. Installation streams to temporary files in the store.
    /// Allow space for both the NAR and its extracted tree.
    pub fn resolve<R: Read>(
        &self,
        root: &str,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Vec<Object>, Error> {
        self.resolve_roots(&[root], fetch)
    }

    fn resolve_roots<R: Read>(
        &self,
        roots: &[&str],
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Vec<Object>, Error> {
        Ok(require_root(
            roots.first().copied().unwrap_or_default(),
            resolve_caches(roots, &mut [CacheSource::new(self, &mut fetch)])?,
        )?
        .into_iter()
        .map(|record| record.object)
        .collect())
    }

    /// Resolve the closure using the supplied caches in order for each path.
    /// A transport may return [io::ErrorKind::NotFound] for a definite miss.
    /// Only that error when opening narinfo permits trying another cache.
    /// Each cache's own key authenticates its narinfo. The closure limits
    /// described in [Self::resolve] are shared across the caches.
    pub fn resolve_from_caches<R: Read>(
        root: &str,
        caches: &mut [CacheSource<'_, R>],
    ) -> Result<Vec<CachedObject>, Error> {
        require_root(root, resolve_caches(&[root], caches)?)
    }

    /// Like [Self::resolve], but fetches and verifies reachable narinfos
    /// concurrently level by level with up to `max_in_flight` in-flight
    /// requests (clamped to `1..=64`).
    ///
    /// Output order, signature verification, closure limits, and fail-closed
    /// error handling match [Self::resolve].
    pub fn resolve_concurrent<R: Read>(
        &self,
        root: &str,
        max_in_flight: usize,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
    ) -> Result<Vec<Object>, Error> {
        let caches = [SharedCacheSource::new(self, &fetch)];
        Ok(require_root(
            root,
            resolve_caches_concurrent(&[root], &caches, max_in_flight)?,
        )?
        .into_iter()
        .map(|record| record.object)
        .collect())
    }

    /// Like [Self::resolve_from_caches], but fetches and verifies reachable
    /// narinfos concurrently level by level with up to `max_in_flight`
    /// in-flight requests (clamped to `1..=64`).
    ///
    /// Per-path cache lookup precedence, output order, signature verification,
    /// closure limits, and fail-closed error handling match
    /// [Self::resolve_from_caches].
    pub fn resolve_from_caches_concurrent<R: Read>(
        root: &str,
        caches: &[SharedCacheSource<'_, R>],
        max_in_flight: usize,
    ) -> Result<Vec<CachedObject>, Error> {
        require_root(
            root,
            resolve_caches_concurrent(&[root], caches, max_in_flight)?,
        )
    }
}

/// The size in bytes over which a narinfo is refused before it is parsed.
pub const MAX_NARINFO_SIZE: u64 = 64 * 1024;
const MAX_INFO: u64 = MAX_NARINFO_SIZE;
const MAX_PATHS: usize = 4096;
const MAX_METADATA_SIZE: usize = 16 << 20;

fn resolve_caches<R: Read>(
    roots: &[&str],
    caches: &mut [CacheSource<'_, R>],
) -> Result<Option<Vec<CachedObject>>, Error> {
    let mut pending = VecDeque::new();
    let mut seen = HashSet::new();
    for &root in roots {
        metadata::path_hash(root).ok_or(Error::InvalidPath)?;
        if seen.insert(root.to_owned()) {
            if seen.len() > MAX_PATHS {
                return Err(Error::Limit);
            }
            pending.push_back(root.to_owned());
        }
    }
    let mut objects = Vec::new();
    let mut metadata_size = 0;
    let mut file_size = 0;
    let mut nar_size = 0;
    let mut missing = None;
    while let Some(path) = pending.pop_front() {
        let hash = metadata::path_hash(&path).ok_or(Error::InvalidPath)?;
        let key = format!("{hash}.narinfo");
        let Some((cache, response)) =
            open_narinfo(&key, caches).map_err(|source| Error::Fetch {
                key: key.clone(),
                source,
            })?
        else {
            if roots == [path.as_str()] {
                return Ok(None);
            }
            // Any other failure says more, wherever it is. So the rest is asked for first.
            missing.get_or_insert(key);
            continue;
        };
        let mut text = String::new();
        response
            .take(MAX_INFO + 1)
            .read_to_string(&mut text)
            .map_err(|source| unread(key, source))?;
        if text.len() as u64 > MAX_INFO {
            checks::refused(format_args!("{path}: narinfo is too large"));
        }
        metadata_size += text.len();
        if text.len() as u64 > MAX_INFO || metadata_size > MAX_METADATA_SIZE {
            return Err(Error::Limit);
        }
        let object = caches[cache]
            .client
            .parse(&path, &text)
            .map_err(|reason| wrong(&path, reason))?;
        file_size += object.file_size;
        nar_size += object.nar_size;
        let limit = metadata::MAX_CLOSURE_SIZE;
        if file_size > limit || nar_size > limit {
            return Err(Error::Limit);
        }
        for reference in &object.references {
            if seen.insert(reference.clone()) {
                if seen.len() > MAX_PATHS {
                    return Err(Error::Limit);
                }
                pending.push_back(reference.clone());
            }
        }
        objects.push(CachedObject {
            object,
            cache_index: cache,
        });
    }
    match missing {
        Some(key) => Err(missing_narinfo(key)),
        None => Ok(Some(objects)),
    }
}

fn open_narinfo<R>(key: &str, caches: &mut [CacheSource<'_, R>]) -> io::Result<Option<(usize, R)>> {
    for (index, cache) in caches.iter_mut().enumerate() {
        match (cache.fetch)(key) {
            Ok(response) => return Ok(Some((index, response))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

fn open_narinfo_shared<R>(
    key: &str,
    caches: &[SharedCacheSource<'_, R>],
) -> io::Result<Option<(usize, R)>> {
    for (index, cache) in caches.iter().enumerate() {
        match (cache.fetch)(key) {
            Ok(response) => return Ok(Some((index, response))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

struct FetchedNarinfo {
    cache_index: usize,
    size: usize,
    object: Result<Object, Error>,
}

type NarinfoOutcome = Result<Option<FetchedNarinfo>, Error>;

fn fetch_narinfo_shared<R: Read>(
    path: &str,
    caches: &[SharedCacheSource<'_, R>],
) -> NarinfoOutcome {
    let hash = metadata::path_hash(path).ok_or(Error::InvalidPath)?;
    let key = format!("{hash}.narinfo");
    let Some((cache, response)) =
        open_narinfo_shared(&key, caches).map_err(|source| Error::Fetch {
            key: key.clone(),
            source,
        })?
    else {
        return Ok(None);
    };
    let mut text = String::new();
    response
        .take(MAX_INFO + 1)
        .read_to_string(&mut text)
        .map_err(|source| unread(key, source))?;
    if text.len() as u64 > MAX_INFO {
        checks::refused(format_args!("{path}: narinfo is too large"));
        return Err(Error::Limit);
    }
    // Here, so that a wrong one counts even if another one is missing.
    let object = (caches[cache].client)
        .parse(path, &text)
        .map_err(|reason| wrong(path, reason));
    Ok(Some(FetchedNarinfo {
        cache_index: cache,
        size: text.len(),
        object,
    }))
}

struct ClosureState {
    objects: Vec<CachedObject>,
    seen: HashSet<String>,
    frontier: Vec<String>,
    metadata_size: usize,
    file_size: u64,
    nar_size: u64,
    /// The first one that no cache has. Any other failure says more, wherever it is. So
    /// this is the error only after the rest was asked for.
    missing: Option<String>,
}

fn process_narinfo(
    roots: &[&str],
    path: String,
    outcome: NarinfoOutcome,
    state: &mut ClosureState,
) -> Result<bool, Error> {
    let Some(fetched) = outcome? else {
        if roots == [path.as_str()] {
            return Ok(false);
        }
        let hash = metadata::path_hash(&path).ok_or(Error::InvalidPath)?;
        state.missing.get_or_insert(format!("{hash}.narinfo"));
        return Ok(true);
    };
    let FetchedNarinfo {
        cache_index,
        size,
        object,
    } = fetched;
    state.metadata_size = state
        .metadata_size
        .checked_add(size)
        .filter(|&total| total <= MAX_METADATA_SIZE)
        .ok_or(Error::Limit)?;
    let object = object?;
    state.file_size += object.file_size;
    state.nar_size += object.nar_size;
    let limit = metadata::MAX_CLOSURE_SIZE;
    if state.file_size > limit || state.nar_size > limit {
        return Err(Error::Limit);
    }
    for reference in &object.references {
        if state.seen.insert(reference.clone()) {
            if state.seen.len() > MAX_PATHS {
                return Err(Error::Limit);
            }
            state.frontier.push(reference.clone());
        }
    }
    state.objects.push(CachedObject {
        object,
        cache_index,
    });
    Ok(true)
}

struct WindowState {
    next: usize,
    commit: usize,
    first_err: usize,
    stop: bool,
    results: VecDeque<(usize, NarinfoOutcome)>,
}

struct StopOnPanic<'a> {
    window: &'a Mutex<WindowState>,
    cvar: &'a Condvar,
    armed: bool,
}

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut guard = self.window.lock().unwrap_or_else(|e| e.into_inner());
            guard.stop = true;
            self.cvar.notify_all();
        }
    }
}

fn resolve_caches_concurrent<R: Read>(
    roots: &[&str],
    caches: &[SharedCacheSource<'_, R>],
    max_in_flight: usize,
) -> Result<Option<Vec<CachedObject>>, Error> {
    let max_in_flight = max_in_flight.clamp(1, MAX_CONCURRENCY);
    let mut state = ClosureState {
        objects: Vec::new(),
        seen: HashSet::new(),
        frontier: Vec::new(),
        metadata_size: 0,
        file_size: 0,
        nar_size: 0,
        missing: None,
    };
    for &root in roots {
        metadata::path_hash(root).ok_or(Error::InvalidPath)?;
        if state.seen.insert(root.to_owned()) {
            if state.seen.len() > MAX_PATHS {
                return Err(Error::Limit);
            }
            state.frontier.push(root.to_owned());
        }
    }
    while !state.frontier.is_empty() {
        let batch = std::mem::take(&mut state.frontier);
        let workers = batch.len().min(max_in_flight);
        if workers <= 1 {
            for path in batch {
                let outcome = fetch_narinfo_shared(&path, caches);
                if !process_narinfo(roots, path, outcome, &mut state)? {
                    return Ok(None);
                }
            }
            continue;
        }

        let batch_len = batch.len();
        let window = Mutex::new(WindowState {
            next: 0,
            commit: 0,
            first_err: usize::MAX,
            stop: false,
            results: VecDeque::with_capacity(workers),
        });
        let cvar = Condvar::new();
        let progress = jdix_core::progress::context();
        let early_result = std::thread::scope(|scope| {
            let mut helpers = Vec::with_capacity(workers);
            for _ in 0..workers {
                let batch = &batch;
                let window = &window;
                let cvar = &cvar;
                let progress = progress.as_ref();
                let work = move || {
                    jdix_core::progress::enter(progress, || {
                        let mut stop_guard = StopOnPanic {
                            window,
                            cvar,
                            armed: true,
                        };
                        loop {
                            let idx = {
                                let mut guard = window.lock().unwrap_or_else(|e| e.into_inner());
                                loop {
                                    if guard.stop
                                        || guard.next >= batch_len
                                        || guard.next >= guard.first_err
                                    {
                                        stop_guard.armed = false;
                                        return;
                                    }
                                    if guard.next < guard.commit + workers {
                                        let idx = guard.next;
                                        guard.next += 1;
                                        break idx;
                                    }
                                    guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                                }
                            };
                            let outcome = fetch_narinfo_shared(&batch[idx], caches);
                            let mut guard = window.lock().unwrap_or_else(|e| e.into_inner());
                            if outcome.is_err() {
                                guard.first_err = guard.first_err.min(idx);
                            }
                            if guard.stop {
                                stop_guard.armed = false;
                                return;
                            }
                            guard.results.push_back((idx, outcome));
                            cvar.notify_all();
                        }
                    });
                };
                if let Ok(handle) = std::thread::Builder::new().spawn_scoped(scope, work) {
                    helpers.push(handle);
                }
            }

            let mut early: Option<Result<Option<Vec<CachedObject>>, Error>> = None;
            if helpers.is_empty() {
                for path in &batch {
                    let outcome = fetch_narinfo_shared(path, caches);
                    match process_narinfo(roots, path.clone(), outcome, &mut state) {
                        Ok(true) => {}
                        Ok(false) => {
                            early = Some(Ok(None));
                            break;
                        }
                        Err(err) => {
                            early = Some(Err(err));
                            break;
                        }
                    }
                }
            } else {
                let mut pending: BTreeMap<usize, NarinfoOutcome> = BTreeMap::new();
                let mut commit = 0usize;
                while commit < batch_len {
                    let next = {
                        let mut guard = window.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if guard.stop {
                                break None;
                            }
                            if let Some(item) = guard.results.pop_front() {
                                break Some(item);
                            }
                            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let Some((idx, outcome)) = next else {
                        break;
                    };
                    if idx < commit {
                        continue;
                    }
                    pending.insert(idx, outcome);
                    while let Some(outcome) = pending.remove(&commit) {
                        match process_narinfo(roots, batch[commit].clone(), outcome, &mut state) {
                            Ok(true) => commit += 1,
                            Ok(false) => {
                                early = Some(Ok(None));
                                break;
                            }
                            Err(err) => {
                                early = Some(Err(err));
                                break;
                            }
                        }
                    }
                    {
                        let mut guard = window.lock().unwrap_or_else(|e| e.into_inner());
                        guard.commit = commit;
                        if early.is_some() {
                            guard.stop = true;
                        }
                        cvar.notify_all();
                    }
                    if early.is_some() {
                        break;
                    }
                }
                {
                    let mut guard = window.lock().unwrap_or_else(|e| e.into_inner());
                    guard.stop = true;
                    cvar.notify_all();
                }
            }

            for helper in helpers {
                helper
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            }
            early
        });
        if let Some(result) = early_result {
            return result;
        }
    }
    match state.missing {
        Some(key) => Err(missing_narinfo(key)),
        None => Ok(Some(state.objects)),
    }
}

/// A narinfo that no trusted key signed, or that has something wrong in it.
fn wrong(path: &str, reason: &'static str) -> Error {
    checks::refused(format_args!("{path}: {reason}"));
    Error::Metadata {
        path: path.to_owned(),
        reason,
    }
}

/// Reading what a cache answered for `key` failed.
fn unread(key: String, source: io::Error) -> Error {
    checks::judge(&key, &source);
    Error::Fetch { key, source }
}

fn missing_narinfo(key: String) -> Error {
    Error::Fetch {
        key,
        source: io::ErrorKind::NotFound.into(),
    }
}

fn require_root<T>(root: &str, result: Option<T>) -> Result<T, Error> {
    if let Some(result) = result {
        return Ok(result);
    }
    let hash = metadata::path_hash(root).ok_or(Error::InvalidPath)?;
    Err(missing_narinfo(format!("{hash}.narinfo")))
}
