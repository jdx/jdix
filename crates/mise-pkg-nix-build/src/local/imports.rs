//! Explicit, bounded evaluation of generated Nix expressions.
use super::{
    BuildError, FetchedSources, Installable, LocalFlake, ResolvedInstallable, SourceSnapshot,
};
use crate::sources::{GitDemands, retry};
use crate::{
    EvaluationStep, FetchTree, ImportedOutput, Request, ShallowGitPolicy, ShallowGitResolution,
    ShallowGitSources,
};
use mise_pkg_nix_eval::verified::{FlakeClosure, SourceOptions, plan_installable_at};
use std::io::{self, Read};

impl LocalFlake {
    /// Plan a trusted selection offline. If evaluation needs an intermediate
    /// derivation, the caller can retry with the resulting [crate::ImportedOutput].
    /// Extra fetchTree sources and generated outputs are explicit read grants to all
    /// evaluated code. Neither fetching nor executing a builder is implicit.
    /// Git metadata and the lock always come from this exact snapshot.
    pub fn plan_evaluation(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        trees: &[crate::FetchTree<'_>],
        imports: &[crate::ImportedOutput<'_>],
    ) -> Result<crate::EvaluationStep, BuildError> {
        self.with_planner(inputs, system, installable, |plan| {
            plan(trees, imports).map_err(|err| FetchedSources::selection_error(installable, err))
        })
    }

    /// Resolve a trusted flake that reads generated sources. For every
    /// demanded output, `realize` must either refuse or return its original
    /// logical path and authenticated, unrelocated snapshot. Authenticate
    /// the path and digest together, or use a trusted sandboxed build.
    /// The flake can read and execute Nix code from each supplied output.
    ///
    /// This opt-in does not enable shell hooks, builders, or network access
    /// on its own. Review all producers before realizing them. Errors from
    /// the callback stop evaluation. At most eight distinct outputs and
    /// 256 MiB of generated archives are retained per call.
    pub fn resolve_with_imports_trusted(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        trees: &[FetchTree<'_>],
        mut realize: impl FnMut(&FlakeClosure) -> Result<(String, SourceSnapshot), BuildError>,
    ) -> Result<ResolvedInstallable, BuildError> {
        self.with_planner(inputs, system, installable, |plan| {
            retry(
                installable,
                GitDemands::default(),
                |_| -> io::Result<io::Empty> { Err(io::ErrorKind::PermissionDenied.into()) },
                |_, imports| plan(trees, imports),
                |producer, _| realize(producer),
            )
            .map(|answer| answer.resolved)
        })
    }

    /// Resolve one trusted local selection with explicit Git and output read grants.
    /// The Git policy authenticates the entire snapshot, including the lock.
    /// All code may demand each granted tree, including generated expressions.
    /// Follow [FetchedSources::resolve_with_shallow_git] for transport and cache policy.
    ///
    /// Review producers and authenticate their exact logical paths and snapshots
    /// as for [Self::resolve_with_imports_trusted]. The callback receives the
    /// verified Git trees available when planning that producer. Returning an
    /// error refuses the import and stops the selection. No implicit I/O or builds.
    pub fn resolve_with_sources_trusted<R: Read>(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        policy: ShallowGitPolicy<'_>,
        send: impl FnMut(&Request<'_>) -> io::Result<R>,
        realize: impl FnMut(
            &FlakeClosure,
            &ShallowGitSources<'_>,
        ) -> Result<(String, SourceSnapshot), BuildError>,
    ) -> Result<ShallowGitResolution, BuildError> {
        let git = GitDemands::new(self.nar_hash(), policy)?;
        self.with_planner(inputs, system, installable, |plan| {
            retry(installable, git, send, plan, realize)
        })
    }

    // Keep the root, metadata and locked inputs bound once for every retry.
    fn with_planner<T>(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        f: impl FnOnce(
            &dyn Fn(
                &[FetchTree<'_>],
                &[ImportedOutput<'_>],
            ) -> Result<EvaluationStep, mise_pkg_nix_eval::Error>,
        ) -> Result<T, BuildError>,
    ) -> Result<T, BuildError> {
        let root = self.bound_source(inputs)?;
        inputs.with_sources(|sources| {
            f(&|trees, imports| {
                plan_installable_at(
                    &self.lock,
                    &root,
                    &self.flake_dir,
                    sources,
                    system,
                    installable,
                    SourceOptions {
                        fetch_trees: trees,
                        imports,
                        ..self.source_options()
                    },
                )
            })
        })
    }
}
