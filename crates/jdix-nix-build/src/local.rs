//! Bind the local root and its lock to one immutable snapshot.
use crate::sources::{Accepted, SourceNar};
use crate::{BuildError, ClosureProfile, FetchedSources, Installable, ResolvedInstallable};
use jdix_nix_eval::locked_inputs::SeparateInputs;
use jdix_nix_eval::verified::{FlakeClosure, LocalGitRevision, SourceOptions};
use jdix_nix_eval::{Suggestion, Suggestions};
use jdix_store::source::{
    LargeSource, PinnedArchive, SourceReads, SourceSnapshot, SourceTrace, Spool,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

mod contents;
mod imports;
#[cfg(test)]
mod tests;
mod untracked;

use contents::Contents;

const EMPTY_LOCK: &str = r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{}}}}"#;

/// A local path flake. The snapshot owns the contents of selected files,
/// including the lock. It does not grant network or build permissions.
/// Clones share the contents.
#[derive(Clone)]
pub struct LocalFlake {
    snapshot: Contents,
    lock: String,
    overridden_inputs: Vec<String>,
    lock_override: bool,
    // See [Self::accept_replaced_inputs].
    accept_replaced: bool,
    // See [Self::accept_separate_inputs]. Clones share the list, and nothing is removed
    // from it, so an evaluation never hides what another one accepted.
    separate: Option<Arc<SeparateInputs>>,
    // Clones share it, as they share the names in the flake.
    suggestions: Arc<Suggestions>,
    flake_dir: String,
    git: Option<LocalGitRevision>,
    last_modified: Option<u64>,
    profile: ClosureProfile,
    omitted_gitlinks: bool,
    archive: bool,
    // The Git worktree of the snapshot, to explain a file it lacks.
    checkout: Option<PathBuf>,
}

impl LocalFlake {
    /// Snapshot a trusted local source. See [jdix_store::source::nar_from_directory]
    /// for path selection. An input-free flake can omit its lock, in which case no
    /// synthetic file is added to the source tree. A present lock must be
    /// readable inside that tree. No host paths are read during evaluation.
    pub fn snapshot(root: &Path, include: impl FnMut(&Path) -> bool) -> Result<Self, BuildError> {
        Self::snapshot_at(root, "", include)
    }

    /// Snapshot an entire source tree and select a flake within it. `flake_dir`
    /// is a canonical slash-separated path relative to `root`, or empty.
    /// Each component names a directory in the snapshot.
    /// The selected flake and its adjacent lock are read from the complete
    /// snapshot, which also preserves any files the flake imports from siblings.
    pub fn snapshot_at(
        root: &Path,
        flake_dir: &str,
        include: impl FnMut(&Path) -> bool,
    ) -> Result<Self, BuildError> {
        Self::snapshot_at_with_gitlinks(root, flake_dir, include, &BTreeSet::new())
    }

    /// Like [Self::snapshot_at] for a Git worktree with submodule fetching
    /// disabled. Supply Git index paths with mode 160000 relative to `root`.
    /// Select the gitlinks and their parents with `include`. A selected,
    /// present gitlink becomes an empty directory, even when replaced by
    /// a file or symlink. Missing gitlinks are omitted. The caller determines
    /// the revision and dirty state separately.
    pub fn snapshot_at_with_gitlinks(
        root: &Path,
        flake_dir: &str,
        include: impl FnMut(&Path) -> bool,
        gitlinks: &BTreeSet<PathBuf>,
    ) -> Result<Self, BuildError> {
        Self::snapshot_spooled(root, flake_dir, include, gitlinks, None)
    }

    /// Like [Self::snapshot_at_with_gitlinks], but keep a source of more than 8 MiB in a
    /// temporary file in `spool`, and not in memory as the other functions do. The file
    /// has no name, and what is read from it is checked. If it cannot be written, for
    /// example because the disk is full, the source stays in memory, and
    /// [Self::kept_in_memory] says why.
    pub fn snapshot_spooled(
        root: &Path,
        flake_dir: &str,
        include: impl FnMut(&Path) -> bool,
        gitlinks: &BTreeSet<PathBuf>,
        spool: Option<&Spool>,
    ) -> Result<Self, BuildError> {
        let archive = PinnedArchive::capture(root, include, gitlinks, spool)?;
        Self::from_contents(Contents::captured(archive), flake_dir, !gitlinks.is_empty())
    }

    /// Build a flake snapshot from a verified [PinnedArchive], such as one
    /// fetched from a remote repository or tarball. `flake_dir` is a canonical
    /// slash-separated directory path within the archive, or empty.
    pub fn from_archive(archive: PinnedArchive, flake_dir: &str) -> Result<Self, BuildError> {
        let snapshot = SourceSnapshot::from_pinned(archive)?;
        Self::from_contents(Contents::Loaded(snapshot), flake_dir, false)
    }

    /// Like [Self::from_archive], but leave a large archive in its file, which has to
    /// stay as it is. Only [Self::try_nar] loads all of it.
    pub(crate) fn from_verified(
        archive: PinnedArchive,
        flake_dir: &str,
    ) -> Result<Self, BuildError> {
        Self::from_contents(Contents::archive(archive), flake_dir, false)
    }

    fn from_contents(
        snapshot: Contents,
        flake_dir: &str,
        omitted_gitlinks: bool,
    ) -> Result<Self, BuildError> {
        let source = snapshot.index()?;
        let (resolved, _) = source.resolve(flake_dir)?;
        if resolved != flake_dir {
            return Err(BuildError::Invalid(
                "expected an exact local flake directory".into(),
            ));
        }
        let has_lock = source
            .read_dir(flake_dir)?
            .any(|(name, _)| name == b"flake.lock");
        let prefix = if flake_dir.is_empty() {
            String::new()
        } else {
            format!("{flake_dir}/")
        };
        source
            .file_contents(&format!("{prefix}flake.nix"))
            .map_err(|err| BuildError::Invalid(format!("flake.nix: {err}")))?;
        let lock = if has_lock {
            let failed = |err| BuildError::Invalid(format!("flake.lock: {err}"));
            let contents = source
                .file_contents(&format!("{prefix}flake.lock"))
                .map_err(failed)?;
            crate::sources::check_lock_size(contents.len())?;
            let bytes = contents.bytes().map_err(failed)?;
            std::str::from_utf8(bytes)
                .map_err(|_| BuildError::Invalid("flake.lock is not UTF-8".into()))?
        } else {
            EMPTY_LOCK
        }
        .to_owned();
        Ok(Self {
            snapshot,
            lock,
            overridden_inputs: Vec::new(),
            lock_override: false,
            accept_replaced: false,
            separate: None,
            suggestions: Arc::default(),
            flake_dir: flake_dir.to_owned(),
            git: None,
            last_modified: None,
            omitted_gitlinks,
            archive: false,
            checkout: None,
            profile: ClosureProfile::default(),
        })
    }

    /// Whether this Git tree needs the files of its submodules: the selected
    /// manifest's literal `inputs.self.submodules` flag. Absent or false
    /// returns false. Unsupported self options and nonliteral values fail.
    /// Nix ignores the flag outside a Git tree, so this returns false after
    /// [with_archive_source](Self::with_archive_source). It reads only the
    /// captured NAR, never evaluates outputs and does not authorize a checkout,
    /// network request or build.
    pub fn requests_submodules(&self) -> Result<bool, BuildError> {
        if self.archive {
            return Ok(false);
        }
        jdix_nix_eval::verified::requests_submodules(&self.source()?, &self.flake_dir, self.profile)
            .map_err(|err| BuildError::Invalid(format!("flake.nix: {err}")))
    }

    /// Choose resource limits for every evaluation of this snapshot, including
    /// retries with additional Git trees. Each attempt has its own budget, which
    /// covers the outputs it realizes on the way. Bound concurrency and total time
    /// independently.
    ///
    /// The default is [ClosureProfile::Standard]. Select [ClosureProfile::Nixpkgs]
    /// only for authenticated inputs and when memory for a larger evaluation is
    /// available. This grants no additional source, network or build permissions.
    #[must_use]
    pub fn with_closure_profile(mut self, profile: ClosureProfile) -> Self {
        self.profile = profile;
        self
    }

    pub(crate) fn flake_dir(&self) -> &str {
        &self.flake_dir
    }

    pub(crate) fn git(&self) -> Option<&LocalGitRevision> {
        self.git.as_ref()
    }

    pub(crate) fn is_archive(&self) -> bool {
        self.archive
    }

    // The time evaluated code sees for a tree without Git metadata.
    pub(crate) fn last_modified(&self) -> Option<u64> {
        self.last_modified.filter(|_| self.git.is_none())
    }

    pub(crate) fn has_overrides(&self) -> bool {
        self.lock_override
    }

    pub(crate) fn profile(&self) -> ClosureProfile {
        self.profile
    }

    pub fn lock(&self) -> &str {
        &self.lock
    }

    /// Replace the lock used to fetch and evaluate inputs in memory without
    /// modifying the flake's source snapshot or writing `flake.lock` on disk.
    /// Do not look up an [activation](crate::activation::ActivationCache)
    /// for such a flake: entries describe the lock file on disk.
    pub fn set_lock_override(&mut self, lock: String, overridden_inputs: Vec<String>) {
        self.lock = lock;
        self.overridden_inputs = overridden_inputs;
        self.lock_override = true;
        self.accept_replaced = false;
        self.separate = None;
    }

    /// Let evaluation use inputs that the lock has from another source than their flake
    /// declares, as Nix does. An override in an earlier `jdix lock` or `nix flake lock`
    /// leaves such inputs, and a changed `flake.lock` can have them without a sign of it
    /// in `flake.nix`. Without this call, they are an error that names both sources.
    ///
    /// **Nothing else tells the user.** The caller must show what this returns, for
    /// example as [replaced_input_warnings](crate::replaced_input_warnings), on each use
    /// of the flake: before evaluating it or looking up a saved evaluation. This reads
    /// only the lock, so neither the code of the flake nor a later error changes the
    /// answer. It is empty for most locks. Inputs that
    /// [Self::set_lock_override] names are left out, because the user has just chosen
    /// their source. That method also takes this permission back.
    #[must_use = "nothing else tells the user about these inputs"]
    pub fn accept_replaced_inputs(&mut self) -> Vec<crate::ReplacedInput> {
        self.accept_replaced = true;
        self.replaced_inputs()
    }

    /// Let evaluation use a pin of its own in the lock for an input that a flake below
    /// the root has follow another one, as Nix does. An override in an earlier
    /// `jdix lock` or `nix flake lock` leaves such pins. Without this call, they are an
    /// error. The pin must be complete and what the flake with that input declares, and
    /// anything that the root's `flake.nix` says must still match the lock.
    ///
    /// **Nothing else tells the user.** Only the declarations of the inputs show them, so
    /// the caller must show what [Self::separate_inputs] returns after each evaluation,
    /// also one that failed, for example with
    /// [separate_input_warning](crate::separate_input_warning). An evaluation with such an
    /// input is never saved. [Self::set_lock_override] takes this permission back.
    pub fn accept_separate_inputs(&mut self) {
        self.separate.get_or_insert_default();
    }

    /// The inputs that any evaluation of this flake or its clones has used so far by the
    /// permission of [Self::accept_separate_inputs], once each. A later evaluation can add
    /// to them but removes none. Empty for most locks.
    #[must_use = "nothing else tells the user about these inputs"]
    pub fn separate_inputs(&self) -> Vec<crate::SeparateInput> {
        let separate = self.separate.as_ref();
        separate.map_or_else(Vec::new, |separate| separate.list())
    }

    /// What to say about a name that isn't there, such as `did you mean hello?`, if that
    /// is why an evaluation of this snapshot failed with `error`. It is one line without control
    /// characters, and the message of `error` doesn't have it. Only names that the
    /// evaluation had already seen are compared, so this neither evaluates nor fetches
    /// anything.
    pub fn suggestion(&self, error: &BuildError) -> Option<Suggestion> {
        self.suggestions.find(&error.to_string())
    }

    fn accepted(&self) -> Accepted<'_> {
        Accepted {
            replaced: self.accept_replaced,
            separate: self.separate.as_deref(),
            suggestions: Some(&self.suggestions),
        }
    }

    fn replaced_inputs(&self) -> Vec<crate::ReplacedInput> {
        let replaced = crate::replaced_inputs(&self.lock).unwrap_or_default();
        let chosen = |input: &crate::ReplacedInput| {
            let path = input.input.join("/");
            self.overridden_inputs.contains(&path)
        };
        replaced
            .into_iter()
            .filter(|input| !chosen(input))
            .collect()
    }

    // Whether evaluation refuses this flake for such an input.
    pub(crate) fn refuses_replaced_inputs(&self) -> bool {
        !self.accept_replaced && !self.replaced_inputs().is_empty()
    }

    fn source_options(&self) -> SourceOptions<'_> {
        SourceOptions {
            git: self.git.as_ref(),
            archive: self.archive,
            last_modified: self.last_modified,
            profile: self.profile,
            overridden_inputs: &self.overridden_inputs,
            ..Default::default()
        }
    }

    /// State that this snapshot is an archive, such as a GitHub tarball, or a
    /// plain directory, and not a Git tree. As in Nix, `inputs.self.submodules`
    /// and `inputs.self.lfs` then have no effect, and `self` has no
    /// `submodules` attribute. Never use this for a Git tree: evaluation would
    /// accept it without the submodule files that the flake asks for.
    #[must_use]
    pub fn with_archive_source(mut self) -> Self {
        self.archive = true;
        self
    }

    /// Attach a modification timestamp for a non-Git snapshot (such as a
    /// fetched tarball). Ignored when Git metadata is also attached.
    #[must_use]
    pub fn with_last_modified(mut self, last_modified: u64) -> Self {
        self.last_modified = Some(last_modified);
        self
    }

    /// Attach metadata for a clean Git snapshot without submodules. Supply
    /// the authenticated HEAD revision, commit timestamp and optional count
    /// of reachable commits. The caller must compare the snapshot to HEAD.
    pub fn with_git_revision(
        mut self,
        revision: &str,
        last_modified: u64,
        rev_count: Option<u64>,
    ) -> Result<Self, BuildError> {
        self.git = Some(
            LocalGitRevision::clean(revision, last_modified, rev_count)
                .map_err(|err| BuildError::Invalid(err.to_string()))?,
        );
        Ok(self)
    }

    /// Bind a clean root snapshot containing verified tracked submodule files.
    /// The caller must verify HEAD and each recursive gitlink commit and tree,
    /// exclude Git metadata and untracked files, and independently authenticate
    /// the expected SHA-256 SRI of the complete expanded NAR. The snapshot
    /// must not have replaced any gitlinks with empty directories. For
    /// `inputs.self.submodules`, Nix reads every file as Git stores it, so the
    /// snapshot must not contain line endings, `$Id$` keywords or encodings
    /// that `.gitattributes` changed during the checkout. No Git
    /// operation or network access is performed here.
    pub fn with_git_submodules(
        mut self,
        revision: &str,
        last_modified: u64,
        rev_count: Option<u64>,
        expected_hash: &str,
    ) -> Result<Self, BuildError> {
        if self.omitted_gitlinks || expected_hash != self.nar_hash() {
            return Err(BuildError::Invalid("expanded Git snapshot required".into()));
        }
        self.git = Some(
            LocalGitRevision::clean_with_submodules(
                revision,
                last_modified,
                rev_count,
                expected_hash,
            )
            .map_err(|err| BuildError::Invalid(err.to_string()))?,
        );
        Ok(self)
    }

    /// Attach metadata for a dirty tracked working tree without submodules.
    /// The caller supplies the authenticated HEAD revision and timestamp and
    /// checks that the snapshot contains the tracked working tree contents.
    pub fn with_dirty_git_revision(
        mut self,
        revision: &str,
        last_modified: u64,
    ) -> Result<Self, BuildError> {
        self.git = Some(
            LocalGitRevision::dirty(revision, last_modified)
                .map_err(|err| BuildError::Invalid(err.to_string()))?,
        );
        Ok(self)
    }

    /// SHA-256 SRI of the root. Compare with any saved pin before fetching.
    pub fn nar_hash(&self) -> &str {
        self.snapshot.nar_hash()
    }

    /// Exact bytes for replay or source materialization.
    ///
    /// # Panics
    ///
    /// The source of a remote flake can still be in the file of its
    /// [ReferenceCache](crate::ReferenceCache), and a large local one in a temporary file,
    /// also if `Session` in `jdix-flake` opened it. The first call then reads all of it,
    /// and panics if the file cannot be read or was changed. Prefer [Self::try_nar], which returns that as an error.
    pub fn nar(&self) -> &[u8] {
        self.try_nar()
            .expect("the file of a flake's source stays readable and unchanged")
    }

    /// Exact bytes for replay or source materialization. The source of a remote flake can
    /// still be in a file of the cache, and a large local one in a temporary file. The first call then reads all of it into memory,
    /// and it is an error if the file cannot be read or was changed. To read only some of
    /// its files, use [Self::source].
    pub fn try_nar(&self) -> io::Result<&[u8]> {
        self.snapshot.nar()
    }

    /// Why [Self::snapshot_spooled] kept a large source in memory, for a log.
    pub fn kept_in_memory(&self) -> Option<&str> {
        self.snapshot.kept_in_memory()
    }

    pub(crate) fn source_nar(&self) -> SourceNar<'_> {
        self.snapshot.source_nar()
    }

    pub(crate) fn nar_digest(&self) -> Result<[u8; 32], BuildError> {
        self.snapshot.nar_digest()
    }

    /// Whether this is a downloaded archive, so that no directory of this machine has
    /// its files.
    pub(crate) fn is_detached(&self) -> bool {
        self.snapshot.is_archive()
    }

    /// Read the same snapshot to compare Git trees without reading worktree
    /// files or computing the NAR digest a second time.
    pub fn source(&self) -> io::Result<LargeSource<'_>> {
        self.snapshot.index()
    }

    /// Refuse a downloaded flake whose lock has an input with a local path, in any
    /// spelling and whether or not it is pinned. Call this before
    /// [Self::substitute_paths] and the fetch methods, which cannot tell that the
    /// snapshot was downloaded and read a pinned local repository. A relative path
    /// is part of a source and is fine, and so is nixpkgs as the exact store path
    /// that its `narHash` gives, since nothing opens that path. This opens nothing.
    ///
    /// To replace such inputs, use [FlakeLocker](crate::FlakeLocker) with
    /// `downloaded_root()` instead, which makes the same check for the others.
    pub fn refuse_local_inputs(&self) -> Result<(), BuildError> {
        crate::sources::check_downloaded_lock(&self.lock)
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

    /// Resolve the lock with a transport that can also fetch `git` inputs,
    /// as described by [FetchedSources::fetch_with]. As for [Self::fetch],
    /// the caller must authorize this root first.
    pub fn fetch_with<R: Read>(
        &self,
        cache: &dyn crate::SourceCache,
        send: impl FnMut(&crate::Request<'_>) -> io::Result<R>,
    ) -> Result<FetchedSources, BuildError> {
        FetchedSources::fetch_with(&self.lock, Sha256::digest(&self.lock).into(), cache, send)
    }

    /// Substitute the lock's missing nixpkgs store path inputs into `cache`,
    /// as described by [FetchedSources::substitute_paths]. Call this before
    /// [Self::fetch_with]. As for [Self::fetch], the caller must authorize
    /// this root first.
    pub fn substitute_paths<R: Read>(
        &self,
        cache: &dyn crate::SourceCache,
        client: &jdix_store::Client,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<usize, BuildError> {
        let digest = Sha256::digest(&self.lock).into();
        FetchedSources::substitute_paths(&self.lock, digest, cache, client, fetch)
    }

    /// Like [Self::substitute_paths], but only report a path that cannot be
    /// had, as described by [FetchedSources::substitute_available]. Call this
    /// before [Self::fetch_available], and [Self::refuse_local_inputs] before
    /// both if the flake was downloaded.
    pub fn substitute_available<R: Read>(
        &self,
        cache: &dyn crate::SourceCache,
        client: &jdix_store::Client,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<crate::MissingPaths, BuildError> {
        let digest = Sha256::digest(&self.lock).into();
        FetchedSources::substitute_available(&self.lock, digest, cache, client, fetch)
    }

    /// Like [Self::fetch_with], but only record an input that cannot be had,
    /// as described by [FetchedSources::fetch_available]. Evaluation fails
    /// once it needs that input.
    ///
    /// Call [Self::refuse_local_inputs] first if the flake was downloaded. This
    /// cannot tell, and reads a pinned local repository or records another
    /// local path as unavailable.
    pub fn fetch_available<R: Read>(
        &self,
        cache: &dyn crate::SourceCache,
        send: impl FnMut(&crate::Request<'_>) -> io::Result<R>,
    ) -> Result<FetchedSources, BuildError> {
        FetchedSources::fetch_available_with(
            &self.lock,
            cache,
            (&self.overridden_inputs, self.accept_replaced),
            send,
        )
    }

    /// Check this snapshot's input declarations against its lock using only
    /// a caller-supplied offline cache. Authenticate the snapshot first.
    ///
    /// Verify every complete input under the [Self::fetch_with] archive limits,
    /// charging each label. Only regular flake.nix files enter the parser, up
    /// to 128 files and 1 MiB total, regardless of [Self::with_closure_profile].
    /// Every input needs an independent pin. Linked input manifests, relative
    /// path inputs and expanded Git snapshots are unsupported. Declarations
    /// requesting submodules also fail.
    /// A missing entry is an error. No downloads, writes or output evaluation.
    /// This grants no permissions. Fetch and verify again before evaluation.
    pub fn check_cached_declarations(
        &self,
        cache: &dyn crate::SourceCache,
    ) -> Result<(), BuildError> {
        // File-map reconciliation assumes submodules are disabled. Do not
        // let an explicit false declaration pass on an expanded snapshot.
        if self
            .git
            .as_ref()
            .is_some_and(LocalGitRevision::has_submodules)
        {
            return Err(BuildError::Unsupported(
                "cached declaration checks cannot bind expanded Git snapshots".into(),
            ));
        }
        let root = self.source()?;
        let path = if self.flake_dir.is_empty() {
            "flake.nix".into()
        } else {
            format!("{}/flake.nix", self.flake_dir)
        };
        FetchedSources::inspect_declarations(
            &self.lock,
            root.file(&path)?,
            cache,
            &self.overridden_inputs,
            self.accept_replaced,
        )
    }

    /// Evaluate one package from this snapshot and its verified inputs.
    /// Multiple packages can reuse the same downloads.
    pub fn closure(
        &self,
        inputs: &FetchedSources,
        system: &str,
        package: &str,
    ) -> Result<FlakeClosure, BuildError> {
        self.installable_closure(inputs, system, Installable::Package(package))
    }

    /// Evaluate a package, development shell or app from this snapshot.
    /// The result contains build metadata and does not execute anything.
    pub fn installable_closure(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
    ) -> Result<FlakeClosure, BuildError> {
        Ok(self
            .resolve_installable(inputs, system, installable)?
            .closure)
    }

    /// Evaluate an installable and retain its untrusted logical program path
    /// when selecting an app. The result does not authorize running a program.
    pub fn resolve_installable(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
    ) -> Result<ResolvedInstallable, BuildError> {
        let trace = SourceTrace::new();
        let root = self.explained_source(inputs, &trace)?;
        inputs.resolve_installable_at(
            (&root, &self.flake_dir),
            system,
            installable,
            self.source_options(),
            self.accepted(),
            |err| self.explain(&trace, err),
        )
    }

    /// Like [Self::resolve_installable], fetching sources the evaluated code
    /// locks itself through `fetcher`, such as [crate::LockedFetches].
    /// Unlocked fetches fail as in Nix's pure evaluation mode.
    pub fn resolve_installable_with_fetches(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        fetcher: &dyn crate::LockedFetcher,
    ) -> Result<ResolvedInstallable, BuildError> {
        self.resolve_installable_with_env(inputs, system, installable, fetcher, None)
    }

    /// Like [Self::resolve_installable_with_fetches], supplying variables
    /// that `builtins.getEnv` may read (as with `--impure`). `None` keeps
    /// evaluation pure: every name reads as `""`.
    pub fn resolve_installable_with_env(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        fetcher: &dyn crate::LockedFetcher,
        environment: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<ResolvedInstallable, BuildError> {
        let trace = SourceTrace::new();
        let root = self.explained_source(inputs, &trace)?;
        inputs.resolve_installable_at(
            (&root, &self.flake_dir),
            system,
            installable,
            SourceOptions {
                fetcher: Some(fetcher),
                environment,
                ..self.source_options()
            },
            self.accepted(),
            |err| self.explain(&trace, err),
        )
    }

    /// Evaluate and print an attribute of this snapshot, as `nix eval`
    /// does, fetching sources the evaluated code locks itself through
    /// `fetcher`. Nothing is built or run.
    pub fn evaluate_attribute(
        &self,
        inputs: &FetchedSources,
        system: &str,
        request: jdix_nix_eval::verified::AttributeRequest<'_>,
        fetcher: Option<&dyn crate::LockedFetcher>,
    ) -> Result<jdix_nix_eval::verified::EvaluatedAttribute, BuildError> {
        let trace = SourceTrace::new();
        let root = self.explained_source(inputs, &trace)?;
        inputs
            .evaluate_attribute_at(
                &root,
                &self.flake_dir,
                system,
                request,
                SourceOptions {
                    fetcher,
                    ..self.source_options()
                },
                self.accepted(),
            )
            .map_err(|err| match err {
                BuildError::Eval(err) => BuildError::Eval(self.explain(&trace, err)),
                other => other,
            })
    }

    /// Like [Self::resolve_installable_with_fetches], recording which parts
    /// of the snapshot this evaluation reads, for
    /// [crate::activation::ActivationCache::store]. Recording costs a little
    /// memory per distinct path and grants nothing.
    pub fn resolve_installable_traced(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        fetcher: Option<&dyn crate::LockedFetcher>,
    ) -> Result<TracedResolution, BuildError> {
        self.trace(
            inputs,
            system,
            installable,
            fetcher,
            |root, trace, fetcher| {
                inputs.resolve_installable_at(
                    (root, &self.flake_dir),
                    system,
                    installable,
                    SourceOptions {
                        fetcher,
                        ..self.source_options()
                    },
                    self.accepted(),
                    |err| self.explain(trace, err),
                )
            },
        )
    }

    // Evaluate with `evaluate`, which gets the traced snapshot and a fetcher
    // that notes its use, and keep what the result depended on.
    fn trace(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        fetcher: Option<&dyn crate::LockedFetcher>,
        evaluate: impl FnOnce(
            &LargeSource<'_>,
            &SourceTrace,
            Option<&dyn crate::LockedFetcher>,
        ) -> Result<ResolvedInstallable, BuildError>,
    ) -> Result<TracedResolution, BuildError> {
        let trace = SourceTrace::new();
        let root = self.bound_source(inputs)?.traced(&trace);
        let snapshot = root.nar_hash().to_owned();
        let recorded = fetcher.map(|inner| Recorded {
            inner,
            fetches: Mutex::default(),
        });
        let resolved = evaluate(
            &root,
            &trace,
            recorded
                .as_ref()
                .map(|fetcher| fetcher as &dyn crate::LockedFetcher),
        )?;
        Ok(TracedResolution {
            resolved,
            reads: trace.reads(),
            context: TracedContext {
                snapshot,
                flake_dir: self.flake_dir.clone(),
                profile: self.profile,
                git: self.git.clone(),
                archive: self.archive,
                last_modified: self.last_modified(),
                system: system.to_owned(),
                installable: format!("{installable:?}"),
            },
            overridden: self.has_overrides(),
            fetches: recorded.map_or_else(Vec::new, |fetcher| {
                let fetches = fetcher.fetches.into_inner();
                fetches.unwrap_or_else(PoisonError::into_inner)
            }),
            imported: false,
            separate: !self.separate_inputs().is_empty(),
            incomplete: !inputs.unavailable().is_empty(),
        })
    }

    /// The [activation](crate::activation::ActivationCache) key of an
    /// installable of this snapshot. `root` is the absolute source root it
    /// was captured from. For a flake from an archive, it is any relative path that
    /// names the source, such as a hash of its URL. See
    /// [ActivationKey::salt](crate::activation::ActivationKey::salt) for
    /// what `salt` must hold.
    pub fn activation_key<'a>(
        &'a self,
        root: &'a Path,
        system: &'a str,
        installable: Installable<'a>,
        salt: &'a [u8],
    ) -> crate::activation::ActivationKey<'a> {
        crate::activation::ActivationKey {
            root,
            flake_dir: &self.flake_dir,
            system,
            installable,
            profile: self.profile,
            salt,
        }
    }

    fn bound_source(&self, inputs: &FetchedSources) -> Result<LargeSource<'_>, BuildError> {
        if self.lock != inputs.lock() {
            return Err(BuildError::Invalid(
                "flake.lock does not match the fetched inputs".into(),
            ));
        }
        Ok(self.source()?)
    }
}

/// An evaluation result and the parts of the snapshot that evaluation
/// read, from [LocalFlake::resolve_installable_traced].
#[derive(Debug)]
pub struct TracedResolution {
    resolved: ResolvedInstallable,
    reads: SourceReads,
    context: TracedContext,
    overridden: bool,
    fetches: Vec<TracedFetch>,
    imported: bool,
    separate: bool,
    incomplete: bool,
}

// Everything besides the reads that the evaluation depended on.
#[derive(Debug, PartialEq)]
pub(crate) struct TracedContext {
    // The NAR hash of the snapshot that was evaluated.
    pub(crate) snapshot: String,
    pub(crate) flake_dir: String,
    pub(crate) profile: ClosureProfile,
    pub(crate) git: Option<LocalGitRevision>,
    pub(crate) archive: bool,
    pub(crate) last_modified: Option<u64>,
    pub(crate) system: String,
    pub(crate) installable: String,
}

impl TracedResolution {
    /// The evaluation result.
    pub fn resolved(&self) -> &ResolvedInstallable {
        &self.resolved
    }

    /// Take the evaluation result.
    pub fn into_resolved(self) -> ResolvedInstallable {
        self.resolved
    }

    /// What the evaluation read from the snapshot.
    pub fn reads(&self) -> &SourceReads {
        &self.reads
    }

    // What the evaluation was of, besides the reads.
    pub(crate) fn context(&self) -> &TracedContext {
        &self.context
    }

    // Whether the lock was replaced in memory, which no read shows.
    pub(crate) fn overridden(&self) -> bool {
        self.overridden
    }

    // Whether evaluation asked for a derivation output.
    pub(crate) fn imported(&self) -> bool {
        self.imported
    }

    // Whether [LocalFlake::accept_separate_inputs] was needed, here or in another
    // evaluation of the same flake. A saved result could not say so.
    pub(crate) fn separate(&self) -> bool {
        self.separate
    }

    // Whether a locked input could not be had. The result does not depend on
    // it, but a later evaluation could have it and refuse its contents.
    pub(crate) fn incomplete(&self) -> bool {
        self.incomplete
    }

    // Every source that evaluated code fetched, in order.
    pub(crate) fn fetches(&self) -> &[TracedFetch] {
        &self.fetches
    }
}

// A source that evaluated code fetched, and all that it saw of it. No hash
// covers the time, so it is kept too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TracedFetch {
    pub(crate) request: crate::LockedFetch,
    // None if the fetch failed.
    pub(crate) found: Option<(String, u64)>,
}

// Notes what evaluated code fetched.
struct Recorded<'a> {
    inner: &'a dyn crate::LockedFetcher,
    fetches: Mutex<Vec<TracedFetch>>,
}

impl crate::LockedFetcher for Recorded<'_> {
    fn fetch(
        &self,
        request: &crate::LockedFetch,
    ) -> Result<jdix_nix_eval::verified::FetchedArchive<'_>, String> {
        let answer = self.inner.fetch(request);
        self.fetches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(TracedFetch {
                request: request.clone(),
                found: answer
                    .as_ref()
                    .ok()
                    .map(|fetched| (fetched.nar_hash.to_owned(), fetched.last_modified)),
            });
        answer
    }
}
