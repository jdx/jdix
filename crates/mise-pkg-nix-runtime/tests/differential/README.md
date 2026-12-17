# Differential evaluator probe

Run from the repository root on Linux x86-64 or AArch64. Supply the local
official Nix 2.36.0 tarball for the host architecture. The runtime checks the
embedded archive and store digests before executing anything from it. The
reference requires working Bubblewrap user namespaces and a private temporary
directory under trusted parents. No system Nix, installer, daemon, network
access or builder is needed.

```sh
export MISE_PKG_TEST_NIX_ARCHIVE=/absolute/path/to/nix-2.36.0-x86_64-linux.tar.xz
bash crates/mise-pkg-nix-runtime/tests/differential/run.sh > results.jsonl
jq -s 'group_by(.status) | map({status: .[0].status, cases: map(.case)})' results.jsonl
```

Start with the Rust workspace dependencies already cached. The script builds
an unpublished scratch package offline from local crates and a copy of the
workspace lockfile. Its tests and reference runs are opt-in. It adds no edges
to the workspace dependency graph. Use the same Git commit for a repeat run.

For `.drv` and output path parity on a real flake with pinned nixpkgs,
see [parity/README.md](parity/README.md).

## Choose a suite

The default, also available as `run.sh baseline`, preserves the original 24
expressions, two output selections and six package cases. Keep those results
separate from the 32 harder package plans in `composition`.

```sh
bash crates/mise-pkg-nix-runtime/tests/differential/run.sh composition > composition.jsonl
jq -c 'select(.status == "value-mismatch")' composition.jsonl
```

The first 28 composition cases each vary a derivation’s argument list. The
last four are complete flakes. `flake-defaults` and `flake-profiles` check
interacting defaults, overrides, computed keys and laziness. The remaining
two exercise several features together. For a rejected flake, use the smaller
cases to distinguish missing features from problems with their interaction.

Suggested order for closing the gaps on the original evaluator (b5d733a)

1. Lazy `map` and explicit `toString` unlock `flake-release`. Check empty and
   partially demanded maps. Keep implicit derivation argument coercion separate.
2. Equality, `with` lookup and indented strings unlock `flake-manifest`. Check
   short-circuiting, lexical precedence and literal interpolation escapes.
3. Pattern aliases and list and attribute helpers cover package selection and
   flag generation. Check that aliases exclude defaults, unused values stay
   lazy and duplicate table keys keep the first value.

## What is compared

- For plain expressions the native side calls `evaluate`. For output selection
  it calls `evaluate_output` with explicit data. The reference evaluates the
  same expressions or applies the same output function to the same data.
  A synthetic locked flake carries the result in one derivation argument via
  `builtins.toJSON`. This lets the existing isolated planner force the value
  without building anything. Keep examples deterministic and JSON-compatible.
- Package cases use the same flake source, empty-input lock, system and package
  for both planners. Compare the four fields available from
  `plan_locked_package` in order — name, system, builder and arguments. This
  leaves output identities, environment, inputs and realization untested.
- Each JSON line records the two outcomes, status and median elapsed times in
  nanoseconds. `match` and `value-mismatch` compare typed JSON values.
  `native-rejected` marks coverage gaps, including deliberate restrictions.
  `native-only` flags over-acceptance. `both-rejected` compares acceptance only.
  Only the named negative case permits the expected reference rejection.
  Unexpected reference errors and unstable repetitions fail the run.
  Each differing successful result also emits an immediate warning on stderr.
  Differences are data and do not change the exit status. Discard partial
  output if the run fails.

## Interpreting timings

Each case runs 3 reference calls and 101 optimized in-process native calls.
Both include JSON normalization. The reference also includes Bubblewrap,
a fresh Nix process and disposable store, derivation handling and the runtime's
5 ms idle polling. Archive provisioning, compilation and fixture writes are
outside the timer. These numbers describe the two calling paths. They cannot
isolate evaluator speed or predict performance on a real package collection.
