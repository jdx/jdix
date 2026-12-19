---
title: Upstream Nix parity
description: How jdix verifies exact .drv closure equality, end-to-end realization, offline cleanliness, and performance against official Nix 2.36.
---

# Upstream Nix parity

Compatibility with upstream Nix is measured against **real, unchanged open-source repositories** on dedicated Linux and Apple Silicon test machines (the harness runs locally rather than in PR CI) — never synthetic toy fixtures alone.

## The 106-project real-flake scoreboard

`jdix` maintains a frozen corpus of **106 popular GitHub developer projects** (465 selections across default and named dev shells, packages, and apps) spanning:

- **Ecosystems:** Rust (26), Nix tooling (14), Python (12), Haskell (12), Go (11), C/C++ (10), Zig (7), Node (6), plus OCaml, Lua, Scala, Lean, Clojure, and Android.
- **Flake frameworks:** `crane`, `naersk`, `rust-overlay`, `gomod2nix`, `buildGoModule`, `uv2nix`, `poetry2nix`, `flake-parts`, `flake-utils`, `devenv`, `numtide/devshell`, `blueprint`, and plain `mkShell`.

Every project is frozen at an exact commit SHA and evaluated side-by-side against **official Nix 2.36** on Linux (`x86_64-linux`), alongside a 20-project subset on Apple Silicon (`aarch64-darwin`).

### What the scoreboard verifies

1. **Exact `.drv` closure equality (evaluated subset):** For every selection that evaluates natively, both evaluators must pick the same root `.drv`, produce the exact same set of transitive `.drv` paths, and emit identical v4 derivation JSON for every node (plus identical app `program` strings). Any mismatch is logged as a regression case — **0 mismatches** across all natively evaluated selections.
2. **End-to-end realization & smoke test (realized subset):** For the subset of selections marked for realization in `selections.tsv`, realizes packages, apps, and dev shells from `cache.nixos.org` + local sandboxed builds and executes each selection's smoke command inside a network-less sandbox.
3. **Offline `strace` audit (Linux audited runs):** Verifies that audited warm offline runs execute **zero network `connect()` calls** and **zero host `nix` binaries**.
4. **Checkout cleanliness (all projects):** Confirms every Git repository stays at its exact commit with zero untracked, ignored, or modified files and zero installed Git hooks.
5. **Cold & warm latency, peak RSS, and disk usage (Linux comparable subset):** Tracked on Linux over the selections realized with comparable timings on both sides against official Nix.

## Differential & nixpkgs sweeps

In addition to the 106-project flake cohort, the repository includes:

- **nixpkgs evaluation sweep:** Differential `.drv` and `outPath` verification across thousands of top-level and nested nixpkgs attributes (including the 1,000 most popular developer CLI tools on Linux and Apple Silicon).
- **CLI contract suite:** Black-box parity tests comparing `jdix` (and `nix` via `argv[0]`) stdout, stderr, `--json` shapes, and exit codes against official Nix 2.36.1 — including the exact `direnv` `use flake` sequence.
- **Fuzzing & property tests:** Continuous libFuzzer and proptest coverage over the Nix lexer/parser, NAR/narinfo decoders, binary relocator, and catalog verifier.

## Inspect the live scoreboards

The committed scoreboard snapshots and runner instructions live in the repository:

- [Linux scoreboard (`SCOREBOARD.md`)](https://github.com/jdx/jdix/blob/main/crates/mise-pkg-nix-build/tests/real-flakes/SCOREBOARD.md)
- [macOS scoreboard (`SCOREBOARD-darwin.md`)](https://github.com/jdx/jdix/blob/main/crates/mise-pkg-nix-build/tests/real-flakes/SCOREBOARD-darwin.md)
- [Harness protocol (`real-flakes/README.md`)](https://github.com/jdx/jdix/blob/main/crates/mise-pkg-nix-build/tests/real-flakes/README.md)
- [Regression log (`regressions.tsv`)](https://github.com/jdx/jdix/blob/main/crates/mise-pkg-nix-build/tests/real-flakes/regressions.tsv)
