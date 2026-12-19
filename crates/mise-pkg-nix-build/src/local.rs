//! Bind the local root and its lock to one immutable, in-memory snapshot.
use crate::{BuildError, ClosureProfile, FetchedSources, Installable, ResolvedInstallable};
use mise_pkg_nix_eval::verified::{FlakeClosure, LocalGitRevision, SourceOptions};
use mise_pkg_store::source::{LargeSource, SourceReads, SourceSnapshot, SourceTrace};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod imports;

const EMPTY_LOCK: &str = r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{}}}}"#;

/// A local path flake. The snapshot owns the contents of selected files,
/// including the lock. It does not grant network or build permissions.
pub struct LocalFlake {
    snapshot: SourceSnapshot,
    lock: String,
    flake_dir: String,
    git: Option<LocalGitRevision>,
    profile: ClosureProfile,
    omitted_gitlinks: bool,
    trace: Option<Arc<SourceTrace>>,
}

impl LocalFlake {
    /// Snapshot a trusted local source. See [mise_pkg_store::source::nar_from_directory]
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
        let snapshot = SourceSnapshot::capture(root, include, gitlinks)?;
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
            .file(&format!("{prefix}flake.nix"))
            .map_err(|err| BuildError::Invalid(format!("local flake.nix: {err}")))?;
        let lock = if has_lock {
            let bytes = source
                .file(&format!("{prefix}flake.lock"))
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
        Ok(Self {
            snapshot,
            lock,
            flake_dir: flake_dir.to_owned(),
            git: None,
            omitted_gitlinks: !gitlinks.is_empty(),
            profile: ClosureProfile::default(),
            trace: None,
        })
    }

    /// Read the selected manifest's literal `inputs.self.submodules` flag.
    /// Absent or false returns false. Unsupported self options and nonliteral
    /// values fail. This reads only the captured NAR, never evaluates outputs
    /// and does not authorize a checkout, network request or build.
    pub fn requests_submodules(&self) -> Result<bool, BuildError> {
        mise_pkg_nix_eval::verified::requests_submodules(
            &self.source()?,
            &self.flake_dir,
            self.profile,
        )
        .map_err(|err| BuildError::Invalid(format!("local flake.nix: {err}")))
    }

    /// Choose resource limits for every evaluation of this snapshot, including
    /// retries with additional Git trees or generated outputs. Each attempt has
    /// its own budget. Bound concurrency and total time independently.
    ///
    /// The default is [ClosureProfile::Standard]. Select [ClosureProfile::Nixpkgs]
    /// only for authenticated inputs and when memory for a larger evaluation is
    /// available. This grants no additional source, network or build permissions.
    #[must_use]
    pub fn with_closure_profile(mut self, profile: ClosureProfile) -> Self {
        self.profile = profile;
        self
    }

    /// Record which parts of the snapshot every later evaluation of it reads,
    /// for [crate::activation::ActivationCache::store]. Reads made directly
    /// through [Self::source] are not recorded. Recording costs a little
    /// memory per distinct path and grants nothing.
    #[must_use]
    pub fn with_read_trace(mut self) -> Self {
        self.trace = Some(Arc::new(SourceTrace::new()));
        self
    }

    /// What evaluations of this snapshot have read so far, or `None` without
    /// [Self::with_read_trace].
    pub fn read_trace(&self) -> Option<SourceReads> {
        self.trace.as_ref().map(|trace| trace.reads())
    }

    pub(crate) fn flake_dir(&self) -> &str {
        &self.flake_dir
    }

    pub(crate) fn git(&self) -> Option<&LocalGitRevision> {
        self.git.as_ref()
    }

    pub(crate) fn profile(&self) -> ClosureProfile {
        self.profile
    }

    pub(crate) fn lock(&self) -> &str {
        &self.lock
    }

    fn source_options(&self) -> SourceOptions<'_> {
        SourceOptions {
            git: self.git.as_ref(),
            profile: self.profile,
            ..Default::default()
        }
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
    /// must not have replaced any gitlinks with empty directories. No Git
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
    pub fn nar(&self) -> &[u8] {
        self.snapshot.nar()
    }

    /// Read the same snapshot to compare Git trees without reading worktree
    /// files or computing the NAR digest a second time.
    pub fn source(&self) -> io::Result<LargeSource<'_>> {
        self.snapshot.index()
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

    /// Check this snapshot's input declarations against its lock using only
    /// a caller-supplied offline cache. Authenticate the snapshot first.
    ///
    /// Verify every complete input under the [Self::fetch_with] archive limits,
    /// charging each label. Only regular flake.nix files enter the parser, up
    /// to 128 files and 1 MiB total, regardless of [Self::with_closure_profile].
    /// Every input needs an independent pin. Linked input manifests, ancestor
    /// aliases and expanded Git snapshots are unsupported. Declarations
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
        FetchedSources::inspect_declarations(&self.lock, root.file(&path)?, cache)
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
        let root = self.bound_source(inputs)?;
        inputs.resolve_installable_at(
            &root,
            &self.flake_dir,
            system,
            installable,
            self.source_options(),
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
        let root = self.bound_source(inputs)?;
        inputs.resolve_installable_at(
            &root,
            &self.flake_dir,
            system,
            installable,
            SourceOptions {
                fetcher: Some(fetcher),
                ..self.source_options()
            },
        )
    }

    fn bound_source(&self, inputs: &FetchedSources) -> Result<LargeSource<'_>, BuildError> {
        if self.lock != inputs.lock() {
            return Err(BuildError::Invalid(
                "local flake lock does not match fetched inputs".into(),
            ));
        }
        let source = self.source()?;
        Ok(match &self.trace {
            Some(trace) => source.traced(trace),
            None => source,
        })
    }
}
