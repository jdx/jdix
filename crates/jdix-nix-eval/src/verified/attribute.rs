//! Evaluate any attribute of a locked flake for display, as `nix eval` does.
use super::{AvailableInputs, Job, Outcome, SourceOptions, run_locked};
use crate::{Printed, Result};
use jdix_store::source::LargeSource;
use std::collections::BTreeMap;

/// Which value of a locked flake to evaluate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Attribute<'a> {
    /// A decoded fragment as typed after `#`, searched like `nix eval`.
    /// An empty fragment tries `packages.<system>.default`, then
    /// `defaultPackage.<system>`. A name tries `packages.<system>.<name>`,
    /// `legacyPackages.<system>.<name>`, then `<name>`. A leading dot
    /// skips the system prefixes. Quote a whole component to include dots.
    /// A miss fails with [crate::Error::MissingAttribute] listing each
    /// path tried.
    Fragment(&'a str),
    /// The flake's outputs set itself, without the metadata Nix adds to
    /// the flake (`inputs`, `outPath`, `sourceInfo` and the like). Only
    /// the outputs function is called. Fields stay lazy until printed or
    /// demanded by [AttributeRequest::apply].
    Outputs,
}

/// What [evaluate_attribute] selects and how it transforms the value.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct AttributeRequest<'a> {
    pub attribute: Attribute<'a>,
    /// A Nix function expression, as `nix eval --apply` takes it, applied
    /// to the selected value before printing. It sees only the built-ins.
    /// Positions in it name the file `«string»`. Applied to
    /// [Attribute::Outputs], it forces only what it demands, so a
    /// classifier built from `builtins.attrNames`, `isAttrs`, `isFunction`
    /// and `x.type or null` can walk the outputs without evaluating the
    /// fields it skips.
    pub apply: Option<&'a str>,
    /// Variables `builtins.getEnv` returns, as with `--impure`. `None`,
    /// the default, keeps evaluation pure: every name reads as `""`. The
    /// evaluator never reads the process environment itself.
    pub environment: Option<&'a BTreeMap<String, String>>,
    /// What the value is forced for. [crate::Output::Display], the
    /// default, forces it deeply except into derivations.
    pub output: crate::Output,
}

impl<'a> AttributeRequest<'a> {
    /// Print the selected value as is, in pure mode.
    pub fn new(attribute: Attribute<'a>) -> Self {
        Self {
            attribute,
            apply: None,
            environment: None,
            output: crate::Output::Display,
        }
    }
}

/// The result of [evaluate_attribute].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct EvaluatedAttribute {
    /// The attribute path that matched, such as
    /// `packages.x86_64-linux.default`. `None` for [Attribute::Outputs].
    pub attribute: Option<String>,
    /// The value, or the result of the applied function, forced deeply
    /// except into derivations.
    pub value: Printed,
    /// Untrusted `nixConfig` setting names across the locked flakes, as
    /// in [super::ResolvedInstallable::ignored_nix_config]. Never applied.
    pub ignored_nix_config: Vec<&'static str>,
}

/// Evaluate an attribute of a locked flake with its whole input graph and
/// force it for display, as `nix eval` does. The lock, root, `root_dir`,
/// inputs and options have the same authentication requirements, resource
/// profile and fetch policy as [super::resolve_installable_at_with_sources].
///
/// Printing forces every attribute and list item of the result. A set whose
/// `type` is `"derivation"` is not entered: only its `drvPath` and
/// `outPath` are forced. No derivation is built. An output is read only
/// if [SourceOptions::imports] holds it or [SourceOptions::realizer]
/// supplies it. Evaluation errors carry the innermost known binding
/// position in [crate::Error::At].
pub fn evaluate_attribute(
    lock: &str,
    root: &LargeSource<'_>,
    root_dir: &str,
    inputs: &BTreeMap<String, &LargeSource<'_>>,
    system: &str,
    request: AttributeRequest<'_>,
    options: SourceOptions<'_>,
) -> Result<EvaluatedAttribute> {
    let none = BTreeMap::new();
    let inputs = AvailableInputs::new(inputs, &none);
    evaluate_attribute_with_available(lock, root, root_dir, inputs, system, request, options)
}

/// Like [evaluate_attribute], but go on without the inputs that
/// [AvailableInputs::unavailable] names unless evaluation needs one.
pub fn evaluate_attribute_with_available(
    lock: &str,
    root: &LargeSource<'_>,
    root_dir: &str,
    inputs: AvailableInputs<'_>,
    system: &str,
    request: AttributeRequest<'_>,
    options: SourceOptions<'_>,
) -> Result<EvaluatedAttribute> {
    let job = Job::Print(request);
    match run_locked(lock, root, root_dir, inputs, system, job, options)? {
        (Outcome::Printed(attribute, value), ignored_nix_config) => Ok(EvaluatedAttribute {
            attribute,
            value,
            ignored_nix_config,
        }),
        (Outcome::Closure(..), _) => unreachable!("a print job builds no closure"),
    }
}
