# Real-project scoreboard

Generated 2026-12-24 on linux-x86_64 for `x86_64-linux`: 106 projects, 465 selections from [selections.tsv](selections.tsv), official Nix 2.36.0, jdix 1.4.0. Bulk results stay in the data directory.

| Measure | Native | Nix |
|---|---|---|
| Selections that evaluate (of 465 Nix has) | 432 | 434 |
| Identical `.drv` closures | 429 (92%) | – |
| Identical output paths | 429 | – |
| Derivation mismatches | 0 | – |
| Realized selections that work, smoke included (of 213) | 149 | 149 (tried 196; 2 harness failures not counted) |
| Warm offline runs with no network or host program use | 163 of 163 audited | network blocked by namespace |
| Audited runs that executed a host Nix binary | 0 of 163 | – |
| Median cold seconds, over the 151 selections both sides realized with comparable times (a shell's include its smoke command on both sides) | 89.3 | 24.4 |
| Median warm seconds, same selections | 2.6 | 1.4 |
| Median share of native cold time spent substituting (the plan step) | 54% | – |
| Selections with comparable times on both sides (the sample above), of 213 realized and 465 listed | 151 | – |
| Selections each side realized with times | 163 | 166 |
| Median cold seconds over each side's own timed selections | 91.8 | 28.2 |
| Timeouts, left out of every median (listed below) | 19 realize online (30 min) | 1 cold (30 min), 2 cold (90 min) |
| Checkouts unchanged at the final check | 106 of 106 | – |
| Host has a Nix binary | no | – |

## What this page measures

jdix 1.4.0 is commit 67d5a5f15. The jdix results come from two runs on 2026-12-24. 32 projects ran at that commit, and so did jj-vcs/jj, on its own: beside other projects it had hit the time limit, alone it took 23 minutes. The other 73 ran at f9bd521a9, which has every change of 1.4.0 except stricter checks and work limits for crafted files in the relocation code. Official Nix's builds come from a run on 2026-12-23 and 24, on the same machine.

- Time limits: 30 minutes for each phase of jdix. Nix had 90 minutes in 23 projects, the slow ones among them, and 30 in the others.
- 19 selections in 13 projects hit jdix's time limit and count as not working. 12 of them worked at cf1783745, with limits of 90 minutes online and 180 offline, and jdix 1.4.0 selects the same derivation for them: hyprwm/Hyprland `nix build`; cachix/devenv `nix build`; cachix/devenv `nix develop`; atuinsh/atuin `nix build`; nushell/nushell `nix build`; DioxusLabs/dioxus `nix build`; nickel-lang/nickel `nix build`; nickel-lang/nickel `nix run`; topiary/topiary `nix build`; flox/flox `nix develop`; PostgREST/postgrest `nix build`; lumen-oss/lux `nix build`.
- The other 7 have not finished in any run: nix-community/nixvim `nix build .#docs`; zed-industries/zed `nix build`; zed-industries/zed `nix develop`; flox/flox `nix build`; PostgREST/postgrest `nix run`; PostgREST/postgrest `nix develop`; NixOS/nixos-search `nix build`.

The cold and warm times are not what a user of the `jdix` command sees, and they can't be compared with those of a run that measured one project at a time:

- Up to 14 projects ran at once for jdix and up to 20 for Nix, in different runs under different load.
- The harness fetches one store object at a time. The `jdix` command fetches up to 16 at once.
- jdix's cold and warm runs are under `strace`, for the audit of network and program use. Nix's are not.
- Both sides build one derivation at a time on one core.

## Failures by stage

Bucket counts by stage:

- both eval: 28
- native online: 19
- native smoke (Nix too): 14
- native online realize: 12
- nix realize cold: 10
- native eval: 5
- nix realize smoke: 3
- nix eval (native ok): 3
- native online plan: 3
- native online develop-local: 1
- nix harness: 1

## Timeouts

Phases that ran out of time. A selection a timeout stopped has no time, so the medians above leave it out. The Nix prime phases serve a whole project and are listed once for it; a prime fetch that ran out of time can still leave a cold time.

| Project | Selection | Side | Phase | Limit |
|---|---|---|---|---|
| hyprwm/Hyprland | `nix build` | native | realize online | 30 min |
| cachix/devenv | `nix build` | native | realize online | 30 min |
| cachix/devenv | `nix develop` | native | realize online | 30 min |
| nix-community/nixvim | `nix build .#docs` | native | realize online | 30 min |
| zed-industries/zed | `nix build` | native | realize online | 30 min |
| zed-industries/zed | `nix build` | nix | cold | 90 min |
| zed-industries/zed | `nix develop` | native | realize online | 30 min |
| atuinsh/atuin | `nix build` | native | realize online | 30 min |
| nushell/nushell | `nix build` | native | realize online | 30 min |
| DioxusLabs/dioxus | `nix build` | native | realize online | 30 min |
| nickel-lang/nickel | `nix build` | native | realize online | 30 min |
| nickel-lang/nickel | `nix run` | native | realize online | 30 min |
| topiary/topiary | `nix build` | native | realize online | 30 min |
| flox/flox | `nix build` | native | realize online | 30 min |
| flox/flox | `nix develop` | native | realize online | 30 min |
| PostgREST/postgrest | `nix build` | native | realize online | 30 min |
| PostgREST/postgrest | `nix run` | native | realize online | 30 min |
| PostgREST/postgrest | `nix run` | nix | cold | 90 min |
| PostgREST/postgrest | `nix develop` | native | realize online | 30 min |
| lumen-oss/lux | `nix build` | native | realize online | 30 min |
| NixOS/nixos-search | `nix build` | native | realize online | 30 min |
| NixOS/nixos-search | `nix build` | nix | cold | 30 min |

## Failure buckets

Each selection stops at its first failure. Ranked by selections, then projects. The example error is exact, from the first project listed.

| # | Bucket | Selections | Projects | Example | Exact error |
|---|---|---|---|---|---|
| 1 | native online: timeout after 30 min | 19 | 13 | hyprwm/Hyprland `nix build` | exit 124: edWorkspaceSwipeGesture.cpp.o [ 45%] Building CXX object CMakeFiles/hyprland_lib.dir/src/input/trackpad/TrackpadGestures.cpp.o [ 45%] Building CXX object CMakeFiles/hyprland_lib.dir/src/input/trackpad/gestures/CloseGesture.cpp.o [ |
| 2 | native online realize: builder failed with exit status: N | 8 | 6 | haskell/haskell-language-server `nix build .#docs` | builder failed with exit status: 2 |
| 3 | native eval: flake input <name> is needed but unavailable: fetching https://github.com/commercialhaskell/all-cabal-hashes/archive/<hash>.tar.gz: offline: | 4 | 1 | jgm/pandoc `nix develop` | invalid build input: flake dev shell: flake input "all-cabal-hashes" is needed but unavailable: fetching https://github.com/commercialhaskell/all-cabal-hashes/archive/3f643276ec74eefdb0368b14d483626c179754e5.tar.gz: offline: input missing f |
| 4 | nix eval (native ok): fetch outside the root lock | 3 | 1 | niri-wm/niri `nix build` | ng deltas: 28% (34/119) Resolving deltas: 31% (37/119) Resolving deltas: 32% (39/119) Resolving deltas: 33% (40/119) Resolving deltas: 34% (41/119) Resolving deltas: 35% (42/119) Resolving deltas: 36% (43/119) Resolving deltas: 37% (45/119) |
| 5 | native online plan: unsupported derivation: <store-path> is not in the binary cache: <hash>-sys_v0.N.drv: public Go proxy fetch requires host approval | 2 | 2 | direnv/direnv `nix develop` | unsupported derivation: /nix/store/4yhrgnjfrbiycwajyp4i97svii04dk47-sys_v0.14.0.drv is not in the binary cache: 4yhrgnjfrbiycwajyp4i97svii04dk47-sys_v0.14.0.drv: public Go proxy fetch requires host approval |
| 6 | native eval: Nix expression exceeds evaluator limits | 1 | 1 | jgm/pandoc `nix run .#pandoc` | invalid build input: flake app: Nix expression exceeds evaluator limits while evaluating the binding at /nix/store/nlawm43dvjgaz5q9bj45vwk6a3rfddbn-source/parsec.nix:529:7 |
| 7 | native online develop-local: exit status: N: /bin/sh: line N: git: command not found | 1 | 1 | cachix/git-hooks.nix `nix develop` | exit status: 127: /bin/sh: line 1: git: command not found |
| 8 | native online plan: unsupported derivation: <store-path> is not in the binary cache: <hash>-pflag_v1.N.drv: public Go proxy fetch requires host approval | 1 | 1 | elves/elvish `nix develop` | unsupported derivation: /nix/store/nzgqz38kfi17r1svhgjixbwnc5khijxi-pflag_v1.0.5.drv is not in the binary cache: nzgqz38kfi17r1svhgjixbwnc5khijxi-pflag_v1.0.5.drv: public Go proxy fetch requires host approval |
| 9 | native online realize: fixed-output derivation <hash>-gum-N.N-go-modules.drv: buildGoModule: go.mod requires go >= N.N, but the builder has Go N | 1 | 1 | charmbracelet/gum `nix develop` | fixed-output derivation hiqlpgl0ypgrhqixrilgds3c0flag9l2-gum-0.15.2-go-modules.drv: buildGoModule: go.mod requires go >= 1.26.7, but the builder has Go 1.23 |
| 10 | native online realize: private build I/O: /work/w/96s0/on/b/<hash>/<hash>-ocaml+flambda-N.N: /work/w/96s0/on/b/<hash>/<hash>-ocaml+flambda-N.N/bin/ocaml: store ref | 1 | 1 | ocaml/ocaml-lsp `nix build` | private build I/O: /work/w/96s0/on/b/e915534ba53f4e541c4ba5ee4be4678d4fc6b1b095e1058b812fe5724016ac89/r3n2cg2f5bbaggqzihzbjgmgz0jym4q9-ocaml+flambda-5.5.2: /work/w/96s0/on/b/e915534ba53f4e541c4ba5ee4be4678d4fc6b1b095e1058b812fe5724016ac89/r |
| 11 | native online realize: unsupported derivation: <store-path> is not in the binary cache: <hash>-tailscale-go-modules.drv: public Go proxy fetch requires host approv | 1 | 1 | tailscale/tailscale `nix build` | unsupported derivation: /nix/store/qm672xsgakxb9770jnlrk4rx1adcdgaq-tailscale-go-modules.drv is not in the binary cache: qm672xsgakxb9770jnlrk4rx1adcdgaq-tailscale-go-modules.drv: public Go proxy fetch requires host approval |
| 12 | native online realize: unsupported derivation: <store-path> is not in the binary cache: <hash>-toml_v1.N.drv: public Go proxy fetch requires host approval | 1 | 1 | elves/elvish `nix build` | unsupported derivation: /nix/store/lg6wnscmi0jny0nrwkshxs91zl307icn-toml_v1.4.0.drv is not in the binary cache: lg6wnscmi0jny0nrwkshxs91zl307icn-toml_v1.4.0.drv: public Go proxy fetch requires host approval |

Official Nix fails as well on 42 selections, which are not counted above: Cannot build '<store-path>'. (10); attribute 'currentTime' missing (4); info: Usage: zig [command] [options] (3); attribute '<attribute>' does not exist (3); Failed assertions: (2); attribute 'riscv64' missing (2); function 'anonymous lambda' called with unexpected argument 'default-groups' (2); flag needs an argument: --version (2); devenv was not able to determine the current directory. (1); enumerating outputs: packages could not be enumerated (1); expected flake output attribute '<attribute>' to be a derivation or path but found a function: «lambda @ /project/extra-pkgs/bbenv/lib/bbenv (1); expected flake output attribute '<attribute>' to be a derivation or path but found a set: { __functionArgs = «thunk»; __functor = «thunk»; o (1); expected flake output attribute '<attribute>' to be a derivation or path but found a set: { all = «thunk»; cargo-config = «thunk»; cargo-wil (1); /work/w/99s2/of/c/GTNQ4B3B4LOB2BE2QNFJRAME33IHLBY5RV33/bin/sbt: line N: uname: command not found (1); Error: unknown flag: --version (1); Invalid option `--version' (1); [RequirementError]: --version: Expected package name at the start of dependency specifier (1); bwrap: execvp /work/w/35s1/of/c/WIEQMK5GHFXS6UZJLSSXCZW6IDDPIAFRW3RZOFPNOXWUN/bin/cargo-package: No such file or directory (1); nix-output-monitor N.N (1); npm error code ENOENT (1); unrecognised flag '--version' (1); usage: nix-fast-build [-h] [--nix NIX] [--nix-eval-jobs NIX_EVAL_JOBS] (1).

Official Nix failed to realize 13 selections where the native side had no failure (it may not have realized them), also not counted above: nix realize cold: Cannot build '<store-path>'. (8); nix realize smoke: bwrap: execvp <store-path>: No such file or directory (3); nix realize cold: st/fixtures.py", line N, in call_fixture_func (1); nix realize cold: sts::test_gitignore_negative_parent_directory (1).

Official Nix could not be run fairly on 2 realized selections, a fault of this harness rather than of Nix, so they count neither as Nix failing nor among those it tried: prime failed (2).

## Regression cases

Every derivation mismatch, recorded in [regressions.tsv](regressions.tsv). `report` fails when a fixed case mismatches again.

None: every selection both sides evaluate has identical derivations.

## Projects

Eval: selections that evaluate, native/Nix. Match: identical `.drv` closures. Works: realized selections whose build, app or shell worked with its smoke command, native/Nix. Times are medians over selections both sides realized, in seconds; peak memory and disk in MiB. Hits/builds count cache hits and local builds in the cold run.

| # | Project | Eco | Style | Sel | Eval N/X | Match | Works N/X | Cold N/X | Warm N/X | Peak N/X | Disk N/X | Hits/builds N | Hits/builds X | First stop |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 01 | numtide/flake-utils | nix | plain | 0 | 0/0 | 0/0 | 0/0 of 0 | –/– | –/– | –/– | –/– | – | – |  |
| 02 | nix-community/nix-direnv | nix | flake-parts | 5 | 5/5 | 5/5 | 2/2 of 2 | 14.3/2.9 | 1.9/1.2 | 339/440 | 746/1154 | 32/15 | 251/16 |  |
| 03 | oxalica/nil | rust | plain | 4 | 4/4 | 4/4 | 2/2 of 2 | 327/249 | 3.5/2.2 | 584/692 | 3380/3820 | 394/111 | 699/112 |  |
| 04 | zigtools/zls | zig | plain | 3 | 3/3 | 3/3 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – | nix realize cold: Cannot build '<store-path>'. |
| 05 | cachix/cachix | haskell | devenv | 5 | 3/3 | 3/5 | 1/1 of 2 | 686/310 | 3.3/1.7 | 513/2723 | 7045/7533 | 187/4 | 809/7 | both eval: Failed assertions: |
| 06 | numtide/treefmt-nix | nix | plain | 0 | 0/0 | 0/0 | 0/0 of 0 | –/– | –/– | –/– | –/– | – | – |  |
| 07 | helix-editor/helix | rust | rust-overlay | 3 | 3/3 | 3/3 | 2/1 of 2 | 176/92.8 | 5.7/8.1 | 436/597 | 4679/5180 | 27/11 | 169/12 |  |
| 08 | pyproject-nix/uv2nix | python | pyproject-nix | 4 | 4/4 | 4/4 | 2/2 of 2 | 21.9/5.9 | 2.0/1.8 | 326/473 | 1048/1553 | 29/7 | 349/8 |  |
| 09 | nix-community/gomod2nix | go | flake-utils | 2 | 2/2 | 2/2 | 2/2 of 2 | 88.5/30.1 | 2.1/1.1 | 346/450 | 1228/1508 | 23/18 | 162/19 |  |
| 10 | hercules-ci/flake-parts | nix | plain | 1 | 1/1 | 1/1 | 1/1 of 1 | 111/24.4 | 26.5/2.2 | 845/896 | 1494/1510 | 21/2 | 172/4 |  |
| 11 | nix-community/nixd | cpp | flake-parts | 8 | 8/8 | 8/8 | 2/2 of 2 | 259/178 | 2.4/1.4 | 479/680 | 2780/2952 | 36/3 | 305/4 |  |
| 12 | ghostty-org/ghostty | zig | zig-overlay,zon2nix | 8 | 8/8 | 8/8 | 2/1 of 2 | 421/256 | 8.1/2.6 | 848/6104 | 5658/5616 | 271/11 | 1166/14 | nix realize smoke: bwrap: execvp <store-path>: No such file or directory |
| 13 | ipetkov/crane | rust | crane | 6 | 6/6 | 6/6 | 2/2 of 2 | 9.4/1.6 | 3.0/0.8 | 446/376 | 373/380 | 17/3 | 155/4 |  |
| 14 | cachix/git-hooks.nix | nix | plain | 5 | 5/5 | 5/5 | 1/1 of 2 | 20.9/2.7 | 3.0/1.9 | 402/472 | 738/864 | 65/0 | 65/0 | native online develop-local: exit status: N: /bin/sh: line N: git: command not f |
| 15 | nix-community/poetry2nix | python | flake-utils | 6 | 6/6 | 6/6 | 3/3 of 3 | 30.7/5.0 | 1.1/0.8 | 224/361 | 1093/1108 | 60/26 | 514/32 |  |
| 16 | jj-vcs/jj | rust | rust-overlay,flake-utils | 3 | 3/3 | 3/3 | 2/1 of 2 | 64.3/41.0 | 5.8/1.3 | 482/634 | 4956/5414 | 37/12 | 208/13 | nix realize cold: sts::test_gitignore_negative_parent_directory |
| 17 | maralorn/nix-output-monitor | haskell | flake-utils | 3 | 3/3 | 3/3 | 1/1 of 2 | 132/58.2 | 18.2/4.3 | 1211/1314 | 7704/8643 | 271/18 | 1266/24 | native smoke (Nix too): nix-output-monitor N.N |
| 18 | Mic92/sops-nix | nix | plain | 7 | 7/7 | 7/7 | 2/2 of 2 | 44.6/5.8 | 2.2/1.8 | 381/499 | 1615/1396 | 16/1 | 291/2 |  |
| 19 | numtide/devshell | nix | plain | 4 | 4/4 | 4/4 | 2/2 of 2 | 53.6/4.6 | 1.3/0.8 | 209/315 | 1264/1291 | 38/13 | 243/16 |  |
| 20 | hyprwm/Hyprland | cpp | plain | 5 | 5/5 | 5/5 | 1/2 of 2 | 744/223 | 5.7/1.7 | 538/888 | 5081/5656 | 71/13 | 425/14 | native online: timeout after 30 min |
| 21 | NixOS/nixfmt | haskell | plain | 4 | 4/4 | 4/4 | 2/2 of 2 | 267/24.2 | 147/3.8 | 778/719 | 13438/9317 | 58/4 | 378/7 |  |
| 22 | cachix/devenv | nix | rust-overlay,flake-parts,crate2nix | 5 | 5/5 | 5/5 | 0/2 of 2 | –/– | –/– | –/– | –/– | – | – | native online: timeout after 30 min |
| 23 | nix-community/nixvim | nix | flake-parts | 5 | 5/5 | 5/5 | 1/1 of 2 | 21.4/10.2 | 3.8/2.0 | 454/615 | 1073/1592 | 33/24 | 133/27 | native online: timeout after 30 min |
| 24 | oxalica/rust-overlay | rust | plain | 5 | 5/5 | 5/5 | 2/2 of 2 | 99.3/80.2 | 7.2/3.3 | 1692/874 | 3670/2905 | 26/13 | 161/14 |  |
| 25 | haskell/haskell-language-server | haskell | flake-utils | 5 | 5/5 | 5/5 | 1/1 of 2 | 232/59.3 | 11.7/5.5 | 732/1347 | 10419/10893 | 174/4 | 851/8 | native online realize: builder failed with exit status: N |
| 26 | nix-community/disko | nix | plain | 5 | 5/5 | 5/5 | 2/2 of 2 | 203/10.0 | 4.2/2.7 | 781/636 | 1554/1819 | 20/3 | 334/16 |  |
| 27 | nix-community/naersk | rust | fenix | 2 | 1/1 | 1/2 | 1/1 of 1 | 57.1/15.9 | 2.1/1.6 | 502/706 | 2084/2552 | 10/18 | 109/18 | both eval: expected flake output attribute '<attribute>' to be a derivation or p |
| 28 | nix-community/fenix | rust | plain | 5 | 2/2 | 2/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: attribute '<attribute>' does not exist |
| 29 | zed-industries/zed | rust | crane,rust-overlay,flake-parts | 4 | 4/4 | 4/4 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online: timeout after 30 min |
| 30 | sxyazi/yazi | rust | rust-overlay,flake-utils | 4 | 4/4 | 4/4 | 2/2 of 2 | 934/687 | 19.8/1.5 | 388/1701 | 5228/5201 | 425/213 | 1451/220 |  |
| 31 | eza-community/eza | rust | naersk,rust-overlay,flake-utils | 5 | 5/5 | 5/5 | 2/2 of 2 | 354/272 | 7.0/5.3 | 750/770 | 4296/4188 | 101/295 | 886/296 |  |
| 32 | atuinsh/atuin | rust | crane,fenix,flake-parts | 3 | 3/3 | 3/3 | 1/2 of 2 | 285/57.8 | 6.9/1.6 | 449/507 | 3204/3800 | 27/9 | 87/10 | native online: timeout after 30 min |
| 33 | nushell/nushell | rust | rust-overlay | 7 | 7/7 | 7/7 | 1/1 of 2 | 99.2/38.9 | 5.0/0.8 | 355/457 | 4458/4915 | 25/9 | 115/10 | native online: timeout after 30 min |
| 34 | DioxusLabs/dioxus | rust | crane,rust-overlay,flake-parts | 3 | 3/3 | 3/3 | 1/2 of 2 | 104/32.4 | 6.6/1.6 | 468/582 | 3442/4355 | 22/9 | 324/10 | native online: timeout after 30 min |
| 35 | lldap/lldap | rust | crane,rust-overlay,flake-utils | 4 | 4/4 | 4/4 | 2/2 of 3 | 907/699 | 5.8/1.1 | 319/2449 | 4446/4893 | 852/962 | 1645/967 | native smoke (Nix too): bwrap: execvp /work/w/35s1/of/c/WIEQMK5GHFXS6UZJLSSXCZW6 |
| 36 | nickel-lang/nickel | rust | crane,rust-overlay,flake-utils | 6 | 6/6 | 6/6 | 1/3 of 3 | 157/36.4 | 12.7/2.5 | 841/963 | 5299/5726 | 61/10 | 907/14 | native online: timeout after 30 min |
| 37 | topiary/topiary | rust | crane,rust-overlay | 7 | 7/7 | 7/7 | 1/2 of 2 | 1059/343 | 12.3/2.8 | 846/795 | 3936/4841 | 229/427 | 566/439 | native online: timeout after 30 min |
| 38 | orhun/git-cliff | rust | rust-overlay,flake-utils | 4 | 4/4 | 4/4 | 2/2 of 2 | 619/498 | 3.2/0.8 | 430/796 | 3186/4082 | 441/121 | 622/122 |  |
| 39 | casey/just | rust | flake-utils | 2 | 2/2 | 2/2 | 2/2 of 2 | 167/96.7 | 1.1/1.5 | 374/761 | 4096/3189 | 156/100 | 302/101 |  |
| 40 | niri-wm/niri | rust | plain | 4 | 4/1 | 1/4 | 1/1 of 2 | 89.3/10.1 | 4.3/1.2 | 523/712 | 9532/5278 | 23/0 | 403/1 | nix eval (native ok): fetch outside the root lock |
| 41 | nix-community/comma | rust | naersk,flake-utils | 4 | 4/4 | 4/4 | 3/2 of 3 | 113/88.3 | 1.4/0.9 | 509/509 | 2646/2888 | 74/120 | 306/124 | nix realize smoke: bwrap: execvp <store-path>: No such file or directory |
| 42 | flox/flox | rust | crane,fenix | 6 | 6/6 | 6/6 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online: timeout after 30 min |
| 43 | DeterminateSystems/flake-checker | rust | crane,fenix | 3 | 3/3 | 3/3 | 2/2 of 2 | 374/318 | 4.9/1.9 | 541/863 | 5533/6097 | 406/348 | 734/351 |  |
| 44 | NixOS/nix-index | rust | plain | 6 | 6/6 | 6/6 | 3/3 of 3 | 416/327 | 1.4/0.6 | 418/550 | 2747/3187 | 499/76 | 774/77 |  |
| 45 | nix-community/nh | rust | plain | 3 | 3/3 | 3/3 | 2/2 of 2 | 422/352 | 1.8/1.5 | 438/612 | 5694/4046 | 277/60 | 504/61 |  |
| 46 | nix-community/nurl | rust | plain | 2 | 2/2 | 2/2 | 2/1 of 2 | 203/170 | 1.6/1.3 | 404/480 | 2674/2322 | 205/38 | 380/39 | nix realize smoke: bwrap: execvp <store-path>: No such file or directory |
| 47 | serokell/deploy-rs | rust | flake-utils | 5 | 5/5 | 5/5 | 3/3 of 3 | 264/178 | 1.0/0.7 | 341/677 | 2265/2632 | 357/54 | 604/55 |  |
| 48 | tailscale/tailscale | go | plain | 3 | 3/3 | 3/3 | 1/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 49 | direnv/direnv | go | gomod2nix | 2 | 2/2 | 2/2 | 1/2 of 2 | 55.9/23.6 | 1.0/1.2 | 236/353 | 818/1233 | 9/8 | 66/8 | native online plan: unsupported derivation: <store-path> is not in the binary ca |
| 50 | jesseduffield/lazygit | go | flake-parts | 3 | 3/3 | 3/3 | 1/1 of 2 | 166/51.1 | 1.9/0.7 | 284/480 | 1610/2541 | 11/1 | 125/2 | native online realize: builder failed with exit status: N |
| 51 | charmbracelet/gum | go | flake-utils | 2 | 2/2 | 2/2 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: builder failed with exit status: N |
| 52 | jetify-com/devbox | go | flake-utils | 2 | 2/2 | 2/2 | 1/1 of 2 | 69.0/30.7 | 1.3/0.6 | 226/344 | 827/1304 | 8/1 | 106/2 | native smoke (Nix too): Error: unknown flag: --version |
| 53 | numtide/treefmt | go | blueprint | 5 | 5/5 | 5/5 | 2/2 of 2 | 271/94.3 | 4.2/3.0 | 640/874 | 7760/8232 | 58/11 | 564/8 |  |
| 54 | peterldowns/nix-search-cli | go | flake-utils | 5 | 5/5 | 5/5 | 1/1 of 3 | 76.5/19.3 | 0.7/0.6 | 175/326 | 681/1070 | 17/2 | 161/3 | native smoke (Nix too): flag needs an argument: --version |
| 55 | elves/elvish | go | gomod2nix | 3 | 3/3 | 3/3 | 0/2 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 56 | yorukot/superfile | go | gomod2nix,flake-utils | 5 | 5/5 | 5/5 | 2/3 of 3 | 110/42.0 | 2.1/0.4 | 364/386 | 1277/1669 | 18/16 | 278/16 | native online plan: unsupported derivation: <store-path> is not in the binary ca |
| 57 | a-h/templ | go | plain | 5 | 5/5 | 5/5 | 2/2 of 2 | 102/36.2 | 1.8/1.2 | 345/502 | 1370/1852 | 20/2 | 257/4 |  |
| 58 | Mic92/nixpkgs-review | python | flake-parts | 4 | 4/4 | 4/4 | 2/2 of 2 | 206/98.0 | 2.9/1.4 | 430/546 | 1900/2146 | 68/3 | 469/5 |  |
| 59 | Mic92/nix-fast-build | python | flake-parts | 3 | 3/3 | 3/3 | 1/1 of 2 | 34.1/4.0 | 1.1/0.7 | 223/368 | 1318/1268 | 42/1 | 269/2 | native smoke (Nix too): usage: nix-fast-build [-h] [--nix NIX] [--nix-eval-jobs  |
| 60 | nix-community/vulnix | python | flake-parts | 3 | 3/3 | 3/3 | 2/1 of 2 | 57.3/4.2 | 2.7/2.0 | 346/464 | 1728/1352 | 15/0 | 177/1 | nix realize cold: st/fixtures.py", line N, in call_fixture_func |
| 61 | element-hq/synapse | python | rust-overlay,devenv | 1 | 0/0 | 0/1 | 0/0 of 1 | –/– | –/– | –/– | –/– | – | – | both eval: devenv was not able to determine the current directory. |
| 62 | amperser/proselint | python | uv2nix,pyproject-nix | 8 | 8/8 | 8/8 | 3/3 of 3 | 53.8/13.1 | 0.8/0.9 | 204/345 | 824/1082 | 88/101 | 363/103 |  |
| 63 | sshuttle/sshuttle | python | uv2nix,flake-utils,pyproject-nix | 3 | 1/1 | 1/3 | 1/1 of 2 | 12.5/2.8 | 1.0/0.9 | 249/299 | 1108/1050 | 4/0 | 55/1 | both eval: function 'anonymous lambda' called with unexpected argument 'default- |
| 64 | kainctl/isd | python | uv2nix,pyproject-nix | 5 | 5/5 | 5/5 | 2/2 of 2 | 239/95.4 | 3.6/1.1 | 366/588 | 3354/3698 | 61/139 | 686/140 |  |
| 65 | laixintao/flameshow | python | poetry2nix,flake-utils | 3 | 1/1 | 1/3 | 1/1 of 2 | 39.8/4.5 | 2.4/1.5 | 382/449 | 1404/1077 | 11/0 | 127/1 | both eval: attribute 'riscv64' missing |
| 66 | sdaqo/anipy-cli | python | poetry2nix | 3 | 3/3 | 3/3 | 3/3 of 3 | 88.0/38.5 | 1.1/0.8 | 219/364 | 1001/1201 | 114/116 | 404/120 |  |
| 67 | pyproject-nix/build-system-pkgs | python | uv2nix,pyproject-nix | 1 | 1/1 | 1/1 | 1/1 of 1 | 45.6/3.7 | 2.9/1.6 | 402/547 | 1051/1570 | 6/1 | 201/2 |  |
| 68 | Effect-TS/effect | node | plain | 1 | 1/1 | 1/1 | 1/1 of 1 | 56.2/6.9 | 1.7/1.1 | 598/587 | 5618/3316 | 11/0 | 110/2 |  |
| 69 | oven-sh/bun | node | flake-utils | 1 | 1/1 | 1/1 | 1/1 of 1 | 105/26.6 | 7.2/4.1 | 1041/905 | 12900/6941 | 97/0 | 380/2 |  |
| 70 | nix-community/cache-nix-action | node | devshell,flake-parts | 4 | 4/4 | 4/4 | 1/1 of 2 | 17.5/3.0 | 1.1/1.1 | 241/286 | 411/750 | 12/6 | 116/8 | native smoke (Nix too): npm error code ENOENT |
| 71 | numtide/llm-agents.nix | node | flake-parts,bun2nix | 5 | 5/5 | 5/5 | 2/2 of 2 | 26.9/5.8 | 2.9/2.1 | 394/505 | 984/1380 | 55/6 | 385/8 |  |
| 72 | gitbutlerapp/gitbutler | node | rust-overlay,flake-utils | 1 | 1/1 | 1/1 | 1/1 of 1 | 189/38.7 | 8.8/2.3 | 645/986 | 7975/9377 | 80/10 | 644/12 |  |
| 73 | tree-sitter/tree-sitter | c | plain | 8 | 8/8 | 8/8 | 1/1 of 3 | 138/16.3 | 4.5/1.6 | 759/1296 | 8288/8795 | 29/1 | 283/3 | native online realize: builder failed with exit status: N |
| 74 | NixOS/nixos-homepage | node | flake-parts | 5 | 5/5 | 5/5 | 2/0 of 2 | –/– | –/– | –/– | –/– | – | – | nix realize cold: Cannot build '<store-path>'. |
| 75 | jgm/pandoc | haskell | haskell-flake,flake-parts | 6 | 0/5 | 0/6 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: flake input <name> is needed but unavailable: fetching https://gith |
| 76 | PostgREST/postgrest | haskell | plain | 5 | 5/5 | 5/5 | 0/1 of 3 | –/– | –/– | –/– | –/– | – | – | native online: timeout after 30 min |
| 77 | hercules-ci/arion | haskell | haskell-flake,flake-parts | 7 | 7/7 | 7/7 | 1/1 of 2 | 401/23.5 | 141/4.8 | 1046/738 | 13462/9568 | 184/4 | 593/7 | native smoke (Nix too): Invalid option `--version' |
| 78 | srid/emanote | haskell | haskell-flake,flake-parts | 8 | 8/8 | 8/8 | 3/3 of 3 | 624/281 | 30.7/1.4 | 960/2656 | 14490/8104 | 859/50 | 1693/37 |  |
| 79 | srid/haskell-template | haskell | haskell-flake,flake-parts | 5 | 5/5 | 5/5 | 3/3 of 3 | 139/30.5 | 19.7/1.7 | 527/611 | 4494/4563 | 174/8 | 1007/9 |  |
| 80 | tweag/ormolu | haskell | haskell.nix,flake-utils | 7 | 0/0 | 0/7 | 0/0 of 3 | –/– | –/– | –/– | –/– | – | – | both eval: Cannot build '<store-path>'. |
| 81 | simplex-chat/simplex-chat | haskell | haskell.nix,flake-utils | 4 | 1/1 | 1/4 | 1/1 of 2 | 10.1/5.8 | 4.2/1.8 | 734/709 | 562/6174 | 13/2 | 86/3 | both eval: Cannot build '<store-path>'. |
| 82 | nmattia/niv | haskell | flake-utils | 5 | 5/5 | 5/5 | 2/2 of 2 | 152/52.3 | 2.9/2.0 | 521/1576 | 10165/5650 | 44/1 | 641/6 |  |
| 83 | mitchellh/libxev | zig | flake-utils,zig-overlay | 3 | 3/3 | 3/3 | 1/1 of 2 | 43.9/10.9 | 2.0/0.9 | 269/441 | 1797/2689 | 11/1 | 116/2 | native online realize: builder failed with exit status: N |
| 84 | mitchellh/zig-overlay | zig | plain | 7 | 7/7 | 7/7 | 1/1 of 3 | 34.2/8.1 | 1.0/0.4 | 272/535 | 1304/1293 | 12/2 | 182/3 | native smoke (Nix too): info: Usage: zig [command] [options] |
| 85 | rockorager/libvaxis | zig | plain | 1 | 1/1 | 1/1 | 1/1 of 1 | 55.0/15.5 | 2.1/3.1 | 315/497 | 4912/2936 | 6/0 | 148/1 |  |
| 86 | natecraddock/zf | zig | plain | 1 | 1/1 | 1/1 | 1/1 of 1 | 67.8/10.3 | 1.2/0.8 | 245/397 | 4444/2716 | 4/0 | 58/1 |  |
| 87 | Cloudef/zig2nix | zig | flake-utils | 10 | 10/10 | 10/10 | 0/0 of 3 | 10.5/9.6 | 1.0/0.5 | 270/194 | 716/928 | 2/1 | 33/1 | native online realize: builder failed with exit status: N |
| 88 | NixOS/nix | cpp | flake-parts | 9 | 9/9 | 9/9 | 2/2 of 2 | 48.1/7.6 | 3.4/3.6 | 542/820 | 5104/3722 | 112/0 | 389/3 |  |
| 89 | NixOS/patchelf | cpp | flake-parts | 7 | 7/7 | 7/7 | 2/2 of 2 | 42.6/6.7 | 2.2/1.9 | 374/490 | 1424/1832 | 38/6 | 182/7 |  |
| 90 | Alexays/Waybar | cpp | plain | 3 | 3/3 | 3/3 | 2/2 of 2 | 376/329 | 4.0/2.4 | 396/678 | 4577/2936 | 81/1 | 935/2 |  |
| 91 | hyprwm/hyprlock | cpp | plain | 3 | 3/3 | 3/3 | 2/2 of 2 | 254/214 | 1.8/1.4 | 254/459 | 1169/1560 | 56/9 | 418/10 |  |
| 92 | hyprwm/hyprpaper | cpp | plain | 4 | 4/4 | 4/4 | 2/2 of 2 | 669/409 | 1.8/0.8 | 266/806 | 1364/1628 | 82/15 | 492/16 |  |
| 93 | NixOS/nix-eval-jobs | cpp | plain | 5 | 5/5 | 5/5 | 2/2 of 2 | 93.4/28.4 | 1.6/0.8 | 246/786 | 1828/2306 | 48/2 | 346/4 |  |
| 94 | nix-community/nixGL | cpp | flake-utils | 5 | 1/1 | 1/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: attribute 'currentTime' missing |
| 95 | ocaml/dune | ocaml | plain | 8 | 8/8 | 8/8 | 2/1 of 2 | 410/495 | 7.4/6.5 | 1564/640 | 944/1966 | 5/3 | 48/4 | nix realize cold: Cannot build '<store-path>'. |
| 96 | ocaml/ocaml-lsp | ocaml | flake-utils | 8 | 8/8 | 8/8 | 1/1 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: private build I/O: /work/w/96s0/on/b/<hash>/<hash>-ocaml+ |
| 97 | leanprover/lean4 | lean | plain | 3 | 3/3 | 3/3 | 1/1 of 1 | 344/93.3 | 2.8/0.8 | 1102/459 | 2622/3386 | 22/3 | 126/4 |  |
| 98 | jlesquembre/clj-nix | clojure | devshell | 4 | 2/2 | 2/4 | 2/1 of 2 | 27.9/3.7 | 2.2/1.1 | 672/954 | 2273/2766 | 17/15 | 177/17 | nix realize cold: Cannot build '<store-path>'. |
| 99 | typelevel/typelevel-nix | scala | devshell,flake-utils | 3 | 3/3 | 3/3 | 1/0 of 2 | 57.5/4.2 | 1.4/0.7 | 591/713 | 2750/2176 | 7/1 | 155/1 | nix realize cold: Cannot build '<store-path>'. |
| 100 | tadfisher/android-nixpkgs | android | devshell,flake-utils | 4 | 4/4 | 4/4 | 1/1 of 1 | 20.7/2.4 | 0.8/0.4 | 264/256 | 697/1095 | 4/1 | 47/1 |  |
| 101 | mrcjkb/rustaceanvim | lua | flake-parts | 7 | 7/7 | 7/7 | 2/2 of 2 | 146/63.0 | 2.6/2.0 | 476/654 | 2648/3236 | 90/19 | 357/22 |  |
| 102 | lumen-oss/lux | lua | crane,flake-parts | 8 | 8/8 | 8/8 | 1/2 of 2 | 38.5/6.3 | 3.5/1.7 | 641/856 | 2979/3506 | 49/3 | 194/4 | native online: timeout after 30 min |
| 103 | nix-community/dream2nix | nix | pyproject-nix | 7 | 7/7 | 7/7 | 1/1 of 2 | 68.4/5.6 | 12.0/3.1 | 932/619 | 976/1070 | 30/10 | 289/12 | native smoke (Nix too): [RequirementError]: --version: Expected package name at  |
| 104 | numtide/blueprint | nix | plain | 2 | 2/2 | 2/2 | 1/1 of 1 | 64.2/4.2 | 1.2/0.7 | 246/308 | 418/835 | 6/1 | 95/1 |  |
| 105 | nix-community/nix-unit | nix | plain | 4 | 4/4 | 4/4 | 1/1 of 2 | 66.4/17.3 | 1.9/2.3 | 340/756 | 2057/2401 | 43/3 | 303/6 | native smoke (Nix too): unrecognised flag '--version' |
| 106 | NixOS/nixos-search | nix | flake-parts | 8 | 8/8 | 8/8 | 1/1 of 2 | 33.4/11.3 | 2.8/2.3 | 616/762 | 2794/3345 | 28/3 | 134/5 | native online: timeout after 30 min |

## Rerun

See README.md, "Scoreboard". In short, on Linux x86-64:

```sh
set -e
bin=$(bash $tool/prepare.sh "$data")
python3 -I $tool/scoreboard.py "$data" "$bin" enumerate --jobs 8
python3 -I $tool/scoreboard.py "$data" "$bin" compare --jobs 8
# --redo: realizations from another build of the tool are not kept.
python3 -I $tool/scoreboard.py "$data" "$bin" native --redo --jobs 8
python3 -I $tool/scoreboard.py "$data" "$bin" nix --jobs 8
python3 -I $tool/scoreboard.py "$data" "$bin" check
python3 -I $tool/scoreboard.py "$data" "$bin" report --record --revision $(git rev-parse --short HEAD) --output $tool/SCOREBOARD.md
```
