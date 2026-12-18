//! Retain the original NARs behind explicit shallow Git fetchTree grants.

use crate::{BuildError, LocalFlake};
use mise_pkg_nix_eval::locked_inputs::{FetchPin, Location};
use mise_pkg_nix_eval::verified::{FetchTree, FlakeClosure};
use mise_pkg_store::source::LargeSource;
use std::collections::{BTreeMap, BTreeSet};

struct Snapshot<'a> {
    pin: &'a FetchPin,
    nar: &'a [u8],
    index: LargeSource<'a>,
}

impl Snapshot<'_> {
    fn tree(&self) -> Result<FetchTree<'_>, BuildError> {
        FetchTree::from_trusted_shallow_git(self.pin, &self.index)
            .map_err(|err| BuildError::Invalid(err.to_string()))
    }
}

/// Caller-authenticated shallow Git archives for a single local evaluation
/// and its build. No lock inputs are replaced and no download is attempted.
pub struct ShallowGitSources<'a> {
    snapshots: Vec<Snapshot<'a>>,
}

impl<'a> ShallowGitSources<'a> {
    /// Bind each pin to the complete uncompressed NAR. Independently
    /// authenticate each URL, full commit, committer time and NAR hash
    /// together as required by [FetchTree::from_trusted_shallow_git].
    /// Neither a project declaration nor a cache hit supplies that authority.
    ///
    /// The set shares a 256 MiB and 100,000 entry budget. At most 511
    /// additional trees fit alongside the root. The evaluator checks its
    /// combined limit again including all locked inputs.
    pub fn from_trusted_pins(inputs: &[(&'a FetchPin, &'a [u8])]) -> Result<Self, BuildError> {
        let limit = || BuildError::Invalid("shallow Git sources exceed input limits".into());
        if inputs.len() > 511 {
            return Err(limit());
        }
        // Count each grant even if several borrow the same bytes. Reject
        // oversized sets before hashing or retaining any indexes.
        inputs
            .iter()
            .try_fold(LargeSource::MAX_NAR, |left, (_, nar)| {
                left.checked_sub(nar.len()).ok_or_else(limit)
            })?;
        let mut entries = 100_000usize;
        let mut seen = BTreeSet::new();
        let mut snapshots = Vec::with_capacity(inputs.len());
        for &(pin, nar) in inputs {
            let index = LargeSource::verify(nar, &pin.nar_hash)
                .map_err(|err| BuildError::Invalid(format!("shallow Git source: {err}")))?;
            entries = entries
                .checked_sub(index.entries().count())
                .ok_or_else(limit)?;
            let snapshot = Snapshot { pin, nar, index };
            snapshot.tree()?;
            if let Location::Git { url, rev, .. } = &pin.location
                && !seen.insert((url, rev))
            {
                return Err(BuildError::Invalid("duplicate shallow Git pin".into()));
            }
            snapshots.push(snapshot);
        }
        Ok(Self { snapshots })
    }

    /// Supply these grants as [mise_pkg_nix_eval::verified::SourceOptions::fetch_trees].
    /// All evaluated code can read each complete tree through an exact request.
    pub fn fetch_trees(&self) -> Result<Vec<FetchTree<'_>>, BuildError> {
        self.snapshots.iter().map(Snapshot::tree).collect()
    }

    /// Assemble source NARs for [crate::ClosurePlan::with_sources] from
    /// the same trusted local snapshot and unchanged closure evaluated with
    /// [Self::fetch_trees]. Include only referenced whole Git trees alongside
    /// the local root and generated sources. The planner rechecks every
    /// staged identity and still requires signed cache dependencies.
    pub fn plan_sources<'s>(
        &'s self,
        root: &'s LocalFlake,
        closure: &'s FlakeClosure,
    ) -> Result<BTreeMap<String, &'s [u8]>, BuildError> {
        let mut sources = root.plan_sources(closure)?;
        for snapshot in &self.snapshots {
            let path = snapshot.index.source_path()?;
            if !closure.sources.contains(&path) {
                continue;
            }
            if let Some(previous) = sources.insert(path, snapshot.nar)
                && previous != snapshot.nar
            {
                return Err(BuildError::Invalid("conflicting local source NARs".into()));
            }
        }
        Ok(sources)
    }
}
