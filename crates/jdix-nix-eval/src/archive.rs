use crate::{CompatibilityTarget, Error, Result, Value, bundle, eval, parse};
use jdix_store::source::LargeSource;
use std::collections::BTreeMap;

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
    /// Select one package from a nixpkgs source that the caller pinned by
    /// hash. Allows 4,096 files, 6,144 lookup paths, 24 MiB of ordinary
    /// source, 2,097,152 tokens, 8 MiB per JSON document and 480 times the
    /// basic work budget. Two larger modules, such as the Hackage package
    /// set, can have up to 16 MiB each. Depth and stack are those of
    /// [Self::Nixpkgs]. It also limits copied text and lists to 640 MiB and
    /// evaluation to 5,242,880 thunks. The worst hostile expressions measured
    /// on x86_64 Linux had a peak of 1.9 GiB or took 10 seconds. Don't use it
    /// for a source that a project chooses.
    NixpkgsSelection,
}

pub(crate) const MAX_MANIFEST: usize = 8 << 20;
pub(crate) const STANDARD_JSON_BYTES: usize = 3 << 20;

pub(crate) struct Limits {
    pub(crate) large_set: bool,
    pub(crate) toml_bytes: usize,
    pub(crate) json_bytes: usize,
    stack_bytes: usize,
    pub(crate) depth: usize,
    pub(crate) files: usize,
    pub(crate) paths: usize,
    pub(crate) bytes: usize,
    pub(crate) module_bytes: usize,
    pub(crate) tokens: usize,
    pub(crate) work: usize,
    /// The part of `work` that single charges above 256 units can take, each
    /// counted without its first 256. Copying long strings and lists fills
    /// memory about four times as fast as other work.
    pub(crate) bulk: usize,
    /// Thunks in the evaluator's arena, which keeps every one until the end.
    pub(crate) thunks: usize,
}

// The depth limit is what keeps a runaway recursion from overflowing the
// worker stack. Measured on x86_64 Linux, one depth unit takes at most
// about 16 KiB of stack in a debug build and 1.3 KiB in a release build,
// so 8,192 units leave half the 256 MiB debug stack and most of the
// 64 MiB release stack free. nixpkgs needs the depth: pub2nix builds each
// Flutter app's dependency list as a chain of `previous ++ [ name ]`
// thunks, two units per package, and real flake closures can recurse past
// 2,048 units.
const NIXPKGS_DEPTH: usize = 8192;
const NIXPKGS_STACK: usize = if cfg!(debug_assertions) {
    256 << 20
} else {
    64 << 20
};

impl Limits {
    pub(crate) fn verified_closure() -> Self {
        // Ghostty's Linux devShell at 6f8ac8af needs 1,574 files, 2,164
        // lookups, 11,407,094 bytes and 851,612 ordinary tokens. Its Zig
        // overlay reads a 2,245,106-byte JSON manifest. All trees share
        // one work budget (4.19 billion units for this shell).
        Self {
            large_set: true,
            // The git-hooks.nix shell at 98ad280 imports Hackage and
            // TeX Live. The latter uses dotted keys in a 2,672,911-byte
            // module, so it needs the ordinary parser and shared budgets.
            module_bytes: 3 << 20,
            // Cap at usize::MAX on 32-bit targets.
            work: eval::WORK_BUDGET.saturating_mul(512),
            files: 2048,
            paths: 3072,
            bytes: 12 << 20,
            tokens: 1 << 20,
            json_bytes: STANDARD_JSON_BYTES,
            stack_bytes: 64 << 20,
            depth: 512,
            ..ArchiveProfile::Nixpkgs.limits()
        }
    }
}

/// Aggregate resource limits for one verified flake closure, shared by
/// the root, all inputs and extra trees. Only the caller can opt in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClosureProfile {
    /// The default limits documented on [crate::verified::flake_closure].
    #[default]
    Standard,
    /// For large nixpkgs workloads, allow 8,192 files, 9,216 lookup paths,
    /// 2 MiB and 524,288 tokens per TOML document, 64 MiB of ordinary
    /// source, 6,291,456 tokens, depth 8,192, 8 MiB per ordinary JSON
    /// document and 3,072 times the basic work budget (capped at
    /// `usize::MAX`). The scoped worker has a 64 MiB stack in release
    /// builds (256 MiB with debug assertions). Large
    /// evaluations can use over 2 GiB of memory. Bound concurrent evaluations
    /// independently. A directory import caches the directory and its
    /// default.nix file as separate paths. The Proxmox system at 42f17a57
    /// used 4,298 paths and about 1.8 GiB of peak RSS on x86_64 Linux.
    /// Source permissions are unchanged.
    Nixpkgs,
}

impl ClosureProfile {
    pub(crate) fn limits(self) -> Limits {
        let standard = Limits::verified_closure();
        match self {
            Self::Standard => standard,
            // At 42f17a57 the minimal NixOS ISO needs 3,574 files,
            // 3,948 paths, 21,698,577 source bytes, 2,114,314 tokens, depth 549 and
            // 11.48 billion work units. Wine alone needs 6.66 billion.
            Self::Nixpkgs => Limits {
                stack_bytes: NIXPKGS_STACK,
                depth: NIXPKGS_DEPTH,
                // Large nixpkgs JSON manifests (such as MELPA recipes and
                // generated package metadata) can exceed 3.5 MiB while
                // staying within the 8 MiB manifest cap.
                json_bytes: MAX_MANIFEST,
                // Proxmox opens 3,835 distinct files and 463 directories.
                // Ghostty's wayland-cinnamon app at 6f8ac8af opens over
                // 4,096 files and looks up 5,437 paths. The nixos-homepage
                // shell at ebcc9d3b evaluates 7,444 files of three nixpkgs
                // revisions, as official Nix does, and looks up over 8,200
                // paths. The byte limit below still bounds what the files hold.
                files: 8192,
                paths: 9216,
                // rust-overlay at d7247da5 forces all 960 release manifests
                // (26.6 MB) for its package set: 32,621,991 source bytes and
                // 2,942,802 tokens with nixpkgs. Official Nix reads them too.
                // The nixos-homepage shell needs 56,747,928 bytes and
                // 5,486,552 tokens. nixpkgs averages about 80 bytes of syntax
                // tree per token, so this budget holds about 480 MiB of its
                // syntax. The densest syntax measured, a list of `({a}:a)`,
                // fills the budget with 1.2 GiB in 1.5 seconds.
                bytes: 64 << 20,
                tokens: 3 << 21,
                // A Rust channel manifest that atuin's toolchain reads has
                // 898,637 bytes and 180,158 tokens. nixpkgs' catalog of Typst
                // packages at 9215894a has 1,725,971 bytes and 267,830 tokens,
                // and its tree takes 9 MiB. The densest document measured,
                // a list of inline tables, takes 95 MiB and 0.1 seconds. The
                // work budget charges every parse, so it bounds the total.
                toml_bytes: 2 << 20,
                // The flox crate2nix shell needs 20.7 billion units and
                // 2.3 GiB of peak RSS. dune's packages need 18.3 billion.
                work: eval::WORK_BUDGET.saturating_mul(3072),
                ..standard
            },
        }
    }
}

/// A value from [CompatibilityTarget::evaluate_archive_with_derivations].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ArchiveEvaluation {
    pub value: Value,
    /// Each derivation that evaluation computed and whose `.drv` path is a
    /// string in the value, by that path. A `.drv` path that the expression
    /// only wrote as text is not here.
    pub derivations: BTreeMap<String, ArchiveDerivation>,
}

/// What a derivation itself says, whatever attributes a package puts over it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ArchiveDerivation {
    pub system: String,
    /// The store path of each output, by output name.
    pub outputs: BTreeMap<String, String>,
}

impl CompatibilityTarget {
    /// Evaluate as in [Self::evaluate_archive] with an explicit resource profile.
    /// [ArchiveProfile::Nixpkgs] reserves a 64 MiB worker stack per call in
    /// release builds (256 MiB with debug assertions) and
    /// allows depth 8,192, 6 MiB of aggregate input, 589,824 tokens and 144 times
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

    /// Evaluate as in [Self::evaluate_archive_with_profile], and also report
    /// the derivations whose `drvPath` is in the value. A package set can
    /// replace every attribute of a derivation, including `drvAttrs` and
    /// `outPath`. Compare those attributes with this record.
    pub fn evaluate_archive_with_derivations(
        self,
        expression: &str,
        source: &LargeSource<'_>,
        profile: ArchiveProfile,
    ) -> Result<ArchiveEvaluation> {
        let limits = profile.limits();
        on_worker(&limits, || {
            let (bundle, expr) = bundle::Bundle::from_archive(expression, source, &limits)?;
            eval::archive_with_derivations(&expr, &bundle, self, &limits)
        })
    }
}

impl ArchiveProfile {
    pub(crate) fn limits(self) -> Limits {
        match self {
            ArchiveProfile::Standard => Limits {
                large_set: false,
                toml_bytes: eval::DEFAULT_TOML_BYTES,
                json_bytes: parse::MAX_SOURCE,
                stack_bytes: 16 << 20,
                depth: 192,
                files: bundle::MAX_FILES,
                paths: 2 * bundle::MAX_FILES,
                bytes: parse::MAX_SOURCE,
                module_bytes: parse::MAX_SOURCE,
                tokens: parse::MAX_TOKENS,
                work: eval::WORK_BUDGET,
                bulk: usize::MAX,
                thunks: usize::MAX,
            },
            ArchiveProfile::Nixpkgs => Limits {
                large_set: false,
                toml_bytes: 512 * 1024,
                json_bytes: parse::MAX_SOURCE,
                stack_bytes: NIXPKGS_STACK,
                depth: NIXPKGS_DEPTH,
                files: 4 * bundle::MAX_FILES,
                paths: 8 * bundle::MAX_FILES,
                bytes: 6 * parse::MAX_SOURCE,
                module_bytes: 2 * parse::MAX_SOURCE,
                // The pinned nixpkgs Git closure at dd3cfca uses 547,421
                // tokens across 439 files, within the 6 MiB source budget.
                tokens: 576 * 1024,
                work: 144 * eval::WORK_BUDGET,
                bulk: usize::MAX,
                thunks: usize::MAX,
            },
            // The highest use in 1,243 requests to nixpkgs dd3cfca
            // (181 common tools on three systems and 700 random packages):
            // 2,001 files, 3,083 paths, 11,446,335 bytes, 981,727 tokens,
            // 4,245,396 thunks and a 7,590,571-byte JSON index of R packages.
            // Tools written in Haskell need the Hackage set. yt-dlp needs
            // most among the common tools: 2.54 billion work units and
            // 594,748,072 copied bytes, 89% of that limit. Three of the
            // random packages need more. The worst hostile expression found
            // takes 1,900 MiB: dense syntax and many small sets, then one
            // long string. The slowest one formats floats for 10 seconds.
            ArchiveProfile::NixpkgsSelection => Limits {
                large_set: true,
                json_bytes: MAX_MANIFEST,
                files: 4096,
                paths: 6144,
                bytes: 24 << 20,
                module_bytes: 3 << 20,
                tokens: 2 << 20,
                // Not above usize::MAX on 32-bit targets.
                work: eval::WORK_BUDGET.saturating_mul(480),
                bulk: 640 << 20,
                thunks: 5 << 20,
                ..ArchiveProfile::Nixpkgs.limits()
            },
        }
    }
}

/// Run one evaluation on a scoped worker with the profile's stack size.
pub(crate) fn on_worker<T: Send>(
    limits: &Limits,
    run: impl FnOnce() -> Result<T> + Send,
) -> Result<T> {
    on_worker_with(limits, run, || ())
}

/// Like [on_worker], and call `serve` on this thread until it returns.
pub(crate) fn on_worker_with<T: Send>(
    limits: &Limits,
    run: impl FnOnce() -> Result<T> + Send,
    serve: impl FnOnce(),
) -> Result<T> {
    let progress = jdix_core::progress::context();
    #[cfg(all(test, feature = "verified-sources"))]
    let export = crate::eval::closure::TEST_EXPORT.get();
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .stack_size(limits.stack_bytes)
            .spawn_scoped(scope, || {
                #[cfg(all(test, feature = "verified-sources"))]
                crate::eval::closure::TEST_EXPORT.set(export);
                jdix_core::progress::enter(progress.as_ref(), run)
            })
            .map_err(|_| Error::Limit)?;
        serve();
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
            (ArchiveProfile::NixpkgsSelection.limits(), 2_097_152),
            (ClosureProfile::Standard.limits(), 1_048_576),
            (ClosureProfile::Nixpkgs.limits(), 6_291_456),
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

    #[test]
    fn only_the_nixpkgs_closure_profile_reads_two_megabyte_toml_documents() {
        for (limits, bytes) in [
            (ArchiveProfile::Standard.limits(), eval::DEFAULT_TOML_BYTES),
            (ArchiveProfile::Nixpkgs.limits(), 512 * 1024),
            (ArchiveProfile::NixpkgsSelection.limits(), 512 * 1024),
            (ClosureProfile::Standard.limits(), 512 * 1024),
            (ClosureProfile::Nixpkgs.limits(), 2 << 20),
        ] {
            assert_eq!(limits.toml_bytes, bytes);
        }
    }

    #[test]
    fn only_the_nixpkgs_profiles_expand_json_and_depth_budgets() {
        for (limits, json_bytes, depth) in [
            (ArchiveProfile::Standard.limits(), parse::MAX_SOURCE, 192),
            (
                ArchiveProfile::Nixpkgs.limits(),
                parse::MAX_SOURCE,
                NIXPKGS_DEPTH,
            ),
            (
                ArchiveProfile::NixpkgsSelection.limits(),
                MAX_MANIFEST,
                NIXPKGS_DEPTH,
            ),
            (ClosureProfile::Standard.limits(), 3 << 20, 512),
            (
                ClosureProfile::Nixpkgs.limits(),
                MAX_MANIFEST,
                NIXPKGS_DEPTH,
            ),
        ] {
            assert_eq!(limits.json_bytes, json_bytes);
            assert_eq!(limits.depth, depth);
        }
    }
}
