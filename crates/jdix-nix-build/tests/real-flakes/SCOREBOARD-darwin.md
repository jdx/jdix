# Real-project scoreboard: aarch64-darwin subset

Generated 2026-12-25 on darwin-arm64 for `aarch64-darwin`: 20 projects, 82 selections from [selections.tsv](selections.tsv), official Nix 2.36.0 (evaluated on Linux), jdix at two commits. Bulk results stay in the data directory.

The projects marked ‡ were built and run at a1e2114a8, which has the code of jdix 1.6.0. The others were built and run at 119d82d7, an earlier release candidate, and not again at a1e2114a8. eza-community/eza was not built at all, because it does not evaluate. Both commits evaluate all 20 projects with the same result. Median times are left out, because the Mac was also doing other work.

| Measure | Native | Nix |
|---|---|---|
| Selections that evaluate (of 81 Nix has) | 73 | 73 |
| Identical `.drv` closures | 73 (90%) | – |
| Identical output paths | 73 | – |
| Derivation mismatches | 0 | – |
| Realized selections that work, smoke included (of 40) | 28 | not run: no Nix on macOS (see below) |
| Warm offline runs with no network or host program use | not audited: no strace on macOS | – |
| Audited runs that executed a host Nix binary | not audited | – |
| Timeouts | none | – |
| Checkouts unchanged at the final check | 20 of 20 | – |
| Host has a Nix binary | no | – |

There is no official Nix side on macOS. Nix needs `/nix`, which a rootless account cannot create, and this harness never installs Nix on a host. So Nix's column covers only evaluation, done on Linux for the Darwin outputs: nothing is built, run or timed with Nix on macOS, and the native results here have no Nix baseline to compare with.

Bucket counts by stage:

- both eval: 8
- native online realize: 5
- native online plan: 3
- native online develop-local: 1

## Failure buckets

Each selection stops at its first failure. Ranked by selections, then projects.

| # | Stage | Selections | Projects | What happens |
|---|---|---|---|---|
| 1 | native online realize | 2 | charmbracelet/gum `nix build`, `nix develop` | its Go modules ask for Go 1.26.7 or newer, but its builder has Go 1.23 |
| 2 | native online plan | 2 | amperser/proselint `nix develop`; ocaml/dune `nix develop` | a derivation asks for local networking (`__darwinAllowLocalNetworking`), which jdix refuses |
| 3 | native online realize | 1 | cachix/cachix `nix build` | 44 of its 249 tests fail; in an earlier run with the same count, many of them could not use sockets in the sandbox |
| 4 | native online realize | 1 | numtide/treefmt `nix build` | two tests fail: one cannot open `/dev/stdin` in the sandbox, the cause of the other is unknown |
| 5 | native online realize | 1 | numtide/blueprint `nix build .#docs` | `mkdocs` aborts during the build |
| 6 | native online plan | 1 | direnv/direnv `nix develop` | a Go module (`sys` v0.14.0) is not among the reviewed ones in [go-modules.tsv](go-modules.tsv) |
| 7 | native online develop-local | 1 | nix-community/poetry2nix `nix develop` | jdix cannot relocate one of the shell's store objects; not understood yet |

Official Nix fails as well on 8 selections, which are not counted above: 5 of eza-community/eza use an SDK that nixpkgs has removed, 2 of cachix/cachix fail an assertion, and 1 of ocaml/dune needs a package that nixpkgs marks as broken.

## Regression cases

Every derivation mismatch, recorded in [regressions.tsv](regressions.tsv). `report` fails when a fixed case mismatches again.

None: every selection both sides evaluate has identical derivations.

## Projects

Eval: selections that evaluate, native/Nix. Match: identical `.drv` closures. Works: realized selections whose build, app or shell worked with its smoke command, native/Nix. The columns for times, memory, disk and hits/builds are empty, because they need a Nix side to compare with.

| # | Project | Eco | Style | Sel | Eval N/X | Match | Works N/X | Cold N/X | Warm N/X | Peak N/X | Disk N/X | Hits/builds N | Hits/builds X | First stop |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 02 | nix-community/nix-direnv | nix | flake-parts | 5 | 5/5 | 5/5 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 03 | oxalica/nil | rust | plain | 4 | 4/4 | 4/4 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 04 | zigtools/zls | zig | plain | 3 | 3/3 | 3/3 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 05 | cachix/cachix ‡ | haskell | devenv | 5 | 3/3 | 3/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: failed assertion |
| 09 | nix-community/gomod2nix | go | flake-utils | 2 | 2/2 | 2/2 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 13 | ipetkov/crane | rust | crane | 6 | 6/6 | 6/6 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 15 | nix-community/poetry2nix | python | flake-utils | 6 | 6/6 | 6/6 | 2/0 of 3 | –/– | –/– | –/– | –/– | – | – | native online develop-local: store object not relocated |
| 19 | numtide/devshell | nix | plain | 4 | 4/4 | 4/4 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 31 | eza-community/eza | rust | naersk,rust-overlay,flake-utils | 5 | 0/0 | 0/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: removed SDK |
| 39 | casey/just ‡ | rust | flake-utils | 2 | 2/2 | 2/2 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 46 | nix-community/nurl ‡ | rust | plain | 2 | 2/2 | 2/2 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 49 | direnv/direnv | go | gomod2nix | 2 | 2/2 | 2/2 | 1/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online plan: Go module not reviewed |
| 51 | charmbracelet/gum ‡ | go | flake-utils | 2 | 2/2 | 2/2 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: Go too old for the modules |
| 53 | numtide/treefmt ‡ | go | blueprint | 5 | 5/5 | 5/5 | 1/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: tests fail |
| 57 | a-h/templ | go | plain | 5 | 4/4 | 4/4 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 62 | amperser/proselint | python | uv2nix,pyproject-nix | 8 | 8/8 | 8/8 | 2/0 of 3 | –/– | –/– | –/– | –/– | – | – | native online plan: local networking |
| 82 | nmattia/niv ‡ | haskell | flake-utils | 5 | 5/5 | 5/5 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – |  |
| 86 | natecraddock/zf | zig | plain | 1 | 1/1 | 1/1 | 1/0 of 1 | –/– | –/– | –/– | –/– | – | – |  |
| 95 | ocaml/dune | ocaml | plain | 8 | 7/7 | 7/8 | 1/0 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: broken package |
| 104 | numtide/blueprint ‡ | nix | plain | 2 | 2/2 | 2/2 | 0/0 of 1 | –/– | –/– | –/– | –/– | – | – | native online realize: `mkdocs` aborts |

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
