# Real-project scoreboard: aarch64-darwin subset

Generated 2026-12-22 on darwin-arm64 for `aarch64-darwin`: 20 projects, 82 selections from [selections.tsv](selections.tsv), official Nix 2.36.0 (evaluated on Linux), mise-pkg at 237649bd. Bulk results stay in the data directory.

| Measure | Native | Nix |
|---|---|---|
| Selections that evaluate (of 81 Nix has) | 73 | 73 |
| Identical `.drv` closures | 73 (90%) | – |
| Identical output paths | 73 | – |
| Derivation mismatches | 0 | – |
| Realized selections that work, smoke included (of 40) | 19 | not run: no Nix on macOS (see below) |
| Warm offline runs with no network or host program use | not audited: no strace on macOS | – |
| Audited runs that executed a host Nix binary | not audited | – |
| Selections each side realized with times | 21 | – |
| Median cold seconds over each side's own timed selections | 143 | – |
| Timeouts, left out of every median (listed below) | none | – |
| Checkouts unchanged at the final check | 20 of 20 | – |
| Host has a Nix binary | no | – |

There is no official Nix side on macOS. Nix needs `/nix`, which a rootless account cannot create, and this harness never installs Nix on a host. So Nix's column covers only evaluation, done on Linux for the Darwin outputs: nothing is built, run or timed with Nix on macOS, and the native results here have no Nix baseline to compare with.

Bucket counts by stage:

- both eval: 8
- native online realize: 7
- native online plan: 5
- native online develop-local: 4
- native smoke: 2

## Failure buckets

Each selection stops at its first failure. Ranked by selections, then projects. The example error is exact, from the first project listed.

| # | Bucket | Selections | Projects | Example | Exact error |
|---|---|---|---|---|---|
| 1 | native online realize: builder failed with exit status: N | 4 | 4 | cachix/cachix `nix build` | builder failed with exit status: 1 |
| 2 | native online develop-local: private build I/O: <path>: <path>: unsupported static archive or store reference outside object strings | 2 | 2 | numtide/treefmt `nix develop` | private build I/O: ~/rf7d/53s1/on/s/1klmqh1b9p89il585an5gxag5jhixnn8-hspec-2.11.16: ~/rf7d/53s1/on/s/1klmqh1b9p89il585an5gxag5jhixnn8-hspec-2.11.16/lib/ghc-9.10.3/lib/aarch64-osx-ghc-9.10.3-b04b/hspec-2.11.16-7iiVcwG8WKN2pxAAM8IE68/libHShsp |
| 3 | native online plan: unsupported derivation: __darwinAllowLocalNetworking | 2 | 2 | amperser/proselint `nix develop` | unsupported derivation: __darwinAllowLocalNetworking |
| 4 | native online develop-local: exit status: N: mise-develop: line N: exec: sh: not found | 1 | 1 | numtide/devshell `nix develop` | exit status: 127: mise-develop: line 29: exec: sh: not found |
| 5 | native online develop-local: private build I/O: <path>: <path>: a CPython source reached through an unsupported symlink | 1 | 1 | nix-community/poetry2nix `nix develop` | private build I/O: ~/rf7d/15s2/on/b/827cfedf08fd0f5afec14de8c10e56de99705399737cfd48ca866d0ece1d020a/b84y39hbyls4wzaz5b4aflrchjcbgs3c-python3-3.12.6-env: ~/rf7d/15s2/on/b/827cfedf08fd0f5afec14de8c10e56de99705399737cfd48ca866d0ece1d020a/b84y |
| 6 | native online plan: unsupported derivation: <store-path> is not in the binary cache: <hash>-sys_v0.N.drv: public Go proxy fetch requires host approval | 1 | 1 | direnv/direnv `nix develop` | unsupported derivation: /nix/store/8f97kjgin4yqd2r26qa971p65lprw8k4-sys_v0.14.0.drv is not in the binary cache: 8f97kjgin4yqd2r26qa971p65lprw8k4-sys_v0.14.0.drv: public Go proxy fetch requires host approval |
| 7 | native online plan: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-gum-N.N-go-modules.drv: unsupported fetcher  | 1 | 1 | charmbracelet/gum `nix develop` | unsupported derivation: /nix/store/pal12mrklbfm04mlbd0wbr0yn7jyvilw-gum-0.15.2-go-modules.drv is not in the binary cache: fixed-output derivation pal12mrklbfm04mlbd0wbr0yn7jyvilw-gum-0.15.2-go-modules.drv: unsupported fetcher without struct |
| 8 | native online plan: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-version-go-modules.drv: unsupported fetcher  | 1 | 1 | a-h/templ `nix develop` | unsupported derivation: /nix/store/aw1i3d3w8lvf5jy9w6l1hkspxw5n0s02-version-go-modules.drv is not in the binary cache: fixed-output derivation aw1i3d3w8lvf5jy9w6l1hkspxw5n0s02-version-go-modules.drv: unsupported fetcher without structured f |
| 9 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-gum-N.N-go-modules.drv: unsupported fetcher  | 1 | 1 | charmbracelet/gum `nix build` | unsupported derivation: /nix/store/pal12mrklbfm04mlbd0wbr0yn7jyvilw-gum-0.15.2-go-modules.drv is not in the binary cache: fixed-output derivation pal12mrklbfm04mlbd0wbr0yn7jyvilw-gum-0.15.2-go-modules.drv: unsupported fetcher without struct |
| 10 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-templ-N.N-go-modules.drv: unsupported fetche | 1 | 1 | a-h/templ `nix build` | unsupported derivation: /nix/store/jywi359yj5xiv5qmvhclp86jjmfni97d-templ-0.3.1123-go-modules.drv is not in the binary cache: fixed-output derivation jywi359yj5xiv5qmvhclp86jjmfni97d-templ-0.3.1123-go-modules.drv: unsupported fetcher withou |
| 11 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-treefmt-c97ebc5-go-modules.drv: unsupported  | 1 | 1 | numtide/treefmt `nix build` | unsupported derivation: /nix/store/wbv5ifi3x7a7g9wdr5m5kknddm5y44bi-treefmt-c97ebc5-go-modules.drv is not in the binary cache: fixed-output derivation wbv5ifi3x7a7g9wdr5m5kknddm5y44bi-treefmt-c97ebc5-go-modules.drv: unsupported fetcher with |
| 12 | native smoke: <path>: line N: exec: --version: not found | 1 | 1 | numtide/devshell `nix build` | ~/rf7d/19s0/of/c/RFAWQO4QDME7YMX4OFXVB2N4ONP/bin/devshell: line 88: exec: --version: not found |
| 13 | native smoke: usage: .poetry2nix-cli-wrapped [-h] {lock} ... | 1 | 1 | nix-community/poetry2nix `nix run` | usage: .poetry2nix-cli-wrapped [-h] {lock} ... .poetry2nix-cli-wrapped: error: the following arguments are required: subcommand |

Official Nix fails as well on 8 selections, which are not counted above: darwin.apple_sdk_11_0 has been removed as it was a legacy compatibility stub; see <https://nixos.org/manual/nixpkgs/stable/#sec-darwin-legac (5); Failed assertions: (2); Package ‘ocaml-N.N’ in <store-path>:N is marked as broken, refusing to evaluate. (1).

## Regression cases

Every derivation mismatch, recorded in [regressions.tsv](regressions.tsv). `report` fails when a fixed case mismatches again.

None: every selection both sides evaluate has identical derivations.

## Projects

Eval: selections that evaluate, native/Nix. Match: identical `.drv` closures. Works: realized selections whose build, app or shell worked with its smoke command, native/Nix. Times are medians over selections both sides realized, in seconds; peak memory and disk in MiB. Hits/builds count cache hits and local builds in the cold run.

| # | Project | Eco | Style | Sel | Eval N/X | Match | Works N/X | Cold N/X | Warm N/X | Peak N/X | Disk N/X | Hits/builds N | Hits/builds X | First stop |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 02 | nix-community/nix-direnv | nix | flake-parts | 5 | 5/5 | 5/5 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 03 | oxalica/nil | rust | plain | 4 | 4/4 | 4/4 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 04 | zigtools/zls | zig | plain | 3 | 3/3 | 3/3 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 05 | cachix/cachix | haskell | devenv | 5 | 3/3 | 3/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: Failed assertions: |
| 09 | nix-community/gomod2nix | go | flake-utils | 2 | 2/2 | 2/2 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 13 | ipetkov/crane | rust | crane | 6 | 6/6 | 6/6 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 15 | nix-community/poetry2nix | python | flake-utils | 6 | 6/6 | 6/6 | 1/0 of 3 | –/– | –/– | –/– | –/– | – | – | native smoke: usage: .poetry2nix-cli-wrapped [-h] {lock} ... |
| 19 | numtide/devshell | nix | plain | 4 | 4/4 | 4/4 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native smoke: <path>: line N: exec: --version: not found |
| 31 | eza-community/eza | rust | naersk,rust-overlay,flake-utils | 5 | 0/0 | 0/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: darwin.apple_sdk_11_0 has been removed as it was a legacy compatibili |
| 39 | casey/just | rust | flake-utils | 2 | 2/2 | 2/2 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 46 | nix-community/nurl | rust | plain | 2 | 2/2 | 2/2 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 49 | direnv/direnv | go | gomod2nix | 2 | 2/2 | 2/2 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: builder failed with exit status: N |
| 51 | charmbracelet/gum | go | flake-utils | 2 | 2/2 | 2/2 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 53 | numtide/treefmt | go | blueprint | 5 | 5/5 | 5/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 57 | a-h/templ | go | plain | 5 | 4/4 | 4/4 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 62 | amperser/proselint | python | uv2nix,pyproject-nix | 8 | 8/8 | 8/8 | 2/0 of 3 | –/– | –/– | –/– | –/– | – | – | native online plan: unsupported derivation: __darwinAllowLocalNetworking |
| 82 | nmattia/niv | haskell | flake-utils | 5 | 5/5 | 5/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: builder failed with exit status: N |
| 86 | natecraddock/zf | zig | plain | 1 | 1/1 | 1/1 | 1/0 of 1 | –/– | –/– | –/– | –/– | – | – |  |
| 95 | ocaml/dune | ocaml | plain | 8 | 7/7 | 7/8 | 1/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online plan: unsupported derivation: __darwinAllowLocalNetworking |
| 104 | numtide/blueprint | nix | plain | 2 | 2/2 | 2/2 | 0/0 of 1 | –/– | –/– | –/– | –/– | – | – | native online realize: builder failed with exit status: N |

## Rerun

See README.md, "Scoreboard". Official Nix evaluates the Darwin outputs on Linux x86-64:

```sh
set -e
bin=$(bash $tool/prepare.sh "$data")
python3 -I $tool/scoreboard.py "$data" "$bin" enumerate --system aarch64-darwin --only 02 03 04 05 09 13 15 19 31 39 46 49 51 53 57 62 82 86 95 104 --jobs 8
python3 -I $tool/scoreboard.py "$data" "$bin" compare --system aarch64-darwin --only 02 03 04 05 09 13 15 19 31 39 46 49 51 53 57 62 82 86 95 104 --jobs 8
```

Then copy `cohort.tsv`, `git/` (keeping its symbolic links), `nars/`, `fetch/` and `scoreboard-aarch64-darwin/` from the data directory to the Mac, and there build the tool and run:

```sh
set -e
bin=$(bash $tool/build.sh)
python3 -I $tool/scoreboard.py "$data" "$bin" compare --recorded-nix --system aarch64-darwin --only 02 03 04 05 09 13 15 19 31 39 46 49 51 53 57 62 82 86 95 104 --jobs 1
python3 -I $tool/scoreboard.py "$data" "$bin" native --redo --system aarch64-darwin --only 02 03 04 05 09 13 15 19 31 39 46 49 51 53 57 62 82 86 95 104 --jobs 1
python3 -I $tool/scoreboard.py "$data" "$bin" check --system aarch64-darwin --only 02 03 04 05 09 13 15 19 31 39 46 49 51 53 57 62 82 86 95 104
python3 -I $tool/scoreboard.py "$data" "$bin" report --system aarch64-darwin --only 02 03 04 05 09 13 15 19 31 39 46 49 51 53 57 62 82 86 95 104 --revision $(git rev-parse --short HEAD) \
  --title 'Real-project scoreboard: aarch64-darwin subset' --output $tool/SCOREBOARD-darwin.md
```
