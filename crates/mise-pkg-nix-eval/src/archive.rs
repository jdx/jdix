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
    /// allows depth 512, 7 MiB of aggregate input, 688,128 tokens and 192 times
    /// the usual work budget. The expression is limited to 1 MiB and each
    /// imported module to 2 MiB. Up to 1,024 files (including the expression) and
    /// 2,048 lookup paths can be cached. Bound concurrent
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
                // The pinned nix-update shell at c0642193 imports 872 files
                // (~6.7 MiB, 651k tokens) across its two verified archives.
                files: 8 * bundle::MAX_FILES,
                bytes: 7 * parse::MAX_SOURCE,
                module_bytes: 2 * parse::MAX_SOURCE,
                tokens: 672 * 1024,
                work: 192 * eval::WORK_BUDGET,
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
        for (profile, tokens) in [
            (ArchiveProfile::Standard, 131_072),
            (ArchiveProfile::Nixpkgs, 688_128),
        ] {
            let limits = profile.limits();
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
