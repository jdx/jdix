use crate::BuildError;
use jdix_core::{printable, progress::Task, redact};
use jdix_nix_eval::locked_inputs::{self, FetchPin, Forge, Location};
use jdix_store::source::{LargeSource, PinnedArchive, TarballLimits, TarballWork};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, Read};
use std::sync::OnceLock;

// Room for several nixpkgs-sized inputs next to ordinary ones in memory (matching
// LockedFetchPolicy::default). With SourceCache::spool, inputs in files may take
// what MAX_FILE_NAR_BYTES has beyond that. Each archive is further limited by
// LargeSource: 1 GiB on 64-bit (512 MiB on 32-bit), or 3 GiB if it stays in a
// file, and 1,000,000 entries.
#[cfg(target_pointer_width = "64")]
const MAX_NAR_BYTES: usize = 4 << 30;
#[cfg(target_pointer_width = "64")]
const MAX_FILE_NAR_BYTES: usize = 6 << 30;
#[cfg(not(target_pointer_width = "64"))]
const MAX_NAR_BYTES: usize = 1 << 30;
#[cfg(not(target_pointer_width = "64"))]
const MAX_FILE_NAR_BYTES: usize = MAX_NAR_BYTES;
const MAX_ENTRIES: usize = 2_000_000;
// Cache files kept open for on-demand reads. Further inputs are read into
// memory, so a large lock cannot exhaust the process's descriptors.
const MAX_FILES: usize = 64;
// Free descriptors kept before starting a transport call that cannot be
// blindly retried.
const TRANSPORT_HEADROOM: usize = 16;

// At most a quarter of the soft descriptor limit, so later cache opens,
// evaluation and builds keep room even under a low limit.
fn max_files() -> usize {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(soft) = rustix::process::getrlimit(rustix::process::Resource::Nofile).current {
        return MAX_FILES.min(usize::try_from(soft / 4).unwrap_or(MAX_FILES));
    }
    MAX_FILES
}

mod budget;
mod cache;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod declarations;
mod eval;
pub(crate) use eval::Accepted;
mod failure;
mod git;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod lock;
mod locked;
mod notice;
mod substitute;
use budget::{Budget, Work, check_room, transfer_limit};
pub use cache::{DamagedEntry, SourceCache};
use failure::Failure;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use git::demand::GitDemands;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use git::demand::{ShallowGitCache, ShallowGitPolicy, ShallowGitResolution};
pub(crate) use git::{Checkout, check_fetchgit_rev, fetch_fixed as fetch_git_fixed};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use lock::downloaded::check_lock as check_downloaded_lock;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use lock::{
    FetchedFlake, FlakeLocker, LockChange, LockOutcome, LockTarget, Prefetched, fetch_flake,
    kept::{KeptSource, ReferenceCache, RemoteFlake, fetch_flake_with},
    locked_flake_url, prefetch_flake,
    reference::reference_parameters,
};
pub use locked::{LockedFetchPolicy, LockedFetches};
pub(crate) use notice::{evaluation_text, inputs_text};
pub use substitute::MissingPaths;

/// Uncompressed NARs for every non-root node of a pinned v7 flake lock,
/// downloaded through a caller-supplied transport and checked against each
/// node's `narHash`.
pub struct FetchedSources {
    lock: String,
    downloads: usize,
    // Each distinct input with the narHash it matched.
    nars: Vec<PinnedArchive>,
    labels: BTreeMap<String, usize>,
    git: BTreeMap<String, GitSourceInfo>,
    // Labels without an archive, each with the reason.
    unavailable: BTreeMap<String, String>,
    // The unavailable labels whose server sent something unusable.
    unusable: BTreeSet<String>,
}

/// The locked metadata Nix's git fetcher puts in a `git` input's
/// `sourceInfo`. A download checks `last_modified` and `rev_count` against
/// the fetched commit. A hit takes them from the lock, as Nix does for a
/// store path it already has, but only if the cache held that NAR hash when
/// it was looked up before the fetch's first request. A hash first stored
/// after that, such as another label's download, never counts. Presence is
/// tracked by hash, not by entry: the cache is trusted like the store, and
/// a writer that can publish a matching NAR can always do so before the
/// fetch. Either is `None` when the lock omits it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct GitSourceInfo {
    /// The full commit ID.
    pub rev: String,
    pub shallow: bool,
    pub submodules: bool,
    /// Committer time of `rev`.
    pub last_modified: Option<u64>,
    /// Commits reachable from `rev`, including itself.
    pub rev_count: Option<u64>,
}

impl GitSourceInfo {
    /// The first seven hex digits of `rev`, as `sourceInfo.shortRev`.
    pub fn short_rev(&self) -> &str {
        &self.rev[..7]
    }
}

/// One HTTPS request made while fetching flake inputs.
///
/// Archive downloads are plain GETs. A `git` input adds the smart HTTP
/// requests of Git's protocol version 2: a GET of `info/refs` and POSTs to
/// `git-upload-pack`, each with the headers given here.
#[derive(Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Request<'a> {
    /// An HTTPS URL.
    pub url: &'a str,
    /// Headers to send in addition to the transport's own.
    pub headers: &'a [(&'a str, &'a str)],
    /// The body of a POST, or `None` for a GET.
    pub body: Option<&'a [u8]>,
    /// Where a transport that follows redirects stores the URL that answered.
    /// Git sends the requests after `info/refs` to the repository that
    /// answered it, as `git` does, so without this a server that redirects
    /// one repository path to another refuses them. A transport that leaves
    /// it empty has not been redirected.
    pub final_url: Option<&'a OnceLock<String>>,
    /// Where a transport stores the `Link` headers of the response and of each
    /// redirect before it, one per line, in the order they came. [FlakeLocker]
    /// reads the immutable link of a movable archive there. The NixOS channels
    /// send theirs with a redirect. If a transport leaves this empty, the lock
    /// records the declared URL.
    pub link: Option<&'a OnceLock<String>>,
    /// The only hosts that may get this request, if there is such a limit, as
    /// for a Go module, whose name can be private. A transport that follows
    /// redirects has to refuse any other host before it sends anything there.
    pub hosts: Option<&'a [&'a str]>,
}

/// Leaves out what can have a credential: user info, the values of headers and
/// queries, the body and the server's links.
impl std::fmt::Debug for Request<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let headers: Vec<_> = self.headers.iter().map(|(name, _)| name).collect();
        let final_url = self.final_url.and_then(OnceLock::get);
        f.debug_struct("Request")
            .field("url", &redact::url(self.url))
            .field("headers", &headers)
            .field("final_url", &final_url.map(|url| redact::url(url)))
            .field("hosts", &self.hosts)
            .finish_non_exhaustive()
    }
}

impl FetchedSources {
    /// Download and unpack each locked input once, then serialize it as a NAR
    /// and compare it with the lock's `narHash` before returning anything.
    /// Labels whose pins are identical share one download. Supply a trusted
    /// SHA-256 of the exact lock text.
    ///
    /// `fetch` receives an HTTPS URL. Set timeouts, send no credentials and
    /// restrict redirects to trusted origins. Supports `github`, `gitlab` and
    /// `sourcehut` nodes (on any host), `tarball` nodes and pinned GitHub raw JSON files.
    /// Files have a 64 MiB NAR limit and are never unpacked. Use
    /// [Self::fetch_with] for Git. A nixpkgs store path is only read from a
    /// cache: use [Self::substitute_paths], then [Self::fetch_cached] or
    /// [Self::fetch_with]. Unsupported input types fail before transfer. The first
    /// transport, unpacking or hash failure stops the whole set.
    ///
    /// Each archive is limited to `LargeSource::MAX_NAR` (1 GiB on 64-bit,
    /// 512 MiB on 32-bit) of NAR bytes and 1,000,000 entries,
    /// which fits nixpkgs. With [SourceCache::spool] and
    /// [SourceCache::open_file], a downloaded archive, but no Git or
    /// substituted input, may have `LargeSource::MAX_FILE_NAR` (3 GiB on
    /// 64-bit Linux and macOS). Such an input is not in memory unless
    /// [Self::nar] or [Self::archives] loads it. Without
    /// [SourceCache::open_file], it is downloaded again each time.
    ///
    /// Each transfer is limited to its NAR limit plus a quarter and 1 MiB for
    /// archive overhead. Across all labels the limits are 4 GiB of NAR bytes
    /// (1 GiB on 32-bit targets) and 2,000,000 entries. With [SourceCache::spool],
    /// 64-bit Linux and macOS allow 6 GiB, of which at most 4 GiB in memory. An input over
    /// `LargeSource::MAX_NAR` or 400,000 entries is counted after all others. One with
    /// more than 400,000 entries is then read again from the cache. This method has none:
    /// it downloads such an input twice, and can refuse one that would fit. Use
    /// [Self::fetch_with] for those.
    /// [super::FlakeSources::verify] accepts only 64 MiB in total. Gzip, xz and uncompressed tar archives
    /// are accepted. Linux and macOS also support zstd.
    pub fn fetch<R: Read>(
        lock: &str,
        lock_sha256: [u8; 32],
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        Self::fetch_cached(lock, lock_sha256, &cache::Disabled, fetch)
    }

    /// Like [Self::fetch], first looking for each input by its locked NAR
    /// hash. Verify cache hits under the same aggregate budgets. Only a
    /// missing entry permits a download. Return an error from `fetch` to
    /// enforce offline operation. A verified download can be cached even
    /// when a later input fails.
    pub fn fetch_cached<R: Read>(
        lock: &str,
        lock_sha256: [u8; 32],
        cache: &dyn SourceCache,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        Self::fetch_inner(
            lock,
            lock_sha256,
            cache,
            Accept::ARCHIVES,
            max_files(),
            |request: &Request<'_>| fetch(request.url),
        )
    }

    /// Like [Self::fetch_cached] with a transport that can also send the
    /// headers and POST bodies of [Request], which `git` inputs need.
    ///
    /// A `git` node is fetched from its HTTPS URL with Git's smart HTTP
    /// protocol version 2. The server must allow fetching the locked commit
    /// by ID, as protocol version 2 servers do. It requests only the locked
    /// `rev` and, when the server supports it, only that commit
    /// (`deepen 1`). The tree is serialized as Nix 2.36's git fetcher does: no
    /// `.git` directory, executable bits and symlinks kept, submodules as
    /// empty directories unless `submodules = true` in the lock (in which case
    /// gitlinks are resolved recursively through `.gitmodules` over HTTPS).
    /// The result must match `narHash`. A `dir` selects
    /// only an entrypoint and does not change the archive. A locked
    /// `lastModified` must equal the commit's committer time. A locked
    /// `revCount` is checked against the commit history, fetched with
    /// `filter tree:0` when the server supports it, limited to 128 MiB and
    /// 2,000,000 objects. See [locked_inputs::fetch_pins] for the git
    /// attributes that are rejected. SHA-256 repositories, protocol version
    /// 0 servers and thin packs are unsupported.
    ///
    /// Send each request's headers and body unchanged, decode any
    /// `Content-Encoding`, and fail on a non-success status. The other
    /// transport requirements of [Self::fetch] apply.
    pub fn fetch_with<R: Read>(
        lock: &str,
        lock_sha256: [u8; 32],
        cache: &dyn SourceCache,
        send: impl FnMut(&Request<'_>) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        Self::fetch_inner(lock, lock_sha256, cache, Accept::GIT, max_files(), send)
    }

    /// Like [Self::fetch_with], but keep going past an input that cannot be
    /// had: its type or URL is unsupported, its transfer fails, a Git server
    /// refuses it, or it is over a size limit. [Self::unavailable] lists each
    /// with the reason, and evaluating these sources fails with that reason
    /// once it needs one of them. `builtins.tryEval` does not catch the
    /// failure. An input that evaluation never reads can thus be missing, as
    /// in Nix, which fetches an input only when something reads it.
    ///
    /// Nothing unverified is accepted. A malformed lock, an archive that does
    /// not match its `narHash`, a malformed archive and a cache failure still
    /// stop the whole set, whether or not evaluation would use the input.
    ///
    /// All inputs share a size and an entry limit, and one that fails counts
    /// toward both. An input over a limit spends all that it was allowed, as
    /// does an xz archive that uses something unsupported. Any other one spends
    /// the bytes received before it failed, or what they unpacked to if that
    /// is more. Once a shared limit is used up, no other input is requested.
    /// Cached inputs are read before the first request.
    ///
    /// A damaged cache entry ([SourceCache::damaged]) is fetched again and
    /// replaced. If that fails for any reason, so does this call.
    ///
    /// The `flake.nix` of an unavailable flake cannot be compared with the
    /// lock, so evaluation also refuses any input locked below it. Every input
    /// that evaluation can read has passed the same checks as after
    /// [Self::fetch_with].
    /// [Self::archives] leaves unavailable inputs out, so
    /// [super::FlakeSources::verify] rejects an incomplete set.
    pub fn fetch_available<R: Read>(
        lock: &str,
        lock_sha256: [u8; 32],
        cache: &dyn SourceCache,
        send: impl FnMut(&Request<'_>) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        Self::fetch_inner(
            lock,
            lock_sha256,
            cache,
            Accept::AVAILABLE,
            max_files(),
            send,
        )
    }

    /// [Self::fetch_available], for an evaluation that gets `replaced` as
    /// `overridden_inputs` and `accept_replaced`.
    pub(crate) fn fetch_available_with<R: Read>(
        lock: &str,
        cache: &dyn SourceCache,
        replaced: (&[String], bool),
        send: impl FnMut(&Request<'_>) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        let accept = Accept {
            replaced,
            ..Accept::AVAILABLE
        };
        let digest = Sha256::digest(lock).into();
        Self::fetch_inner(lock, digest, cache, accept, max_files(), send)
    }

    /// Why each input without an archive is unavailable, by node label.
    /// Empty except after [Self::fetch_available]. A reason is safe to print, but a
    /// label is as the lock has it.
    pub fn unavailable(&self) -> &BTreeMap<String, String> {
        &self.unavailable
    }

    /// Warnings to print, without the `warning: ` prefix, by node label: one
    /// for each unavailable input whose response is no known archive or is
    /// over a size or entry limit. An input that is unavailable for another
    /// reason, such as a failed transfer, has none.
    ///
    /// Each says that the input was not needed, so print them only after an
    /// evaluation of these sources succeeded. One that needs such an input
    /// fails, and its error gives the reason. The text holds no credentials
    /// or control characters.
    pub fn warnings(&self) -> BTreeMap<&str, String> {
        self.unusable
            .iter()
            .map(|label| {
                let warning = notice::skipped(label, &self.unavailable[label]);
                (label.as_str(), warning)
            })
            .collect()
    }

    /// The `sourceInfo` metadata of a fetched `git` node, or `None` for
    /// other node types.
    pub fn git_source_info(&self, label: &str) -> Option<&GitSourceInfo> {
        self.git.get(label)
    }

    fn fetch_inner<R: Read>(
        lock: &str,
        lock_sha256: [u8; 32],
        cache: &dyn SourceCache,
        accept: Accept<'_>,
        mut files: usize,
        mut send: impl FnMut(&Request<'_>) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        let (pins, mut unavailable) = authenticated_pins(
            lock,
            lock_sha256,
            accept.unavailable.then_some(accept.replaced),
        )?;
        // Group labels by the exact download and expected hash.
        // Cache-only keys sort ahead of downloads. A miss or damaged entry
        // there must fail before any transport call can populate it.
        let mut unique = BTreeMap::new();
        let mut infos = BTreeMap::new();
        for (label, pin) in &pins {
            if let Location::Git {
                rev,
                shallow,
                submodules,
                last_modified,
                rev_count,
                ..
            } = &pin.location
            {
                if !accept.git {
                    return Err(BuildError::Unsupported(format!(
                        "source node {label:?}: git inputs need FetchedSources::fetch_with"
                    )));
                }
                infos.insert(
                    label.clone(),
                    GitSourceInfo {
                        rev: rev.clone(),
                        shallow: *shallow,
                        submodules: *submodules,
                        last_modified: *last_modified,
                        rev_count: *rev_count,
                    },
                );
            }
            unique
                .entry((
                    download_key(label, pin)?,
                    pin.nar_hash.as_str(),
                    matches!(pin.location, Location::File { .. } | Location::EmptyFile),
                ))
                .or_insert_with(|| (pin, Vec::new()))
                .1
                .push(label);
        }
        let all = match spool(cache) {
            Some(_) => accept.nar_bytes,
            None => accept.nar_bytes.min(accept.in_memory),
        };
        let mut budget = Budget::with_ordinary(all, accept.entries, accept.ordinary);
        budget.ordinary_entries = accept.ordinary_entries;
        // What may still be read into memory. Each archive that stays there is counted
        // once, also one that waits in `large`.
        let mut memory = accept.in_memory;
        let mut large: Vec<(PinnedArchive, _, _, _, _)> = Vec::new();
        let mut downloads = 0;
        let mut nars = Vec::with_capacity(unique.len());
        let mut labels = BTreeMap::new();
        // A cache hit skips a git pin's lastModified and revCount checks.
        // Allow that only for an entry present before this fetch's first
        // request, so that a NAR this call stores for another label cannot
        // stand in for the checks. Record presence only: each reader is
        // opened again when its group is processed, one at a time.
        let mut groups = Vec::with_capacity(unique.len());
        for (key, (pin, shared)) in unique {
            let (present, size) = match cache::open(cache, key.1, key.2, 0) {
                Ok(entry) => (entry.is_some(), entry.map_or(0, |entry| entry.file_size())),
                Err(err) if cache::is_damage(&err) => (true, 0),
                Err(err) => return Err(err.into()),
            };
            let absent = claims_metadata(&pin.location) && !present;
            // Its share of what may be read for large inputs, so that no download
            // takes that away.
            let held = if stays_in_file(&pin.location, cache) {
                budget.hold(size)
            } else {
                0
            };
            let order = (budget.is_large_size(size), !present);
            groups.push((key, pin, shared, absent, held, order));
        }
        // Cached inputs come first, so no download that fails can use up the
        // limits they need. A large one comes last: the others must not have less
        // room because it is in the cache. The order is otherwise unchanged.
        groups.sort_by_key(|(.., order)| *order);
        // A damaged entry is a miss, so its input is fetched after all others.
        // The last field is the text that names such an entry.
        let mut groups: VecDeque<_> = groups
            .into_iter()
            .map(|(key, pin, shared, absent, held, _)| (key, pin, shared, absent, held, None))
            .collect();
        // Inputs with more entries than an ordinary one, by their first label: whether
        // each was cached, and whether a server answered. That they are large shows only
        // when they are read. They then take nothing from the others, wait until those
        // are done, and are read from the cache for what is left.
        let mut waited = BTreeMap::new();
        // Hashes that this call replaced. Their entries passed all checks here.
        let mut replaced = BTreeSet::new();
        // Bytes of the current group's responses.
        let received = Cell::new(0);
        // Whether a server answered any of the group's requests.
        let answered = Cell::new(false);
        let mut unusable = BTreeSet::new();
        // An input whose connection broke off after it had used up a part of the limits.
        let mut broken = None;
        let mut send = |request: &Request<'_>| {
            let inner = send(request)?;
            answered.set(true);
            Ok(Received {
                inner,
                bytes: &received,
            })
        };
        let task = Task::counted("fetching flake inputs", groups.len() as u64);
        while let Some((key, pin, shared, absent, held, damaged)) = groups.pop_front() {
            budget.give_back(held);
            let (ref url, nar_hash, file) = key;
            task.message(shared[0]);
            let copies = shared.len();
            let kind = match pin.location {
                Location::Git { .. } => "a Git input",
                Location::CachedPath => "a substituted input",
                Location::File { .. } | Location::EmptyFile => FILE,
                _ => "one input",
            };
            let in_file = stays_in_file(&pin.location, cache);
            // A group present at the start that has since gone is downloaded.
            // So is a damaged one, which must not be read twice, unless another
            // group has replaced the entry since.
            let refetch = damaged.is_some()
                && (!replaced.contains(nar_hash) || claims_metadata(&pin.location));
            let cached = if absent || refetch {
                None
            } else {
                match with_room(&mut nars, &mut files, &mut memory, |files, memory| {
                    // Without room in memory, use one more file than usual.
                    let most = match files {
                        0 if has_descriptors() => memory,
                        0 => usize::MAX,
                        _ => 0,
                    };
                    cache::open(cache, nar_hash, file, most)
                }) {
                    Ok(entry) => entry.map(Ok),
                    Err(BuildError::Io(err)) if cache::is_damage(&err) => {
                        Some(Err(cache::damage(shared[0], &err)))
                    }
                    Err(err) => return Err(err),
                }
            };
            // The entry can have changed since the inputs were put in order. Only one
            // that is large now has the room of a cached large input.
            let size = match &cached {
                Some(Ok(entry)) => entry.file_size(),
                _ => 0,
            };
            let (limits, most) = if in_file {
                let limits = if budget.is_large_size(size) {
                    budget.cached_limits(copies)
                } else {
                    budget.file_limits(copies)
                };
                (limits, LargeSource::MAX_FILE_NAR)
            } else {
                let mut limits = budget.limits(copies);
                if !cached.as_ref().is_some_and(is_file) {
                    limits.nar_bytes = limits.nar_bytes.min(memory);
                }
                (limits, if file { MAX_FILE } else { LargeSource::MAX_NAR })
            };
            // The limit for all inputs that an error names, for one that is read into what
            // is left in memory.
            let named = |limits: TarballLimits, memory| {
                if limits.nar_bytes == memory && memory < all {
                    accept.in_memory
                } else {
                    all
                }
            };
            let mut of_all = match in_file {
                true => all,
                false => named(limits, memory),
            };
            // What the input costs the others if it is refused, and what it may read.
            let waits = waited.contains_key(shared[0]);
            let share = if waits {
                let entries = budget.cached_limits(copies).entries;
                TarballLimits { entries, ..limits }
            } else {
                limits
            };
            let limits = budget.read_limits(share, copies, cached.is_some());
            // Without [SourceCache::open_file] an entry comes as a stream, which
            // is read into memory. One that is too large for that is a miss, but not one
            // that only has no room beside the others: a download would have none either.
            let stream = in_file && matches!(cached, Some(Ok(cache::Cached::Reader(_))));
            let cached = cached
                .map(|cached| {
                    let mut limits = limits;
                    let mut of_all = of_all;
                    if stream {
                        let ordinary = limits.nar_bytes.min(accept.ordinary);
                        limits.nar_bytes = ordinary.min(memory);
                        // If the total allows no more than the memory, name the total.
                        if memory < ordinary {
                            of_all = named(limits, memory);
                        }
                    }
                    cached
                        .and_then(|cached| cache::verify(cached, nar_hash, limits, shared[0], file))
                        .map_err(|err| err.naming_limits(kind, most, of_all))
                })
                .filter(|found| {
                    if !stream || !found.as_ref().is_err_and(Failure::is_limit) {
                        return true;
                    }
                    let entry = cache::open(cache, nar_hash, file, 0).ok().flatten();
                    let size = entry.map_or(0, |entry| entry.file_size());
                    size > memory && size <= accept.ordinary
                });
            let hit = cached.is_some();
            received.set(0);
            answered.set(false);
            // What a failure below cost beyond the bytes received.
            let mut work = Work::default();
            // Whether a download is stored, and in a file.
            let mut spooled = None;
            // The size of a large input that the cache has no room for.
            let mut unstored = None;
            let found = if let Some(found) = cached {
                found
            } else if let Err(err) = check_room(share, shared[0]) {
                Err(err)
            } else {
                match &pin.location {
                    // The lock can only pin the known contents.
                    Location::EmptyFile => limits
                        .pin_file(b"", nar_hash)
                        .map(|pinned| (pinned, 1))
                        .map_err(|err| {
                            Failure::archive(&err, format!("source node {:?}: {err}", shared[0]))
                        }),
                    Location::Git {
                        url,
                        rev,
                        submodules,
                        last_modified,
                        rev_count,
                        ..
                    } => {
                        if let Some(path) = url.strip_prefix("file://") {
                            if *submodules {
                                Err(BuildError::Unsupported(format!(
                                    "source node {:?}: git+file submodules are unsupported",
                                    shared[0]
                                ))
                                .into())
                            } else {
                                read_local_git(
                                    path,
                                    rev,
                                    *last_modified,
                                    *rev_count,
                                    nar_hash,
                                    limits,
                                    shared[0],
                                )
                            }
                        } else {
                            make_room(&mut nars, &mut files, &mut memory, TRANSPORT_HEADROOM)?;
                            let limits = within(limits, memory);
                            of_all = named(limits, memory);
                            git::download_counted(
                                &mut send,
                                &git::Pin {
                                    url,
                                    rev,
                                    submodules: *submodules,
                                    last_modified: *last_modified,
                                    rev_count: *rev_count,
                                },
                                nar_hash,
                                limits,
                                shared[0],
                                &mut work,
                            )
                        }
                    }
                    _ => match url {
                        Some(url) => {
                            make_room(&mut nars, &mut files, &mut memory, TRANSPORT_HEADROOM)?;
                            if file {
                                let limits = within(limits, memory);
                                of_all = named(limits, memory);
                                download_file(&mut send, url, nar_hash, limits, shared[0])
                            } else {
                                download(
                                    &mut send, url, nar_hash, limits, shared[0], cache, &mut work,
                                )
                            }
                        }
                        None => Err(BuildError::Unsupported(format!(
                            "source node {:?}: verified source missing from cache",
                            shared[0]
                        ))
                        .into()),
                    },
                }
                .map_err(|err| err.naming_limits(kind, most, of_all))
            };
            let found = match found {
                // It was read into what is only reserved, which large inputs may use.
                Ok((archive, count)) if !budget.is_large(&archive) && count > share.entries => {
                    let cached = if hit { "cached " } else { "" };
                    let label = shared[0];
                    let text = format!("{cached}source node {label:?}: NAR exceeds entry limit");
                    Err(Failure::limit(BuildError::Invalid(text)).naming_limits(kind, most, of_all))
                }
                found => found,
            };
            let stores = !hit && found.is_ok();
            let found = match found {
                Ok(input) if stores => {
                    #[cfg(test)]
                    peak::note(
                        &nars,
                        large.iter().map(|(archive, ..)| archive),
                        &input.0,
                        in_file,
                    );
                    // It is in memory too while others are read into it.
                    let held = in_memory(&input.0).min(memory);
                    memory -= held;
                    let stored = with_room(&mut nars, &mut files, &mut memory, |_, _| {
                        store(cache, nar_hash, &input.0)
                    });
                    memory += held;
                    match stored {
                        Ok(file) => {
                            spooled = Some(file);
                            Ok(input)
                        }
                        Err(err) => {
                            let err = Failure::from(err);
                            Err(match &damaged {
                                Some(place) => {
                                    let note = format!("{place} is damaged and was not replaced");
                                    return Err(err.with_note(&note).into());
                                }
                                // As if it had not fitted while it was unpacked.
                                None if budget.is_large(&input.0) => {
                                    unstored = Some(Work {
                                        bytes: input.0.nar_size(),
                                        entries: input.1,
                                    });
                                    err.full_disk_as_limit()
                                }
                                None => err,
                            })
                        }
                    }
                }
                found => found,
            };
            let input = match found {
                Ok(input) => input,
                Err(err) if hit && err.is_damaged() && damaged.is_none() => {
                    let place = cache::place(cache, nar_hash);
                    let substituted = matches!(pin.location, Location::CachedPath);
                    cache::report(cache, nar_hash, shared[0], &place, substituted);
                    if substituted {
                        let note = format!("{place} is damaged. {REPAIR}");
                        return Err(err.with_note(&note).into());
                    }
                    groups.push_back((key, pin, shared, absent, 0, Some(place)));
                    continue;
                }
                // Something is wrong here, so this is not just an input that cannot
                // be had, also if nothing needs it.
                Err(err) if damaged.is_some() => {
                    let place = damaged.as_deref().unwrap_or_default();
                    let note = damaged_note(place, &err);
                    return Err(err.with_note(&note).into());
                }
                Err(mut err) => {
                    if let Some(label) = broken
                        && err.is_limit()
                        && unstored.is_none()
                        && share.nar_bytes < most
                    {
                        err = err.with_note(&format!(
                            "the connection for source node {label:?} broke off, and what was \
                             unpacked of it counts for all inputs, so trying again can help"
                        ));
                    }
                    // The disk had room for every ordinary input. Go on without
                    // this one, as if large inputs were not accepted.
                    if in_file && !stores && budget.is_large_work(work, received.get()) {
                        err = err.full_disk_as_limit();
                    }
                    let reason = match err.reason() {
                        Some(reason) if accept.unavailable => reason,
                        _ => return Err(err.into()),
                    };
                    if waits {
                        // Only large inputs are left, and this one takes nothing from them.
                    } else if let Some(size) = unstored {
                        budget.waste_read(share, size, received.get());
                    } else if err.is_limit() {
                        budget.waste_limits(allowance(share, file), received.get());
                    } else {
                        budget.waste_read(share, work, received.get());
                        if matches!(err.error(), BuildError::Fetch { .. })
                            && work.bytes > received.get()
                        {
                            broken = Some(shared[0]);
                        }
                    }
                    // An unsupported Git feature is not a bad response.
                    let bad = err.is_limit()
                        || (err.is_unsupported() && !matches!(pin.location, Location::Git { .. }));
                    // One that waited is read from the cache now, after a download.
                    let before = waited.get(shared[0]).is_some_and(|(_, answered)| *answered);
                    if bad && (answered.get() || before) {
                        unusable.extend(shared.iter().map(|label| (*label).to_owned()));
                    }
                    for label in shared {
                        infos.remove(label);
                        unavailable.insert(label.to_owned(), reason.clone());
                    }
                    task.advance(1);
                    continue;
                }
            };
            let (archive, count) = if let Some(spooled) = spooled {
                if damaged.is_some() {
                    replaced.insert(nar_hash);
                }
                downloads += usize::from(pin.location != Location::EmptyFile);
                if spooled {
                    // The archive reads the file that the cache now has too.
                    let (mut archive, count) = input;
                    if files == 0 && archive.nar_size() <= memory {
                        release(&mut archive)?;
                    }
                    (archive, count)
                } else if files > 0 || (in_memory(&input.0) > memory && has_descriptors()) {
                    reopen(cache, nar_hash, limits, file).unwrap_or(input)
                } else {
                    input
                }
            } else {
                input
            };
            // An archive that is dropped below closes its file again.
            let open = usize::from(!archive.is_resident());
            let held = in_memory(&archive);
            #[cfg(test)]
            peak::note(
                &nars,
                large.iter().map(|(archive, ..)| archive),
                &archive,
                !hit && in_file,
            );
            // Nor can a download keep its file if no more may be open. Few are so large
            // that they must.
            let too_many = spooled == Some(true)
                && open > 0
                && files == 0
                && archive.nar_size() <= accept.ordinary
                && !has_descriptors();
            let fits = held <= memory && !too_many;
            if fits && budget.is_large(&archive) {
                if !waits && !budget.is_large_size(archive.nar_size()) {
                    if !hit {
                        budget.downloaded_large(count);
                    }
                    waited.insert(shared[0], (hit, answered.get()));
                    groups.push_back((key, pin, shared, false, 0, None));
                    continue;
                }
                let (hit, answered) = match waited.get(shared[0]) {
                    Some(first) => *first,
                    None => (hit, answered.get()),
                };
                budget.reserve(&archive, copies);
                files = files.saturating_sub(open);
                memory -= held;
                large.push((archive, shared, hit, answered, (kind, most)));
                task.advance(1);
                continue;
            }
            if !fits || !budget.keep(&archive, count, copies) {
                let err = if fits {
                    too_much(&archive, shared[0], kind, (most, all), "")
                } else {
                    too_much(
                        &archive,
                        shared[0],
                        kind,
                        (most, accept.in_memory),
                        " in memory",
                    )
                };
                let reason = match err.reason() {
                    Some(reason) if accept.unavailable => reason,
                    _ => return Err(err.into()),
                };
                if !waits {
                    budget.waste(Work {
                        bytes: archive.nar_size(),
                        entries: count.min(share.entries),
                    });
                }
                for label in shared {
                    if answered.get() {
                        unusable.insert(label.to_owned());
                    }
                    infos.remove(label);
                    unavailable.insert(label.to_owned(), reason.clone());
                }
                task.advance(1);
                continue;
            }
            for label in shared {
                labels.insert(label.to_owned(), nars.len());
            }
            files = files.saturating_sub(open);
            memory -= held;
            nars.push(archive);
            task.advance(1);
        }
        budget.settle();
        // A download must not replace what an earlier fetch used.
        large.sort_by_key(|(_, _, hit, ..)| !hit);
        for (archive, shared, _, answered, (kind, most)) in large {
            if budget.admit(&archive, shared.len()) {
                for label in shared {
                    labels.insert(label.to_owned(), nars.len());
                }
                nars.push(archive);
                continue;
            }
            let err = too_much(&archive, shared[0], kind, (most, all), "");
            let reason = match err.reason() {
                Some(reason) if accept.unavailable => reason,
                _ => return Err(err.into()),
            };
            for label in shared {
                if answered {
                    unusable.insert(label.to_owned());
                }
                infos.remove(label);
                unavailable.insert(label.to_owned(), reason.clone());
            }
        }
        task.finish();
        Ok(Self {
            lock: lock.to_owned(),
            downloads,
            nars,
            labels,
            git: infos,
            unavailable,
            unusable,
        })
    }

    /// The lock these sources were fetched for, as authenticated by [Self::fetch].
    pub fn lock(&self) -> &str {
        &self.lock
    }

    /// One NAR per non-root node label, as expected by
    /// [super::FlakeSources::verify]. Shared pins share resident bytes. An
    /// input read from [SourceCache::open_file] is read and checked again.
    pub fn archives(&self) -> Result<BTreeMap<String, Cow<'_, [u8]>>, BuildError> {
        self.labels
            .iter()
            .map(|(label, index)| Ok((label.clone(), self.nars[*index].nar()?)))
            .collect()
    }

    /// Every non-root node label with a fetched archive, in order.
    pub fn labels(&self) -> impl Iterator<Item = &str> {
        self.labels.keys().map(String::as_str)
    }

    /// Index a complete, verified input archive for direct evaluation
    /// (for example, a pinned nixpkgs tree). This does not select a flake
    /// subdirectory. The root and unknown labels have no fetched archive.
    /// As in [Self::closure], indexing enforces the evaluation link budget.
    pub fn source(&self, label: &str) -> Result<LargeSource<'_>, BuildError> {
        let index = self
            .labels
            .get(label)
            .ok_or_else(|| match self.unavailable.get(label) {
                Some(reason) => BuildError::Unsupported(format!(
                    "source node {label:?} is unavailable: {reason}"
                )),
                None => BuildError::Invalid(format!("missing source node {label:?}")),
            })?;
        self.nars[*index]
            .index()
            .map_err(|err| BuildError::Invalid(format!("source node {label:?}: {err}")))
    }

    /// The verified NAR of one node label. See [Self::archives].
    pub fn nar(&self, label: &str) -> Result<Option<Cow<'_, [u8]>>, BuildError> {
        self.labels
            .get(label)
            .map(|index| self.nars[*index].nar().map_err(BuildError::Io))
            .transpose()
    }

    /// Number of distinct downloads, excluding cache hits.
    pub fn downloads(&self) -> usize {
        self.downloads
    }

    // The archive of each label that evaluation may use. An input locked
    // below an unavailable one is left out: no declaration that leads to it
    // was compared with the lock.
    fn usable(&self) -> Result<BTreeMap<&str, usize>, BuildError> {
        let withheld = if self.unavailable.is_empty() {
            BTreeMap::new()
        } else {
            locked_inputs::withheld(&self.lock, &self.unavailable)
                .map_err(|err| lock_error(&self.lock, err))?
        };
        let labels = self.labels.iter();
        Ok(labels
            .filter(|(label, _)| !withheld.contains_key(*label))
            .map(|(label, index)| (label.as_str(), *index))
            .collect())
    }

    /// The archives of fetched flake input trees that `closure` uses directly as
    /// derivation sources (excluding entries already exported in
    /// `closure.generated_sources`), keyed by original store path.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn plan_sources(
        &self,
        closure: &jdix_nix_eval::verified::FlakeClosure,
    ) -> Result<BTreeMap<String, super::SourceNar<'_>>, BuildError> {
        if self.nars.is_empty() || closure.sources.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut unique = Vec::with_capacity(self.nars.len());
        let mut seen = vec![false; self.nars.len()];
        for (label, index) in self.usable()? {
            if !std::mem::replace(&mut seen[index], true) {
                unique.push((index, self.source(label)?));
            }
        }
        let mut sources = BTreeMap::new();
        for path in &closure.sources {
            if closure.generated_sources.contains_key(path)
                || closure.derivations.contains_key(path)
                || closure.source_derivations.contains_key(path)
                || closure.generated_texts.contains_key(path)
            {
                continue;
            }
            let name = &crate::derivation::store::store_name(path)?[33..];
            for &(index, ref source) in &unique {
                if source.named_source_path(name)? == *path {
                    sources.insert(path.clone(), super::SourceNar::input(&self.nars[index]));
                    break;
                }
            }
        }
        Ok(sources)
    }
}

type Pins = BTreeMap<String, FetchPin>;

// Check the lock's digest, then list the pin of every non-root node. With
// `set_aside`, also list why each unsupported node has none. Else it is an error.
fn authenticated_pins(
    lock: &str,
    lock_sha256: [u8; 32],
    set_aside: Option<(&[String], bool)>,
) -> Result<(Pins, BTreeMap<String, String>), BuildError> {
    super::check_lock_size(lock.len())?;
    if Sha256::digest(lock)[..] != lock_sha256 {
        return Err(BuildError::Invalid("flake.lock digest mismatch".into()));
    }
    let Some((overridden, accept_replaced)) = set_aside else {
        let pins = locked_inputs::fetch_pins(lock).map_err(|err| lock_error(lock, err))?;
        return Ok((pins, BTreeMap::new()));
    };
    let found = locked_inputs::fetch_available_pins_with(lock, overridden, accept_replaced)
        .map_err(|err| lock_error(lock, err))?;
    let reasons = found.unavailable.into_iter();
    let reasons = reasons.map(|(label, err)| (label, printable::printable_text(&err.to_string())));
    Ok((found.pins, reasons.collect()))
}

// A response that adds the bytes read from it to `bytes`.
struct Received<'a, R> {
    inner: R,
    bytes: &'a Cell<usize>,
}

impl<R: Read> Read for Received<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.bytes.set(self.bytes.get().saturating_add(read));
        Ok(read)
    }
}

// What a fetch accepts besides archives it can download and verify.
#[derive(Clone, Copy)]
struct Accept<'a> {
    /// `git` nodes, which need a transport that can POST.
    git: bool,
    /// Record an input that cannot be had instead of failing the set.
    unavailable: bool,
    /// What evaluation will get as `overridden_inputs` and `accept_replaced`. An input
    /// that it cannot use then is unavailable.
    replaced: (&'a [String], bool),
    /// The NAR bytes of all inputs together, if the cache has a [SourceCache::spool].
    nar_bytes: usize,
    /// The NAR bytes of all inputs in memory together.
    in_memory: usize,
    /// The entries of all inputs together.
    entries: usize,
    /// The NAR bytes of an input that can be in memory.
    ordinary: usize,
    /// The entries of an input that is read in order. One with more waits for the others.
    ordinary_entries: usize,
}

impl Accept<'_> {
    const ARCHIVES: Self = Self {
        git: false,
        unavailable: false,
        replaced: (&[], false),
        nar_bytes: MAX_FILE_NAR_BYTES,
        in_memory: MAX_NAR_BYTES,
        entries: MAX_ENTRIES,
        ordinary: LargeSource::MAX_NAR,
        ordinary_entries: budget::ORDINARY_ENTRIES,
    };
    const GIT: Self = Self {
        git: true,
        unavailable: false,
        replaced: (&[], false),
        nar_bytes: MAX_FILE_NAR_BYTES,
        in_memory: MAX_NAR_BYTES,
        entries: MAX_ENTRIES,
        ordinary: LargeSource::MAX_NAR,
        ordinary_entries: budget::ORDINARY_ENTRIES,
    };
    const AVAILABLE: Self = Self {
        git: true,
        unavailable: true,
        replaced: (&[], false),
        nar_bytes: MAX_FILE_NAR_BYTES,
        in_memory: MAX_NAR_BYTES,
        entries: MAX_ENTRIES,
        ordinary: LargeSource::MAX_NAR,
        ordinary_entries: budget::ORDINARY_ENTRIES,
    };
}

/// What is wrong with `lock`, and with which of its inputs.
pub(super) fn lock_message(lock: &str, err: &locked_inputs::Error) -> String {
    let (label, reason) = node_and_reason(err);
    let Some(label) = label else {
        return format!("flake.lock: {reason}");
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let input =
        lock::downloaded::input_name(&serde_json::from_str(lock).unwrap_or_default(), label);
    // Elsewhere nothing here reads the inputs of a lock.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let input = {
        let _ = lock;
        format!("node '{label}'")
    };
    format!("flake.lock: {input}: {reason}")
}

// An error of the evaluator has the label of the node, such as `nixpkgs_2`, for which a
// message has a better name. An error without a label is about the whole lock, or its
// reason has the labels.
fn node_and_reason(err: &locked_inputs::Error) -> (Option<&str>, String) {
    use locked_inputs::Error;
    let (label, reason) = match err {
        Error::AtNode { node, error } => (node, error.to_string()),
        Error::UnsupportedSource(node) => (node, "unsupported locked source".to_owned()),
        Error::UnsupportedFeature { node, feature } => {
            (node, format!("unsupported locked source: {feature}"))
        }
        Error::InvalidSource(node) => (node, "invalid locked source".to_owned()),
        Error::Unlocked(node) => (node, "missing narHash or other source pin".to_owned()),
        other => return (None, other.to_string()),
    };
    (Some(label), reason)
}

fn lock_error(lock: &str, err: locked_inputs::Error) -> BuildError {
    let message = lock_message(lock, &err);
    locked_error(message, err)
}

fn locked_error(message: String, err: locked_inputs::Error) -> BuildError {
    match err {
        locked_inputs::Error::UnsupportedSource(_)
        | locked_inputs::Error::UnsupportedFeature { .. } => BuildError::Unsupported(message),
        locked_inputs::Error::AtNode { error, .. }
            if matches!(*error, locked_inputs::Error::UnsupportedType(_)) =>
        {
            BuildError::Unsupported(message)
        }
        _ => BuildError::Invalid(message),
    }
}

// Read one retained archive into memory and close its file, if `memory` has room for one.
fn release_one(nars: &mut [PinnedArchive], memory: &mut usize) -> Result<bool, BuildError> {
    let mut files = nars.iter_mut().rev();
    let Some(archive) =
        files.find(|nar| !nar.is_resident() && fits_in_memory(nar) && nar.nar_size() <= *memory)
    else {
        return Ok(false);
    };
    release(archive)?;
    *memory -= in_memory(archive);
    Ok(true)
}

// The bytes that an archive has in memory.
fn in_memory(archive: &PinnedArchive) -> usize {
    match archive.is_resident() {
        true => archive.nar_size(),
        false => 0,
    }
}

// The limits of an input that is read into memory.
fn within(limits: TarballLimits, memory: usize) -> TarballLimits {
    TarballLimits {
        nar_bytes: limits.nar_bytes.min(memory),
        ..limits
    }
}

// Whether one more file can stay open than [max_files]. Not if nobody knows how many are.
fn has_descriptors() -> bool {
    descriptor_headroom().is_some_and(|free| free > TRANSPORT_HEADROOM)
}

fn is_file(cached: &Result<cache::Cached<'_>, Failure>) -> bool {
    match cached {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Ok(cache::Cached::File(_)) => true,
        _ => false,
    }
}

fn fits_in_memory(archive: &PinnedArchive) -> bool {
    archive.nar_size() <= LargeSource::MAX_NAR
}

// Read an archive into memory and close its file. One that is too large for that
// stays a file. Few of those fit into a lock.
fn release(archive: &mut PinnedArchive) -> Result<(), BuildError> {
    release_up_to(archive, LargeSource::MAX_NAR)
}

fn release_up_to(archive: &mut PinnedArchive, most: usize) -> Result<(), BuildError> {
    if archive.nar_size() > most {
        return Ok(());
    }
    // The same verified bytes, checked again against the pin.
    let limits = TarballLimits {
        nar_bytes: archive.nar_size(),
        entries: archive.entries(),
    };
    let nar = archive.nar()?.into_owned();
    *archive = limits.verify_nar(nar, &archive.nar_hash())?;
    Ok(())
}

// Remaining descriptors under the soft RLIMIT_NOFILE, unless nobody knows how many are open.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn descriptor_headroom() -> Option<usize> {
    #[cfg(test)]
    if let Some(headroom) = tests::HEADROOM.get() {
        return headroom;
    }
    let soft = rustix::process::getrlimit(rustix::process::Resource::Nofile).current;
    let open = match std::fs::read_dir("/dev/fd") {
        Ok(entries) => entries.count().saturating_sub(1),
        Err(err) if cache::exhausted(&err) => return Some(0),
        Err(_) => return None,
    };
    Some(free_descriptors(soft, open))
}

// Without a limit there are enough. The system then has one of its own, and reaching that
// frees some, as reaching any other does.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn free_descriptors(soft: Option<u64>, open: usize) -> usize {
    soft.map_or(usize::MAX, |soft| {
        usize::try_from(soft).unwrap_or(usize::MAX)
    })
    .saturating_sub(open)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn descriptor_headroom() -> Option<usize> {
    None
}

// Before a transport call that cannot be blindly retried, release retained
// cache files while fewer than `needed` descriptors remain free.
fn make_room(
    nars: &mut [PinnedArchive],
    files: &mut usize,
    memory: &mut usize,
    needed: usize,
) -> Result<(), BuildError> {
    while nars.iter().any(|nar| !nar.is_resident())
        && descriptor_headroom().is_some_and(|free| free < needed)
    {
        *files = 0;
        if !release_one(nars, memory)? {
            break;
        }
    }
    Ok(())
}

/// How to replace a damaged entry of the cache.
const REPAIR: &str = "Run this again with network access to replace it, or delete it";

// Why an input whose cached copy is damaged was fetched, for the error `err` of that.
fn damaged_note(place: &str, err: &Failure) -> String {
    match err.error() {
        BuildError::Fetch { .. } => format!("{place} is damaged. {REPAIR}"),
        _ => format!("it was fetched because {place} is damaged"),
    }
}

// Whether a download checks metadata that a cache hit takes from the lock.
fn claims_metadata(location: &Location) -> bool {
    matches!(
        location,
        Location::Git { last_modified, rev_count, .. }
            if last_modified.is_some() || rev_count.is_some()
    )
}

// Run a cache operation. While it fails for lack of descriptors, read a
// retained archive into memory, close its file and stop retaining more.
fn with_room<T>(
    nars: &mut [PinnedArchive],
    files: &mut usize,
    memory: &mut usize,
    mut op: impl FnMut(usize, usize) -> io::Result<T>,
) -> Result<T, BuildError> {
    loop {
        match op(*files, *memory) {
            Err(err) if cache::exhausted(&err) => {
                *files = 0;
                if !release_one(nars, memory)? {
                    return Err(err.into());
                }
            }
            result => return Ok(result?),
        }
    }
}

// Store a verified download. Return whether it is in a temporary file, which the
// archive goes on reading.
fn store(cache: &dyn SourceCache, nar_hash: &str, archive: &PinnedArchive) -> io::Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(file) = archive.nar_file() {
        cache.store_file(nar_hash, file)?;
        return Ok(true);
    }
    cache.store(nar_hash, &archive.nar()?)?;
    Ok(false)
}

// Read a just-stored directory download back from a reopenable cache so it
// need not stay in memory. Keep the verified download if the entry cannot
// be reopened or does not verify.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn reopen(
    cache: &dyn SourceCache,
    nar_hash: &str,
    limits: TarballLimits,
    file: bool,
) -> Option<(PinnedArchive, usize)> {
    if file {
        return None;
    }
    let entry = cache.open_file(nar_hash).ok()??;
    cache::verify(cache::Cached::File(entry), nar_hash, limits, "", false).ok()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn reopen(
    _: &dyn SourceCache,
    _: &str,
    _: TarballLimits,
    _: bool,
) -> Option<(PinnedArchive, usize)> {
    None
}

// Whether an input is never in memory as a whole. Only a downloaded archive goes
// through files, so only that can be a large one.
fn stays_in_file(location: &Location, cache: &dyn SourceCache) -> bool {
    matches!(location, Location::Forge { .. } | Location::Tarball { .. }) && spool(cache).is_some()
}

// Why an input that was read can't be used. The limits are those of one input and of
// all inputs `place`, such as in memory.
fn too_much(
    archive: &PinnedArchive,
    label: &str,
    kind: &str,
    (most, all): (usize, usize),
    place: &str,
) -> Failure {
    Failure::limit(BuildError::Invalid(format!(
        "source node {label:?}: unpacks to {} MiB and {} entries, too much beside the other inputs{place}",
        archive.nar_size() >> 20,
        archive.entries()
    )))
    .naming_limits(kind, most, all)
}

// A plain file, and what it may have.
const FILE: &str = "a file input";
const MAX_FILE: usize = 64 << 20;

// What one input may use. A plain file is one entry.
fn allowance(limits: TarballLimits, file: bool) -> TarballLimits {
    if file {
        TarballLimits {
            nar_bytes: limits.nar_bytes.min(MAX_FILE),
            entries: 1,
        }
    } else {
        limits
    }
}

fn download<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    url: &str,
    nar_hash: &str,
    limits: TarballLimits,
    label: &str,
    cache: &dyn SourceCache,
    work: &mut Work,
) -> Result<(PinnedArchive, usize), Failure> {
    let mut unpacked = TarballWork::default();
    let result = download_unpacking(send, url, nar_hash, limits, label, cache, &mut unpacked);
    // Whatever went wrong, what was unpacked until then counts.
    *work = Work {
        bytes: unpacked.bytes.min(limits.nar_bytes),
        entries: unpacked.entries.min(limits.entries),
    };
    result
}

fn download_unpacking<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    url: &str,
    nar_hash: &str,
    limits: TarballLimits,
    label: &str,
    cache: &dyn SourceCache,
    work: &mut TarballWork,
) -> Result<(PinnedArchive, usize), Failure> {
    // One transfer serves every label sharing the pin.
    let max_transfer = transfer_limit(limits.nar_bytes);
    let spool = spool(cache);
    let archive = send(&get(url))
        .and_then(|r| Download::read_unpacking(r, max_transfer, spool.as_ref(), limits, work))
        .map_err(|source| transfer_error(url, source))?;
    if archive.len() > max_transfer {
        // This is charged all that it was allowed.
        return Err(Failure::limit(BuildError::Invalid(format!(
            "source node {label:?}: download exceeds the remaining budget"
        ))));
    }
    // An xz file can use something unsupported after any amount of data.
    let unpacked = archive
        .finish(Some(nar_hash), work)
        .map_err(|err| Failure::archive(&err, format!("source node {label:?}: {err}")))?;
    let entries = unpacked.archive.entries();
    Ok((unpacked.archive, entries))
}

// A plain file input is small, so it stays in memory.
fn download_file<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    url: &str,
    nar_hash: &str,
    limits: TarballLimits,
    label: &str,
) -> Result<(PinnedArchive, usize), Failure> {
    let max = allowance(limits, true).nar_bytes;
    let mut bytes = Vec::new();
    send(&get(url))
        .and_then(|r| r.take(max as u64 + 1).read_to_end(&mut bytes))
        .map_err(|source| BuildError::fetch(url, source))?;
    if bytes.len() > max {
        return Err(Failure::limit(BuildError::Invalid(format!(
            "source node {label:?}: download exceeds the remaining budget"
        ))));
    }
    let pinned = limits
        .pin_file(&bytes, nar_hash)
        .map_err(|err| Failure::archive(&err, format!("source node {label:?}: {err}")))?;
    Ok((pinned, 1))
}

fn get(url: &str) -> Request<'_> {
    Request {
        url,
        headers: &[],
        body: None,
        final_url: None,
        link: None,
        hosts: None,
    }
}

// Tell a full disk from a failed transfer.
fn transfer_error(url: &str, source: io::Error) -> BuildError {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if jdix_store::source::SpoolError::is_in(&source) {
        return source.into();
    }
    BuildError::fetch(url, source)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
use jdix_store::source::{Download, Spool};

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn spool(cache: &dyn SourceCache) -> Option<Spool> {
    cache.spool()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
type Spool = ();

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn spool(_: &dyn SourceCache) -> Option<Spool> {
    None
}

// Elsewhere every download stays in memory, and is unpacked once it is there.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
struct Download {
    bytes: Vec<u8>,
    limits: TarballLimits,
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl Download {
    fn read_unpacking(
        reader: impl Read,
        max: usize,
        _: Option<&Spool>,
        limits: TarballLimits,
        _: &mut TarballWork,
    ) -> io::Result<Self> {
        let mut bytes = Vec::new();
        reader.take(max as u64 + 1).read_to_end(&mut bytes)?;
        Ok(Self { bytes, limits })
    }

    fn len(&self) -> usize {
        self.bytes.len()
    }

    fn finish(
        self,
        nar_hash: Option<&str>,
        work: &mut TarballWork,
    ) -> io::Result<jdix_store::source::TarballNar> {
        self.limits
            .unpack_tarball(&self.bytes, nar_hash.unwrap_or_default(), work)
    }
}

/// The archive of a commit. Without a `host`, it is on the forge's public one.
fn forge_archive(forge: Forge, host: Option<&str>, owner: &str, repo: &str, rev: &str) -> String {
    match (forge, host) {
        (Forge::Gitlab, host) => format!(
            "https://{}/api/v4/projects/{owner}%2F{repo}/repository/archive.tar.gz?sha={rev}",
            host.unwrap_or("gitlab.com")
        ),
        (Forge::Sourcehut, host) => format!(
            "https://{}/{owner}/{repo}/archive/{rev}.tar.gz",
            host.unwrap_or("git.sr.ht")
        ),
        // GitHub Enterprise serves archives through its REST API.
        (_, Some(host)) => format!("https://{host}/api/v3/repos/{owner}/{repo}/tarball/{rev}"),
        (_, None) => format!("https://github.com/{owner}/{repo}/archive/{rev}.tar.gz"),
    }
}

/// The transport key for a pin. A cache-only or known input has no download URL.
fn download_key(label: &str, pin: &FetchPin) -> Result<Option<String>, BuildError> {
    let key = match &pin.location {
        Location::CachedPath | Location::EmptyFile => return Ok(None),
        Location::Forge {
            forge: forge @ (Forge::Github | Forge::Gitlab | Forge::Sourcehut),
            host,
            owner,
            repo,
            rev,
        } => forge_archive(*forge, host.as_deref(), owner, repo, rev),
        Location::Tarball { url } | Location::File { url } => url.clone(),
        // A grouping key only. Requests go to the repository URL. Labels
        // share a download only when every checked claim is identical, so
        // each label's lastModified and revCount are verified.
        Location::Git {
            url,
            rev,
            shallow,
            submodules,
            last_modified,
            rev_count,
        } => format!(
            "git+{url}?rev={rev}&shallow={shallow}&submodules={submodules}&lastModified={last_modified:?}&revCount={rev_count:?}"
        ),
        // Forge and Location are non-exhaustive.
        _ => {
            return Err(BuildError::Unsupported(format!(
                "source node {label:?}: unsupported location"
            )));
        }
    };
    Ok(Some(key))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_local_git(
    path: &str,
    rev: &str,
    last_modified: Option<u64>,
    rev_count: Option<u64>,
    nar_hash: &str,
    limits: TarballLimits,
    label: &str,
) -> Result<(PinnedArchive, usize), Failure> {
    let commit = git::local::read(
        std::path::Path::new(path),
        git::local::Selector::Rev(rev),
        rev_count.is_some(),
        limits,
        label,
    )?;
    if commit.nar_hash != nar_hash {
        let message = format!(
            "source node {label:?}: NAR hash mismatch: expected {nar_hash}, got {}",
            commit.nar_hash
        );
        jdix_core::checks::refused(&message);
        return Err(BuildError::Invalid(message).into());
    }
    if let Some(locked) = last_modified
        && commit.last_modified != locked
    {
        return Err(BuildError::Invalid(format!(
            "source node {label:?}: lastModified mismatch: locked {locked}, commit has {}",
            commit.last_modified
        ))
        .into());
    }
    if let Some(locked) = rev_count {
        match commit.rev_count {
            Some(count) if count == locked => {}
            Some(count) => {
                return Err(BuildError::Invalid(format!(
                    "source node {label:?}: revCount mismatch: locked {locked}, history has {count}"
                ))
                .into());
            }
            None => {
                return Err(BuildError::Invalid(format!(
                    "source node {label:?}: revCount mismatch: locked {locked}, repository is shallow"
                )).into());
            }
        }
    }
    Ok((commit.archive, commit.entries))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[allow(clippy::too_many_arguments)]
fn read_local_git(
    _path: &str,
    _rev: &str,
    _last_modified: Option<u64>,
    _rev_count: Option<u64>,
    _nar_hash: &str,
    _limits: TarballLimits,
    label: &str,
) -> Result<(PinnedArchive, usize), Failure> {
    Err(BuildError::Unsupported(format!(
        "source node {label:?}: git+file inputs are not supported on this platform"
    ))
    .into())
}

#[cfg(test)]
mod tests;

// The most that archives had in memory at once, counted from the archives themselves.
#[cfg(test)]
mod peak {
    use super::{Cell, PinnedArchive, in_memory};

    /// What must keep to the limit, and what there was in all. The difference is a small
    /// download, which can be in memory for a moment before it is a file or is refused.
    #[derive(Clone, Copy, Debug, Default)]
    pub(super) struct Peak {
        pub limited: usize,
        pub all: usize,
    }

    thread_local! {
        static PEAK: Cell<Peak> = const { Cell::new(Peak { limited: 0, all: 0 }) };
    }

    pub(super) fn note<'a>(
        nars: &'a [PinnedArchive],
        large: impl Iterator<Item = &'a PinnedArchive>,
        current: &PinnedArchive,
        downloaded: bool,
    ) {
        let others = nars.iter().chain(large).map(in_memory).sum::<usize>();
        let all = others + in_memory(current);
        let limited = if downloaded { others } else { all };
        let peak = PEAK.get();
        PEAK.set(Peak {
            limited: peak.limited.max(limited),
            all: peak.all.max(all),
        });
    }

    pub(super) fn take() -> Peak {
        PEAK.take()
    }
}
