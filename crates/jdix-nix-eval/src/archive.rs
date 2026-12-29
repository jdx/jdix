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
    /// set, can have up to 20 MiB each. Depth and stack are those of
    /// [Self::Nixpkgs]. It also limits copied text and lists to 768 MiB and
    /// evaluation to 5,242,880 thunks. The worst hostile expressions measured
    /// had a peak just below 2 GiB, or took 15 seconds on x86_64 Linux and 19
    /// on an Apple M4. Don't use it for a source that a project chooses.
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
// worker stack. It allows as many nested calls as Nix documents for its
// max-call-depth, 10,000. A plain recursive call takes two units here: the
// call, and the operation that waits for its result. nixpkgs needs the depth
// too: pub2nix builds each Flutter app's dependency list as a chain of
// `previous ++ [ name ]` thunks, two units per package.
const NIXPKGS_DEPTH: usize = 20_480;
// Measured on x86_64 Linux over 281 kinds of deep nesting: one unit takes up to
// 28 KiB of stack in a debug build, 2.2 KiB in a release build and 4.2 KiB in
// one with opt-level "z", which a caller of this library may choose. The whole
// depth so needs 560, 44 and 84 MiB. Keep a margin of 1.5 above each. A test
// checks the margin of the profile that it is built with. A build without
// optimization and without debug assertions is not covered. Only the part that
// an evaluation uses takes memory.
const NIXPKGS_STACK: usize = if cfg!(debug_assertions) {
    1280 << 20
} else if cfg!(target_pointer_width = "32") {
    // Address space is scarce there, and a pointer is half as large.
    80 << 20
} else {
    160 << 20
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
            depth: 1024,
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
    /// source, 6,291,456 tokens, depth 20,480, 8 MiB per ordinary JSON
    /// document and 3,584 times the basic work budget (capped at
    /// `usize::MAX`). The depth is enough for the 10,000 nested calls that Nix
    /// allows. The scoped worker reserves a stack of 160 MiB (1.25 GiB with
    /// debug assertions), which takes memory only as far as it is used. Large
    /// evaluations can use over 4 GiB of memory. Bound concurrent evaluations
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
                // Listing the outputs of moq at a37df1a8 needs 26.73 billion and
                // 4.2 GiB, because the name of a check evaluates NixOS systems.
                // Official Nix makes as many calls there. Expressions made to use
                // much memory reached 5.8 GiB with this budget, and 9.7 GiB with
                // 4,096 times the basic one.
                work: eval::WORK_BUDGET.saturating_mul(3584),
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
    /// [ArchiveProfile::Nixpkgs] reserves a 160 MiB worker stack per call in
    /// release builds (1.25 GiB with debug assertions) and
    /// allows depth 20,480, 6 MiB of aggregate input, 589,824 tokens and 144 times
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
        self.evaluate_archive_suggesting(expression, source, profile, None)
    }

    /// Like [Self::evaluate_archive_with_derivations]. If evaluation stops at a name that
    /// isn't there, add what to say about it to `suggestions`.
    pub fn evaluate_archive_suggesting(
        self,
        expression: &str,
        source: &LargeSource<'_>,
        profile: ArchiveProfile,
        suggestions: Option<&crate::Suggestions>,
    ) -> Result<ArchiveEvaluation> {
        let limits = profile.limits();
        on_worker(&limits, || {
            let (bundle, expr) = bundle::Bundle::from_archive(expression, source, &limits)?;
            eval::archive_with_derivations(&expr, &bundle, self, &limits, suggestions)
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
                depth: 384,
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
            // 594,748,072 copied bytes.
            //
            // The limit for copies is 768 MiB because aider-chat needs 749 MiB
            // for aarch64-darwin (687 for x86_64-linux). It must keep the peak
            // of a hostile expression below 2 GiB. The worst one found takes
            // 2,018 MiB, which leaves 30 MiB: dense syntax and many small
            // sets, then one long string. The slowest one formats floats for
            // up to 15 seconds. Of all 28,868 top-level names for x86_64-linux,
            // 17 usable packages still exceed a limit, such as TeX Live's full
            // set. haskell-language-server needs 820 MiB for aarch64-darwin.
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
                bulk: 768 << 20,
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
            .map_err(|err| Error::worker(limits.stack_bytes, &err))?;
        serve();
        worker
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CompatibilityTarget::Nix2_36;
    use crate::Expression;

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
            (ArchiveProfile::Standard.limits(), parse::MAX_SOURCE, 384),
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
            (ClosureProfile::Standard.limits(), 3 << 20, 1024),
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

    // Every way found to call a function again before it returns.
    const ENDLESS: &[(&str, &str)] = &[
        ("call", "let f = x: 1 + f (x + 1); in f 0"),
        ("tail", "let f = x: f (x + 1); in f 0"),
        ("let", "let f = x: let y = f (x + 1); in y + 1; in f 0"),
        ("if", "let f = x: if f (x + 1) == 0 then 1 else 2; in f 0"),
        ("assert", "let f = x: assert f (x + 1) == 0; 1; in f 0"),
        ("with", "let f = x: with f (x + 1); a; in f 0"),
        ("select", "let f = x: { a = f (x + 1); }.a.b; in f 0"),
        ("default", "let f = { x ? f { } + 1 }: x; in f { }"),
        ("or", "let f = x: (f (x + 1)).a or 1; in f 0"),
        ("has", "let f = x: if (f (x + 1)) ? a then 1 else 2; in f 0"),
        ("update", "let f = x: (f (x + 1)) // { a = 1; }; in f 0"),
        ("append", "let f = x: (f (x + 1)) ++ [ 1 ]; in f 0"),
        ("and", "let f = x: f (x + 1) && true; in f 0"),
        ("less", "let f = x: f (x + 1) < 1; in f 0"),
        (
            "equal",
            "let f = x: [ (f (x + 1)) ] == [ (f (x + 2)) ]; in f 0",
        ),
        (
            "equal sets",
            "let f = x: { a = f (x + 1); } == { a = f (x + 2); }; in f 0",
        ),
        ("string", "let f = x: \"a${f (x + 1)}\"; in f 0"),
        ("path", "let f = x: /a/${f (x + 1)}; in f 0"),
        (
            "functor",
            "let s = { __functor = self: x: 1 + self (x + 1); }; in s 0",
        ),
        (
            "toString",
            "let s = x: { __toString = _: toString (s (x + 1)); }; in toString (s 0)",
        ),
        (
            "toString list",
            "let f = x: toString [ (f (x + 1)) ]; in f 0",
        ),
        (
            "outPath",
            "let f = x: { outPath = \"${f (x + 1)}\"; }; in \"${f 0}\"",
        ),
        (
            "map",
            "let f = x: builtins.head (map f [ (x + 1) ]) + 1; in f 0",
        ),
        (
            "genList",
            "let f = x: builtins.concatStringsSep \"\" (builtins.genList (i: f (x + 1)) 3); in f 0",
        ),
        (
            "filter",
            "let f = x: builtins.length (builtins.filter (y: f y == 0) [ (x + 1) ]); in f 0",
        ),
        ("any", "let f = x: builtins.any f [ (x + 1) ]; in f 0"),
        ("all", "let f = x: builtins.all f [ (x + 1) ]; in f 0"),
        (
            "partition",
            "let f = x: builtins.length (builtins.partition (y: f y == 0) [ (x + 1) ]).right; in f 0",
        ),
        (
            "groupBy",
            "let f = x: builtins.head (builtins.attrNames (builtins.groupBy f [ (x + 1) ])); in f 0",
        ),
        (
            "concatMap",
            "let f = x: builtins.concatMap f [ (x + 1) ]; in f 0",
        ),
        (
            "foldl'",
            "let f = x: builtins.foldl' (a: b: a + f (x + 1)) 0 [ 1 ]; in f 0",
        ),
        (
            "sort",
            "let f = x: builtins.head (builtins.sort (a: b: f (x + 1) < 1) [ 1 2 ]); in f 0",
        ),
        (
            "mapAttrs",
            "let f = x: builtins.attrValues (builtins.mapAttrs (n: v: builtins.head (f (x + 1))) { a = 1; }); in builtins.head (f 0)",
        ),
        (
            "zipAttrsWith",
            "let f = x: (builtins.zipAttrsWith (n: v: f (x + 1) + 1) [ { a = 1; } ]).a; in f 0",
        ),
        (
            "listToAttrs",
            "let f = x: (builtins.listToAttrs [ { name = f (x + 1); value = 1; } ]).a; in f 0",
        ),
        (
            "genericClosure",
            "let f = x: builtins.length (builtins.genericClosure { startSet = [ { key = 1; } ]; operator = _: f (x + 1); }); in f 0",
        ),
        ("seq", "let f = x: builtins.seq (f (x + 1)) 1; in f 0"),
        (
            "deepSeq",
            "let f = x: builtins.deepSeq [ (f (x + 1)) ] 1; in f 0",
        ),
        (
            "tryEval",
            "let f = x: (builtins.tryEval (f (x + 1))).value + 1; in f 0",
        ),
        (
            "addErrorContext",
            "let f = x: 1 + builtins.addErrorContext \"a\" (f (x + 1)); in f 0",
        ),
        (
            "toJSON",
            "let f = x: builtins.toJSON { a = f (x + 1); }; in f 0",
        ),
        (
            "toXML",
            "let f = x: builtins.toXML { a = f (x + 1); }; in f 0",
        ),
        (
            "fromJSON",
            "let f = x: builtins.fromJSON (f (x + 1)); in f 0",
        ),
        (
            "match",
            "let f = x: builtins.head (builtins.match \"(.*)\" (f (x + 1))); in f 0",
        ),
        (
            "split",
            "let f = x: builtins.head (builtins.split \"a\" (f (x + 1))); in f 0",
        ),
        (
            "replaceStrings",
            "let f = x: builtins.replaceStrings [ \"a\" ] [ (f (x + 1)) ] \"a\"; in f 0",
        ),
        (
            "hashString",
            "let f = x: builtins.hashString \"sha256\" (f (x + 1)); in f 0",
        ),
        (
            "toFile",
            "let f = x: builtins.toFile \"a\" (f (x + 1)); in f 0",
        ),
        (
            "derivation",
            "let f = x: (derivation { name = \"x\"; system = \"x\"; builder = \"x\"; y = f (x + 1); }).drvPath; in f 0",
        ),
        (
            "structured",
            "let f = x: (derivation { name = \"x\"; system = \"x\"; builder = \"x\"; __structuredAttrs = true; y.a = [ (f (x + 1)) ]; }).drvPath; in f 0",
        ),
        (
            "overlay",
            "let f = x: let s = rec { a = b; b = f (x + 1); }; in s.a + 1; in f 0",
        ),
        (
            "inherit",
            "let f = x: let inherit (f (x + 1)) a; in { inherit a; }; in (f 0).a",
        ),
    ];

    // Members that each need the one before them, without a call for each: an
    // operation on `v`, and what the first `v` is. Replaced operators are here
    // because they take more stack than others for the same depth.
    const CHAINS: &[(&str, &str)] = &[
        ("1 + v", "0"),
        ("{ a = v.a; }", "{ a = 1; }"),
        ("builtins.head (builtins.split \"a\" v)", "\"x\""),
        ("builtins.head (builtins.match \"(.*)\" v)", "\"x\""),
        ("builtins.replaceStrings [ \"a\" ] [ \"b\" ] v", "\"x\""),
        ("builtins.toFile \"a\" v", "\"x\""),
        ("builtins.toJSON v", "1"),
        (
            "builtins.head (builtins.attrNames (builtins.groupBy (_: v) [ 1 ]))",
            "\"x\"",
        ),
        ("toString [ [ [ [ [ [ v ] ] ] ] ] ]", "\"x\""),
        ("toString { outPath.outPath.outPath.outPath = v; }", "\"x\""),
        ("{ __functor = _: _: v; } 1", "1"),
        (
            "(derivation { name = \"x\"; system = \"x\"; builder = \"x\"; y = v; }).drvPath",
            "\"x\"",
        ),
        ("let __sub = a: b: a + b; in v - 1", "1"),
        ("let __sub = builtins.seq; in v - 1", "1"),
        ("let __sub = builtins.deepSeq; in v - 1", "1"),
        ("let __sub = builtins.trace; in \"a\" - v", "1"),
        ("let __sub = builtins.elem; in 1 - v", "[ 1 ]"),
        (
            "let __sub = builtins.getAttr; in { a = \"a\" - v; }",
            "{ a = 1; }",
        ),
        (
            "let __sub = builtins.split; in builtins.head (\"a\" - v)",
            "\"x\"",
        ),
        (
            "let __sub = builtins.replaceStrings [ \"a\" ]; in [ \"b\" ] - v",
            "\"x\"",
        ),
        (
            "let __sub = builtins.hashString; in \"sha256\" - v",
            "\"x\"",
        ),
        ("let __lessThan = builtins.seq; in v < 1", "1"),
        ("let __nixPath = v; __findFile = builtins.seq; in <a>", "1"),
    ];

    fn chain((operation, first): (&str, &str)) -> String {
        format!(
            "(builtins.foldl' ({{ v }}: _: {{ v = {operation}; }}) {{ v = {first}; }}
              (builtins.genList (x: x) 30000)).v"
        )
    }

    #[test]
    fn endless_recursion_stops_with_stack_to_spare() {
        // The same share of the depth and of two thirds of the stack. That
        // shows a margin of 1.5 without touching the whole stack of a debug
        // build. An overflow aborts the test process.
        let mut limits = ClosureProfile::Nixpkgs.limits();
        limits.depth /= 8;
        limits.stack_bytes = limits.stack_bytes / 8 * 2 / 3;
        let endless = ENDLESS.iter().map(|(_, source)| source.to_string());
        for source in endless.chain(CHAINS.iter().map(|&kind| chain(kind))) {
            let result = Nix2_36.print_within(&Expression::new(&source), &limits);
            assert_eq!(result.unwrap_err().root(), &Error::Limit, "{source}");
        }
    }

    #[test]
    fn nested_calls_reach_the_documented_limit_of_nix() {
        // Nix has max-call-depth 10,000. A caller's own small stack is no limit.
        let eval = |source: &str| {
            let mut expression = Expression::new(source);
            expression.profile = ArchiveProfile::Nixpkgs;
            Nix2_36.evaluate_printed(&expression).map(|_| ())
        };
        std::thread::scope(|scope| {
            let small = std::thread::Builder::new().stack_size(128 * 1024);
            let caller = small.spawn_scoped(scope, || {
                for operators in [
                    "",
                    "__sub = a: b: builtins.sub a b;",
                    "__sub = builtins.sub;",
                ] {
                    let nested = "f = n: if n == 0 then 0 else 1 + f (n - 1); in f 9999";
                    assert_eq!(eval(&format!("let {operators} {nested}")), Ok(()));
                }
                let endless = eval("let f = x: 1 + f (x + 1); in f 0");
                assert_eq!(endless.unwrap_err().root(), &Error::Limit);
            });
            caller.unwrap().join().unwrap();
        });
    }

    #[test]
    fn a_stack_that_cannot_be_reserved_is_named() {
        let mut limits = ArchiveProfile::Nixpkgs.limits();
        // More than any address space has left, on 32-bit targets too.
        limits.stack_bytes = usize::MAX / 2;
        let err = Nix2_36
            .print_within(&Expression::new("1"), &limits)
            .unwrap_err();
        assert!(matches!(err, Error::Worker { .. }), "{err:?}");
        assert!(err.to_string().contains("MiB"), "{err}");
    }
}
