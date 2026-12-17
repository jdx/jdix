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
    pub(crate) large_set: bool,
    pub(crate) toml_bytes: usize,
    stack_bytes: usize,
    pub(crate) depth: usize,
    pub(crate) files: usize,
    pub(crate) bytes: usize,
    pub(crate) module_bytes: usize,
    pub(crate) tokens: usize,
    pub(crate) work: usize,
}

impl Limits {
    pub(crate) fn verified_closure() -> Self {
        // Planning the locked mise development shell at bead772f costs
        // 2.83 billion work units. Share one allowance across all inputs.
        Self {
            large_set: true,
            work: 384 * eval::WORK_BUDGET,
            // With nixpkgs 08264346, LibreOffice needs 1,375 files and
            // KiCad needs 8,462,662 bytes and 780,042 ordinary tokens.
            // Neither needs extra copied roots or lookup paths.
            files: 1408,
            bytes: 8448 * 1024,
            tokens: 768 * 1024,
            ..ArchiveProfile::Nixpkgs.limits()
        }
    }
}

impl CompatibilityTarget {
    /// Evaluate as in [Self::evaluate_archive] with an explicit resource profile.
    /// [ArchiveProfile::Nixpkgs] reserves a 64 MiB worker stack per call and
    /// allows depth 512, 6 MiB of aggregate input, 589,824 tokens and 144 times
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
                large_set: false,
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
                large_set: false,
                toml_bytes: 512 * 1024,
                stack_bytes: 64 << 20,
                depth: 512,
                files: 4 * bundle::MAX_FILES,
                bytes: 6 * parse::MAX_SOURCE,
                module_bytes: 2 * parse::MAX_SOURCE,
                // The pinned nixpkgs Git closure at dd3cfca uses 547,421
                // tokens across 439 files, within the 6 MiB source budget.
                tokens: 576 * 1024,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_token_budget_is_shared_across_modules_and_stops_at_the_boundary() {
        // Charge a list and its two brackets per module. Discard each
        // parsed tree immediately to keep this test's peak allocation small.
        const CHUNK: usize = 4096;
        let module = format!("[{}]", "0 ".repeat(CHUNK - 2));
        for (limits, tokens) in [
            (ArchiveProfile::Standard.limits(), 131_072),
            (ArchiveProfile::Nixpkgs.limits(), 589_824),
            (Limits::verified_closure(), 786_432),
        ] {
            let state = parse::ParseState::archive(limits.tokens, limits.module_bytes);
            for _ in 0..tokens / CHUNK {
                parse::parse_module(&module, None, &state, Some("data.nix")).unwrap();
            }
            assert!(matches!(
                parse::parse_module("1", None, &state, Some("next.nix")),
                Err(Error::Limit)
            ));
        }
    }
}
