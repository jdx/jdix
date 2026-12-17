# Flake parity probe

This local-only tool compares the native evaluator with official Nix 2.36.0
on a small real flake that has one pinned nixpkgs input. For each package it
reports one of three outcomes: an exact `.drv` and output path match, the
first derivation where the two diverge, or the native error that stops
evaluation. It needs official Nix, a 500 MB nixpkgs snapshot and Bubblewrap,
so CI never runs it. Like the probe in the parent directory, it builds as a
scratch package and adds no edges to the workspace dependency graph.

## Run it

Use Linux x86-64 with working Bubblewrap user namespaces. No system Nix,
daemon, network or builder is needed.

1. Get the official `nix-2.36.0-x86_64-linux.tar.xz`. The runtime checks its
   embedded digests before running anything from it.
2. Unpack nixpkgs at commit `dd3cfcafd3168dacca0c76edcb40f60247041ade` (the
   same pin as `mise-pkg-nix-build/tests/official.rs`) into a directory of
   its own. The probe hashes that directory as a NAR and refuses to run
   unless the hash is `sha256-T8KUB70oTLD9fjeCP0yS2gNVD4FiVTParnFUtZy42oI=`,
   the `narHash` in `fixture/flake.lock`.

   ```sh
   mkdir -p ~/parity && cd ~/parity
   curl -LO https://github.com/NixOS/nixpkgs/archive/dd3cfcafd3168dacca0c76edcb40f60247041ade.tar.gz
   tar xzf dd3cfcafd3168dacca0c76edcb40f60247041ade.tar.gz
   mv nixpkgs-dd3cfcafd3168dacca0c76edcb40f60247041ade nixpkgs
   ```

3. Run the probe from the repository root, with the Rust workspace
   dependencies already cached:

   ```sh
   export MISE_PKG_TEST_NIX_ARCHIVE=$HOME/parity/nix-2.36.0-x86_64-linux.tar.xz
   export MISE_PKG_TEST_NIXPKGS=$HOME/parity/nixpkgs
   bash crates/mise-pkg-nix-runtime/tests/differential/parity/run.sh > parity.json
   jq '.packages[] | {package, native: (.native | map_values(.status // .result.status))}' parity.json
   ```

To reuse an unpacked runtime, set `MISE_PKG_TEST_NIX` and
`MISE_PKG_TEST_NIX_STORE` instead of `MISE_PKG_TEST_NIX_ARCHIVE`, as for the
official tests. Keep the nixpkgs directory on the same filesystem as
`TMPDIR`. The probe hard-links it into the flake source it gives to Nix, and
falls back to copying when it can't. A run takes about 20 seconds once
compiled. Progress and a one-line summary per package go to stderr, and the
JSON report goes to stdout.

Two optional variables help with debugging:

- `MISE_PKG_PARITY_DUMP=<dir>` writes each package's official closure as
  `<package>.closure.json`.
- `MISE_PKG_PARITY_NATIVE_OVERLAY='<nixpkgs overlay>'` adds an overlay to the
  native run only, so the walk has a known divergence to find. For example,
  `final: prev: { gnu-config = prev.gnu-config.overrideAttrs (o: { postPatch = "# probe"; }); }`
  makes both packages report `gnu-config-2024-01-01` 15 levels down the
  bootstrap. There, the only difference beyond the output paths is
  `structuredAttrs.postPatch`.

`run.sh` runs the probe's own tests first. Those include a synthetic
three-derivation graph that checks the walk stops at the deepest diverging
input.

## The fixture

`fixture/flake.nix` declares `inputs.nixpkgs.url = "github:NixOS/nixpkgs/<rev>"`
and uses `pkgs = nixpkgs.legacyPackages.${system}`. That is the most common
idiom in real flakes. The fixture defines two packages:

- `default` is a `pkgs.stdenv.mkDerivation` with `pname`, `version`, custom
  `buildPhase` and `installPhase`, and `dontConfigure`. Its `src` is
  `pkgs.fetchurl` for the same GNU hello tarball and hash as nixpkgs' own
  `hello`. This is a fixed-output derivation, which the archive evaluator
  supports, and its output is already on cache.nixos.org. A fetcher is more
  typical of real flakes than `builtins.toFile`.
- `script` is `pkgs.writeShellScriptBin`. Its text reads
  `self.packages.${system}.default.pname`, which exercises the flake's
  recursive `self`.

## What runs on each side

**Official Nix** runs through `NixRuntime::plan_closure`, which wraps
`nix derivation show --recursive` in the runtime's usual sandbox. Nix cannot
fetch a GitHub input offline into its throwaway store. So the probe gives it
a copy of the flake whose only change is the nixpkgs URL and lock node, which
point at the snapshot as `path:/source/nixpkgs` with the same `narHash`. The
runtime mounts the source at `/source`. Nix checks the `narHash` and copies
the input to the same `/nix/store/…-source` path the GitHub input would get.
The path input has no `rev`, so `lib.trivial.versionSuffix` comes out as
`.19700101.dirty` on both sides. None of the fixture's derivations depend on
it.

**Native** runs three strategies:

1. `locked-graph`: `verified::plan_package` with the GitHub-locked fixture
   unchanged and a `VerifiedSource` of the snapshot. This is the planner a
   locked flake would use today.
2. `archive`: `evaluate_archive_with_profile` with the `Nixpkgs` profile.
   The expression calls the fixture's `outputs` the way Nix's call-flake does.
   It builds the `nixpkgs` input from nixpkgs' own `flake.nix` and gives it
   the same `outPath` and `narHash` as the official side.
3. `archive-substituted`: the same, except `legacyPackages` is nixpkgs'
   expression with `import ./pkgs/top-level/impure-overlays.nix` replaced by
   `[ ]`, its value under pure evaluation. Everything else is evaluated as
   written, including the `flake-version-info.nix` overlay. A match here
   shows that the rest of the evaluation agrees with Nix.

The report also lists probes, small expressions that localize native
failures. The native evaluator's errors carry no source position. So for a
probe that names a file, the tool scans that file for lookup paths
(`<name>`) and for each `builtins.NAME` the evaluator rejects, and reports
each as `file:line:column`.

## Reading a mismatch

If the native `drvPath` or any output path differs, the tool walks Nix's
input derivations depth-first. It pairs each with a native value through the
attribute that refers to it. The attribute can hold exactly one output path
(`stdenv`, `src`), or a list position in a list of derivations
(`nativeBuildInputs[3]`). Structured attributes are paired through
`structuredAttrs`. An input the native side also has is skipped. If the
native parent holds that input in an attribute, its output map must also
equal Nix's; the parent's own evaluation already reports it. An input held
in several attributes, or at several list positions, is followed through
each of them. Inputs walked elsewhere are not skipped: a diverging input
ends the walk, so it descends one path and a matching input costs one
evaluation. The report
names the deepest diverging derivation on the first diverging branch, with
the attribute chain that leads to it. It also lists that derivation's
field-by-field differences: outputs, input derivations and sources, system,
builder, args, `env.<name>` and `structuredAttrs.<name>`. Long strings show
the first differing byte with some context.

The walk cannot follow a reference that appears only inside a longer string,
such as a builder path or a script. It lists such inputs under
`unpaired_nix_inputs`, next to any native input with the same name.
Reconstructing the environment relies on the evaluator's own coercion rules.
It covers plain and structured attributes, but not `passAsFile` contents.

## Current result (2026-12-17)

The archive evaluator matches the official root derivation and output paths
for both packages with the original nixpkgs overlay lookup. The substituted
run is a control. Closure sizes below come from official Nix.

| Package | Official Nix | `locked-graph` | `archive` | `archive-substituted` |
|---|---|---|---|---|
| `default` | `gfif54n1…-hello-parity-1.drv` → `61jcw0gs…-hello-parity-1`, 620 derivations | source NAR exceeds size limit | **match** | **match** |
| `script` | `qsf1lf6r…-hello-parity-script.drv` → `fzcy6pqg…-hello-parity-script`, 579 derivations | source NAR exceeds size limit | **match** | **match** |

All six native probes produce their expected values.

| Probe | Native result |
|---|---|
| `import ./. { … }` hello `.drvPath` | `cndmmlpr…-hello-2.12.3.drv` |
| nixpkgs `flake.nix` `lib.trivial.release` | `"26.11"` |
| `import ./pkgs/top-level/impure-overlays.nix` | `[ ]` |
| `builtins.pathExists "/.config/nixpkgs/overlays.nix"` | `false` |
| `(import { outPath = "${./.}"; } { … }).hello.name` | `"hello-2.12.3"` |
| nixpkgs `flake.nix` `legacyPackages.x86_64-linux.hello.name` | `"hello-2.12.3"` |

The scan still flags `<nixpkgs-overlays>` in `impure-overlays.nix`. In pure
evaluation the lookup fails inside `builtins.tryEval`, and nixpkgs falls
back to an empty list. Check the probe's `native` value when interpreting
these static warnings.

The `import nixpkgs { … }` probe exercises a set whose `outPath` comes from
the verified archive root. A matching string or a context constructed with
`builtins.appendContext` cannot grant access to a source.

## Remaining limits

The locked-graph planner rejects this 210 MiB snapshot at the 64 MiB
`VerifiedSource` limit. The archive strategy uses a separate `LargeSource`
with the `Nixpkgs` profile. Its success does not imply that a locked flake
can load nixpkgs through the graph planner.

Native errors still lack file and line information. The scan can help narrow
down a failure when several built-ins occur in the same expression.
