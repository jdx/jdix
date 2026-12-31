//! Reuse an earlier evaluation of a local flake when nothing it read changed.
//!
//! A traced evaluation ([LocalFlake::resolve_installable_traced]) records
//! every path of the snapshot it looked up, listed or copied, whether it
//! exposed the identity of the whole snapshot (its store path or
//! `narHash`), which depends on every tracked file, and whether it saw Git
//! metadata or the tree's modification time, or that there is none. [ActivationCache::store] saves that trace with the result
//! and a stat fingerprint and SHA-256 for each file it read.
//! [ActivationCache::lookup] compares the host tree with the trace without
//! taking a snapshot, fetching inputs or starting the evaluator. It
//! rehashes only the files whose fingerprint changed.
//!
//! The native evaluator is pure: `builtins.getEnv` returns an empty string,
//! `currentTime` and `currentSystem` are absent and unlocked fetches fail.
//! So the result depends only on the snapshot, its lock (and through it the
//! locked inputs), the selection, the system, the closure profile, the
//! Git metadata or modification time and the evaluator build, which the
//! cache compares. Evaluations that read derivation outputs (import from
//! derivation) are not cached, nor are those with a lock override, which
//! the files on the host do not show.
//!
//! An evaluation can also fetch sources that it pins itself. The pin does
//! not cover all that it sees: no hash holds a tarball's `lastModified`, and
//! a GitHub commit without `narHash` is trusted as it was first downloaded.
//! A caller that goes on to build also needs the fetched trees. So an entry
//! keeps each request with the NAR hash and time of its answer, and
//! [ActivationCache::saved_with_fetches] makes every request again through
//! the caller's fetcher. Only the same answers are a hit. Without a fetcher
//! such an entry is a miss, so only
//! [ActivationCache::resolve_missed_with_fetches] writes one.
//!
//! Any mismatch, unreadable entry or error is a miss, so the caller
//! evaluates again; a lookup never returns a stale result.
//!
//! [ActivationCache::resolve] does all of this for a [LocalFlake] that is
//! already open. It compares the trace with that snapshot and its own Git
//! metadata instead of the host tree, so a hit describes exactly the source
//! the caller authorized and goes on to use.
//!
//! A flake from an archive ([LocalFlake::from_archive]) has no host tree. Its
//! entries have no stat fingerprints and are only compared with a snapshot.
use crate::local::TracedFetch;
use crate::{
    BuildError, ClosureProfile, Installable, LocalFlake, LockedFetch, LockedFetcher,
    ResolvedInstallable, TracedResolution,
};
use jdix_core::{FileLock, redact};
use jdix_nix_eval::locked_inputs::ignored_setting;
use jdix_nix_eval::verified::{ClosureDerivation, FlakeClosure, GeneratedText, LocalGitRevision};
use jdix_store::derivation::FixedHash;
use jdix_store::source::{Contents, ContentsReader, Entry, LargeSource, SourceReads};
use rustix::fs::{AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, Stat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const MAGIC: &[u8; 16] = b"mise-pkg-activ\x00\x01";
const FORMAT: u32 = 7;
// A file changed less than this long before it was fingerprinted could
// change again without a visible stat change, so it is always rehashed.
const RACY: Duration = Duration::from_secs(2);
const MAX_ENTRY: u64 = 64 << 20;

/// Limits on the cache directory. The oldest entries by last use are
/// removed after each store until both hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivationLimits {
    /// Most entries kept.
    pub entries: usize,
    /// Most bytes kept across entries.
    pub bytes: u64,
}

impl Default for ActivationLimits {
    fn default() -> Self {
        Self {
            entries: 256,
            bytes: 512 << 20,
        }
    }
}

/// A private directory of saved evaluations. See the [module docs](self).
///
/// Entries are written to a temporary file and renamed into place, so
/// concurrent writers and readers never see a partial entry. Each entry
/// ends in a SHA-256 of its contents and a damaged entry is a miss. Every
/// operation is relative to the directory opened by [Self::open], so
/// renaming a parent later cannot redirect the cache.
#[derive(Debug)]
pub struct ActivationCache {
    dir: PathBuf,
    fd: OwnedFd,
    limits: ActivationLimits,
}

/// What selects an entry. Pass the same values to
/// [ActivationCache::lookup] and [ActivationCache::store].
#[derive(Clone, Copy)]
pub struct ActivationKey<'a> {
    /// The absolute source root the snapshot was captured from, or for a flake
    /// from an archive the name of its source. See [LocalFlake::activation_key].
    pub root: &'a Path,
    /// The flake directory relative to `root`, as for [LocalFlake::snapshot_at].
    pub flake_dir: &'a str,
    /// The system evaluated for.
    pub system: &'a str,
    /// The selected output.
    pub installable: Installable<'a>,
    /// The profile the snapshot is evaluated with.
    pub profile: ClosureProfile,
    /// Anything else the caller's result depends on, such as its own
    /// version, authorization policy or the meaning of `payload`. Mix in
    /// every grant the evaluation was allowed to use.
    pub salt: &'a [u8],
}

/// The current state of the source, as the caller would snapshot it now.
pub struct ActivationSource<'a> {
    /// The same selection as the snapshot's `include`.
    pub include: &'a mut dyn FnMut(&Path) -> bool,
    /// The same gitlinks as [LocalFlake::snapshot_at_with_gitlinks].
    pub gitlinks: &'a BTreeSet<PathBuf>,
    /// The Git metadata the caller would attach now.
    pub git: Option<&'a LocalGitRevision>,
    /// Whether the caller would call [LocalFlake::with_archive_source]. The
    /// same files evaluate differently as an archive and as a Git tree.
    pub archive: bool,
    /// The time the caller would attach now with
    /// [LocalFlake::with_last_modified]. Ignored when `git` is set.
    pub last_modified: Option<u64>,
}

impl<'a> ActivationSource<'a> {
    /// Construct an [ActivationSource] with `git` and `last_modified` unset
    /// and `archive` set to `false`.
    #[must_use]
    pub fn new(include: &'a mut dyn FnMut(&Path) -> bool, gitlinks: &'a BTreeSet<PathBuf>) -> Self {
        Self {
            include,
            gitlinks,
            git: None,
            archive: false,
            last_modified: None,
        }
    }

    /// Set [Self::git].
    #[must_use]
    pub fn with_git(mut self, git: Option<&'a LocalGitRevision>) -> Self {
        self.git = git;
        self
    }

    /// Set [Self::archive].
    #[must_use]
    pub fn with_archive(mut self, archive: bool) -> Self {
        self.archive = archive;
        self
    }

    /// Set [Self::last_modified].
    #[must_use]
    pub fn with_last_modified(mut self, last_modified: Option<u64>) -> Self {
        self.last_modified = last_modified;
        self
    }
}

/// A saved evaluation whose inputs are unchanged. A lookup reads only the
/// entry's small header. [Self::resolved] reads and decodes the result,
/// which can be megabytes of derivations, from the same open file.
#[derive(Debug)]
pub struct Activation {
    payload: Vec<u8>,
    drv_path: String,
    file: File,
    // The result section's offset and length, including its digest.
    result: (u64, u64),
    fetches: Vec<StoredFetch>,
}

impl Activation {
    fn new(file: File, stored: Header, result: (u64, u64)) -> Self {
        Self {
            payload: stored.payload,
            drv_path: stored.drv_path,
            file,
            result,
            fetches: stored.fetches,
        }
    }

    /// The bytes the caller stored with the result.
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    /// The selected derivation's store path.
    pub fn drv_path(&self) -> &str {
        &self.drv_path
    }

    /// The evaluation result, as [LocalFlake::resolve_installable] returned
    /// it. Each generated source is checked against its store path. An
    /// error means the entry is damaged: evaluate again.
    pub fn resolved(&self) -> io::Result<ResolvedInstallable> {
        use std::os::unix::fs::FileExt;
        let (offset, len) = self.result;
        let mut bytes = vec![0; usize::try_from(len).map_err(io::Error::other)?];
        self.file.read_exact_at(&mut bytes, offset)?;
        let damaged = || io::Error::new(io::ErrorKind::InvalidData, "damaged activation entry");
        let body = checked(&bytes).ok_or_else(damaged)?;
        let (json_len, rest) = take_len(body).ok_or_else(damaged)?;
        let (json, mut rest) = rest.split_at_checked(json_len).ok_or_else(damaged)?;
        let stored: StoredResult = serde_json::from_slice(json).map_err(|_| damaged())?;
        let mut blobs = Vec::new();
        for _ in &stored.generated_sources {
            let (len, next) = take_len(rest).ok_or_else(damaged)?;
            let (blob, next) = next.split_at_checked(len).ok_or_else(damaged)?;
            blobs.push(blob.to_vec());
            rest = next;
        }
        let mut text_blobs = Vec::new();
        for _ in &stored.generated_texts {
            let (len, next) = take_len(rest).ok_or_else(damaged)?;
            let (blob, next) = next.split_at_checked(len).ok_or_else(damaged)?;
            text_blobs.push(blob.to_vec());
            rest = next;
        }
        if !rest.is_empty() || stored.drv_path != self.drv_path {
            return Err(damaged());
        }
        stored.restore(blobs, text_blobs).ok_or_else(damaged)
    }
}

/// The outcome of [ActivationCache::lookup].
#[derive(Debug)]
pub enum Lookup {
    /// Nothing the saved evaluation read has changed.
    Hit(Box<Activation>),
    /// Evaluate again, then [ActivationCache::store] the result.
    Miss(Miss),
}

/// Why a lookup missed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Miss {
    /// No entry for this key.
    Absent,
    /// The entry is damaged or from another format.
    Unreadable,
    /// The entry was saved by a different build of the evaluator.
    Evaluator,
    /// The Git metadata differs in a way the evaluation could see, or only
    /// one of the two sources is an archive.
    Git,
    /// The modification time of a tree without Git metadata differs in a
    /// way the evaluation could see.
    LastModified,
    /// A source path the evaluation read changed. Holds the archive path, which is
    /// empty for the root.
    Changed(String),
    /// The evaluation fetched a source that cannot be had again, that has
    /// another hash or time now, or that no fetcher was given for. Names the
    /// source, without what may be a secret in its URL.
    Fetch(String),
    /// A host error while checking. Holds its description.
    Error(String),
    /// The key does not describe the flake, or the flake cannot have an
    /// entry: it has a lock override or expanded Git submodules, or an input that needs
    /// [LocalFlake::accept_replaced_inputs].
    Key,
}

/// What [ActivationCache::resolve] did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Reuse {
    /// Returned the saved evaluation. Nothing was evaluated.
    Hit,
    /// Evaluated and saved the result.
    Stored(Miss),
    /// Evaluated. The result cannot be cached.
    Skipped(Miss, Skipped),
    /// Evaluated. Saving the result failed. Holds the error's description.
    Failed(Miss, String),
}

/// The outcome of [ActivationCache::resolve].
#[derive(Debug)]
#[non_exhaustive]
pub struct CachedResolution {
    /// The saved or fresh evaluation result.
    pub resolved: ResolvedInstallable,
    /// Where it came from.
    pub reuse: Reuse,
}

/// Why [ActivationCache::store] did not save a result.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Skipped {
    /// The evaluation read derivation outputs.
    Imports,
    /// Evaluated code fetched a source. Only
    /// [ActivationCache::resolve_missed_with_fetches] saves such a result,
    /// unless the URL may hold a secret or an entry cannot describe the
    /// request.
    Fetches,
    /// The flake or the evaluation used a lock other than the lock file,
    /// from [LocalFlake::set_lock_override].
    Overrides,
    /// The snapshot includes expanded Git submodules.
    Submodules,
    /// A locked input could not be had. The evaluation did not need it, but
    /// the next one has to try again and report on it. See
    /// [FetchedSources::unavailable](crate::FetchedSources::unavailable).
    Inputs,
    /// An input has a pin of its own although a flake has it follow another one, which
    /// only [LocalFlake::accept_separate_inputs] allows. The user must hear of it on each
    /// use, and an entry could not say it.
    SeparateInputs,
    /// The key or the evaluation does not describe this snapshot.
    Key,
    /// A file the evaluation read changed after the snapshot was taken.
    Changed(String),
    /// The entry would exceed 64 MiB or the cache's limits.
    Size,
    /// The running executable could not be identified.
    Evaluator,
    /// The evaluation read a path that is not UTF-8.
    Path,
    /// The entry's temporary file was removed before it could be
    /// published, as cleanup does after a writer stalls for an hour.
    Interrupted,
}

impl ActivationCache {
    /// Open or create a private cache directory, which must not be inside
    /// any source root it caches. [Self::store] refuses roots that contain it.
    /// The directory must belong to the current user and be writable by no
    /// one else, so every entry in it was written by this user. A new one
    /// is created that way.
    pub fn open(dir: &Path) -> io::Result<Self> {
        Self::with_limits(dir, ActivationLimits::default())
    }

    /// Like [Self::open], with explicit size limits.
    pub fn with_limits(dir: &Path, limits: ActivationLimits) -> io::Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let dir = dir.canonicalize()?;
        let fd = rustix::fs::open(
            &dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        // Checked on the open directory: a parent another user can write
        // could swap the path, but not the directory this descriptor holds.
        let stat = rustix::fs::fstat(&fd)?;
        if unsigned(stat.st_uid) != u64::from(rustix::process::geteuid().as_raw())
            || unsigned(stat.st_mode) & 0o022 != 0
        {
            return Err(io::Error::other(
                "activation cache must belong to the current user and be writable by no one else",
            ));
        }
        let cache = Self { dir, fd, limits };
        // Reclaim what interrupted writers left and apply the limits now,
        // rather than only after the next store.
        cache.collect(None);
        Ok(cache)
    }

    /// Return a saved evaluation if nothing it depends on changed. This
    /// reads only the paths the evaluation read, never runs package code or
    /// shell hooks and needs no snapshot. Authorize the source as for a
    /// fresh evaluation first: a hit grants nothing a fresh evaluation of
    /// the same tree would not. Entries describe the lock file, so evaluate
    /// without a lookup when inputs are overridden. This doesn't read the lock, so first
    /// show the user what [replaced_inputs](crate::replaced_inputs) returns for it.
    pub fn lookup(&self, key: &ActivationKey<'_>, source: ActivationSource<'_>) -> Lookup {
        let last_modified = source.last_modified.filter(|_| source.git.is_none());
        let (file, mut stored, result) =
            match self.entry(key, source.git, source.archive, last_modified) {
                Ok(entry) => entry,
                Err(miss) => return Lookup::Miss(miss),
            };
        let mut host = match Host::new(key.root, source.include, source.gitlinks) {
            Ok(host) => host,
            Err(miss) => return Lookup::Miss(miss),
        };
        if let Some(fetch) = stored.fetches.first() {
            return Lookup::Miss(fetch.miss());
        }
        let refreshed = match host.check(&mut stored.facts) {
            Ok(refreshed) => refreshed,
            Err(miss) => return Lookup::Miss(miss),
        };
        if refreshed {
            // Save the fingerprints of files that were touched but kept
            // their contents, so the next lookup need not hash them. Only
            // replace this same entry, never one stored since.
            use std::os::unix::fs::FileExt;
            let mut section = vec![0; result.1 as usize];
            if let Ok(stat) = rustix::fs::fstat(&file)
                && file.read_exact_at(&mut section, result.0).is_ok()
            {
                let _ = self.write(key, &stored, &section, Some(file_id(&stat)));
            }
        } else {
            self.touch(&entry_name(key));
        }
        Lookup::Hit(Box::new(Activation::new(file, stored, result)))
    }

    /// Like [Self::lookup], but compare the entry with the snapshot in
    /// `flake` and the metadata attached to it, never with the host tree. A
    /// hit is what evaluating this snapshot returns, whatever happened to
    /// the host since it was taken. A flake with a lock override or expanded
    /// submodules always misses. See [LocalFlake::activation_key].
    pub fn lookup_snapshot(&self, key: &ActivationKey<'_>, flake: &LocalFlake) -> Lookup {
        match self.lookup_unfetched(key, flake) {
            Ok(hit) => match hit.fetches.first() {
                Some(fetch) => Lookup::Miss(fetch.miss()),
                None => Lookup::Hit(Box::new(hit)),
            },
            Err(miss) => Lookup::Miss(miss),
        }
    }

    // The entry of this snapshot. What its evaluation fetched is still to
    // be checked.
    fn lookup_unfetched(
        &self,
        key: &ActivationKey<'_>,
        flake: &LocalFlake,
    ) -> Result<Activation, Miss> {
        if flake.has_overrides()
            || flake.refuses_replaced_inputs()
            || flake.git().is_some_and(LocalGitRevision::has_submodules)
            || key.flake_dir != flake.flake_dir()
            || key.profile != flake.profile()
        {
            return Err(Miss::Key);
        }
        let (file, stored, result) =
            self.entry(key, flake.git(), flake.is_archive(), flake.last_modified())?;
        // The same NAR holds the same files. Otherwise only the files the
        // evaluation read have to be the same.
        if stored.snapshot != flake.nar_hash() {
            check_snapshot(&stored.facts, flake)?;
        }
        self.touch(&entry_name(key));
        Ok(Activation::new(file, stored, result))
    }

    /// Return the saved evaluation of this snapshot, or call `evaluate` and
    /// save what it returns. `evaluate` must evaluate `key`'s selection of
    /// `flake`, with [LocalFlake::resolve_installable_traced] or
    /// [LocalFlake::resolve_with_imports_traced]. On a hit it is not called,
    /// so fetch and verify the locked inputs inside it.
    ///
    /// Only an error from `evaluate` is an error here. A cache that cannot
    /// be read or written costs an evaluation and nothing else.
    ///
    /// Authorize the source and decide every trust question before calling
    /// this, as for a fresh evaluation, and mix the answers into
    /// [ActivationKey::salt].
    pub fn resolve<E>(
        &self,
        key: &ActivationKey<'_>,
        flake: &LocalFlake,
        evaluate: impl FnOnce() -> Result<TracedResolution, E>,
    ) -> Result<CachedResolution, E> {
        match self.saved(key, flake) {
            Ok(resolved) => Ok(CachedResolution {
                resolved,
                reuse: Reuse::Hit,
            }),
            Err(miss) => self.resolve_missed(key, flake, miss, evaluate),
        }
    }

    /// The first half of [Self::resolve]: the saved evaluation, or why there
    /// is none. For a caller that has work to do before it evaluates, such as
    /// fetching the inputs of several evaluations at once.
    pub fn saved(
        &self,
        key: &ActivationKey<'_>,
        flake: &LocalFlake,
    ) -> Result<ResolvedInstallable, Miss> {
        match self.lookup_snapshot(key, flake) {
            // Storing a fresh result replaces a damaged entry.
            Lookup::Hit(hit) => hit.resolved().map_err(|_| Miss::Unreadable),
            Lookup::Miss(miss) => Err(miss),
        }
    }

    /// Like [Self::saved], but also return an evaluation that fetched
    /// sources, if `fetcher` still has the same answer to each request.
    ///
    /// Pass the fetcher that a fresh evaluation would get, with the same
    /// policy. Everything else is compared first, so it gets no request that
    /// the fresh evaluation would not make. After a hit it has answered all
    /// of them, so [LockedFetches](crate::LockedFetches) holds the trees
    /// that a build needs. A request that it refuses, or cannot answer
    /// offline, is a miss.
    pub fn saved_with_fetches(
        &self,
        key: &ActivationKey<'_>,
        flake: &LocalFlake,
        fetcher: &dyn crate::LockedFetcher,
    ) -> Result<ResolvedInstallable, Miss> {
        let hit = self.lookup_unfetched(key, flake)?;
        let resolved = hit.resolved().map_err(|_| Miss::Unreadable)?;
        for fetch in &hit.fetches {
            fetch.check(fetcher)?;
        }
        Ok(resolved)
    }

    /// The second half of [Self::resolve]: evaluate after `miss`, which
    /// [Self::saved] returned for this key and snapshot, and save the result.
    /// The result of an evaluation that fetched sources is not saved, since
    /// [Self::saved] would never return it. See
    /// [Self::resolve_missed_with_fetches].
    pub fn resolve_missed<E>(
        &self,
        key: &ActivationKey<'_>,
        flake: &LocalFlake,
        miss: Miss,
        evaluate: impl FnOnce() -> Result<TracedResolution, E>,
    ) -> Result<CachedResolution, E> {
        self.evaluate_missed(key, flake, miss, evaluate, false)
    }

    /// Like [Self::resolve_missed], for a `miss` from
    /// [Self::saved_with_fetches]. This also saves an evaluation that
    /// fetched sources, for a later [Self::saved_with_fetches].
    pub fn resolve_missed_with_fetches<E>(
        &self,
        key: &ActivationKey<'_>,
        flake: &LocalFlake,
        miss: Miss,
        evaluate: impl FnOnce() -> Result<TracedResolution, E>,
    ) -> Result<CachedResolution, E> {
        self.evaluate_missed(key, flake, miss, evaluate, true)
    }

    fn evaluate_missed<E>(
        &self,
        key: &ActivationKey<'_>,
        flake: &LocalFlake,
        miss: Miss,
        evaluate: impl FnOnce() -> Result<TracedResolution, E>,
        with_fetches: bool,
    ) -> Result<CachedResolution, E> {
        let traced = evaluate()?;
        let reuse = match self.store_traced(key, flake, &traced, b"", with_fetches) {
            Ok(Ok(())) => Reuse::Stored(miss),
            Ok(Err(skipped)) => Reuse::Skipped(miss, skipped),
            Err(err) => Reuse::Failed(miss, err.to_string()),
        };
        Ok(CachedResolution {
            resolved: traced.into_resolved(),
            reuse,
        })
    }

    // The entry for `key`, if this evaluator saved it for a source with the
    // same metadata, as far as the evaluation could see it. Its facts are
    // still to be checked. `last_modified` is None for a Git tree.
    fn entry(
        &self,
        key: &ActivationKey<'_>,
        git: Option<&LocalGitRevision>,
        archive: bool,
        last_modified: Option<u64>,
    ) -> Result<OpenEntry, Miss> {
        let entry = match read_header(self.fd.as_fd(), &entry_name(key)) {
            Ok(Some(entry)) => entry,
            Ok(None) => return Err(Miss::Absent),
            Err(_) => return Err(Miss::Unreadable),
        };
        let stored = &entry.1;
        if stored.key != key_text(key) {
            return Err(Miss::Unreadable);
        }
        match evaluator_identity() {
            Some(identity) if identity == stored.evaluator => {}
            _ => return Err(Miss::Evaluator),
        }
        if stored.archive != archive || !git_matches(&stored.git, git, stored.metadata) {
            return Err(Miss::Git);
        }
        // As for Git metadata, whether the field exists is always visible.
        if stored.last_modified.is_some() != last_modified.is_some()
            || (stored.metadata && stored.last_modified != last_modified)
        {
            return Err(Miss::LastModified);
        }
        Ok(entry)
    }

    /// Save a traced evaluation of `flake` for `key` and the caller's
    /// `payload`. Returns `Ok(Err(_))` when the result cannot be cached;
    /// the caller can still use it. Files the evaluation read are hashed
    /// again from the host to bind their fingerprints to the snapshot's
    /// contents.
    pub fn store(
        &self,
        key: &ActivationKey<'_>,
        flake: &LocalFlake,
        traced: &TracedResolution,
        payload: &[u8],
    ) -> Result<Result<(), Skipped>, BuildError> {
        self.store_traced(key, flake, traced, payload, false)
    }

    // [Self::store]. An evaluation that fetched is saved only for a caller
    // that looks it up with a fetcher.
    fn store_traced(
        &self,
        key: &ActivationKey<'_>,
        flake: &LocalFlake,
        traced: &TracedResolution,
        payload: &[u8],
        with_fetches: bool,
    ) -> Result<Result<(), Skipped>, BuildError> {
        let resolved = traced.resolved();
        let reads = traced.reads();
        if traced.imported() || !resolved.closure.imported_outputs.is_empty() {
            return Ok(Err(Skipped::Imports));
        }
        if traced.separate() {
            return Ok(Err(Skipped::SeparateInputs));
        }
        if traced.incomplete() {
            return Ok(Err(Skipped::Inputs));
        }
        if !with_fetches && !traced.fetches().is_empty() {
            return Ok(Err(Skipped::Fetches));
        }
        let fetches = traced.fetches().iter().map(StoredFetch::new);
        let Some(fetches) = fetches.collect::<Option<Vec<_>>>() else {
            return Ok(Err(Skipped::Fetches));
        };
        if flake.has_overrides() || traced.overridden() {
            return Ok(Err(Skipped::Overrides));
        }
        if flake.git().is_some_and(LocalGitRevision::has_submodules) {
            return Ok(Err(Skipped::Submodules));
        }
        // Compare resolved paths: a root reached through a link or given
        // relative would not lexically contain the canonical cache path.
        let detached = flake.is_detached();
        if !detached && self.dir.starts_with(key.root.canonicalize()?) {
            return Ok(Err(Skipped::Key));
        }
        let Some(evaluator) = evaluator_identity() else {
            return Ok(Err(Skipped::Evaluator));
        };
        // The key, the flake and the evaluation must all describe the same
        // snapshot, selection and metadata.
        let source = flake.source()?;
        let context = crate::local::TracedContext {
            snapshot: source.nar_hash().to_owned(),
            flake_dir: flake.flake_dir().to_owned(),
            profile: flake.profile(),
            git: flake.git().cloned(),
            archive: flake.is_archive(),
            last_modified: flake.last_modified(),
            system: key.system.to_owned(),
            installable: format!("{:?}", key.installable),
        };
        if key.flake_dir != flake.flake_dir()
            || key.profile != flake.profile()
            || *traced.context() != context
        {
            return Ok(Err(Skipped::Key));
        }
        let facts = match record(&source, reads, (!detached).then_some(key.root))? {
            Ok(facts) => facts,
            Err(skipped) => return Ok(Err(skipped)),
        };
        let stored = Header {
            key: key_text(key),
            evaluator,
            snapshot: source.nar_hash().to_owned(),
            lock: hex(&Sha256::digest(flake.lock())),
            git: flake.git().map(StoredGit::from),
            archive: flake.is_archive(),
            last_modified: flake.last_modified(),
            identity: reads.identity,
            metadata: reads.metadata,
            facts,
            fetches,
            drv_path: resolved.closure.drv_path.clone(),
            payload: payload.to_vec(),
        };
        let Some(section) = encode_result(resolved) else {
            return Ok(Err(Skipped::Size));
        };
        Ok(self.write(key, &stored, &section, None)?)
    }

    // Write a header and an encoded result section in place of the entry,
    // or only in place of the file `replaces` names by device and inode.
    fn write(
        &self,
        key: &ActivationKey<'_>,
        stored: &Header,
        section: &[u8],
        replaces: Option<(u64, u64)>,
    ) -> io::Result<Result<(), Skipped>> {
        let Some(header) = encode_header(stored) else {
            return Ok(Err(Skipped::Size));
        };
        let total = (header.len() + section.len()) as u64;
        if total > MAX_ENTRY || total > self.limits.bytes || self.limits.entries == 0 {
            return Ok(Err(Skipped::Size));
        }
        let name = entry_name(key);
        let tmp = format!(
            ".tmp-{}-{}",
            std::process::id(),
            hex(&Sha256::digest(
                format!("{:?}{:?}", std::thread::current().id(), SystemTime::now()).as_bytes()
            ))
        );
        let result = (|| {
            let fd = rustix::fs::openat(
                &self.fd,
                tmp.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            )?;
            let mut file = File::from(fd);
            file.write_all(&header)?;
            file.write_all(section)?;
            drop(file);
            self.publish(&tmp, &name, replaces)
        })();
        if !matches!(result, Ok(Ok(()))) {
            let _ = rustix::fs::unlinkat(&self.fd, tmp.as_str(), AtFlags::empty());
        }
        let published = result?;
        if published.is_ok() {
            self.collect(Some(&name));
        }
        Ok(published)
    }

    // The directory's lock, which publication and collection hold. Without
    // `wait`, try briefly and return None if another process holds it.
    fn lock(&self, wait: bool) -> io::Result<Option<FileLock>> {
        let lock = rustix::fs::openat(
            &self.fd,
            ".lock",
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )?;
        if wait {
            rustix::fs::flock(&lock, FlockOperation::LockExclusive)?;
            return Ok(Some(FileLock::held(File::from(lock))));
        }
        for _ in 0..5 {
            match rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => return Ok(Some(FileLock::held(File::from(lock)))),
                Err(rustix::io::Errno::WOULDBLOCK | rustix::io::Errno::INTR) => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(err) => return Err(err.into()),
            }
        }
        Ok(None)
    }

    // Rename under the directory's lock, so a refresh can check that the
    // entry it read is still the one in place. A refresh is optional and
    // never waits on another writer.
    fn publish(
        &self,
        tmp: &str,
        name: &str,
        replaces: Option<(u64, u64)>,
    ) -> io::Result<Result<(), Skipped>> {
        let Some(_lock) = self.lock(replaces.is_none())? else {
            return Ok(Err(Skipped::Interrupted));
        };
        if let Some(id) = replaces {
            match rustix::fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) if file_id(&stat) == id => {}
                _ => return Ok(Err(Skipped::Interrupted)),
            }
        }
        match rustix::fs::renameat(&self.fd, tmp, &self.fd, name) {
            Ok(()) => Ok(Ok(())),
            // Cleanup removed a temporary file whose writer stalled.
            Err(rustix::io::Errno::NOENT) => Ok(Err(Skipped::Interrupted)),
            Err(err) => Err(err.into()),
        }
    }

    // Remove the least recently used entries beyond the limits. Errors are
    // ignored. The lock is held from listing to removal, so no entry
    // published in between is removed; if it is busy, collect another time.
    fn collect(&self, keep: Option<&str>) {
        let Ok(Some(_lock)) = self.lock(false) else {
            return;
        };
        let Ok(fd) = rustix::fs::openat(
            &self.fd,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        ) else {
            return;
        };
        let Ok(dir) = Dir::new(fd) else { return };
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |now| now.as_secs() as i64);
        let mut entries = Vec::new();
        let mut kept = 0;
        for item in dir.flatten() {
            let name = item.file_name().to_bytes();
            let Ok(name) = std::str::from_utf8(name) else {
                continue;
            };
            let Ok(stat) = rustix::fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) else {
                continue;
            };
            let used = (signed(stat.st_mtime), signed(stat.st_mtime_nsec));
            if name.starts_with(".tmp-") {
                // A writer that died leaves its temporary file behind.
                if now.saturating_sub(used.0) > 3600 {
                    let _ = rustix::fs::unlinkat(&self.fd, name, AtFlags::empty());
                }
                continue;
            }
            if !name.ends_with(".entry")
                || FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            {
                continue;
            }
            if Some(name) == keep {
                kept = unsigned(stat.st_size);
            } else {
                entries.push((used, unsigned(stat.st_size), name.to_owned()));
            }
        }
        // The new entry is kept whatever the clock says, so reserve its
        // slot and bytes before keeping older entries by last use.
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        let mut count = usize::from(keep.is_some());
        let mut bytes = kept;
        for (_, len, name) in entries {
            count += 1;
            bytes = bytes.saturating_add(len);
            if count > self.limits.entries || bytes > self.limits.bytes {
                let _ = rustix::fs::unlinkat(&self.fd, name.as_str(), AtFlags::empty());
            }
        }
    }

    fn touch(&self, name: &str) {
        if let Ok(fd) = rustix::fs::openat(
            &self.fd,
            name,
            OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            let _ = File::from(fd).set_modified(SystemTime::now());
        }
    }
}

fn entry_name(key: &ActivationKey<'_>) -> String {
    format!("{}.entry", hex(&Sha256::digest(key_text(key).as_bytes())))
}

// A file's device and inode.
fn file_id(stat: &Stat) -> (u64, u64) {
    (unsigned(stat.st_dev), unsigned(stat.st_ino))
}

// An open entry, its checked header, and the offset and length of the
// result section that follows the header.
type OpenEntry = (File, Header, (u64, u64));

fn read_header(dir: BorrowedFd<'_>, name: &str) -> io::Result<Option<OpenEntry>> {
    use std::os::unix::fs::FileExt;
    let file = match rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let damaged = || io::Error::new(io::ErrorKind::InvalidData, "damaged activation entry");
    let size = file.metadata()?.len();
    if !file.metadata()?.is_file() || size > MAX_ENTRY {
        return Err(damaged());
    }
    let mut prefix = [0; MAGIC.len() + 4 + 8];
    file.read_exact_at(&mut prefix, 0)?;
    let rest = prefix.strip_prefix(MAGIC.as_slice()).ok_or_else(damaged)?;
    let (format, rest) = rest.split_at(4);
    if u32::from_le_bytes(format.try_into().map_err(|_| damaged())?) != FORMAT {
        return Err(damaged());
    }
    let (len, _) = take_len(rest).ok_or_else(damaged)?;
    let header_end = (prefix.len() as u64)
        .checked_add(len as u64)
        .and_then(|end| end.checked_add(32))
        .filter(|end| *end <= size)
        .ok_or_else(damaged)?;
    let mut header = vec![0; (header_end - prefix.len() as u64) as usize];
    file.read_exact_at(&mut header, prefix.len() as u64)?;
    let mut whole = prefix.to_vec();
    whole.extend_from_slice(&header);
    let json = checked(&whole).ok_or_else(damaged)?;
    let stored: Header = serde_json::from_slice(&json[prefix.len()..]).map_err(|_| damaged())?;
    Ok(Some((file, stored, (header_end, size - header_end))))
}

// The bytes before a trailing SHA-256 of them, if it matches.
fn checked(bytes: &[u8]) -> Option<&[u8]> {
    let (body, digest) = bytes.split_at_checked(bytes.len().checked_sub(32)?)?;
    (Sha256::digest(body).as_slice() == digest).then_some(body)
}

fn key_text(key: &ActivationKey<'_>) -> String {
    let installable = match key.installable {
        Installable::Package(name) => format!("package\0{name}"),
        Installable::DevShell(name) => {
            format!("devshell\0{}\0{}", name.is_some(), name.unwrap_or(""))
        }
        Installable::App(name) => format!("app\0{}\0{}", name.is_some(), name.unwrap_or("")),
        _ => format!("{:?}", key.installable),
    };
    let mut text = String::from("mise-pkg-activation-v1\0");
    for part in [
        hex(key.root.as_os_str().as_bytes()),
        hex(key.flake_dir.as_bytes()),
        hex(key.system.as_bytes()),
        hex(installable.as_bytes()),
        format!("{:?}", key.profile),
        hex(key.salt),
    ] {
        text.push_str(&part);
        text.push('\0');
    }
    text
}

// The crate version alone does not identify a build from a Git revision,
// so include the running executable's file identity.
fn evaluator_identity() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let meta = fs::metadata(exe).ok()?;
    Some(format!(
        "{}:{FORMAT}:{}:{}:{}:{}.{}",
        env!("CARGO_PKG_VERSION"),
        meta.dev(),
        meta.ino(),
        meta.size(),
        meta.mtime(),
        meta.mtime_nsec()
    ))
}

fn hex(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct StoredGit {
    revision: String,
    last_modified: u64,
    rev_count: Option<u64>,
    dirty: bool,
}

impl From<&LocalGitRevision> for StoredGit {
    fn from(git: &LocalGitRevision) -> Self {
        Self {
            revision: git.revision().to_owned(),
            last_modified: git.last_modified(),
            rev_count: git.rev_count(),
            dirty: git.is_dirty(),
        }
    }
}

// The values of the metadata matter only if the evaluation looked at one, or
// at whether there is one. Which fields exist is always compared, as a second
// check that does not depend on the evaluator noticing every such look.
fn git_matches(
    stored: &Option<StoredGit>,
    current: Option<&LocalGitRevision>,
    metadata: bool,
) -> bool {
    if current.is_some_and(LocalGitRevision::has_submodules) {
        return false;
    }
    let current = current.map(StoredGit::from);
    match (stored, &current) {
        (None, None) => true,
        (Some(a), Some(b)) if metadata => a == b,
        (Some(a), Some(b)) => a.dirty == b.dirty && a.rev_count.is_some() == b.rev_count.is_some(),
        _ => false,
    }
}

// A source that the evaluation fetched, and the answer it got.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct StoredFetch {
    request: StoredRequest,
    nar_hash: String,
    last_modified: u64,
}

// A [LockedFetch], in the entry's own format.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
enum StoredRequest {
    GitHub {
        owner: String,
        repo: String,
        rev: String,
        nar_hash: Option<String>,
    },
    Tarball {
        url: String,
        nar_hash: String,
    },
    File {
        url: String,
        nar_hash: String,
    },
    Url {
        url: String,
        sha256: String,
    },
    Git {
        url: String,
        rev: String,
        nar_hash: Option<String>,
        submodules: bool,
    },
}

impl StoredFetch {
    fn new(fetch: &TracedFetch) -> Option<Self> {
        let (nar_hash, last_modified) = fetch.found.clone()?;
        // Keep a password or an unknown parameter out of the cache directory. A
        // secret in the path is not recognized. It comes from the flake's code,
        // and only the user can read the entry.
        let url = fetch.request.url();
        if redact::url_has_secret(&url) {
            return None;
        }
        Some(Self {
            request: StoredRequest::new(&fetch.request)?,
            nar_hash,
            last_modified,
        })
    }

    fn miss(&self) -> Miss {
        Miss::Fetch(self.request.restore().to_string())
    }

    // Fetch it again. The bytes are hashed here too, as the evaluator does.
    fn check(&self, fetcher: &dyn LockedFetcher) -> Result<(), Miss> {
        let fetched = fetcher
            .fetch(&self.request.restore())
            .map_err(|_| self.miss())?;
        let same = fetched.nar_hash == self.nar_hash
            && fetched.last_modified == self.last_modified
            && FixedHash::Nar(Sha256::digest(fetched.nar).into())
                .encode("sri")
                .is_ok_and(|hash| hash == self.nar_hash);
        if same { Ok(()) } else { Err(self.miss()) }
    }
}

impl StoredRequest {
    // None for a kind of request that this format does not know.
    fn new(request: &LockedFetch) -> Option<Self> {
        Some(match request.clone() {
            LockedFetch::GitHub {
                owner,
                repo,
                rev,
                nar_hash,
            } => Self::GitHub {
                owner,
                repo,
                rev,
                nar_hash,
            },
            LockedFetch::Tarball { url, nar_hash } => Self::Tarball { url, nar_hash },
            LockedFetch::File { url, nar_hash } => Self::File { url, nar_hash },
            LockedFetch::Url { url, sha256 } => Self::Url { url, sha256 },
            LockedFetch::Git {
                url,
                rev,
                nar_hash,
                submodules,
            } => Self::Git {
                url,
                rev,
                nar_hash,
                submodules,
            },
            _ => return None,
        })
    }

    fn restore(&self) -> LockedFetch {
        match self.clone() {
            Self::GitHub {
                owner,
                repo,
                rev,
                nar_hash,
            } => LockedFetch::GitHub {
                owner,
                repo,
                rev,
                nar_hash,
            },
            Self::Tarball { url, nar_hash } => LockedFetch::Tarball { url, nar_hash },
            Self::File { url, nar_hash } => LockedFetch::File { url, nar_hash },
            Self::Url { url, sha256 } => LockedFetch::Url { url, sha256 },
            Self::Git {
                url,
                rev,
                nar_hash,
                submodules,
            } => LockedFetch::Git {
                url,
                rev,
                nar_hash,
                submodules,
            },
        }
    }
}

// What a fresh snapshot shows at one archive path.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
enum Node {
    Absent,
    Directory,
    File {
        executable: bool,
        size: u64,
        sha256: String,
        // None when the file changed too recently to trust its stat.
        stat: Option<Fingerprint>,
    },
    Symlink(Vec<u8>),
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
struct Fingerprint {
    dev: u64,
    ino: u64,
    size: u64,
    mode: u32,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

// Stat field types differ between platforms and architectures.
fn unsigned<T: TryInto<u64>>(value: T) -> u64 {
    value.try_into().unwrap_or(u64::MAX)
}

fn signed<T: TryInto<i64>>(value: T) -> i64 {
    value.try_into().unwrap_or(i64::MIN)
}

impl Fingerprint {
    fn of(stat: &Stat) -> Self {
        Self {
            dev: unsigned(stat.st_dev),
            ino: unsigned(stat.st_ino),
            size: unsigned(stat.st_size),
            mode: unsigned(stat.st_mode) as u32,
            mtime: (signed(stat.st_mtime), signed(stat.st_mtime_nsec)),
            ctime: (signed(stat.st_ctime), signed(stat.st_ctime_nsec)),
        }
    }

    // Changed too recently for a later edit to show in the stat.
    fn racy(&self) -> bool {
        let newest = self.mtime.max(self.ctime);
        let Ok(now) = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) else {
            return true;
        };
        let limit = now.saturating_sub(RACY);
        newest.0 < 0
            || (newest.0 as u64, newest.1 as u32) >= (limit.as_secs(), limit.subsec_nanos())
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Directory,
    File,
    Symlink,
}

impl Kind {
    fn of(entry: &Entry<'_>) -> Self {
        match entry {
            Entry::Directory => Self::Directory,
            Entry::Regular { .. } => Self::File,
            Entry::Symlink { .. } => Self::Symlink,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
struct Facts {
    // The evaluation saw the identity of an archive, so only the same one will do.
    // The rest is empty then.
    whole: bool,
    nodes: BTreeMap<String, Node>,
    listings: BTreeMap<String, Vec<(String, Kind)>>,
}

// Expand the trace against the snapshot the evaluation read. A file whose
// host contents differ from the snapshot skips the store. An archive has no
// `root` on the host.
fn record(
    source: &LargeSource<'_>,
    reads: &SourceReads,
    root: Option<&Path>,
) -> Result<Result<Facts, Skipped>, BuildError> {
    // Two archives with one identity have the same files, so no file has to be
    // compared. A checkout still says which file changed.
    if root.is_none() && reads.identity {
        return Ok(Ok(Facts {
            whole: true,
            ..Facts::default()
        }));
    }
    // Take nodes from the index itself rather than resolving each path
    // again: the index can hold names that resolution rejects.
    let index: BTreeMap<&[u8], Entry<'_>> = source.entries().collect();
    let mut nodes: BTreeMap<&[u8], Option<Entry<'_>>> = BTreeMap::new();
    for path in &reads.entries {
        nodes.insert(path, index.get(path.as_slice()).copied());
    }
    let mut listings: BTreeSet<&[u8]> = reads.listings.iter().map(Vec::as_slice).collect();
    let mut subtrees: BTreeSet<&[u8]> = reads.subtrees.iter().map(Vec::as_slice).collect();
    if reads.identity {
        subtrees.insert(b"");
    }
    // Expand each outermost subtree once. Its nodes are the contiguous run
    // of indexed paths that start with it, less siblings such as `src-old`
    // for `src`.
    for tree in subtrees.iter().copied() {
        let nested = !tree.is_empty()
            && (subtrees.contains(b"".as_slice())
                || tree
                    .iter()
                    .enumerate()
                    .any(|(at, byte)| *byte == b'/' && subtrees.contains(&tree[..at])));
        if nested {
            continue;
        }
        for (path, entry) in index.range::<&[u8], _>(tree..) {
            if !path.starts_with(tree) {
                break;
            }
            if within(path, tree) {
                nodes.insert(path, Some(*entry));
                if matches!(entry, Entry::Directory) {
                    listings.insert(path);
                }
            }
        }
    }
    let mut host = root.map(Tree::open).transpose()?;
    let mut facts = Facts::default();
    let mut reader = ContentsReader::new();
    for (path, entry) in nodes {
        let Ok(text) = std::str::from_utf8(path) else {
            return Ok(Err(Skipped::Path));
        };
        let node = match entry {
            None => Node::Absent,
            Some(Entry::Directory) => Node::Directory,
            Some(Entry::Symlink { target }) => Node::Symlink(target.to_vec()),
            Some(Entry::Regular {
                contents,
                executable,
            }) => {
                let size = contents.len() as u64;
                let sha256 = digest(&mut reader, &contents)?;
                let stat = match &mut host {
                    Some(host) => match fingerprint(host, path, executable, size, &sha256)? {
                        Some(stat) => (!stat.racy()).then_some(stat),
                        None => return Ok(Err(Skipped::Changed(text.to_owned()))),
                    },
                    None => None,
                };
                Node::File {
                    executable,
                    size,
                    sha256,
                    stat,
                }
            }
        };
        facts.nodes.insert(text.to_owned(), node);
    }
    if !listings.is_empty() {
        let children = children(&index);
        for path in listings {
            let Ok(text) = std::str::from_utf8(path) else {
                return Ok(Err(Skipped::Path));
            };
            if !path.is_empty() && !matches!(index.get(path), Some(Entry::Directory)) {
                return Ok(Err(Skipped::Path));
            }
            let mut listing = Vec::new();
            for (name, kind) in children.get(path).into_iter().flatten() {
                let Ok(name) = std::str::from_utf8(name) else {
                    return Ok(Err(Skipped::Path));
                };
                listing.push((name.to_owned(), *kind));
            }
            facts.listings.insert(text.to_owned(), listing);
        }
    }
    Ok(Ok(facts))
}

// The SHA-256 of a file, in hexadecimal.
fn digest<'a>(reader: &mut ContentsReader<'a>, contents: &Contents<'a>) -> io::Result<String> {
    let mut hash = Sha256::new();
    reader.each(contents, |bytes| {
        hash.update(bytes);
        Ok(())
    })?;
    Ok(hex(&hash.finalize()))
}

// Every directory's children in a snapshot, in path order.
fn children<'i>(index: &BTreeMap<&'i [u8], Entry<'_>>) -> HashMap<&'i [u8], Vec<(&'i [u8], Kind)>> {
    let mut children: HashMap<&[u8], Vec<(&[u8], Kind)>> = HashMap::new();
    for (path, entry) in index {
        if path.is_empty() {
            continue;
        }
        let (parent, name) = split(path);
        children
            .entry(parent)
            .or_default()
            .push((name, Kind::of(entry)));
    }
    children
}

// Compare what an evaluation read with another snapshot of the source.
fn check_snapshot(facts: &Facts, flake: &LocalFlake) -> Result<(), Miss> {
    if facts.whole {
        return Err(Miss::Changed(String::new()));
    }
    let source = flake.source().map_err(host_error)?;
    let index: BTreeMap<&[u8], Entry<'_>> = source.entries().collect();
    let mut reader = ContentsReader::new();
    for (path, node) in &facts.nodes {
        let same = match (node, index.get(path.as_bytes())) {
            (Node::Absent, None) | (Node::Directory, Some(Entry::Directory)) => true,
            (Node::Symlink(saved), Some(Entry::Symlink { target })) => saved == target,
            (
                Node::File {
                    executable: saved,
                    size,
                    sha256,
                    stat: _,
                },
                Some(Entry::Regular {
                    contents,
                    executable,
                }),
            ) => {
                saved == executable
                    && *size == contents.len() as u64
                    && *sha256 == digest(&mut reader, contents).map_err(host_error)?
            }
            _ => false,
        };
        if !same {
            return Err(Miss::Changed(path.clone()));
        }
    }
    if facts.listings.is_empty() {
        return Ok(());
    }
    let children = children(&index);
    for (path, saved) in &facts.listings {
        let current = children.get(path.as_bytes()).map_or(&[][..], Vec::as_slice);
        let same = (path.is_empty()
            || matches!(index.get(path.as_bytes()), Some(Entry::Directory)))
            && current.len() == saved.len()
            && current
                .iter()
                .zip(saved)
                .all(|((name, kind), (saved, was))| *name == saved.as_bytes() && kind == was);
        if !same {
            return Err(Miss::Changed(path.clone()));
        }
    }
    Ok(())
}

fn within(path: &[u8], tree: &[u8]) -> bool {
    tree.is_empty()
        || path == tree
        || (path.starts_with(tree) && path.get(tree.len()) == Some(&b'/'))
}

// A path's parent directory and last component. The root's parent is "".
fn split(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == b'/') {
        Some(slash) => (&path[..slash], &path[slash + 1..]),
        None => (b"", path),
    }
}

// Hash the host file and return its stat if it still holds the bytes the
// snapshot captured and did not change while being read.
fn fingerprint(
    host: &mut Tree,
    path: &[u8],
    executable: bool,
    size: u64,
    sha256: &str,
) -> io::Result<Option<Fingerprint>> {
    let (parent, name) = split(path);
    let Some(dir) = host.dir(parent)? else {
        return Ok(None);
    };
    let Some((before, digest)) = hash_file(dir, name, size)? else {
        return Ok(None);
    };
    let after = match rustix::fs::statat(dir, OsStr::from_bytes(name), AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Fingerprint::of(&stat),
        Err(_) => return Ok(None),
    };
    let same = before == after && digest == sha256 && (before.mode & 0o100 != 0) == executable;
    Ok(same.then_some(before))
}

// Open `name` in `dir` without following links or blocking on a FIFO and
// hash it, reading at most `size` bytes and one more. Returns None unless
// it is a regular file of exactly that size.
fn hash_file(
    dir: BorrowedFd<'_>,
    name: &[u8],
    size: u64,
) -> io::Result<Option<(Fingerprint, String)>> {
    use rustix::io::Errno;
    let fd = match rustix::fs::openat(
        dir,
        OsStr::from_bytes(name),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR | Errno::NXIO) => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let stat = rustix::fs::fstat(&fd)?;
    let fingerprint = Fingerprint::of(&stat);
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile || fingerprint.size != size {
        return Ok(None);
    }
    let mut file = File::from(fd).take(size.saturating_add(1));
    let mut hash = Sha256::new();
    let mut buf = vec![0; 64 << 10];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        total += read as u64;
        hash.update(&buf[..read]);
    }
    if total != size {
        return Ok(None);
    }
    Ok(Some((fingerprint, hex(&hash.finalize()))))
}

// At most this many directories stay open. Past it, all but the root are
// closed and reopened on demand, still one component at a time.
const OPEN_DIRS: usize = 64;

// Directories of the host tree, each opened relative to its parent without
// following links, so no later step can resolve outside the root.
struct Tree {
    dirs: HashMap<Vec<u8>, OwnedFd>,
}

impl Tree {
    fn open(root: &Path) -> io::Result<Self> {
        let fd = rustix::fs::open(
            root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self {
            dirs: HashMap::from([(Vec::new(), fd)]),
        })
    }

    // The directory at `path`, or None if a component is not one.
    fn dir(&mut self, path: &[u8]) -> io::Result<Option<BorrowedFd<'_>>> {
        Ok(if self.ensure(path)? {
            self.dirs.get(path).map(AsFd::as_fd)
        } else {
            None
        })
    }

    fn ensure(&mut self, path: &[u8]) -> io::Result<bool> {
        use rustix::io::Errno;
        if self.dirs.contains_key(path) {
            return Ok(true);
        }
        if path.is_empty() {
            return Ok(false);
        }
        let (parent, name) = split(path);
        if !self.ensure(parent)? {
            return Ok(false);
        }
        let fd = match rustix::fs::openat(
            &self.dirs[parent],
            OsStr::from_bytes(name),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Ok(false),
            Err(err) => return Err(err.into()),
        };
        if self.dirs.len() >= OPEN_DIRS {
            self.dirs.retain(|path, _| path.is_empty());
        }
        self.dirs.insert(path.to_vec(), fd);
        Ok(true)
    }
}

// The host tree seen through the caller's selection, as a snapshot would
// capture it now. Views are memoized for one lookup.
struct Host<'a> {
    tree: Tree,
    include: &'a mut dyn FnMut(&Path) -> bool,
    gitlinks: &'a BTreeSet<PathBuf>,
    views: HashMap<Vec<u8>, View>,
}

#[derive(Clone)]
enum View {
    Absent,
    Directory,
    File(Fingerprint),
    Symlink(Vec<u8>),
    Unsupported,
}

fn host_error(err: impl std::fmt::Display) -> Miss {
    Miss::Error(err.to_string())
}

impl<'a> Host<'a> {
    fn new(
        root: &Path,
        include: &'a mut dyn FnMut(&Path) -> bool,
        gitlinks: &'a BTreeSet<PathBuf>,
    ) -> Result<Self, Miss> {
        Ok(Self {
            tree: Tree::open(root).map_err(host_error)?,
            include,
            gitlinks,
            views: HashMap::new(),
        })
    }

    // Returns whether any fingerprint was refreshed.
    fn check(&mut self, facts: &mut Facts) -> Result<bool, Miss> {
        if facts.whole {
            return Err(Miss::Changed(String::new()));
        }
        let mut refreshed = false;
        for (path, node) in &mut facts.nodes {
            let changed = || Miss::Changed(path.clone());
            let view = self.view(path.as_bytes())?;
            match (node, view) {
                (Node::Absent, View::Absent) | (Node::Directory, View::Directory) => {}
                (Node::Symlink(target), View::Symlink(current)) if *target == current => {}
                (
                    Node::File {
                        executable,
                        size,
                        sha256,
                        stat,
                    },
                    View::File(current),
                ) => {
                    if (current.mode & 0o100 != 0) != *executable || current.size != *size {
                        return Err(changed());
                    }
                    if *stat == Some(current) {
                        continue;
                    }
                    // Touched, replaced or recently written: compare contents.
                    let (parent, name) = split(path.as_bytes());
                    let Some(dir) = self.tree.dir(parent).map_err(host_error)? else {
                        return Err(changed());
                    };
                    match hash_file(dir, name, *size) {
                        Ok(Some((now, digest))) if now == current && digest == *sha256 => {
                            if !now.racy() {
                                *stat = Some(now);
                                refreshed = true;
                            }
                        }
                        Ok(_) => return Err(changed()),
                        Err(err) => return Err(host_error(err)),
                    }
                }
                _ => return Err(changed()),
            }
        }
        for (path, children) in &facts.listings {
            if self.listing(path)? != *children {
                return Err(Miss::Changed(path.clone()));
            }
        }
        Ok(refreshed)
    }

    fn view(&mut self, path: &[u8]) -> Result<View, Miss> {
        if let Some(view) = self.views.get(path) {
            return Ok(view.clone());
        }
        let view = self.compute(path)?;
        self.views.insert(path.to_vec(), view.clone());
        Ok(view)
    }

    fn compute(&mut self, path: &[u8]) -> Result<View, Miss> {
        use rustix::io::Errno;
        // The root was opened as a directory without following a link.
        if path.is_empty() {
            return Ok(View::Directory);
        }
        let relative = Path::new(OsStr::from_bytes(path));
        let (parent, name) = split(path);
        // A gitlink is captured as an empty directory.
        if !matches!(self.view(parent)?, View::Directory)
            || self.gitlinks.contains(Path::new(OsStr::from_bytes(parent)))
            || !(self.include)(relative)
        {
            return Ok(View::Absent);
        }
        let is_gitlink = self.gitlinks.contains(relative);
        let Some(dir) = self.tree.dir(parent).map_err(host_error)? else {
            return Ok(View::Absent);
        };
        let name = OsStr::from_bytes(name);
        let stat = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT | Errno::NOTDIR) => return Ok(View::Absent),
            Err(err) => return Err(host_error(err)),
        };
        if is_gitlink {
            return Ok(View::Directory);
        }
        Ok(match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => View::Directory,
            FileType::RegularFile => View::File(Fingerprint::of(&stat)),
            FileType::Symlink => match rustix::fs::readlinkat(dir, name, Vec::new()) {
                Ok(target) => View::Symlink(target.into_bytes()),
                Err(err) => return Err(host_error(err)),
            },
            _ => View::Unsupported,
        })
    }

    fn listing(&mut self, path: &str) -> Result<Vec<(String, Kind)>, Miss> {
        let changed = || Miss::Changed(path.to_owned());
        if !matches!(self.view(path.as_bytes())?, View::Directory) {
            return Err(changed());
        }
        if !path.is_empty() && self.gitlinks.contains(Path::new(path)) {
            return Ok(Vec::new());
        }
        let Some(dir) = self.tree.dir(path.as_bytes()).map_err(host_error)? else {
            return Err(changed());
        };
        // A fresh descriptor, so the listing starts at the beginning.
        let fd = rustix::fs::openat(
            dir,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(host_error)?;
        let mut names = Vec::new();
        for item in Dir::new(fd).map_err(host_error)? {
            let item = item.map_err(host_error)?;
            let name = item.file_name().to_bytes();
            if name != b"." && name != b".." {
                names.push(name.to_vec());
            }
        }
        names.sort_unstable();
        let mut children = Vec::new();
        for name in names {
            let mut child = path.as_bytes().to_vec();
            if !child.is_empty() {
                child.push(b'/');
            }
            child.extend_from_slice(&name);
            let kind = match self.view(&child)? {
                View::Absent => continue,
                View::Directory => Kind::Directory,
                View::File(_) => Kind::File,
                View::Symlink(_) => Kind::Symlink,
                View::Unsupported => return Err(changed()),
            };
            // A name that is not UTF-8 was not in the recorded listing.
            let Ok(name) = String::from_utf8(name) else {
                return Err(changed());
            };
            children.push((name, kind));
        }
        Ok(children)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct StoredResult {
    attribute: String,
    drv_path: String,
    output_name: Option<String>,
    derivations: BTreeMap<String, (BTreeMap<String, String>, serde_json::Value)>,
    sources: BTreeSet<String>,
    // Bodies follow the JSON document in this order.
    generated_sources: Vec<String>,
    // Text bodies follow the generated_sources blobs in this order.
    #[serde(default)]
    generated_texts: Vec<(String, BTreeSet<String>)>,
    #[serde(default)]
    generated_text_references: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    source_derivations: BTreeMap<String, String>,
    program: Option<String>,
    ignored_nix_config: Vec<String>,
}

impl From<&ResolvedInstallable> for StoredResult {
    fn from(resolved: &ResolvedInstallable) -> Self {
        let closure = &resolved.closure;
        Self {
            attribute: closure.attribute.clone(),
            drv_path: closure.drv_path.clone(),
            output_name: closure.output_name.clone(),
            derivations: closure
                .derivations
                .iter()
                .map(|(path, drv)| (path.clone(), (drv.outputs.clone(), drv.json.clone())))
                .collect(),
            sources: closure.sources.clone(),
            generated_sources: closure.generated_sources.keys().cloned().collect(),
            generated_texts: closure
                .generated_texts
                .iter()
                .map(|(path, text)| (path.clone(), text.references.clone()))
                .collect(),
            generated_text_references: closure.generated_text_references.clone(),
            source_derivations: closure.source_derivations.clone(),
            program: resolved.program.clone(),
            ignored_nix_config: resolved
                .ignored_nix_config
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
        }
    }
}

impl StoredResult {
    fn restore(
        &self,
        blobs: Vec<Vec<u8>>,
        text_blobs: Vec<Vec<u8>>,
    ) -> Option<ResolvedInstallable> {
        if blobs.len() != self.generated_sources.len()
            || text_blobs.len() != self.generated_texts.len()
        {
            return None;
        }
        let mut generated = BTreeMap::new();
        for (path, nar) in self.generated_sources.iter().zip(blobs) {
            // Each generated source is a NAR named by its own digest.
            let name = path
                .strip_prefix("/nix/store/")?
                .split_once('-')
                .map(|(_, name)| name)?;
            let expected =
                jdix_store::identity::nar(name, Sha256::digest(&nar).into(), &[]).ok()?;
            if expected != *path {
                return None;
            }
            generated.insert(path.clone(), nar);
        }
        let mut generated_texts = BTreeMap::new();
        for ((path, references), contents) in self.generated_texts.iter().zip(text_blobs) {
            if contents.len() > jdix_store::MAX_TEXT {
                return None;
            }
            let name = path
                .strip_prefix("/nix/store/")?
                .split_once('-')
                .map(|(_, name)| name)?;
            if name.ends_with(".drv") || references.contains(path) {
                return None;
            }
            let ref_slices: Vec<&str> = references.iter().map(String::as_str).collect();
            let expected = jdix_store::identity::text(name, &contents, &ref_slices).ok()?;
            if expected != *path {
                return None;
            }
            generated_texts.insert(
                path.clone(),
                GeneratedText {
                    contents,
                    references: references.clone(),
                },
            );
        }
        let ignored_nix_config = self
            .ignored_nix_config
            .iter()
            // Any other name is not from this evaluator.
            .map(|name| ignored_setting(name))
            .collect::<Option<Vec<_>>>()?;
        let derivations: BTreeMap<String, ClosureDerivation> = self
            .derivations
            .iter()
            .map(|(path, (outputs, json))| {
                (
                    path.clone(),
                    ClosureDerivation {
                        outputs: outputs.clone(),
                        json: json.clone(),
                    },
                )
            })
            .collect();
        if !derivations.contains_key(&self.drv_path) {
            return None;
        }
        for (path, aterm) in &self.source_derivations {
            let drv = derivations.get(path)?;
            let name = path
                .strip_prefix("/nix/store/")?
                .split_once('-')
                .map(|(_, name)| name)?;
            let inputs = drv.json.get("inputs")?;
            let mut refs = Vec::new();
            for input in inputs.get("drvs")?.as_object()?.keys() {
                refs.push(format!("/nix/store/{input}"));
            }
            for src in inputs.get("srcs")?.as_array()? {
                refs.push(format!("/nix/store/{}", src.as_str()?));
            }
            let ref_slices: Vec<&str> = refs.iter().map(String::as_str).collect();
            let expected = jdix_store::identity::text(name, aterm.as_bytes(), &ref_slices).ok()?;
            if expected != *path {
                return None;
            }
        }
        Some(ResolvedInstallable {
            closure: FlakeClosure {
                attribute: self.attribute.clone(),
                drv_path: self.drv_path.clone(),
                output_name: self.output_name.clone(),
                derivations,
                sources: self.sources.clone(),
                generated_sources: generated,
                generated_texts,
                generated_text_references: self.generated_text_references.clone(),
                source_derivations: self.source_derivations.clone(),
                imported_outputs: BTreeMap::new(),
            },
            program: self.program.clone(),
            ignored_nix_config,
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct Header {
    key: String,
    evaluator: String,
    // The NAR hash of the snapshot that was evaluated.
    snapshot: String,
    // Recorded for diagnostics. The lock file is also a traced node.
    lock: String,
    git: Option<StoredGit>,
    archive: bool,
    last_modified: Option<u64>,
    // Recorded for diagnostics. The facts already cover every node.
    identity: bool,
    metadata: bool,
    facts: Facts,
    fetches: Vec<StoredFetch>,
    drv_path: String,
    payload: Vec<u8>,
}

// An entry is a header section and a result section, each ending in the
// SHA-256 of its bytes, so a lookup can check the header alone. The header
// is MAGIC, FORMAT, the JSON length and the JSON. The result is the JSON
// length, the JSON, then each generated source as its length and bytes.
fn encode_header(stored: &Header) -> Option<Vec<u8>> {
    let json = serde_json::to_vec(stored).ok()?;
    let mut out = Vec::with_capacity(json.len() + 64);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&FORMAT.to_le_bytes());
    out.extend_from_slice(&(json.len() as u64).to_le_bytes());
    out.extend_from_slice(&json);
    let digest = Sha256::digest(&out);
    out.extend_from_slice(&digest);
    Some(out)
}

fn encode_result(resolved: &ResolvedInstallable) -> Option<Vec<u8>> {
    let stored = StoredResult::from(resolved);
    let blobs = &resolved.closure.generated_sources;
    let text_blobs = &resolved.closure.generated_texts;
    let json = serde_json::to_vec(&stored).ok()?;
    let total = json.len() as u64
        + blobs.values().map(|b| b.len() as u64 + 8).sum::<u64>()
        + text_blobs
            .values()
            .map(|t| t.contents.len() as u64 + 8)
            .sum::<u64>()
        + 40;
    if total > MAX_ENTRY {
        return None;
    }
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&(json.len() as u64).to_le_bytes());
    out.extend_from_slice(&json);
    for body in blobs.values() {
        out.extend_from_slice(&(body.len() as u64).to_le_bytes());
        out.extend_from_slice(body);
    }
    for text in text_blobs.values() {
        out.extend_from_slice(&(text.contents.len() as u64).to_le_bytes());
        out.extend_from_slice(&text.contents);
    }
    let digest = Sha256::digest(&out);
    out.extend_from_slice(&digest);
    Some(out)
}

fn take_len(bytes: &[u8]) -> Option<(usize, &[u8])> {
    let (len, rest) = bytes.split_at_checked(8)?;
    let len = usize::try_from(u64::from_le_bytes(len.try_into().ok()?)).ok()?;
    Some((len, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_of_request_is_saved_as_it_is() {
        let hash = "sha256-QMeo4s//veIq3I4siKqBWPU617n+nsMXGUwDX6LNG28=".to_owned();
        let url = "https://example.com/a?b=c&ref=d".to_owned();
        let rev = "0123456789abcdef0123456789abcdef01234567".to_owned();
        let mut requests = vec![
            LockedFetch::Tarball {
                url: url.clone(),
                nar_hash: hash.clone(),
            },
            LockedFetch::File {
                url: url.clone(),
                nar_hash: hash.clone(),
            },
            LockedFetch::Url {
                url: url.clone(),
                sha256: hash.clone(),
            },
        ];
        for nar_hash in [None, Some(hash.clone())] {
            requests.push(LockedFetch::GitHub {
                owner: "owner".into(),
                repo: "repo".into(),
                rev: rev.clone(),
                nar_hash: nar_hash.clone(),
            });
            requests.extend([false, true].map(|submodules| LockedFetch::Git {
                url: url.clone(),
                rev: rev.clone(),
                nar_hash: nar_hash.clone(),
                submodules,
            }));
        }
        for request in requests {
            let stored = StoredRequest::new(&request).unwrap();
            let json = serde_json::to_vec(&stored).unwrap();
            let read: StoredRequest = serde_json::from_slice(&json).unwrap();
            assert_eq!(read.restore(), request);
        }
    }
}
