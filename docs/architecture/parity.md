---
title: Upstream Nix parity
description: How jdix verifies exact .drv closure equality, end-to-end realization, offline cleanliness, and known gaps against official Nix 2.36.
---

# Upstream Nix parity

Read the results in two steps. First check whether jdix and Nix produced the same build recipe. Then check whether jdix obtained the outputs and the program passed its smoke test. A match in the first step doesn't guarantee success in the second.

The real-project harness runs on dedicated machines outside pull request CI. The [scoreboards](#inspect-the-live-scoreboards) record which selections ran on each platform.

## The 106-project real-flake scoreboard

`jdix` maintains a frozen corpus of **106 popular GitHub developer projects** (465 selections across default and named dev shells, packages, and apps) spanning:

- **Ecosystems:** Rust (26), Nix tooling (14), Python (12), Haskell (12), Go (11), C/C++ (10), Zig (7), Node (6), plus OCaml, Lua, Scala, Lean, Clojure, and Android.
- **Flake frameworks:** `crane`, `naersk`, `rust-overlay`, `gomod2nix`, `buildGoModule`, `uv2nix`, `poetry2nix`, `flake-parts`, `flake-utils`, `devenv`, `numtide/devshell`, `blueprint`, and plain `mkShell`.

Every project is frozen at an exact commit SHA and evaluated side-by-side against **official Nix 2.36** on Linux (`x86_64-linux`), alongside a 20-project subset on Apple Silicon (`aarch64-darwin`).

### Latest committed snapshot

These figures come from the committed scoreboards (Linux: the released `jdix` 1.12.0 command vs. Nix 2.36.0; macOS: 20-project subset, 7 of them on the code of `jdix` 1.6.0 and the rest on an earlier release candidate, where Nix evaluates Darwin outputs on Linux). Inspect the live files linked below for per-project breakdowns.

| Metric | Linux (`x86_64-linux`, 106 projects) | macOS (`aarch64-darwin`, 20 projects) |
|---|---|---|
| Selections evaluating natively / Nix | **438 / 445** (of 465) | **73 / 73** (of 81) |
| Identical derivations (Linux: root `.drv`; macOS: closures & output paths) | **435 of the 435 that both evaluate** | **73 (90%)** |
| Derivation mismatches | **0** | **0** |
| Realized selections passing smoke test | **187 / 213** (Nix: 192 / 213; both: 184) | **28 / 40** (no host Nix on macOS) |
| Warm offline runs audited (`strace`) | **187 / 187** with `--offline` (0 network, 0 host `nix`); without it, 93 of 187 open one connection | N/A (no `strace` on macOS) |
| Checkouts unchanged at final check | **106 / 106** with 1.4.0, not repeated since | **20 / 20** |

::: tip About timeouts & harness timings
On Linux, each build of 1.12.0 had 3 hours and 4 CPUs, and none reached that limit. This run publishes no times, because part of Nix's results come from an earlier run with one core.
:::

::: warning Correction of the numbers for 1.7.0
This page compared 178 selections that work with `jdix` 1.7.0 with only 165 for Nix. Nix's number was wrong: our test harness ran Nix with its sandbox off, and some projects fail that way. With plain Nix 2.36.0 and its own sandbox, 27 more work. That makes 192 for Nix, and 175 of them also worked with `jdix` 1.7.0.

With `jdix` 1.12.0, 184 of the 192 work, so **Nix still builds slightly more of these selections than `jdix`**. Of the 8 that work only with Nix, 6 need a build with network access, which can't be measured with `jdix` in our test container.

Nix's 192 combine two runs: 165 successes from the old harness and the 27 with plain Nix. Of the 165, a random sample of 10 was repeated with plain Nix, and all 10 work. The other 155 weren't repeated. The [scoreboard](https://github.com/jdx/jdix/blob/main/crates/jdix-nix-build/tests/real-flakes/SCOREBOARD.md) has the details.
:::

### What the scoreboard verifies

The Linux run of 1.12.0 used the released command and checked the root `.drv` of every selection (for apps, the `program` string), point 2 and point 3, with the smoke commands of dev shells and apps outside a further sandbox. The other points describe the library harness, which made the Linux run of 1.4.0 and the macOS subset.

1. **Exact `.drv` closure equality:** For every selection that evaluates natively, both evaluators must pick the same root `.drv`, produce the exact same set of transitive `.drv` paths, and emit identical v4 derivation JSON for every node (plus identical app `program` strings). Any mismatch is logged as a regression case — **0 mismatches** across all natively evaluated selections.
2. **End-to-end realization & smoke test:** For selections marked for realization in `selections.tsv`, realizes packages, apps, and dev shells from `cache.nixos.org` + local sandboxed builds and executes each selection's smoke command inside a network-less sandbox.
3. **Offline `strace` audit (Linux):** Confirms audited warm offline runs execute **zero network `connect()` calls** and **zero host `nix` binaries**.
4. **Checkout cleanliness (all projects):** Confirms every Git repository stays at its exact commit with zero untracked, ignored, or modified files and zero installed Git hooks.
5. **Cold & warm latency, peak RSS, and disk usage:** Tracked on Linux over comparable selections realized on both sides.

## Known limitations & current gaps

`jdix` fails closed rather than silently diverging when it hits an unsupported Nix feature. Current gaps to be aware of:

- **Local checkout submodules:** Remote flake inputs with `?submodules=1` are supported, but a local checkout opened with `?submodules=1` or `inputs.self.submodules = true` is currently refused because local submodule collection is not yet implemented.
- **Evaluator resource bounds:** Evaluation has limits on nesting, steps and source size. `jdix` allows 10,000 nested calls, as Nix does by default, but it counts other nested operations too, so an expression with much work inside each call can stop earlier.
- **Rootless relocation limits:** A few binary formats or layouts (such as certain compiled OCaml binaries, compressed Erlang 24–27 literals, compressed ELF sections, or checksummed ZIP/JAR archives embedding store paths) cannot be safely rewritten in rootless mode. Switching to the [opt-in single-user `/nix/store`](/guides/system-store) bypasses relocation entirely. See [Binary relocation](/reference/relocation) for the exact rules.
- **macOS `__darwinAllowLocalNetworking`:** Derivations that require `__darwinAllowLocalNetworking` in Seatbelt are currently refused during planning on macOS.
- **Go module fetchers & private modules:** `buildGoModule` derivations requiring a newer Go toolchain than the builder provides, or private modules blocked by your `GOPRIVATE`/`GOPROXY` settings, stop with an actionable diagnostic. See [Go modules](/architecture/security#go-modules).
- **Nix CLI & OS administration scope:** `jdix` targets developer workflows and CI. Legacy `nix-*` commands (`nix-shell`, `nix-build`, `nix-env`, `nix-store`, etc.), remote stores/builders (`--store`, `--builders`), multi-user daemons, and NixOS system activation (`nixos-rebuild`) are out of scope. See [Nix compatibility & migration](/guides/nix-compatibility) for the exact list of supported and refused `nix` flags and subcommands.

## Differential & nixpkgs sweeps

In addition to the 106-project flake cohort, the repository maintains:

- **nixpkgs evaluation sweep:** Differential `.drv` and `outPath` verification across thousands of top-level and nested nixpkgs attributes (including the 1,000 most popular developer CLI tools on Linux and Apple Silicon).
- **CLI contract suite:** Black-box parity tests comparing `jdix` (and `nix` via `argv[0]`) stdout, stderr, `--json` shapes, and exit codes against official Nix 2.36.1 — including the exact `direnv` `use flake` sequence.
- **Fuzzing & property tests:** Continuous libFuzzer and proptest coverage over the Nix lexer/parser, NAR/narinfo decoders, binary relocator, and catalog verifier.

## Inspect the live scoreboards

The committed scoreboard snapshots and runner instructions live in the repository:

- [Linux scoreboard (`SCOREBOARD.md`)](https://github.com/jdx/jdix/blob/main/crates/jdix-nix-build/tests/real-flakes/SCOREBOARD.md)
- [macOS scoreboard (`SCOREBOARD-darwin.md`)](https://github.com/jdx/jdix/blob/main/crates/jdix-nix-build/tests/real-flakes/SCOREBOARD-darwin.md)
- [Harness protocol (`real-flakes/README.md`)](https://github.com/jdx/jdix/blob/main/crates/jdix-nix-build/tests/real-flakes/README.md)
- [Regression log (`regressions.tsv`)](https://github.com/jdx/jdix/blob/main/crates/jdix-nix-build/tests/real-flakes/regressions.tsv)
