# Real-project scoreboard: aarch64-darwin subset

Generated 2026-12-19 on darwin-arm64 for `aarch64-darwin`: 20 projects, 82 selections from [selections.tsv](selections.tsv), official Nix 2.36.0 (evaluated on Linux), mise-pkg at 83d5e465. Bulk results stay in the data directory.

| Measure | Native | Nix |
|---|---|---|
| Selections that evaluate (of 81 Nix has) | 71 | 73 |
| Identical `.drv` closures | 71 (87%) | – |
| Identical output paths | 71 | – |
| Derivation mismatches | 0 | – |
| Realized selections that work, smoke included (of 40) | 8 | not run: Linux only |
| Warm offline runs with no network or host program use | not audited: no strace on macOS | – |
| Audited runs that executed a host Nix binary | not audited | – |
| Checkouts unchanged at the final check | 20 of 20 | – |
| Host has `/nix` or `nix` on PATH | yes | – |

Bucket counts by stage:

- native online realize: 15
- native online stage: 13
- both eval: 8
- native eval: 2

## Failure buckets

Each selection stops at its first failure. Ranked by selections, then projects. The example error is exact, from the first project listed.

| # | Bucket | Selections | Projects | Example | Exact error |
|---|---|---|---|---|---|
| 1 | native online stage: unsupported derivation: development shell input <store-path>:out (<store-path>) is not in the binary cache | 12 | 12 | nix-community/nix-direnv `nix develop` | unsupported derivation: development shell input /nix/store/xrm8h8xwlj3wpfxylvcs69r6h3wn1yh6-test-runner-latest.drv:out (/nix/store/27cw31xfl6kzjqlv3qnhsaa3j4vn379n-test-runner-latest) is not in the binary cache |
| 2 | native online realize: invalid build input: restoring <store-path>: <path>: build output refers to the private store as <path> | 3 | 2 | zigtools/zls `nix build` | invalid build input: restoring /nix/store/bv0j1zjfsxswfpm778ys2174qlw4yxds-zls: /private/tmp/bv0j1/.done/bv0j1zjfsxswfpm778ys2174qlw4yxds-zls/bin/zls: build output refers to the private store as /private/tmp/bv0j1 |
| 3 | native online realize: builder failed with exit status: N | 2 | 2 | cachix/cachix `nix build` | builder failed with exit status: 1 |
| 4 | native eval: unsupported builtin | 2 | 1 | ocaml/dune `nix develop` | invalid build input: flake dev shell: unsupported Nix built-in builtins.fetchurl while evaluating the binding at /nix/store/przr8sdm8whw7snslc4flv03r4afsmch-source/ocaml/default.nix:2185:5 |
| 5 | native online realize: private build I/O: <path>: <path>: linked __pycache__ directory | 2 | 1 | nix-community/poetry2nix `nix build` | private build I/O: ~/rf7d/15s0/on/s/7h2yykr89jgxbrf9043yind2zgkvy8g4-python3-3.12.6-env: ~/rf7d/15s0/on/s/7h2yykr89jgxbrf9043yind2zgkvy8g4-python3-3.12.6-env/lib/python3.12/__pycache__: linked __pycache__ directory |
| 6 | native online realize: invalid private output: <path> | 1 | 1 | numtide/devshell `nix build` | invalid private output: ~/rf7d/19s0/on/b/0db5dbea57ea76b75a2a270422e163a43f24c04cf168f58a068c69f42a762d37/qq2n3hcb14s41dl4zavrqlzfx55qdkbi-devshell |
| 7 | native online realize: private build I/O: <path>: <path>: Mach-O image exceeds the N MiB file limit | 1 | 1 | nmattia/niv `nix build` | private build I/O: ~/rf7d/82s0/on/s/kay8jnjvng5rqi51016sh55vjlnpvkrd-ghc-9.12.4.20261102: ~/rf7d/82s0/on/s/kay8jnjvng5rqi51016sh55vjlnpvkrd-ghc-9.12.4.20261102/lib/ghc-9.12.4.20261102/lib/aarch64-osx-ghc-9.12.4.20261102-93da/libHSghc-9.12.4 |
| 8 | native online realize: unsupported derivation: <store-path> is not in the binary cache: <hash>-go-isatty_v0.N.drv: public Go proxy fetch requires host approval | 1 | 1 | direnv/direnv `nix build` | unsupported derivation: /nix/store/l5v3vg5v5m6pn255vv6pqksddskf6bh7-go-isatty_v0.0.24.drv is not in the binary cache: l5v3vg5v5m6pn255vv6pqksddskf6bh7-go-isatty_v0.0.24.drv: public Go proxy fetch requires host approval |
| 9 | native online realize: unsupported derivation: <store-path> is not in the binary cache: <hash>-sys_v0.N.drv: public Go proxy fetch requires host approval | 1 | 1 | nix-community/gomod2nix `nix build` | unsupported derivation: /nix/store/kdkjcfb4j348lf70c8s7b37zxqm22crn-sys_v0.14.0.drv is not in the binary cache: kdkjcfb4j348lf70c8s7b37zxqm22crn-sys_v0.14.0.drv: public Go proxy fetch requires host approval |
| 10 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-gum-N.N-go-modules.drv: unsupported fetcher  | 1 | 1 | charmbracelet/gum `nix build` | unsupported derivation: /nix/store/pal12mrklbfm04mlbd0wbr0yn7jyvilw-gum-0.15.2-go-modules.drv is not in the binary cache: fixed-output derivation pal12mrklbfm04mlbd0wbr0yn7jyvilw-gum-0.15.2-go-modules.drv: unsupported fetcher without struct |
| 11 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-source.drv: unsupported fetcher without fetc | 1 | 1 | ocaml/dune `nix build` | unsupported derivation: /nix/store/x6l39jc4z3rvbsnlxz8lqrrj89hl0h18-source.drv is not in the binary cache: fixed-output derivation x6l39jc4z3rvbsnlxz8lqrrj89hl0h18-source.drv: unsupported fetcher without fetchurl's urls |
| 12 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-templ-N.N-go-modules.drv: unsupported fetche | 1 | 1 | a-h/templ `nix build` | unsupported derivation: /nix/store/jywi359yj5xiv5qmvhclp86jjmfni97d-templ-0.3.1123-go-modules.drv is not in the binary cache: fixed-output derivation jywi359yj5xiv5qmvhclp86jjmfni97d-templ-0.3.1123-go-modules.drv: unsupported fetcher withou |
| 13 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-treefmt-c97ebc5-go-modules.drv: unsupported  | 1 | 1 | numtide/treefmt `nix build` | unsupported derivation: /nix/store/wbv5ifi3x7a7g9wdr5m5kknddm5y44bi-treefmt-c97ebc5-go-modules.drv is not in the binary cache: fixed-output derivation wbv5ifi3x7a7g9wdr5m5kknddm5y44bi-treefmt-c97ebc5-go-modules.drv: unsupported fetcher with |
| 14 | native online stage: unsupported derivation: expected one output named out | 1 | 1 | nmattia/niv `nix develop` | unsupported derivation: expected one output named out |

Official Nix fails as well on 8 selections, which are not counted above: darwin.apple_sdk_11_0 has been removed as it was a legacy compatibility stub; see <https://nixos.org/manual/nixpkgs/stable/#sec-darwin-legac (5); Failed assertions: (2); Package ‘ocaml-N.N’ in <store-path>:N is marked as broken, refusing to evaluate. (1).

## Regression cases

Every derivation mismatch, recorded in [regressions.tsv](regressions.tsv). `report` fails when a fixed case mismatches again.

None: every selection both sides evaluate has identical derivations.

## Projects

Eval: selections that evaluate, native/Nix. Match: identical `.drv` closures. Works: realized selections whose build, app or shell worked with its smoke command, native/Nix. Times are medians over selections both sides realized, in seconds; peak memory and disk in MiB. Hits/builds count cache hits and local builds in the cold run.

| # | Project | Eco | Style | Sel | Eval N/X | Match | Works N/X | Cold N/X | Warm N/X | Peak N/X | Disk N/X | Hits/builds N | Hits/builds X | First stop |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 02 | nix-community/nix-direnv | nix | flake-parts | 5 | 5/5 | 5/5 | 1/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online stage: unsupported derivation: development shell input <store-path |
| 03 | oxalica/nil | rust | plain | 4 | 4/4 | 4/4 | 1/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online stage: unsupported derivation: development shell input <store-path |
| 04 | zigtools/zls | zig | plain | 3 | 3/3 | 3/3 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: invalid build input: restoring <store-path>: <path>: buil |
| 05 | cachix/cachix | haskell | devenv | 5 | 3/3 | 3/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: Failed assertions: |
| 09 | nix-community/gomod2nix | go | flake-utils | 2 | 2/2 | 2/2 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 13 | ipetkov/crane | rust | crane | 6 | 6/6 | 6/6 | 1/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online stage: unsupported derivation: development shell input <store-path |
| 15 | nix-community/poetry2nix | python | flake-utils | 6 | 6/6 | 6/6 | 0/0 of 3 | –/– | –/– | –/– | –/– | – | – | native online realize: private build I/O: <path>: <path>: linked __pycache__ dir |
| 19 | numtide/devshell | nix | plain | 4 | 4/4 | 4/4 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: invalid private output: <path> |
| 31 | eza-community/eza | rust | naersk,rust-overlay,flake-utils | 5 | 0/0 | 0/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: darwin.apple_sdk_11_0 has been removed as it was a legacy compatibili |
| 39 | casey/just | rust | flake-utils | 2 | 2/2 | 2/2 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 46 | nix-community/nurl | rust | plain | 2 | 2/2 | 2/2 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 49 | direnv/direnv | go | gomod2nix | 2 | 2/2 | 2/2 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 51 | charmbracelet/gum | go | flake-utils | 2 | 2/2 | 2/2 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 53 | numtide/treefmt | go | blueprint | 5 | 5/5 | 5/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 57 | a-h/templ | go | plain | 5 | 4/4 | 4/4 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 62 | amperser/proselint | python | uv2nix,pyproject-nix | 8 | 8/8 | 8/8 | 0/0 of 3 | –/– | –/– | –/– | –/– | – | – | native online realize: invalid build input: restoring <store-path>: <path>: buil |
| 82 | nmattia/niv | haskell | flake-utils | 5 | 5/5 | 5/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: private build I/O: <path>: <path>: Mach-O image exceeds t |
| 86 | natecraddock/zf | zig | plain | 1 | 1/1 | 1/1 | 1/0 of 1 | –/– | –/– | –/– | –/– | – | – |  |
| 95 | ocaml/dune | ocaml | plain | 8 | 5/7 | 5/8 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported builtin |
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
