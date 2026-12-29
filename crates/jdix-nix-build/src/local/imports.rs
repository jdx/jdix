//! Explicit, bounded evaluation of generated Nix expressions.
use super::{
    BuildError, FetchedSources, Installable, LocalFlake, ResolvedInstallable, SourceSnapshot,
};
use crate::DerivationImports;
use crate::sources::{GitDemands, Narrow, Sources, realizing, retry};
use crate::{
    EvaluationStep, FetchTree, LockedFetcher, Request, ShallowGitPolicy, ShallowGitResolution,
    ShallowGitSources,
};
use jdix_nix_eval::verified::{
    AttributeRequest, AvailableInputs, EvaluatedAttribute, FlakeClosure, SourceOptions,
    plan_installable_with_available,
};
use jdix_store::source::{LargeSource, SourceTrace};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::{self, Read};

type Planner<'a> = dyn Fn(Sources<'_>) -> Result<EvaluationStep, jdix_nix_eval::Error> + 'a;

// Evaluate with `plan`, realizing each output that a read demands.
fn resolve_outputs(
    installable: Installable<'_>,
    trees: &[FetchTree<'_>],
    plan: &Planner<'_>,
    mut realize: impl FnMut(&FlakeClosure) -> Result<(String, SourceSnapshot), BuildError>,
) -> Result<ResolvedInstallable, BuildError> {
    retry(
        installable,
        GitDemands::default(),
        |_| -> io::Result<io::Empty> { Err(io::ErrorKind::PermissionDenied.into()) },
        |held| {
            let realizer = held.realizer.map(Narrow);
            plan(Sources {
                trees,
                imports: held.imports,
                realizer: realizer.as_ref().map(|narrow| narrow as _),
            })
        },
        |producer, _| realize(producer),
    )
    .map(|answer| answer.resolved)
}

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
        self.with_planner(inputs, system, installable, None, |plan| {
            plan(Sources {
                trees,
                imports,
                realizer: None,
            })
            .map_err(|err| FetchedSources::selection_error(installable, err))
        })
    }

    /// Resolve a trusted flake that reads generated sources. For every
    /// demanded output, `realize` must either refuse or return its original
    /// logical path and authenticated, unrelocated snapshot. Authenticate
    /// the path and digest together, or use a trusted sandboxed build.
    /// The flake can read and execute Nix code from each supplied output.
    /// Snapshots from [crate::ClosurePlan::execute_source_trusted] and receipt
    /// replays know the output's references. Attach them to any other with
    /// [SourceSnapshot::with_references], or `builtins.readFile` fails on a
    /// file that names a store path.
    ///
    /// This opt-in does not enable shell hooks, builders, or network access
    /// on its own. Review all producers before realizing them. Errors from
    /// the callback stop evaluation. At most 64 distinct outputs and
    /// 512 MiB of generated archives are retained per call.
    pub fn resolve_with_imports_trusted(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        trees: &[FetchTree<'_>],
        realize: impl FnMut(&FlakeClosure) -> Result<(String, SourceSnapshot), BuildError>,
    ) -> Result<ResolvedInstallable, BuildError> {
        self.resolve_imports(inputs, system, installable, (trees, None), realize)
    }

    /// Like [Self::resolve_with_imports_trusted], fetching sources the
    /// evaluated code locks itself through `fetcher`, such as
    /// [crate::LockedFetches], as [Self::resolve_installable_with_fetches]
    /// does. Unlocked fetches fail as in Nix's pure evaluation mode.
    pub fn resolve_with_imports_trusted_with_fetches(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        (trees, fetcher): (&[FetchTree<'_>], &dyn LockedFetcher),
        realize: impl FnMut(&FlakeClosure) -> Result<(String, SourceSnapshot), BuildError>,
    ) -> Result<ResolvedInstallable, BuildError> {
        self.resolve_imports(inputs, system, installable, (trees, Some(fetcher)), realize)
    }

    /// Like [Self::resolve_with_imports_trusted_with_fetches], recording
    /// what the evaluation reads as [Self::resolve_installable_traced] does.
    /// [crate::activation::ActivationCache::store] refuses the result if
    /// evaluation called `realize`.
    pub fn resolve_with_imports_traced(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        fetcher: &dyn LockedFetcher,
        mut realize: impl FnMut(&FlakeClosure) -> Result<(String, SourceSnapshot), BuildError>,
    ) -> Result<crate::TracedResolution, BuildError> {
        let imported = Cell::new(false);
        let mut traced = self.trace(
            inputs,
            system,
            installable,
            Some(fetcher),
            |root, trace, fetcher| {
                let realize = |producer: &FlakeClosure| {
                    imported.set(true);
                    realize(producer)
                };
                self.importing(
                    (inputs, root, trace),
                    (system, installable),
                    (fetcher, None),
                    realize,
                )
            },
        )?;
        traced.imported = imported.get();
        Ok(traced)
    }

    /// Like [Self::resolve_with_imports_trusted_with_fetches], supplying
    /// variables that `builtins.getEnv` may read, as
    /// [Self::resolve_installable_with_env] does.
    pub fn resolve_with_imports_trusted_with_env(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        (fetcher, environment): (&dyn LockedFetcher, Option<&BTreeMap<String, String>>),
        realize: impl FnMut(&FlakeClosure) -> Result<(String, SourceSnapshot), BuildError>,
    ) -> Result<ResolvedInstallable, BuildError> {
        let trace = SourceTrace::new();
        let root = self.explained_source(inputs, &trace)?;
        self.importing(
            (inputs, &root, &trace),
            (system, installable),
            (Some(fetcher), environment),
            realize,
        )
    }

    /// Like [Self::evaluate_attribute], reading generated sources. `realize`
    /// supplies or refuses each output that evaluation reads, under the
    /// conditions and limits of [Self::resolve_with_imports_trusted].
    pub fn evaluate_attribute_with_imports_trusted(
        &self,
        inputs: &FetchedSources,
        system: &str,
        request: AttributeRequest<'_>,
        fetcher: Option<&dyn LockedFetcher>,
        realize: impl FnMut(&FlakeClosure) -> Result<(String, SourceSnapshot), BuildError>,
    ) -> Result<EvaluatedAttribute, BuildError> {
        let trace = SourceTrace::new();
        let root = self.explained_source(inputs, &trace)?;
        // Only names the kind of what is evaluated, in an error about an output.
        realizing(Installable::Package(""), realize, |realizer| {
            let realizer = Narrow(realizer);
            inputs
                .evaluate_attribute_at(
                    &root,
                    &self.flake_dir,
                    system,
                    request,
                    SourceOptions {
                        fetcher,
                        realizer: Some(&realizer),
                        ..self.source_options()
                    },
                    self.accepted(),
                )
                .map_err(|err| match err {
                    BuildError::Eval(err) => BuildError::Eval(self.explain(&trace, err)),
                    other => other,
                })
        })
    }

    // Resolve as [Self::resolve_installable] does, with the same errors, and
    // get each output that evaluation reads from `realize`.
    fn importing(
        &self,
        (inputs, root, trace): (&FetchedSources, &LargeSource<'_>, &SourceTrace),
        (system, installable): (&str, Installable<'_>),
        (fetcher, environment): (
            Option<&dyn LockedFetcher>,
            Option<&BTreeMap<String, String>>,
        ),
        realize: impl FnMut(&FlakeClosure) -> Result<(String, SourceSnapshot), BuildError>,
    ) -> Result<ResolvedInstallable, BuildError> {
        realizing(installable, realize, |realizer| {
            let realizer = Narrow(realizer);
            inputs.resolve_installable_at(
                (root, &self.flake_dir),
                system,
                installable,
                SourceOptions {
                    fetcher,
                    environment,
                    realizer: Some(&realizer),
                    ..self.source_options()
                },
                self.accepted(),
                |err| self.explain(trace, err),
            )
        })
    }

    fn resolve_imports(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        (trees, fetcher): (&[FetchTree<'_>], Option<&dyn LockedFetcher>),
        realize: impl FnMut(&FlakeClosure) -> Result<(String, SourceSnapshot), BuildError>,
    ) -> Result<ResolvedInstallable, BuildError> {
        self.with_planner(inputs, system, installable, fetcher, |plan| {
            resolve_outputs(installable, trees, plan, realize)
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
        self.resolve_sources(inputs, system, installable, (policy, None), send, realize)
    }

    /// Like [Self::resolve_with_sources_trusted], fetching sources the
    /// evaluated code locks itself through `fetcher`, such as
    /// [crate::LockedFetches]. Plan the result with
    /// [crate::LocalFlake::plan_recorded] for packages (or
    /// [crate::LocalFlake::plan_dev_shell_recorded] for development shells)
    /// using [crate::PlanOptions::with_shallow_git] and
    /// [crate::PlanOptions::with_fetches] with the same fetcher.
    pub fn resolve_with_sources_trusted_with_fetches<R: Read>(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        (policy, fetcher): (ShallowGitPolicy<'_>, &dyn LockedFetcher),
        send: impl FnMut(&Request<'_>) -> io::Result<R>,
        realize: impl FnMut(
            &FlakeClosure,
            &ShallowGitSources<'_>,
        ) -> Result<(String, SourceSnapshot), BuildError>,
    ) -> Result<ShallowGitResolution, BuildError> {
        self.resolve_sources(
            inputs,
            system,
            installable,
            (policy, Some(fetcher)),
            send,
            realize,
        )
    }

    fn resolve_sources<R: Read>(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        (policy, fetcher): (ShallowGitPolicy<'_>, Option<&dyn LockedFetcher>),
        send: impl FnMut(&Request<'_>) -> io::Result<R>,
        realize: impl FnMut(
            &FlakeClosure,
            &ShallowGitSources<'_>,
        ) -> Result<(String, SourceSnapshot), BuildError>,
    ) -> Result<ShallowGitResolution, BuildError> {
        let git = GitDemands::new(self.nar_hash(), policy)?;
        self.with_planner(inputs, system, installable, fetcher, |plan| {
            retry(installable, git, send, plan, realize)
        })
    }

    /// Evaluate like Nix, which realizes a derivation output before
    /// evaluation reads it (import from derivation). `imports` realizes,
    /// replays or refuses each output, as [DerivationImports] describes.
    /// Evaluation only realizes the outputs that a read forces. The result
    /// is the closure Nix evaluates with the same outputs: a derivation that
    /// uses text from `builtins.readFile` gets the output's references that
    /// the file mentions as input sources, and nothing else is added. To
    /// plan such a derivation, the binary cache must have those sources.
    /// If evaluation first copies a path value from the output, as
    /// `"${./sub}/file"` does, the copy has no references, so text read from
    /// it adds none.
    pub fn resolve_with_derivation_imports(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        imports: &mut DerivationImports<'_>,
    ) -> Result<ResolvedInstallable, BuildError> {
        let fetches = imports.fetcher();
        let fetcher = fetches.as_ref().map(|f| f as &dyn LockedFetcher);
        if !imports.enabled() {
            // The evaluator reports a read of an output with Nix's message.
            let root = self.bound_source(inputs)?;
            return inputs.resolve_installable_at(
                (&root, &self.flake_dir),
                system,
                installable,
                SourceOptions {
                    fetcher,
                    ..self.source_options()
                },
                self.accepted(),
                |err| err,
            );
        }
        self.with_planner(inputs, system, installable, fetcher, |plan| {
            retry(
                installable,
                GitDemands::default(),
                |_| -> io::Result<io::Empty> { Err(io::ErrorKind::PermissionDenied.into()) },
                plan,
                |producer, _| imports.realize_output(self, inputs, producer),
            )
            .map(|answer| answer.resolved)
        })
    }

    // Keep the root, metadata and locked inputs bound once for every retry.
    fn with_planner<T>(
        &self,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        fetcher: Option<&dyn LockedFetcher>,
        f: impl FnOnce(&Planner<'_>) -> Result<T, BuildError>,
    ) -> Result<T, BuildError> {
        let root = self.bound_source(inputs)?;
        self.with_planner_at(&root, inputs, system, installable, fetcher, f)
    }

    // `root` is this snapshot's index, bound to `inputs`.
    fn with_planner_at<T>(
        &self,
        root: &LargeSource<'_>,
        inputs: &FetchedSources,
        system: &str,
        installable: Installable<'_>,
        fetcher: Option<&dyn LockedFetcher>,
        f: impl FnOnce(&Planner<'_>) -> Result<T, BuildError>,
    ) -> Result<T, BuildError> {
        inputs.with_sources(|sources| {
            f(&|held| {
                let realizer = held.realizer.map(Narrow);
                plan_installable_with_available(
                    &self.lock,
                    root,
                    &self.flake_dir,
                    AvailableInputs::new(sources, inputs.unavailable())
                        .accept_replaced(self.accept_replaced)
                        .accept_separate(self.separate.as_deref())
                        .suggest(Some(&self.suggestions)),
                    system,
                    installable,
                    SourceOptions {
                        fetch_trees: held.trees,
                        imports: held.imports,
                        realizer: realizer.as_ref().map(|narrow| narrow as _),
                        fetcher,
                        ..self.source_options()
                    },
                )
            })
        })
    }
}
