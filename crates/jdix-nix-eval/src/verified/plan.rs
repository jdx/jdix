//! Demand-driven planning. Both variants describe logical paths only.
use super::{
    AvailableInputs, ClosureDerivation, FlakeClosure, Installable, ResolvedInstallable,
    SourceOptions, evaluate_at,
};
use crate::eval::closure::{Evaluated, Selection};
use crate::{Error, Result};
use jdix_store::source::LargeSource;
use std::collections::BTreeMap;

/// The first action needed when evaluating a locked flake. Neither
/// variant authorizes a build, substitution or access to the host store.
#[derive(Debug, PartialEq)]
pub enum EvaluationStep {
    /// The selected installable evaluated without needing an intermediate output.
    Resolved(ResolvedInstallable),
    /// Evaluation stopped at a read of a derivation output. This is not
    /// the requested installable, even when both use the same derivation.
    NeedsOutput {
        /// The producer graph. Its `output_name` identifies the demanded output.
        producer: FlakeClosure,
        /// The original [Error::UnrealizedOutput] with any source location.
        reason: Error,
        /// Untrusted settings, as in [ResolvedInstallable::ignored_nix_config].
        ignored_nix_config: Vec<&'static str>,
    },
}

/// Like [super::resolve_installable_at_with_sources], but return the build
/// graph for the first derivation output the evaluator needs to read. The
/// caller must authenticate the root, lock and supplied sources as for that
/// function. Only caller-supplied imported outputs are readable. Pass the
/// same inputs with the additional authenticated output to retry, or supply
/// an [super::OutputRealizer] to continue one evaluation instead. Nothing
/// is built or fetched here. Outputs read during evaluation are recorded in
/// [FlakeClosure::imported_outputs] with their verified NAR digests, for
/// intermediate producer graphs as well as the final selection.
pub fn plan_installable_at(
    lock: &str,
    root: &LargeSource<'_>,
    root_dir: &str,
    inputs: &BTreeMap<String, &LargeSource<'_>>,
    system: &str,
    installable: Installable<'_>,
    options: SourceOptions<'_>,
) -> Result<EvaluationStep> {
    let none = BTreeMap::new();
    let inputs = AvailableInputs::new(inputs, &none);
    plan_installable_with_available(lock, root, root_dir, inputs, system, installable, options)
}

/// Like [plan_installable_at], but go on without the inputs that
/// [AvailableInputs::unavailable] names unless evaluation needs one.
pub fn plan_installable_with_available(
    lock: &str,
    root: &LargeSource<'_>,
    root_dir: &str,
    inputs: AvailableInputs<'_>,
    system: &str,
    installable: Installable<'_>,
    options: SourceOptions<'_>,
) -> Result<EvaluationStep> {
    evaluate_at::<true>(lock, root, root_dir, inputs, system, installable, options)
}

impl EvaluationStep {
    pub(super) fn from_selection(
        found: Selection,
        ignored_nix_config: Vec<&'static str>,
        imported_outputs: BTreeMap<String, String>,
    ) -> Self {
        match found {
            Selection::Ready(found) => {
                let (closure, program) = unpack(found, imported_outputs);
                Self::Resolved(ResolvedInstallable {
                    closure,
                    program,
                    ignored_nix_config,
                })
            }
            Selection::NeedsOutput { producer, reason } => Self::NeedsOutput {
                producer: unpack(producer, imported_outputs).0,
                reason,
                ignored_nix_config,
            },
        }
    }
}

/// The graph of a derivation output that evaluation demands.
pub(crate) fn producer(
    found: Evaluated,
    imported_outputs: BTreeMap<String, String>,
) -> FlakeClosure {
    unpack(found, imported_outputs).0
}

fn unpack(
    found: Evaluated,
    imported_outputs: BTreeMap<String, String>,
) -> (FlakeClosure, Option<String>) {
    let closure = FlakeClosure {
        imported_outputs,
        attribute: found.attribute,
        drv_path: found.drv_path,
        output_name: found.output_name,
        derivations: found
            .derivations
            .into_iter()
            .map(|(path, (outputs, json))| (path, ClosureDerivation { outputs, json }))
            .collect(),
        sources: found.sources,
        generated_sources: found.generated_sources,
        generated_texts: found.generated_texts,
        generated_text_references: found.generated_text_references,
        source_derivations: found.source_derivations,
    };
    (closure, found.program)
}
