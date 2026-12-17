use crate::{CompatibilityTarget, Error, Result, Value, bundle, eval, parse};
use mise_pkg_store::source::LargeSource;

/// Resource budgets for explicit, verified archive evaluation. A Nix
/// expression cannot select or raise its own limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ArchiveProfile {
    /// The default for [CompatibilityTarget::evaluate_archive].
    Standard,
    /// Allow deeper imports and a larger aggregate source tree. This does
    /// not enable any additional language features or grant host access.
    Nixpkgs,
}

pub(crate) struct Limits {
    pub(crate) toml_bytes: usize,
    stack_bytes: usize,
    pub(crate) depth: usize,
    pub(crate) files: usize,
    pub(crate) bytes: usize,
    pub(crate) module_bytes: usize,
    pub(crate) tokens: usize,
    pub(crate) work: usize,
}

impl CompatibilityTarget {
    /// Evaluate as in [Self::evaluate_archive] with an explicit resource profile.
    /// [ArchiveProfile::Nixpkgs] reserves a 64 MiB worker stack per call and
    /// allows depth 512, 6 MiB of aggregate input, 524,288 tokens and 144 times
    /// the usual work budget. The expression is limited to 1 MiB and each
    /// imported module to 2 MiB. Up to 512 files (including the expression) and
    /// 1,024 lookup paths can be cached. Bound concurrent
    /// calls independently. Package compatibility depends on
    /// the language features used by the package.
    pub fn evaluate_archive_with_profile(
        self,
        expression: &str,
        source: &LargeSource<'_>,
        profile: ArchiveProfile,
    ) -> Result<Value> {
        let limits = profile.limits();
        // Parse, evaluate and drop the syntax tree on the same stack,
        // independently of the embedding application's thread stack size.
        on_worker(&limits, || {
            let (bundle, expr) = bundle::Bundle::from_archive(expression, source, &limits)?;
            eval::archive(&expr, &bundle, self, &limits)
        })
    }
}

impl ArchiveProfile {
    pub(crate) fn limits(self) -> Limits {
        match self {
            ArchiveProfile::Standard => Limits {
                toml_bytes: eval::DEFAULT_TOML_BYTES,
                stack_bytes: 16 << 20,
                depth: 192,
                files: bundle::MAX_FILES,
                bytes: parse::MAX_SOURCE,
                module_bytes: parse::MAX_SOURCE,
                tokens: parse::MAX_TOKENS,
                work: eval::WORK_BUDGET,
            },
            ArchiveProfile::Nixpkgs => Limits {
                toml_bytes: 512 * 1024,
                stack_bytes: 64 << 20,
                depth: 512,
                files: 4 * bundle::MAX_FILES,
                bytes: 6 * parse::MAX_SOURCE,
                module_bytes: 2 * parse::MAX_SOURCE,
                tokens: 4 * parse::MAX_TOKENS,
                work: 144 * eval::WORK_BUDGET,
            },
        }
    }
}

/// Run one evaluation on a scoped worker with the profile's stack size.
pub(crate) fn on_worker<T: Send>(
    limits: &Limits,
    run: impl FnOnce() -> Result<T> + Send,
) -> Result<T> {
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .stack_size(limits.stack_bytes)
            .spawn_scoped(scope, run)
            .map_err(|_| Error::Limit)?;
        worker
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}
