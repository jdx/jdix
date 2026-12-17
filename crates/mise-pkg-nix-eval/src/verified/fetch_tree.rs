//! Additional, explicitly authorized fetchTree sources. They have no flake
//! labels, edges or outputs and cannot satisfy a missing lock input.

use super::LocalGitRevision;
use crate::locked_inputs::{Forge, Graph, MAX_NODES, Source};
use crate::{Error, Result};
use mise_pkg_store::source::LargeSource;
use std::collections::BTreeSet;

/// A caller-authenticated GitHub archive for non-flake `builtins.fetchTree`
/// requests. Supplying it grants access to the whole tree for this evaluation.
pub struct GitHubTree<'a> {
    pub(crate) pin: &'a Source,
    pub(super) archive: &'a LargeSource<'a>,
}

impl<'a> GitHubTree<'a> {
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
        Ok(Self { pin, archive })
    }
}

/// Optional source authority for [super::resolve_installable_at_with_sources].
/// The default supplies neither Git metadata nor additional archives.
#[derive(Default)]
pub struct SourceOptions<'a> {
    /// Caller-authenticated Git metadata for the local root.
    pub git: Option<&'a LocalGitRevision>,
    /// Extra non-flake GitHub archives for exact fetchTree requests only.
    pub fetch_trees: &'a [GitHubTree<'a>],
    /// Directory outputs that may be read through exact derivation references.
    pub imports: &'a [super::ImportedOutput<'a>],
}

impl SourceOptions<'_> {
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
        let mut keys = BTreeSet::new();
        for pin in graph.nodes.values().filter_map(|node| node.source.as_ref()) {
            if pin.forge == Forge::Github {
                keys.insert((&pin.owner, &pin.repo, &pin.rev));
            }
        }
        for tree in self.fetch_trees {
            let pin = tree.pin;
            if !keys.insert((&pin.owner, &pin.repo, &pin.rev)) {
                return Err(Error::InvalidPackage("duplicate GitHub fetchTree pin"));
            }
        }
        Ok(())
    }
}
