# Real-project scoreboard: aarch64-darwin subset

Generated 2026-12-19 on darwin-arm64 for `aarch64-darwin`: 20 projects, 82 selections from [selections.tsv](selections.tsv), official Nix 2.36.0 (evaluated on Linux), mise-pkg at f8324fba. Bulk results stay in the data directory.

| Measure | Native | Nix |
|---|---|---|
| Selections that evaluate (of 81 Nix has) | 57 | 73 |
| Identical `.drv` closures | 57 (70%) | – |
| Identical output paths | 57 | – |
| Derivation mismatches | 0 | – |
| Realized selections that work, smoke included (of 40) | 11 | not run: Linux only |
| Warm offline runs with no network or host program use | not audited: no strace on macOS | – |
| Audited runs that executed a host Nix binary | not audited | – |
| Checkouts unchanged at the final check | 20 of 20 | – |
| Host has `/nix` or `nix` on PATH | no | – |

Bucket counts by stage:

- native eval: 16
- native online realize: 12
- both eval: 8
- native online plan: 7
- native online develop-local: 1

## Failure buckets

Each selection stops at its first failure. Ranked by selections, then projects. The example error is exact, from the first project listed.

| # | Bucket | Selections | Projects | Example | Exact error |
|---|---|---|---|---|---|
| 1 | native eval: unsupported Nix feature: expected an archive path | 6 | 2 | numtide/devshell `nix build .#docs` | invalid build input: flake package: unsupported Nix feature: expected an archive path while evaluating the binding at /nix/store/j4123xaif21wanqblw4yqr25m1877yqb-source/default.nix:16:7 |
| 2 | native eval: Nix expression exceeds evaluator limits | 4 | 1 | ocaml/dune `nix build` | invalid build input: flake package: Nix expression exceeds evaluator limits while evaluating the binding at /nix/store/hn8vb67bcmpxixj3h2mqwq3hyhgaykaf-source/pkgs/build-support/nix-gitignore/default.nix:127:11 |
| 3 | native eval: unsupported Nix feature: split regular expression | 3 | 1 | a-h/templ `nix build` | invalid build input: flake package: unsupported Nix feature: split regular expression while evaluating the binding at /nix/store/srwkpg4lappyxkrjnsaxb7dkpri7ikgx-source/rules.nix:128:11 |
| 4 | native online plan: unsupported derivation: <store-path> is not in the binary cache: <hash>-sys_v0.N.drv: public Go proxy fetch requires host approval | 2 | 2 | nix-community/gomod2nix `nix develop` | unsupported derivation: /nix/store/jyp1y88rwjj9fk2hpw57ra9sssj250w5-sys_v0.14.0.drv is not in the binary cache: jyp1y88rwjj9fk2hpw57ra9sssj250w5-sys_v0.14.0.drv: public Go proxy fetch requires host approval |
| 5 | native online realize: builder failed with exit status: N | 2 | 2 | cachix/cachix `nix build` | builder failed with exit status: 1 |
| 6 | native eval: unsupported builtin | 2 | 1 | ocaml/dune `nix develop` | invalid build input: flake dev shell: unsupported Nix built-in builtins.fetchurl while evaluating the binding at /nix/store/przr8sdm8whw7snslc4flv03r4afsmch-source/ocaml/default.nix:2185:5 |
| 7 | native online realize: private build I/O: <path>: <path>: linked __pycache__ directory | 2 | 1 | nix-community/poetry2nix `nix build` | private build I/O: ~/dg/rf/15s0/on/s/7h2yykr89jgxbrf9043yind2zgkvy8g4-python3-3.12.6-env: ~/dg/rf/15s0/on/s/7h2yykr89jgxbrf9043yind2zgkvy8g4-python3-3.12.6-env/lib/python3.12/__pycache__: linked __pycache__ directory |
| 8 | native online realize: unsupported derivation: __sandboxProfile | 2 | 1 | amperser/proselint `nix build` | unsupported derivation: __sandboxProfile |
| 9 | native eval: checking flake inputs: unsupported locked source on node <name> | 1 | 1 | natecraddock/zf `nix develop` | invalid build input: flake dev shell: checking flake inputs: unsupported locked source on node "nixpkgs" |
| 10 | native online develop-local: exit status: N: mise-develop: line N: exec: sh: not found | 1 | 1 | numtide/devshell `nix develop` | exit status: 127: mise-develop: line 26: exec: sh: not found |
| 11 | native online plan: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-pynixutil-N.N.tar.gz.drv: unsupported fetche | 1 | 1 | nix-community/poetry2nix `nix develop` | unsupported derivation: /nix/store/h56z1sg3ga489192c12ll1a75a2vybyc-pynixutil-0.5.0.tar.gz.drv is not in the binary cache: fixed-output derivation h56z1sg3ga489192c12ll1a75a2vybyc-pynixutil-0.5.0.tar.gz.drv: unsupported fetcher without stru |
| 12 | native online plan: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-version-go-modules.drv: unsupported fetcher  | 1 | 1 | a-h/templ `nix develop` | unsupported derivation: /nix/store/aw1i3d3w8lvf5jy9w6l1hkspxw5n0s02-version-go-modules.drv is not in the binary cache: fixed-output derivation aw1i3d3w8lvf5jy9w6l1hkspxw5n0s02-version-go-modules.drv: unsupported fetcher without structured f |
| 13 | native online plan: unsupported derivation: __sandboxProfile | 1 | 1 | amperser/proselint `nix develop` | unsupported derivation: __sandboxProfile |
| 14 | native online plan: unsupported derivation: disallowedReferences | 1 | 1 | charmbracelet/gum `nix develop` | unsupported derivation: disallowedReferences |
| 15 | native online plan: unsupported derivation: expected one output named out | 1 | 1 | nmattia/niv `nix develop` | unsupported derivation: expected one output named out |
| 16 | native online realize: invalid build input: restoring <store-path>: <path>: build output refers to the private store as <path> | 1 | 1 | zigtools/zls `nix build` | invalid build input: restoring /nix/store/bv0j1zjfsxswfpm778ys2174qlw4yxds-zls: /private/tmp/bv0j1/.done/bv0j1zjfsxswfpm778ys2174qlw4yxds-zls/bin/zls: build output refers to the private store as /private/tmp/bv0j1 |
| 17 | native online realize: invalid private output: <path> | 1 | 1 | numtide/devshell `nix build` | invalid private output: ~/dg/rf/19s0/on/b/5bc075ff1eac8711f9de3005cb79f3a853da14b98e96d407d77ff89bb4058260/qq2n3hcb14s41dl4zavrqlzfx55qdkbi-devshell |
| 18 | native online realize: private build I/O: <path>: <path>: Mach-O image exceeds the N MiB file limit | 1 | 1 | nmattia/niv `nix build` | private build I/O: ~/dg/rf/82s0/on/s/kay8jnjvng5rqi51016sh55vjlnpvkrd-ghc-9.12.4.20261102: ~/dg/rf/82s0/on/s/kay8jnjvng5rqi51016sh55vjlnpvkrd-ghc-9.12.4.20261102/lib/ghc-9.12.4.20261102/lib/aarch64-osx-ghc-9.12.4.20261102-93da/libHSghc-9.12 |
| 19 | native online realize: unsupported derivation: <store-path> is not in the binary cache: <hash>-go-isatty_v0.N.drv: public Go proxy fetch requires host approval | 1 | 1 | direnv/direnv `nix build` | unsupported derivation: /nix/store/l5v3vg5v5m6pn255vv6pqksddskf6bh7-go-isatty_v0.0.24.drv is not in the binary cache: l5v3vg5v5m6pn255vv6pqksddskf6bh7-go-isatty_v0.0.24.drv: public Go proxy fetch requires host approval |
| 20 | native online realize: unsupported derivation: <store-path> is not in the binary cache: <hash>-sys_v0.N.drv: public Go proxy fetch requires host approval | 1 | 1 | nix-community/gomod2nix `nix build` | unsupported derivation: /nix/store/kdkjcfb4j348lf70c8s7b37zxqm22crn-sys_v0.14.0.drv is not in the binary cache: kdkjcfb4j348lf70c8s7b37zxqm22crn-sys_v0.14.0.drv: public Go proxy fetch requires host approval |
| 21 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-gum-N.N-go-modules.drv: unsupported fetcher  | 1 | 1 | charmbracelet/gum `nix build` | unsupported derivation: /nix/store/pal12mrklbfm04mlbd0wbr0yn7jyvilw-gum-0.15.2-go-modules.drv is not in the binary cache: fixed-output derivation pal12mrklbfm04mlbd0wbr0yn7jyvilw-gum-0.15.2-go-modules.drv: unsupported fetcher without struct |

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
| 04 | zigtools/zls | zig | plain | 3 | 3/3 | 3/3 | 1/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: invalid build input: restoring <store-path>: <path>: buil |
| 05 | cachix/cachix | haskell | devenv | 5 | 3/3 | 3/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: Failed assertions: |
| 09 | nix-community/gomod2nix | go | flake-utils | 2 | 2/2 | 2/2 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 13 | ipetkov/crane | rust | crane | 6 | 6/6 | 6/6 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 15 | nix-community/poetry2nix | python | flake-utils | 6 | 6/6 | 6/6 | 0/0 of 3 | –/– | –/– | –/– | –/– | – | – | native online realize: private build I/O: <path>: <path>: linked __pycache__ dir |
| 19 | numtide/devshell | nix | plain | 4 | 3/4 | 3/4 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: invalid private output: <path> |
| 31 | eza-community/eza | rust | naersk,rust-overlay,flake-utils | 5 | 0/0 | 0/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: darwin.apple_sdk_11_0 has been removed as it was a legacy compatibili |
| 39 | casey/just | rust | flake-utils | 2 | 2/2 | 2/2 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 46 | nix-community/nurl | rust | plain | 2 | 2/2 | 2/2 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 49 | direnv/direnv | go | gomod2nix | 2 | 2/2 | 2/2 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 51 | charmbracelet/gum | go | flake-utils | 2 | 2/2 | 2/2 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 53 | numtide/treefmt | go | blueprint | 5 | 0/5 | 0/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: expected an archive path |
| 57 | a-h/templ | go | plain | 5 | 1/4 | 1/4 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: split regular expression |
| 62 | amperser/proselint | python | uv2nix,pyproject-nix | 8 | 8/8 | 8/8 | 0/0 of 3 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: __sandboxProfile |
| 82 | nmattia/niv | haskell | flake-utils | 5 | 5/5 | 5/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: private build I/O: <path>: <path>: Mach-O image exceeds t |
| 86 | natecraddock/zf | zig | plain | 1 | 0/1 | 0/1 | 0/0 of 1 | –/– | –/– | –/– | –/– | – | – | native eval: checking flake inputs: unsupported locked source on node <name> |
| 95 | ocaml/dune | ocaml | plain | 8 | 1/7 | 1/8 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: Nix expression exceeds evaluator limits |
| 104 | numtide/blueprint | nix | plain | 2 | 2/2 | 2/2 | 0/0 of 1 | –/– | –/– | –/– | –/– | – | – | native online realize: builder failed with exit status: N |

## Rerun

See README.md, "Scoreboard". Official Nix evaluates the Darwin outputs on Linux x86-64:

```sh
bin=$(bash $tool/prepare.sh "$data")
python3 -I $tool/scoreboard.py "$data" "$bin" enumerate --system aarch64-darwin --only 02 03 04 05 09 13 15 19 31 39 46 49 51 53 57 62 82 86 95 104 --jobs 8
python3 -I $tool/scoreboard.py "$data" "$bin" compare --system aarch64-darwin --only 02 03 04 05 09 13 15 19 31 39 46 49 51 53 57 62 82 86 95 104 --jobs 8
```

Then copy `cohort.tsv`, `git/` (keeping its symbolic links), `nars/`, `fetch/` and `scoreboard-aarch64-darwin/` from the data directory to the Mac, and there build the tool and run:

```sh
bin=$(bash $tool/build.sh)
python3 -I $tool/scoreboard.py "$data" "$bin" compare --recorded-nix --system aarch64-darwin --only 02 03 04 05 09 13 15 19 31 39 46 49 51 53 57 62 82 86 95 104 --jobs 1
python3 -I $tool/scoreboard.py "$data" "$bin" native --redo --system aarch64-darwin --only 02 03 04 05 09 13 15 19 31 39 46 49 51 53 57 62 82 86 95 104 --jobs 1
python3 -I $tool/scoreboard.py "$data" "$bin" check --system aarch64-darwin --only 02 03 04 05 09 13 15 19 31 39 46 49 51 53 57 62 82 86 95 104
python3 -I $tool/scoreboard.py "$data" "$bin" report --system aarch64-darwin --only 02 03 04 05 09 13 15 19 31 39 46 49 51 53 57 62 82 86 95 104 --revision $(git rev-parse --short HEAD) \
  --title 'Real-project scoreboard: aarch64-darwin subset' --output $tool/SCOREBOARD-darwin.md
```
