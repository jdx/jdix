//! Additional, explicitly authorized fetchTree sources. They have no flake
//! labels, edges or outputs and cannot satisfy a missing lock input.

use super::{LocalGitRevision, Meta};
use crate::locked_inputs::{FetchPin, Forge, Graph, MAX_NODES, Source};
use crate::{Error, Result};
use jdix_store::source::LargeSource;
use std::collections::{BTreeMap, BTreeSet};

/// A caller-authenticated archive for non-flake `builtins.fetchTree`
/// requests. Supplying it grants access to the whole tree for this evaluation.
pub struct FetchTree<'a> {
    pub(crate) pin: TreePin<'a>,
    pub(super) archive: &'a LargeSource<'a>,
}

#[derive(Clone, Copy)]
pub(crate) enum TreePin<'a> {
    GitHub(&'a Source),
    ShallowGit {
        url: &'a str,
        rev: &'a str,
        hash: &'a str,
        modified: u64,
    },
}

impl TreePin<'_> {
    pub(crate) fn info(self) -> Vec<(&'static str, Meta)> {
        match self {
            Self::GitHub(pin) => super::source_info(pin),
            Self::ShallowGit {
                rev,
                hash,
                modified,
                ..
            } => {
                let mut info = super::revision_fields(rev, hash);
                info.push(("submodules", Meta::Bool(false)));
                info.extend(super::modified_fields(modified));
                info
            }
        }
    }
}

impl<'a> FetchTree<'a> {
    /// Bind a trusted, default-host GitHub archive pin to verified NAR bytes.
    ///
    /// The caller must independently authenticate the owner, repository,
    /// full revision, Unix timestamp and SHA-256 NAR hash **together**.
    /// A hash computed from downloaded bytes or supplied by the evaluated
    /// expression alone cannot establish that binding. This constructor
    /// checks the pin shape and archive hash. It cannot prove Git history.
    pub fn from_trusted_pin(pin: &'a Source, archive: &'a LargeSource<'a>) -> Result<Self> {
        if !pin.is_github_tree() || pin.nar_hash != archive.nar_hash() {
            return Err(Error::InvalidPackage(
                "invalid GitHub fetchTree pin or archive",
            ));
        }
        Ok(Self {
            pin: TreePin::GitHub(pin),
            archive,
        })
    }

    /// Bind a caller-authenticated shallow Git snapshot for an explicit
    /// `ref = "HEAD"` request with a full revision. HEAD is never resolved.
    /// Accepts literal HTTPS URLs of owner/repo on GitHub.com, GitLab.com,
    /// Codeberg.org and ~owner/repo on git.sr.ht, without submodules, LFS or filtering.
    ///
    /// Independently authenticate the exact URL, commit, committer time
    /// and NAR hash together before calling. Neither the expression nor a
    /// matching digest alone proves the binding. No Git operations occur.
    pub fn from_trusted_shallow_git(
        pin: &'a FetchPin,
        archive: &'a LargeSource<'a>,
    ) -> Result<Self> {
        let Some((url, rev, modified)) = pin
            .shallow_git_tree()
            .filter(|_| pin.nar_hash == archive.nar_hash())
        else {
            return Err(Error::InvalidPackage(
                "invalid shallow Git fetchTree pin or archive",
            ));
        };
        Ok(Self {
            pin: TreePin::ShallowGit {
                url,
                rev,
                modified,
                hash: &pin.nar_hash,
            },
            archive,
        })
    }
}

/// Caller-supplied limits and source authority for [super::resolve_installable_at_with_sources].
/// The default uses standard closure limits without Git metadata or extra archives.
#[derive(Default)]
pub struct SourceOptions<'a> {
    /// Aggregate resource profile for this evaluation.
    pub profile: super::ClosureProfile,
    /// Caller-authenticated Git metadata for the local root.
    pub git: Option<&'a LocalGitRevision>,
    /// The root is an archive, such as a GitHub tarball, or a plain directory
    /// and not a Git tree. As in Nix, `inputs.self.submodules` and
    /// `inputs.self.lfs` then have no effect and `self` has no `submodules`
    /// attribute. The default requires a Git tree to satisfy both options.
    pub archive: bool,
    /// Modification timestamp for a non-Git root (such as a fetched tarball).
    /// Ignored when `git` is set.
    pub last_modified: Option<u64>,
    /// Extra non-flake archives for exact fetchTree requests only.
    pub fetch_trees: &'a [FetchTree<'a>],
    /// Directory outputs that may be read through exact derivation references.
    pub imports: &'a [super::ImportedOutput<'a>],
    /// Realizes further outputs while evaluation waits, so that it can go on
    /// from the read that needed them. `None` stops at the first such read.
    pub realizer: Option<&'a dyn super::OutputRealizer<'a>>,
    /// Fetch requests the evaluated code locks itself, as pure Nix does:
    /// GitHub commits and HTTPS tarballs with a NAR hash. Only called when
    /// no verified tree matches and evaluation forces the call. `None`
    /// refuses every such fetch.
    pub fetcher: Option<&'a dyn super::LockedFetcher>,
    /// Variables `builtins.getEnv` returns, as with `--impure`. `None`,
    /// the default, keeps evaluation pure: every name reads as `""`. The
    /// evaluator never reads the process environment itself.
    pub environment: Option<&'a BTreeMap<String, String>>,
    /// Root input names overridden in memory via `--override-input`, allowing
    /// the caller-supplied lock to differ from `flake.lock` on disk and from
    /// those inputs' declarations in `flake.nix` without rewriting `self`.
    pub overridden_inputs: &'a [String],
}

/// The locked inputs of an evaluation that can go on without some of them.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct AvailableInputs<'a> {
    /// One archive per lock label, as for [super::flake_closure].
    pub sources: &'a BTreeMap<String, &'a LargeSource<'a>>,
    /// Locked inputs without a verified archive: lock label to reason, such
    /// as [crate::locked_inputs::fetch_available_pins] reports. Leave their
    /// labels out of `sources`. Evaluation fails with
    /// [crate::Error::UnavailableInput] once it needs one of them, which
    /// `builtins.tryEval` cannot catch. Listing input names does not need
    /// them. Declarations inside an unavailable flake cannot be compared with
    /// the lock, so inputs locked below it are unavailable too, even when
    /// another flake follows one of them. Their archives may be left out of
    /// `sources`. One that is supplied must match its pin, but evaluation
    /// cannot read it, not even by its store path.
    pub unavailable: &'a BTreeMap<String, String>,
    /// Accept inputs that the lock has from another source than their flake declares.
    /// Evaluation then uses what is locked and says nothing: the caller must show the
    /// user what [crate::locked_inputs::replaced_inputs] returns for this lock. Without
    /// this, such an input is an error, except one in [SourceOptions::overridden_inputs].
    pub accept_replaced: bool,
    /// Accept each [SeparateInput](crate::locked_inputs::SeparateInput) of the lock and
    /// add it to this list, which is for one lock but can be for many evaluations. Evaluation then uses its pin and says nothing: the caller must show
    /// the user the list, also if the evaluation fails. With `None`, it is an error. It is
    /// always one in the lock of a flake that `builtins.getFlake` loads.
    pub separate: Option<&'a crate::locked_inputs::SeparateInputs>,
    /// Where to add what to say if evaluation stops at a name that isn't there. `None`
    /// looks for nothing.
    pub suggestions: Option<&'a crate::Suggestions>,
}

impl<'a> AvailableInputs<'a> {
    pub fn new(
        sources: &'a BTreeMap<String, &'a LargeSource<'a>>,
        unavailable: &'a BTreeMap<String, String>,
    ) -> Self {
        Self {
            sources,
            unavailable,
            accept_replaced: false,
            separate: None,
            suggestions: None,
        }
    }

    /// Set [Self::accept_replaced], which has what the caller must do for it.
    #[must_use]
    pub fn accept_replaced(mut self, accept: bool) -> Self {
        self.accept_replaced = accept;
        self
    }

    /// Set [Self::separate], which has what the caller must do for it.
    #[must_use]
    pub fn accept_separate(
        mut self,
        found: Option<&'a crate::locked_inputs::SeparateInputs>,
    ) -> Self {
        self.separate = found;
        self
    }

    /// Set [Self::suggestions].
    #[must_use]
    pub fn suggest(mut self, suggestions: Option<&'a crate::Suggestions>) -> Self {
        self.suggestions = suggestions;
        self
    }
}

impl<'a> SourceOptions<'a> {
    /// Construct default [SourceOptions].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set [Self::profile].
    #[must_use]
    pub fn with_profile(mut self, profile: super::ClosureProfile) -> Self {
        self.profile = profile;
        self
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

    /// Set [Self::fetch_trees].
    #[must_use]
    pub fn with_fetch_trees(mut self, fetch_trees: &'a [FetchTree<'a>]) -> Self {
        self.fetch_trees = fetch_trees;
        self
    }

    /// Set [Self::imports].
    #[must_use]
    pub fn with_imports(mut self, imports: &'a [super::ImportedOutput<'a>]) -> Self {
        self.imports = imports;
        self
    }

    /// Set [Self::realizer].
    #[must_use]
    pub fn with_realizer(mut self, realizer: Option<&'a dyn super::OutputRealizer<'a>>) -> Self {
        self.realizer = realizer;
        self
    }

    /// Set [Self::fetcher].
    #[must_use]
    pub fn with_fetcher(mut self, fetcher: Option<&'a dyn super::LockedFetcher>) -> Self {
        self.fetcher = fetcher;
        self
    }

    /// Set [Self::environment].
    #[must_use]
    pub fn with_environment(mut self, environment: Option<&'a BTreeMap<String, String>>) -> Self {
        self.environment = environment;
        self
    }

    /// Set [Self::overridden_inputs].
    #[must_use]
    pub fn with_overridden_inputs(mut self, overridden_inputs: &'a [String]) -> Self {
        self.overridden_inputs = overridden_inputs;
        self
    }

    /// How many more sources one evaluation can hold.
    pub(super) fn sources_left(&self, graph: &Graph) -> usize {
        MAX_NODES.saturating_sub(self.fetch_trees.len() + self.imports.len() + graph.nodes.len())
    }

    pub(super) fn check(&self, graph: &Graph) -> Result<()> {
        if self.fetch_trees.is_empty() && self.imports.is_empty() {
            return Ok(());
        }
        if self
            .fetch_trees
            .len()
            .saturating_add(self.imports.len())
            .saturating_add(graph.nodes.len())
            > MAX_NODES
        {
            return Err(Error::Limit);
        }
        // Requests match GitHub names without regard to ASCII case, so two
        // spellings of one repository are the same pin here too.
        fn key(pin: &Source) -> (String, String, &str) {
            (
                pin.owner.to_ascii_lowercase(),
                pin.repo.to_ascii_lowercase(),
                &pin.rev,
            )
        }
        let mut keys = BTreeSet::new();
        for pin in graph.nodes.values().filter_map(|node| node.source.as_ref()) {
            if pin.forge == Forge::Github {
                keys.insert(key(pin));
            }
        }
        // Locked Git sources currently only support github.com, which
        // shallow_git_tree excludes. Git and forge archives are distinct.
        let mut git_keys = BTreeSet::new();
        for tree in self.fetch_trees {
            match tree.pin {
                TreePin::GitHub(pin) => {
                    if !keys.insert(key(pin)) {
                        return Err(Error::InvalidPackage("duplicate GitHub fetchTree pin"));
                    }
                }
                TreePin::ShallowGit { url, rev, .. } => {
                    if !git_keys.insert((url, rev)) {
                        return Err(Error::InvalidPackage("duplicate Git fetchTree pin"));
                    }
                }
            }
        }
        Ok(())
    }
}
