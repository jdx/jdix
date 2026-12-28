//! Evaluate an expression string for display, as `nix eval --expr` and
//! `nix eval -f` do.
use crate::archive::{ArchiveProfile, Limits, on_worker};
use crate::{CompatibilityTarget, Printed, Result, bundle, eval};
use jdix_store::source::LargeSource;
use std::collections::BTreeMap;

/// An expression to evaluate with [CompatibilityTarget::evaluate_printed].
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct Expression<'a> {
    /// The Nix source text.
    pub source: &'a str,
    /// The file name in positions, such as a lambda's `«lambda @ «string»:1:1»`.
    /// `«string»` for `--expr`. A caller reading `-f` passes the file's path.
    /// The name grants no access to that file or its directory.
    pub file: &'a str,
    /// A decoded attribute path to select from the value, as typed after
    /// `-f <file>`. Empty selects the value itself. Quote a whole component
    /// to include dots. A missing name fails with
    /// [crate::Error::MissingAttribute] naming the path up to that name.
    /// Unlike Nix, a function value is never called with automatic arguments.
    pub attribute: &'a str,
    /// A Nix function, as `--apply` takes it, applied to the value before
    /// printing. Positions in it name the file `«string»`.
    pub apply: Option<&'a str>,
    /// Variables `builtins.getEnv` returns, as with `--impure`. `None`,
    /// the default, keeps evaluation pure: every name reads as `""`. The
    /// evaluator never reads the process environment itself.
    pub environment: Option<&'a BTreeMap<String, String>>,
    /// What the value is forced for. [crate::Output::Display], the
    /// default, forces it deeply except into derivations.
    pub output: crate::Output,
    /// A verified archive for relative paths, imports and file reads, as in
    /// [CompatibilityTarget::evaluate_archive]. `None` grants no source
    /// tree: relative paths fail when used.
    pub root: Option<&'a LargeSource<'a>>,
    /// An optional local directory for on-demand relative paths, imports and
    /// `builtins.readFile` when evaluating a file (`nix eval -f`). Files are
    /// read lazily from this directory without building a NAR, bounded by
    /// [Expression::profile], and confined so relative paths and symlinks
    /// cannot escape it. Paths display their real filesystem location.
    /// Keep `None` for `--expr`.
    pub root_dir: Option<&'a std::path::Path>,
    /// Resource budgets, [ArchiveProfile::Standard] by default.
    pub profile: ArchiveProfile,
}

impl<'a> Expression<'a> {
    /// A pure `--expr` with no source tree and standard budgets.
    pub fn new(source: &'a str) -> Self {
        Self {
            source,
            file: "«string»",
            attribute: "",
            apply: None,
            environment: None,
            output: crate::Output::Display,
            root: None,
            root_dir: None,
            profile: ArchiveProfile::Standard,
        }
    }
}

impl CompatibilityTarget {
    /// Evaluate an expression and force it for display, as `nix eval
    /// --expr` does. Printing forces every attribute and list item, except
    /// inside a set whose `type` is `"derivation"`, where only `drvPath` and
    /// `outPath` are forced. [Expression::output] selects the lighter
    /// forcing of `--json` or `--raw` instead. Derivations, `builtins.toFile`, `builtins.path`
    /// and the other archive features work as in [Self::evaluate_archive],
    /// computing logical store paths without writing to any store or
    /// running a builder.
    ///
    /// The expression, the apply function and any demanded files share the
    /// budgets of the [Expression::profile]. Each call starts one scoped
    /// worker and waits for it. Bindings and functions in the expression
    /// record positions, so an error in a binding is wrapped in
    /// [crate::Error::At] with the [Expression::file] name. So is one about a
    /// name that the expression uses and that isn't there. Match on
    /// [crate::Error::root] to find the error with or without a position.
    pub fn evaluate_printed(self, expression: &Expression<'_>) -> Result<Printed> {
        self.print_within(expression, &expression.profile.limits())
    }

    pub(crate) fn print_within(
        self,
        expression: &Expression<'_>,
        limits: &Limits,
    ) -> Result<Printed> {
        let attribute = if expression.attribute.is_empty() {
            Vec::new()
        } else {
            eval::closure::components(expression.attribute)?
        };
        on_worker(limits, || {
            let (bundle, root) = if let (None, Some(dir)) = (expression.root, expression.root_dir) {
                bundle::Bundle::from_local_dir(dir, limits)?
            } else {
                let sources = Vec::from_iter(expression.root);
                bundle::Bundle::from_archives("null", &sources, limits)?
            };
            let main = bundle.parse_expression(expression.source, expression.file)?;
            let apply = expression
                .apply
                .map(|text| bundle.parse_expression(text, "«string»"))
                .transpose()?;
            let request = eval::Printing {
                expression: &main,
                attribute: &attribute,
                apply: apply.as_ref(),
                environment: expression.environment,
                output: expression.output,
            };
            eval::print(&root, &bundle, request, self, limits)
        })
    }
}
