# Large evaluation benchmark

This local-only tool measures the native evaluator against official Nix
2.36.0 on large real evaluations. For each case it reports peak RSS, wall
time and the derivation count. A case is only a valid measurement when
every `.drv` path and every derivation's JSON equals the output of
`nix derivation show --recursive`.
It needs official Nix, real nixpkgs snapshots and Bubblewrap, so CI never
runs it. Like the parity probe, it builds the native side as a scratch
package in release mode and adds no edges to the workspace dependency graph.

## Cases

| Case | Flake | Installable |
|---|---|---|
| `hello` | generated, nixpkgs `42f17a57` as a `flake = false` input | `pkgs.hello`, a plain stdenv package |
| `helix-devshell` | [Helix `ffcec2ed`](https://github.com/helix-editor/helix/tree/ffcec2edeb996a0169ca50e5d3e707cf1a1fb4b4) unchanged, with its locked nixpkgs `6201e203` and rust-overlay `20fd44bc` | `devShells.x86_64-linux.default` |
| `nixos-minimal-iso` | generated, nixpkgs `42f17a57` | `installation-cd-minimal.nix`'s `system.build.isoImage` |
| `wine` | generated, nixpkgs `42f17a57` | `wineWowPackages.stable` |
| `texlive-full` (optional) | generated, nixpkgs `42f17a57` | `texlive.combined.scheme-full` |

The generated flakes are written to the output directory. Each imports
nixpkgs with `system = "x86_64-linux"`, an empty `config` and no overlays.

## Inputs

Put these in one directory and point `MISE_PKG_BENCH_INPUTS` at it. Symlinks
are fine. The evaluators verify every NAR against its locked `narHash`.

| Name | Content |
|---|---|
| `nix-2.36.0-x86_64-linux.tar.xz` | The official binary tarball |
| `nixpkgs-42f17a57.nar` | NAR of nixpkgs `42f17a57f4f6e33b3de3dca0a2a5ea5233169d02`, `sha256-RaKngusl5I8pNi8RfrVvsHq3NZe7eFWzDlb01+hEVqY=` |
| `nixpkgs-6201e203.nar` | NAR of nixpkgs `6201e203d09599479a3b3450ed24fa81537ebc4e`, `sha256-ZojAnPuCdy657PbTq5V0Y+AHKhZAIwSIT2cb8UgAz/U=` |
| `rust-overlay-20fd44bc.nar` | NAR of rust-overlay `20fd44bc663daa53a2575e01293e24e681d62244`, `sha256-f2eC+WIfhjevCPQILuV08i/kmKZzYZpUvkom/33VxCA=` |
| `helix-ffcec2ed/` | The Helix tree at that commit, without `.git` |

A NAR of a GitHub archive is what `nix-store --dump` prints for the
unpacked `codeload.github.com` tarball's top directory. The Helix
`flake.lock` must have SHA-256
`362beca841092041cec8d8d6646f9fbd0cd617ff79a6b31b3860ba7c340a5e6f`.

## Run it

Use Linux x86-64 with working Bubblewrap user namespaces, Python 3.10 or
newer, GNU time at `/usr/bin/time` or `/bin/time` (with `ldd` to find its
libraries), and the Rust workspace dependencies already cached.

```sh
export MISE_PKG_BENCH_INPUTS=$HOME/nix-bench-inputs
python3 crates/mise-pkg-nix-runtime/tests/differential/bench/bench.py --label main
python3 crates/mise-pkg-nix-runtime/tests/differential/bench/bench.py wine --repeat 5
```

Each native case runs three times by default. The table shows the median
evaluation time and the highest peak RSS. Official Nix runs once per case,
and its graph, time and peak RSS are cached under the output directory
(`target/nix-bench`, or `MISE_PKG_BENCH_OUT`). Delete `official/` to measure
it again. A cached result is evaluated again when its case definition or
the Nix version changes. `--no-official` skips it, and then no graph
comparison is made, even with a cached reference. A case shows a result only
when every native run succeeded, and `Same graph` is `True` only when every
run matched.
Each run also writes `results-<label>.json` with every native measurement.

Official Nix runs `nix derivation show --recursive` offline in Bubblewrap
with no substituters, builders or import from derivation. It cannot fetch
GitHub inputs offline, so each locked input is overridden with
`--override-input <name> path:/inputs/<name>?narHash=<locked hash>`, which
gives the same store path. GNU time runs inside the sandbox, so the
reported peak RSS is Nix's own. Nix's time includes copying the inputs into
its store, and the native total includes verifying the NARs. The native
evaluation time starts after verification. Its peak RSS is the process's
`VmHWM` when evaluation returns, before the probe builds the comparison
document. It includes the verified input NARs, which the native evaluator
keeps in memory and Nix reads from its store.

## Results

Release build, x86_64-linux, one machine, 2026-12-18, mise-pkg `cb91c2a`.

| Case | Derivations | Nix peak MiB | Nix s | Native peak MiB | Native eval s | Peak ratio | Same graph |
|---|---:|---:|---:|---:|---:|---:|---|
| hello | 609 | 162 | 2.18 | 281 | 0.15 | 1.73 | yes |
| helix-devshell | 3,311 | 360 | 4.40 | 675 | 1.16 | 1.88 | yes |
| nixos-minimal-iso | 4,022 | 806 | 9.92 | 2,100 | 4.18 | 2.61 | yes |
| wine | 7,608 | 836 | 7.21 | 1,218 | 2.82 | 1.46 | yes |
