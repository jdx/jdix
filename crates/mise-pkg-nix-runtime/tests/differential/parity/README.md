# Flake parity probe

This local-only tool compares the native evaluator with official Nix 2.36.0
on a flake with one pinned nixpkgs input. Run the original three examples,
a matrix of 20 nixpkgs packages, or selected names from either set.
It needs official Nix, a 500 MB nixpkgs snapshot and Bubblewrap, so CI
never runs it. Like the probe in the parent directory, it builds as a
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
falls back to copying when it can't. The three examples take about 20 seconds
once compiled. Progress and a one-line summary per package go to stderr, and the
JSON report goes to stdout.

### Choose packages

Run from the repository root with the inputs above. The default run selects
`default`, `script` and `imported`. Explicit names run in the requested order.
Unknown and duplicate names fail before evaluation.

```sh
probe=crates/mise-pkg-nix-runtime/tests/differential/parity/run.sh
bash "$probe" --matrix > matrix.json
jq -r '.packages[] | [.package, .status, .nix.closure_size, (.nix.error // .native["flake-closure"].result.error.message // "")] | @tsv' matrix.json
bash "$probe" git nodejs default jq > selected.json
```

Each row's `status` describes the production `flake-closure` comparison.
`match` requires the same root, derivation paths and derivation JSON.
`mismatch` includes the differences. `native-rejected` preserves the native
error. Both diagnostic archive strategies report their own results under
`native`. If official planning fails, that row gets `official-error` and
`nix.error`, with no native verdict. The probe continues, writes the report
and exits nonzero if any official reference is missing. Native differences
are measurements and do not change the exit code. A setup error such as an
incorrect snapshot hash still aborts the run.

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

## Development shells without mise.toml

Set `MISE_PKG_TEST_NIX_ARCHIVE` as above. This separate Linux x86-64 probe
requires Bash, Bubblewrap, GNU coreutils, prlimit, tar and xz. Its default
run needs no nixpkgs checkout.

```sh
probe=crates/mise-pkg-nix-runtime/tests/differential/parity/dev-shells.sh
bash "$probe" > shells.json
jq '.[] | {project, name, status, nix, native, error}' shells.json
```

The single-file [flake](shells/flake.nix) has two distinct shells, an inert
hook and a package also called `tools`. It has no lock file. The native API
takes an empty input graph in memory. The JSON distinguishes no name
(`null`), explicit `default` and `tools`. Official Nix 2.36.0 reads the
expected `devShells.x86_64-linux.<name>` attribute directly with
`nix derivation show`. A match requires the native selector to pick that
attribute and agree on its root `.drv` path and every output store path.
The native derivation count is informational. The probe never enters the
shell or runs builders or hooks.

### Include a real project

Use clean, unpacked GitHub source archives (without `.git`) for
[Mic92/nix-update at c0642193](https://github.com/Mic92/nix-update/tree/c0642193f0f4bd8b0c6698d5be2dd86bfbad24fe)
and [its locked nixpkgs](https://github.com/NixOS/nixpkgs/tree/9215894a320ddc5c43b6bae70a5aee66b7fe061a).
Keep both directories unchanged during the run. This nixpkgs revision
differs from the package probe's pin.

```sh
MISE_PKG_TEST_NIX_UPDATE="$HOME/parity/nix-update-c0642193f0f4bd8b0c6698d5be2dd86bfbad24fe" \
MISE_PKG_TEST_NIXPKGS="$HOME/parity/nixpkgs-9215894a320ddc5c43b6bae70a5aee66b7fe061a" \
  bash "$probe" > project-shells.json
```

The probe checks the NAR digests of both trees and seeds only the locked
source in a disposable offline store. The upstream flake and lock remain
unchanged. A [control](shell-control.nix) uses the same lock with a smaller
`mkShell` containing hello and jq. All official queries run inside network-
isolated Bubblewrap. The probe fails on setup or reference errors. Check
each row for native rejections or mismatches even if the command succeeds.

On 2026-12-17 at `2085068`, all three standalone selections matched, as did
the control (653 native derivations). The real project uses `inputsFrom`
and Python tooling. Official Nix returned
`aw17gmgxckl7vacxy81dlwp1m2psh8f4-nix-shell.drv` and
`lnm2h6m1k8sgn8a9xpllvksxqv3k8cgz-nix-shell`. The native evaluator reported
`invalid virtual source path` at `lib/path/default.nix:354:7` in nixpkgs'
`lib.path.removePrefix`. That location identifies the failing binding.

A reduction with the same lock reproduces that location by setting a
derivation attribute to `nixpkgs.lib.path.removePrefix ./. ./flake.nix`.
Nix returns `"./flake.nix"`. The path library repeatedly takes the parent
until it reaches the filesystem root. Even in the standalone flake,
`toString (dirOf ./.)` yields `"/nix/store"` in Nix and the same path error
natively, whereas `toString (dirOf ./flake.nix)` agrees. This isolates a
difference in path values. Reading files outside the verified archive
must still be prohibited.

## The fixture

`fixture/flake.nix` declares `inputs.nixpkgs.url = "github:NixOS/nixpkgs/<rev>"`
and uses `pkgs = nixpkgs.legacyPackages.${system}`. That is the most common
idiom in real flakes. The fixture inherits the matrix directly from `pkgs` and
defines three examples.

- `default` is a `pkgs.stdenv.mkDerivation` with `pname`, `version`, custom
  `buildPhase` and `installPhase`, and `dontConfigure`. Its `src` is
  `pkgs.fetchurl` for the same GNU hello tarball and hash as nixpkgs' own
  `hello`. This is a fixed-output derivation, which the archive evaluator
  supports, and its output is already on cache.nixos.org. A fetcher is more
  typical of real flakes than `builtins.toFile`.
- `script` is `pkgs.writeShellScriptBin`. Its text reads
  `self.packages.${system}.default.pname`, which exercises the flake's
  recursive `self`.
- `imported` uses the other common idiom, `import nixpkgs { inherit system; }`,
  and wraps that package set's `hello` in `writeShellScriptBin`.

## What runs on each side

**Official Nix** runs through `NixRuntime::plan_closure`, which wraps
`nix derivation show --recursive` in the runtime's usual sandbox. Nix cannot
fetch a GitHub input offline into its throwaway store. So the probe gives it
a copy of the flake whose only change is the nixpkgs URL and lock node, which
point at the snapshot as `path:/source/nixpkgs` with the same `narHash`. The
runtime mounts the source at `/source`. Nix checks the `narHash` and copies
the input to the same `/nix/store/…-source` path the GitHub input would get.
The path input has no `rev`, so `lib.trivial.versionSuffix` comes out as
`.19700101.dirty` there and in the native archive strategies. `flake-closure`
passes the locked `rev` and `lastModified`, as a GitHub fetch would. None of
the fixture's derivations depend on them.

**Native** runs three strategies:

1. `flake-closure`: `verified::flake_closure` with the GitHub-locked fixture
   unchanged and a `LargeSource` of the snapshot. It calls the flake the way
   `nix build` does, with source metadata from the lock, and returns every
   derivation. This is the API a locked flake uses. The tool compares the
   whole closure: every `.drv` path and every derivation's JSON must equal
   Nix's `nix derivation show --recursive` output.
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
failures. Probes run through the archive evaluator, whose errors carry no
source position. (Errors from `flake_closure` name the file, line and column
of the binding being evaluated.) So for a probe that names a file, the tool
scans that file for lookup paths
(`<name>`) and for each `builtins.NAME` the evaluator rejects, and reports
each as `file:line:column`.

## Reading a mismatch

If the archive probe finds the same `drvPath` but different outputs, compare
the reported output maps directly. When the paths of the derivations differ,
the tool walks Nix's input derivations depth-first. It pairs each with a native value through the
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

`flake-closure` returns the same closure as official Nix for all three
packages: the same `.drv` paths and identical derivation JSON. The archive
strategies match the root derivation and output paths. The substituted run
is a control. Times are for evaluation only, on one machine.

| Package | Official Nix | `flake-closure` | `archive` | `archive-substituted` |
|---|---|---|---|---|
| `default` | `gfif54n1…-hello-parity-1.drv` → `61jcw0gs…-hello-parity-1`, 620 derivations, 3.2 s | **match**, 620 derivations and 156 sources, 0.28 s | **match** | **match** |
| `script` | `qsf1lf6r…-hello-parity-script.drv` → `fzcy6pqg…-hello-parity-script`, 579 derivations, 2.9 s | **match**, 579 derivations and 145 sources, 0.26 s | **match** | **match** |
| `imported` | `hdlfwiv8…-hello-parity-imported.drv` → `nsq44239…-hello-parity-imported`, 622 derivations, 2.9 s | **match**, 622 derivations and 156 sources, 0.24 s | **match** | **match** |

### Direct nixpkgs matrix

On the same pin and system, official Nix produced all 20 closures. The
production evaluator matched 19 exactly. Only `yq-go` hit a source size limit.
These results measure evaluation only. No package was built or run.

| Package | Official derivations | Production closure | Archive and substituted root |
|---|---:|---|---|
| `hello` | 621 | match | match |
| `jq` | 650 | match | match |
| `zlib` | 420 | match | match |
| `openssl` | 622 | match | match |
| `sqlite` | 659 | match | match |
| `curl` | 889 | match | match |
| `git` | 1227 | match | match |
| `bash` | 660 | match | match |
| `coreutils` | 444 | match | match |
| `gnumake` | 645 | match | match |
| `ripgrep` | 1061 | match | match |
| `fd` | 1060 | match | match |
| `bat` | 1064 | match | match |
| `fzf` | 1038 | match | match |
| `shfmt` | 1027 | match | match |
| `yq-go` | 2082 | native-rejected | native-rejected |
| `python3` | 716 | match | match |
| `nodejs` | 912 | match | mismatch |
| `go` | 661 | match | match |
| `rustc` | 960 | match | match |

Git, ripgrep, fd, bat, fzf and shfmt needed 541,205 to 547,421 tokens across
their imported modules. The `Nixpkgs` profile allows 589,824 tokens.
`yq-go` reached `lib/fixed-points.nix:331:9` while loading
`pkgs/development/haskell-modules/hackage-packages.nix`. That file alone
exceeds both the 2 MiB module limit and the 6 MiB aggregate limit.

The Node.js archive
probes reported the same `.drv` but listed the outputs of `nodejs-slim`
through `d.all`. The production comparison agreed on all 912 derivations.

### Native probes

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

The `import nixpkgs { … }` probe and the `imported` package exercise a set
whose `outPath` the evaluator issued for a verified archive root. A matching
string or a context constructed with `builtins.appendContext` cannot grant
access to a source.

## Remaining limits

Only the official side substitutes a `path:` input, so this run can't catch
a difference in source metadata that a derivation depends on. The synthetic
tests in `mise-pkg-nix-eval/tests/flake_closure.rs` cover those values
instead.
