# Real-project scoreboard

Generated 2026-12-19 on linux-x86_64 for `x86_64-linux`: 106 projects, 465 selections from [selections.tsv](selections.tsv), official Nix 2.36.0, mise-pkg at 9cec393b. Bulk results stay in the data directory.

| Measure | Native | Nix |
|---|---|---|
| Selections that evaluate (of 465 Nix has) | 261 | 446 |
| Identical `.drv` closures | 261 (56%) | – |
| Identical output paths | 261 | – |
| Derivation mismatches | 0 | – |
| Realized selections that work, smoke included (of 213) | 59 | 117 (tried 189) |
| Warm offline runs with no network or host program use | 62 of 62 audited | network blocked by namespace |
| Audited runs that executed a host Nix binary | 0 of 62 | – |
| Median cold seconds, over the 22 selections both sides realized with comparable times (a shell's include its smoke command on both sides) | 441 | 12.3 |
| Median warm seconds, same selections | 12.9 | 1.1 |
| Median share of native cold time spent substituting (the plan step) | 81% | – |
| Checkouts unchanged at the final check | 106 of 106 | – |
| Host has `/nix` or `nix` on PATH | no | – |

Bucket counts by stage:

- native eval: 161
- native online realize: 27
- native inputs: 24
- both eval: 19
- native online: 14
- native online plan: 13
- native smoke (Nix too): 3
- nix realize smoke: 2
- nix realize cold: 2
- native online develop-local: 1

## Failure buckets

Each selection stops at its first failure. Ranked by selections, then projects. The example error is exact, from the first project listed.

| # | Bucket | Selections | Projects | Example | Exact error |
|---|---|---|---|---|---|
| 1 | native eval: unsupported Nix feature: expected an archive path | 31 | 9 | numtide/devshell `nix build .#docs` | invalid build input: flake package: unsupported Nix feature: expected an archive path while evaluating the binding at /nix/store/j4123xaif21wanqblw4yqr25m1877yqb-source/default.nix:16:7 |
| 2 | native eval: unsupported builtin | 21 | 6 | sxyazi/yazi `nix build` | invalid build input: flake package: unsupported Nix built-in builtins.fetchGit while evaluating the binding at /nix/store/rdc7skzw7mgf9mbkra1b5hy3hq3y5zya-source/pkgs/build-support/rust/import-cargo-lock.nix:215:9 |
| 3 | native eval: unsupported Nix feature: split regular expression | 17 | 4 | a-h/templ `nix build` | invalid build input: flake package: unsupported Nix feature: split regular expression while evaluating the binding at /nix/store/srwkpg4lappyxkrjnsaxb7dkpri7ikgx-source/rules.nix:128:11 |
| 4 | native inputs: invalid build input: source node <name>: source archive exceeds entry limit | 16 | 3 | NixOS/nixos-homepage `nix build` | invalid build input: source node "nixpkgs_2": source archive exceeds entry limit |
| 5 | native online: timeout after 30 min | 14 | 12 | cachix/cachix `nix build` | exit 124: |
| 6 | native eval: checking flake inputs: unsupported locked source on node <name> | 13 | 5 | DeterminateSystems/flake-checker `nix build` | invalid build input: flake package: checking flake inputs: unsupported locked source on node "crane" |
| 7 | native eval: invalid virtual source path | 13 | 2 | srid/emanote `nix build` | invalid build input: flake package: invalid virtual source path while evaluating the binding at /nix/store/srld02wrki5ma9dhwidapfknz0h1z5f3-source/flake.nix:22:9 |
| 8 | native eval: checking flake inputs: flake node <name>: input <name> does not match its lock declaration | 11 | 2 | sdaqo/anipy-cli `nix build` | invalid build input: flake package: checking flake inputs: flake node "poetry2nix": input "nixpkgs" does not match its lock declaration |
| 9 | native eval: Nix expression exceeds evaluator limits | 10 | 3 | ghostty-org/ghostty `nix run .#wayland-cinnamon` | invalid build input: flake app: Nix expression exceeds evaluator limits while evaluating the binding at /nix/store/0ya4nbmac3fw13w4hmqyc41svdf7z352-source/lib/customisation.nix:314:7 |
| 10 | native eval: timeout after 15 min | 9 | 2 | NixOS/nixfmt `nix build` | exit 124: |
| 11 | native inputs: private build I/O: source NAR exceeds size limit | 8 | 3 | oven-sh/bun `nix develop` | private build I/O: source NAR exceeds size limit |
| 12 | native eval: unsupported Nix feature: import requires a relative path value | 7 | 1 | nix-community/dream2nix `nix develop` | invalid build input: flake dev shell: unsupported Nix feature: import requires a relative path value while evaluating the binding at /nix/store/wmhbrlihk4gx6lqr9dv4gf8f3kgqy0zg-source/dev-flake/flake-compat.nix:232:11 |
| 13 | native online realize: builder failed with exit status: N | 6 | 6 | haskell/haskell-language-server `nix build .#docs` | builder failed with exit status: 2 |
| 14 | native online realize: private build I/O: <path>: <path>: store reference in an unsupported binary format | 6 | 6 | oxalica/rust-overlay `nix build` | private build I/O: ~/.cache/rf/24s0/on/s/nvqlhhcmmad83s14w869vipbr5g1g1pn-libsecret-0.21.6: ~/.cache/rf/24s0/on/s/nvqlhhcmmad83s14w869vipbr5g1g1pn-libsecret-0.21.6/lib/girepository-1.0/Secret-1.typelib: store reference in an unsupported bin |
| 15 | native eval: unsupported Nix feature: invalid or unsupported output hash | 5 | 2 | jetify-com/devbox `nix build` | invalid build input: flake package: unsupported Nix feature: invalid or unsupported output hash while evaluating the binding at /nix/store/vgmdc5mrvn9byp027m0pyj4rixgciw5r-source/lib/customisation.nix:423:11 |
| 16 | native eval: checking flake inputs: flake node <name>: checking flake declarations: unsupported Nix feature: nixConfig setting | 4 | 1 | nix-community/cache-nix-action `nix develop` | invalid build input: flake dev shell: checking flake inputs: flake node "root": checking flake declarations: unsupported Nix feature: nixConfig setting |
| 17 | native eval: unsupported Nix feature: match regular expression | 4 | 1 | flox/flox `nix develop .#crate2nix` | invalid build input: flake dev shell: unsupported Nix feature: match regular expression while evaluating the binding at /nix/store/fvb3fhm8c193i6692v5223bxpa5w2nv7-source/lib/sources.nix:409:7 |
| 18 | native eval: unsupported Nix feature: pathExists on a store path string | 4 | 1 | NixOS/nix `nix develop` | invalid build input: flake dev shell: unsupported Nix feature: pathExists on a store path string while evaluating the binding at /nix/store/9kzzxscf8q3by8484xmy0i1c9d23fr79-source/doc/manual/package.nix:145:13 |
| 19 | native online plan: unsupported derivation: <store-path> is not in the binary cache: <hash>-sys_v0.N.drv: public Go proxy fetch requires host approval | 3 | 3 | nix-community/gomod2nix `nix develop` | unsupported derivation: /nix/store/6sp9wj0bi8mllvwwl31fifrrdsx8vfvi-sys_v0.14.0.drv is not in the binary cache: 6sp9wj0bi8mllvwwl31fifrrdsx8vfvi-sys_v0.14.0.drv: public Go proxy fetch requires host approval |
| 20 | native eval: checking flake inputs: flake node <name>: checking flake declarations: unsupported Nix feature: unquoted URI | 3 | 1 | mitchellh/libxev `nix build` | invalid build input: flake package: checking flake inputs: flake node "root": checking flake declarations: unsupported Nix feature: unquoted URI |
| 21 | native eval: missing attribute <name> | 3 | 1 | mitchellh/zig-overlay `nix build .#0.10.0` | invalid build input: flake package: missing attribute "packages.x86_64-linux.0.10.0 or legacyPackages.x86_64-linux.0.10.0 or 0.10.0" |
| 22 | native online realize: invalid private output: <path> | 2 | 2 | numtide/devshell `nix build` | invalid private output: ~/.cache/rf/19s0/on/b/12a27cce8ebe483d39d6d68c495c9f2e801286f7dc21dbdbbcf30f99fcb3369a/47q5pfw79fc1qkbs59mscfym7kgxhh07-devshell |
| 23 | native eval: fetching git+https://gitlab.com/gabmus/tree-sitter-blueprint?rev=<hash>: fetching https://gitlab.com/gabmus/tree-sitter-blueprint/git-upload | 2 | 1 | helix-editor/helix `nix build` | invalid build input: flake package: fetching git+https://gitlab.com/gabmus/tree-sitter-blueprint?rev=355ef84ef8a958ac822117b652cf4d49bac16c79: fetching https://gitlab.com/gabmus/tree-sitter-blueprint/git-upload-pack: curl https://gitlab.com |
| 24 | native eval: unsupported Nix feature: JSON float formatting | 2 | 1 | nix-community/nixvim `nix build .#docs` | invalid build input: flake package: unsupported Nix feature: JSON float formatting while evaluating the binding at /nix/store/mg8lglsyag6qik6lpcdqv7y9llc5ppj8-source/lib/options.nix:589:11 |
| 25 | native eval: unsupported Nix feature: non-UTF-N substring | 1 | 1 | nix-community/disko `nix build .#disko-doc` | invalid build input: flake package: unsupported Nix feature: non-UTF-8 substring while evaluating the binding at /nix/store/y5hl3ck4w4slkh1r9bcy3rkazs79m5kb-source/lib/types/bcachefs_filesystem.nix:104:17 |
| 26 | native eval: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-source.drv: mirror:// URLs need mirrorsListF | 1 | 1 | haskell/haskell-language-server `nix develop .#debug-shell-ghc914` | unsupported derivation: /nix/store/iv55yqkh9kdi9d6ffar1lbpbv2r5cv5k-source.drv is not in the binary cache: fixed-output derivation iv55yqkh9kdi9d6ffar1lbpbv2r5cv5k-source.drv: mirror:// URLs need mirrorsListFile among the sources |
| 27 | native online develop-local: exit status: N: /bin/sh: line N: git: command not found | 1 | 1 | cachix/git-hooks.nix `nix develop` | exit status: 127: /bin/sh: line 1: git: command not found |
| 28 | native online plan: binary cache: private store <store-path>: unsupported NAR root | 1 | 1 | eza-community/eza `nix develop` | binary cache: private store /nix/store/1989j2pqwv1qkmxrq9fr89f706g5a5jh-chromium-145.0.7632.75-sandbox: unsupported NAR root |
| 29 | native online plan: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-pflag_v1.N.drv: unsupported fetcher without  | 1 | 1 | elves/elvish `nix develop` | unsupported derivation: /nix/store/nzgqz38kfi17r1svhgjixbwnc5khijxi-pflag_v1.0.5.drv is not in the binary cache: fixed-output derivation nzgqz38kfi17r1svhgjixbwnc5khijxi-pflag_v1.0.5.drv: unsupported fetcher without structured fetchurl attr |
| 30 | native online plan: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-pynixutil-N.N.tar.gz.drv: unsupported fetche | 1 | 1 | nix-community/poetry2nix `nix develop` | unsupported derivation: /nix/store/ynq75issjpasnxiylji5g1n55kz6qasc-pynixutil-0.5.0.tar.gz.drv is not in the binary cache: fixed-output derivation ynq75issjpasnxiylji5g1n55kz6qasc-pynixutil-0.5.0.tar.gz.drv: unsupported fetcher without stru |
| 31 | native online plan: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-version-go-modules.drv: unsupported fetcher  | 1 | 1 | a-h/templ `nix develop` | unsupported derivation: /nix/store/gyzpna9zdch4xpj03vzpsbfvi0709y4h-version-go-modules.drv is not in the binary cache: fixed-output derivation gyzpna9zdch4xpj03vzpsbfvi0709y4h-version-go-modules.drv: unsupported fetcher without structured f |
| 32 | native online plan: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-zig-x86_64-linux-N.N.tar.xz.drv: unsupported | 1 | 1 | Cloudef/zig2nix `nix develop` | unsupported derivation: /nix/store/l2lpr3kn2qfpsjywdarvwkm4cq556pxr-zig-x86_64-linux-0.17.1.tar.xz.drv is not in the binary cache: fixed-output derivation l2lpr3kn2qfpsjywdarvwkm4cq556pxr-zig-x86_64-linux-0.17.1.tar.xz.drv: unsupported fetc |
| 33 | native online plan: unsupported derivation: disallowedReferences | 1 | 1 | charmbracelet/gum `nix develop` | unsupported derivation: disallowedReferences |
| 34 | native online plan: unsupported derivation: disallowedRequisites | 1 | 1 | nix-community/nixd `nix develop` | unsupported derivation: disallowedRequisites |
| 35 | native online plan: unsupported derivation: expected one output named out | 1 | 1 | nmattia/niv `nix develop` | unsupported derivation: expected one output named out |
| 36 | native online plan: unsupported derivation: source <store-path> of <store-path> is not in the binary cache | 1 | 1 | mrcjkb/rustaceanvim `nix develop` | unsupported derivation: source /nix/store/mkiiyqp1mn99z57ga7bgwzxf4lgwv7pf-source of /nix/store/7gl8i7yz12c43cxrwclhp7krwcpxxfsw-vimcats-1.2.0.drv is not in the binary cache |
| 37 | native online plan: unsupported derivation: structured development shell attributes | 1 | 1 | Mic92/nix-fast-build `nix develop` | unsupported derivation: structured development shell attributes |
| 38 | native online realize: binary cache: private store <store-path>: unsupported NAR root | 1 | 1 | NixOS/nixos-search `nix build` | binary cache: private store /nix/store/6z3j2rhzp6w5s9sylmgzk2ccys5kg9m7-replace-workspace-values: unsupported NAR root |
| 39 | native online realize: private build I/O: <path>: <path>: linked __pycache__ directory | 1 | 1 | nix-community/poetry2nix `nix build` | private build I/O: ~/.cache/rf/15s0/on/s/0ml5zp9j2rqkj0p5sh8wwid7p081i4j2-python3-3.12.6-env: ~/.cache/rf/15s0/on/s/0ml5zp9j2rqkj0p5sh8wwid7p081i4j2-python3-3.12.6-env/lib/python3.12/__pycache__: linked __pycache__ directory |
| 40 | native online realize: unsupported derivation: <store-path> is not in the binary cache: <hash>-go-isatty_v0.N.drv: public Go proxy fetch requires host approval | 1 | 1 | direnv/direnv `nix build` | unsupported derivation: /nix/store/61s2szndsndk4cnakb9jk3wc5hrqmsah-go-isatty_v0.0.24.drv is not in the binary cache: 61s2szndsndk4cnakb9jk3wc5hrqmsah-go-isatty_v0.0.24.drv: public Go proxy fetch requires host approval |
| 41 | native online realize: unsupported derivation: <store-path> is not in the binary cache: <hash>-sys_v0.N.drv: public Go proxy fetch requires host approval | 1 | 1 | nix-community/gomod2nix `nix build` | unsupported derivation: /nix/store/6sp9wj0bi8mllvwwl31fifrrdsx8vfvi-sys_v0.14.0.drv is not in the binary cache: 6sp9wj0bi8mllvwwl31fifrrdsx8vfvi-sys_v0.14.0.drv: public Go proxy fetch requires host approval |
| 42 | native online realize: unsupported derivation: <store-path> is not in the binary cache: <hash>-term_v0.N.drv: public Go proxy fetch requires host approval | 1 | 1 | yorukot/superfile `nix build` | unsupported derivation: /nix/store/r21pwx94h36g35wq8vwnyfhmk8sc0861-term_v0.2.2.drv is not in the binary cache: r21pwx94h36g35wq8vwnyfhmk8sc0861-term_v0.2.2.drv: public Go proxy fetch requires host approval |
| 43 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-cloverage-9b8f3a4.drv: unsupported fetcher w | 1 | 1 | jlesquembre/clj-nix `nix build .#babashka` | unsupported derivation: /nix/store/q5a1898zg7gsay31c75j3iy1syfqjcgl-cloverage-9b8f3a4.drv is not in the binary cache: fixed-output derivation q5a1898zg7gsay31c75j3iy1syfqjcgl-cloverage-9b8f3a4.drv: unsupported fetcher without fetchurl's url |
| 44 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-gum-N.N-go-modules.drv: unsupported fetcher  | 1 | 1 | charmbracelet/gum `nix build` | unsupported derivation: /nix/store/hiqlpgl0ypgrhqixrilgds3c0flag9l2-gum-0.15.2-go-modules.drv is not in the binary cache: fixed-output derivation hiqlpgl0ypgrhqixrilgds3c0flag9l2-gum-0.15.2-go-modules.drv: unsupported fetcher without struct |
| 45 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-nix-search-v0.N--go-modules.drv: unsupported | 1 | 1 | peterldowns/nix-search-cli `nix build` | unsupported derivation: /nix/store/2abhcscra5d8kkk11hs9az028zz6s37l-nix-search-v0.3--go-modules.drv is not in the binary cache: fixed-output derivation 2abhcscra5d8kkk11hs9az028zz6s37l-nix-search-v0.3--go-modules.drv: unsupported fetcher wi |
| 46 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-tailscale-go-modules.drv: unsupported fetche | 1 | 1 | tailscale/tailscale `nix build` | unsupported derivation: /nix/store/qm672xsgakxb9770jnlrk4rx1adcdgaq-tailscale-go-modules.drv is not in the binary cache: fixed-output derivation qm672xsgakxb9770jnlrk4rx1adcdgaq-tailscale-go-modules.drv: unsupported fetcher without structur |
| 47 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-toml_v1.N.drv: unsupported fetcher without s | 1 | 1 | elves/elvish `nix build` | unsupported derivation: /nix/store/lg6wnscmi0jny0nrwkshxs91zl307icn-toml_v1.4.0.drv is not in the binary cache: fixed-output derivation lg6wnscmi0jny0nrwkshxs91zl307icn-toml_v1.4.0.drv: unsupported fetcher without structured fetchurl attrib |
| 48 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-zig-linux-x86_64-N.N.tar.xz.drv: unsupported | 1 | 1 | Cloudef/zig2nix `nix build .#zig-0_10_0` | unsupported derivation: /nix/store/ci3ddxhpfzl1slqh7axyk3yir2s94mi5-zig-linux-x86_64-0.10.0.tar.xz.drv is not in the binary cache: fixed-output derivation ci3ddxhpfzl1slqh7axyk3yir2s94mi5-zig-linux-x86_64-0.10.0.tar.xz.drv: unsupported fetc |
| 49 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-zig-x86_64-linux-N.N.tar.xz.drv: unsupported | 1 | 1 | Cloudef/zig2nix `nix run` | unsupported derivation: /nix/store/l2lpr3kn2qfpsjywdarvwkm4cq556pxr-zig-x86_64-linux-0.17.1.tar.xz.drv is not in the binary cache: fixed-output derivation l2lpr3kn2qfpsjywdarvwkm4cq556pxr-zig-x86_64-linux-0.17.1.tar.xz.drv: unsupported fetc |
| 50 | native online realize: unsupported derivation: source <store-path> of <store-path> is not in the binary cache | 1 | 1 | maralorn/nix-output-monitor `nix build` | unsupported derivation: source /nix/store/1qyxd2bb309c96blvcr7xzbk8y5dn9la-build-fail.drv of /nix/store/idh2rm5mqnxg5faikaflc7mzaskyk86w-nix-output-monitor-2.2.0.drv is not in the binary cache |

Official Nix fails as well on 22 selections, which are not counted above: attribute 'currentTime' missing (4); attribute '<attribute>' does not exist (3); Failed assertions: (2); attribute 'riscv64' missing (2); function 'anonymous lambda' called with unexpected argument 'default-groups' (2); Cannot build '<store-path>'. (1); Failed to open archive (Unrecognized archive format) (1); devenv was not able to determine the current directory. (1); expected flake output attribute '<attribute>' to be a derivation or path but found a function: «lambda @ /project/extra-pkgs/bbenv/lib/bbenv (1); expected flake output attribute '<attribute>' to be a derivation or path but found a set: { __functionArgs = «thunk»; __functor = «thunk»; o (1); expected flake output attribute '<attribute>' to be a derivation or path but found a set: { all = «thunk»; cargo-config = «thunk»; cargo-wil (1); info: Usage: zig [command] [options] (1); unrecognised flag '--version' (1); usage: nix-fast-build [-h] [--nix NIX] [--nix-eval-jobs NIX_EVAL_JOBS] (1).

Official Nix failed to realize 4 selections where the native side had no failure (it may not have realized them), also not counted above: nix realize smoke: bwrap: execvp <store-path>: No such file or directory (2); nix realize cold: Cannot build '<store-path>'. (1); nix realize cold: home directory "/homeless-shelter" exists; please remove it to assure purity of builds without sandboxing (1).

## Regression cases

Every derivation mismatch, recorded in [regressions.tsv](regressions.tsv). `report` fails when a fixed case mismatches again.

None: every selection both sides evaluate has identical derivations.

## Projects

Eval: selections that evaluate, native/Nix. Match: identical `.drv` closures. Works: realized selections whose build, app or shell worked with its smoke command, native/Nix. Times are medians over selections both sides realized, in seconds; peak memory and disk in MiB. Hits/builds count cache hits and local builds in the cold run.

| # | Project | Eco | Style | Sel | Eval N/X | Match | Works N/X | Cold N/X | Warm N/X | Peak N/X | Disk N/X | Hits/builds N | Hits/builds X | First stop |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 01 | numtide/flake-utils | nix | plain | 0 | 0/0 | 0/0 | 0/0 of 0 | –/– | –/– | –/– | –/– | – | – |  |
| 02 | nix-community/nix-direnv | nix | flake-parts | 5 | 5/5 | 5/5 | 2/2 of 2 | 299/3.1 | 14.8/1.2 | 324/299 | 826/1154 | 32/15 | 251/16 |  |
| 03 | oxalica/nil | rust | plain | 4 | 4/4 | 4/4 | 2/2 of 2 | 1508/231 | 21.8/1.6 | 569/483 | 3416/3820 | 394/111 | 699/112 |  |
| 04 | zigtools/zls | zig | plain | 3 | 3/3 | 3/3 | 2/2 of 2 | 373/87.7 | 110/0.8 | 266/1188 | 1068/1085 | 10/5 | 76/6 |  |
| 05 | cachix/cachix | haskell | devenv | 5 | 3/3 | 3/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: Failed assertions: |
| 06 | numtide/treefmt-nix | nix | plain | 0 | 0/0 | 0/0 | 0/0 of 0 | –/– | –/– | –/– | –/– | – | – |  |
| 07 | helix-editor/helix | rust | rust-overlay | 3 | 1/3 | 1/3 | 1/1 of 2 | –/61.7 | –/2.3 | 418/392 | 4675/5180 | 27/11 | 169/12 | native eval: fetching git+https://gitlab.com/gabmus/tree-sitter-blueprint?rev=<h |
| 08 | pyproject-nix/uv2nix | python | pyproject-nix | 4 | 4/4 | 4/4 | 2/2 of 2 | 458/6.4 | 3.5/1.8 | 312/260 | 1045/1553 | 29/7 | 349/8 |  |
| 09 | nix-community/gomod2nix | go | flake-utils | 2 | 2/2 | 2/2 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 10 | hercules-ci/flake-parts | nix | plain | 1 | 1/1 | 1/1 | 1/1 of 1 | –/27.1 | –/2.0 | 830/898 | 1486/1510 | 21/2 | 172/4 |  |
| 11 | nix-community/nixd | cpp | flake-parts | 8 | 8/8 | 8/8 | 1/2 of 2 | 1568/272 | 13.3/0.8 | 267/773 | 2278/2461 | 16/3 | 144/3 | native online plan: unsupported derivation: disallowedRequisites |
| 12 | ghostty-org/ghostty | zig | zig-overlay,zon2nix | 8 | 6/8 | 6/8 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native online: timeout after 30 min |
| 13 | ipetkov/crane | rust | crane | 6 | 6/6 | 6/6 | 2/2 of 2 | 67.2/1.1 | 2.3/0.6 | 436/280 | 374/380 | 17/3 | 155/4 |  |
| 14 | cachix/git-hooks.nix | nix | plain | 5 | 5/5 | 5/5 | 1/1 of 2 | 343/1.7 | 70.6/1.2 | 389/381 | 1104/864 | 1/0 | 65/0 | native online develop-local: exit status: N: /bin/sh: line N: git: command not f |
| 15 | nix-community/poetry2nix | python | flake-utils | 6 | 6/6 | 6/6 | 0/1 of 3 | –/– | –/– | –/– | –/– | – | – | native online realize: private build I/O: <path>: <path>: linked __pycache__ dir |
| 16 | jj-vcs/jj | rust | rust-overlay,flake-utils | 3 | 3/3 | 3/3 | 1/1 of 2 | –/69.0 | –/1.3 | 460/409 | 4951/5414 | 37/12 | 208/13 | native online: timeout after 30 min |
| 17 | maralorn/nix-output-monitor | haskell | flake-utils | 3 | 3/3 | 3/3 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: source <store-path> of <store-pat |
| 18 | Mic92/sops-nix | nix | plain | 7 | 7/7 | 7/7 | 1/2 of 2 | 271/11.2 | 37.0/3.1 | 347/308 | 910/1048 | 7/1 | 108/1 | native online: timeout after 30 min |
| 19 | numtide/devshell | nix | plain | 4 | 3/4 | 3/4 | 1/1 of 2 | –/3.5 | –/0.5 | 178/209 | 845/1291 | 19/6 | 122/8 | native online realize: invalid private output: <path> |
| 20 | hyprwm/Hyprland | cpp | plain | 5 | 5/5 | 5/5 | 1/1 of 2 | –/163 | –/4.9 | 520/805 | 5073/5656 | 71/13 | 425/14 | native online: timeout after 30 min |
| 21 | NixOS/nixfmt | haskell | plain | 4 | 0/4 | 0/4 | 0/2 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: timeout after 15 min |
| 22 | cachix/devenv | nix | rust-overlay,flake-parts,crate2nix | 5 | 0/5 | 0/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: timeout after 15 min |
| 23 | nix-community/nixvim | nix | flake-parts | 5 | 3/5 | 3/5 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: JSON float formatting |
| 24 | oxalica/rust-overlay | rust | plain | 5 | 5/5 | 5/5 | 1/2 of 2 | –/42.4 | –/2.8 | 1687/738 | 2248/2675 | 13/6 | 81/7 | native online realize: private build I/O: <path>: <path>: store reference in an  |
| 25 | haskell/haskell-language-server | haskell | flake-utils | 5 | 4/5 | 4/5 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native online: timeout after 30 min |
| 26 | nix-community/disko | nix | plain | 5 | 4/5 | 4/5 | 0/2 of 2 | –/– | –/– | –/– | –/– | – | – | native online: timeout after 30 min |
| 27 | nix-community/naersk | rust | fenix | 2 | 1/1 | 1/2 | 1/1 of 1 | 462/7.8 | 3.9/1.7 | 486/357 | 2081/2552 | 10/18 | 109/18 | both eval: expected flake output attribute '<attribute>' to be a derivation or p |
| 28 | nix-community/fenix | rust | plain | 5 | 2/2 | 2/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: attribute '<attribute>' does not exist |
| 29 | zed-industries/zed | rust | crane,rust-overlay,flake-parts | 4 | 0/4 | 0/4 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: Nix expression exceeds evaluator limits |
| 30 | sxyazi/yazi | rust | rust-overlay,flake-utils | 4 | 0/4 | 0/4 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported builtin |
| 31 | eza-community/eza | rust | naersk,rust-overlay,flake-utils | 5 | 5/5 | 5/5 | 0/2 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: builder failed with exit status: N |
| 32 | atuinsh/atuin | rust | crane,fenix,flake-parts | 3 | 0/3 | 0/3 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: expected an archive path |
| 33 | nushell/nushell | rust | rust-overlay | 7 | 3/7 | 3/7 | 1/1 of 2 | –/61.3 | –/1.0 | 346/391 | 4455/4915 | 25/9 | 115/10 | native eval: unsupported builtin |
| 34 | DioxusLabs/dioxus | rust | crane,rust-overlay,flake-parts | 3 | 1/3 | 1/3 | 1/1 of 2 | –/45.5 | –/1.7 | 452/391 | 3436/4355 | 22/9 | 324/10 | native eval: unsupported Nix feature: expected an archive path |
| 35 | lldap/lldap | rust | crane,rust-overlay,flake-utils | 4 | 2/4 | 2/4 | 1/2 of 3 | –/59.8 | –/1.9 | 361/402 | 4492/5015 | 26/12 | 211/13 | native eval: unsupported Nix feature: expected an archive path |
| 36 | nickel-lang/nickel | rust | crane,rust-overlay,flake-utils | 6 | 0/6 | 0/6 | 0/1 of 3 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: expected an archive path |
| 37 | topiary/topiary | rust | crane,rust-overlay | 7 | 1/7 | 1/7 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: expected an archive path |
| 38 | orhun/git-cliff | rust | rust-overlay,flake-utils | 4 | 4/4 | 4/4 | 2/2 of 2 | 1625/624 | 14.4/1.8 | 420/747 | 3217/4082 | 441/121 | 622/122 |  |
| 39 | casey/just | rust | flake-utils | 2 | 2/2 | 2/2 | 2/2 of 2 | 510/86.9 | 9.2/1.8 | 366/602 | 4120/3189 | 156/100 | 302/101 |  |
| 40 | niri-wm/niri | rust | plain | 4 | 1/4 | 1/4 | 1/2 of 2 | –/25.1 | –/1.3 | 507/257 | 9520/5278 | 23/0 | 403/1 | native eval: unsupported builtin |
| 41 | nix-community/comma | rust | naersk,flake-utils | 4 | 4/4 | 4/4 | 2/2 of 3 | 377/43.9 | 12.5/2.1 | 498/320 | 3808/2867 | 42/60 | 186/63 |  |
| 42 | flox/flox | rust | crane,fenix | 6 | 0/6 | 0/6 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: match regular expression |
| 43 | DeterminateSystems/flake-checker | rust | crane,fenix | 3 | 0/3 | 0/3 | 0/2 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: checking flake inputs: unsupported locked source on node <name> |
| 44 | NixOS/nix-index | rust | plain | 6 | 6/6 | 6/6 | 2/2 of 3 | 911/173 | 9.5/1.5 | 404/368 | 3679/2996 | 253/38 | 426/39 |  |
| 45 | nix-community/nh | rust | plain | 3 | 3/3 | 3/3 | 1/2 of 2 | –/31.6 | –/3.2 | 436/218 | 8534/4802 | 15/0 | 112/1 | native online realize: builder failed with exit status: N |
| 46 | nix-community/nurl | rust | plain | 2 | 2/2 | 2/2 | 2/1 of 2 | 951/154 | 59.0/2.6 | 394/373 | 2908/2322 | 205/38 | 380/39 | nix realize smoke: bwrap: execvp <store-path>: No such file or directory |
| 47 | serokell/deploy-rs | rust | flake-utils | 5 | 5/5 | 5/5 | 2/2 of 3 | 651/95.6 | 8.3/3.5 | 405/530 | 3311/2613 | 186/27 | 365/28 |  |
| 48 | tailscale/tailscale | go | plain | 3 | 3/3 | 3/3 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 49 | direnv/direnv | go | gomod2nix | 2 | 2/2 | 2/2 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 50 | jesseduffield/lazygit | go | flake-parts | 3 | 0/3 | 0/3 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: checking flake inputs: unsupported locked source on node <name> |
| 51 | charmbracelet/gum | go | flake-utils | 2 | 2/2 | 2/2 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 52 | jetify-com/devbox | go | flake-utils | 2 | 0/2 | 0/2 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: invalid or unsupported output hash |
| 53 | numtide/treefmt | go | blueprint | 5 | 0/5 | 0/5 | 0/2 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: expected an archive path |
| 54 | peterldowns/nix-search-cli | go | flake-utils | 5 | 5/5 | 5/5 | 1/1 of 3 | –/3.4 | –/0.8 | 172/181 | 1992/1457 | 11/0 | 61/1 | native online realize: unsupported derivation: <store-path> is not in the binary |
| 55 | elves/elvish | go | gomod2nix | 3 | 3/3 | 3/3 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 56 | yorukot/superfile | go | gomod2nix,flake-utils | 5 | 5/5 | 5/5 | 0/1 of 3 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 57 | a-h/templ | go | plain | 5 | 1/5 | 1/5 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: split regular expression |
| 58 | Mic92/nixpkgs-review | python | flake-parts | 4 | 4/4 | 4/4 | 1/2 of 2 | –/11.8 | –/1.8 | 335/326 | 1267/1792 | 33/1 | 224/3 | native online: timeout after 30 min |
| 59 | Mic92/nix-fast-build | python | flake-parts | 3 | 3/3 | 3/3 | 0/1 of 2 | 424/5.9 | 48.1/0.7 | 234/162 | 1436/1269 | 21/1 | 134/1 | native smoke (Nix too): usage: nix-fast-build [-h] [--nix NIX] [--nix-eval-jobs  |
| 60 | nix-community/vulnix | python | flake-parts | 3 | 3/3 | 3/3 | 1/1 of 2 | –/4.4 | –/2.9 | 333/300 | 1720/1352 | 15/0 | 177/1 | native online realize: private build I/O: <path>: <path>: store reference in an  |
| 61 | element-hq/synapse | python | rust-overlay,devenv | 1 | 0/0 | 0/1 | 0/0 of 1 | –/– | –/– | –/– | –/– | – | – | both eval: devenv was not able to determine the current directory. |
| 62 | amperser/proselint | python | uv2nix,pyproject-nix | 8 | 8/8 | 8/8 | 2/1 of 3 | 376/5.6 | 43.8/0.8 | 197/168 | 1014/1082 | 18/14 | 84/14 | nix realize cold: home directory "/homeless-shelter" exists; please remove it to |
| 63 | sshuttle/sshuttle | python | uv2nix,flake-utils,pyproject-nix | 3 | 1/1 | 1/3 | 1/1 of 2 | –/1.8 | –/0.8 | 241/208 | 1106/1050 | 4/0 | 55/1 | both eval: function 'anonymous lambda' called with unexpected argument 'default- |
| 64 | kainctl/isd | python | uv2nix,pyproject-nix | 5 | 1/5 | 1/5 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: split regular expression |
| 65 | laixintao/flameshow | python | poetry2nix,flake-utils | 3 | 0/1 | 0/3 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: attribute 'riscv64' missing |
| 66 | sdaqo/anipy-cli | python | poetry2nix | 3 | 0/3 | 0/3 | 0/2 of 3 | –/– | –/– | –/– | –/– | – | – | native eval: checking flake inputs: flake node <name>: input <name> does not mat |
| 67 | pyproject-nix/build-system-pkgs | python | uv2nix,pyproject-nix | 1 | 1/1 | 1/1 | 1/1 of 1 | –/5.6 | –/2.1 | 384/365 | 1048/1570 | 6/1 | 201/2 |  |
| 68 | Effect-TS/effect | node | plain | 1 | 1/1 | 1/1 | 1/1 of 1 | –/8.9 | –/1.6 | 588/231 | 5610/3316 | 11/0 | 110/2 |  |
| 69 | oven-sh/bun | node | flake-utils | 1 | 0/1 | 0/1 | 0/1 of 1 | –/– | –/– | –/– | –/– | – | – | native inputs: private build I/O: source NAR exceeds size limit |
| 70 | nix-community/cache-nix-action | node | devshell,flake-parts | 4 | 0/4 | 0/4 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: checking flake inputs: flake node <name>: checking flake declaratio |
| 71 | numtide/llm-agents.nix | node | flake-parts,bun2nix | 5 | 1/5 | 1/5 | 1/2 of 2 | –/17.9 | –/1.6 | 378/391 | 1444/1966 | 49/5 | 270/7 | native eval: unsupported Nix feature: split regular expression |
| 72 | gitbutlerapp/gitbutler | node | rust-overlay,flake-utils | 1 | 1/1 | 1/1 | 0/1 of 1 | –/– | –/– | –/– | –/– | – | – | native online: timeout after 30 min |
| 73 | tree-sitter/tree-sitter | c | plain | 8 | 8/8 | 8/8 | 0/1 of 3 | –/– | –/– | –/– | –/– | – | – | native online realize: builder failed with exit status: N |
| 74 | NixOS/nixos-homepage | node | flake-parts | 5 | 0/5 | 0/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native inputs: invalid build input: source node <name>: source archive exceeds e |
| 75 | jgm/pandoc | haskell | haskell-flake,flake-parts | 6 | 0/5 | 0/6 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native inputs: invalid build input: source node <name>: source archive exceeds e |
| 76 | PostgREST/postgrest | haskell | plain | 5 | 0/5 | 0/5 | 0/0 of 3 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: split regular expression |
| 77 | hercules-ci/arion | haskell | haskell-flake,flake-parts | 7 | 0/7 | 0/7 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported builtin |
| 78 | srid/emanote | haskell | haskell-flake,flake-parts | 8 | 0/8 | 0/8 | 0/2 of 3 | –/– | –/– | –/– | –/– | – | – | native eval: invalid virtual source path |
| 79 | srid/haskell-template | haskell | haskell-flake,flake-parts | 5 | 0/5 | 0/5 | 0/2 of 3 | –/– | –/– | –/– | –/– | – | – | native eval: invalid virtual source path |
| 80 | tweag/ormolu | haskell | haskell.nix,flake-utils | 7 | 0/6 | 0/7 | 0/0 of 3 | –/– | –/– | –/– | –/– | – | – | native inputs: invalid build input: source node <name>: source archive exceeds e |
| 81 | simplex-chat/simplex-chat | haskell | haskell.nix,flake-utils | 4 | 0/4 | 0/4 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native inputs: private build I/O: source NAR exceeds size limit |
| 82 | nmattia/niv | haskell | flake-utils | 5 | 5/5 | 5/5 | 0/2 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: private build I/O: <path>: <path>: store reference in an  |
| 83 | mitchellh/libxev | zig | flake-utils,zig-overlay | 3 | 0/3 | 0/3 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: checking flake inputs: flake node <name>: checking flake declaratio |
| 84 | mitchellh/zig-overlay | zig | plain | 7 | 4/7 | 4/7 | 1/1 of 3 | 246/7.0 | 110/0.5 | 228/362 | 1299/1084 | 9/1 | 136/2 | native eval: missing attribute <name> |
| 85 | rockorager/libvaxis | zig | plain | 1 | 0/1 | 0/1 | 0/1 of 1 | –/– | –/– | –/– | –/– | – | – | native eval: checking flake inputs: unsupported locked source on node <name> |
| 86 | natecraddock/zf | zig | plain | 1 | 0/1 | 0/1 | 0/1 of 1 | –/– | –/– | –/– | –/– | – | – | native eval: checking flake inputs: unsupported locked source on node <name> |
| 87 | Cloudef/zig2nix | zig | flake-utils | 10 | 10/10 | 10/10 | 0/0 of 3 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 88 | NixOS/nix | cpp | flake-parts | 9 | 5/9 | 5/9 | 1/1 of 2 | 50.9/1.8 | 10.2/1.7 | 560/573 | 342/1267 | 1/0 | 58/0 | native eval: unsupported Nix feature: pathExists on a store path string |
| 89 | NixOS/patchelf | cpp | flake-parts | 7 | 7/7 | 7/7 | 2/2 of 2 | 30.1/9.2 | 6.2/1.9 | 364/342 | 1442/1832 | 32/6 | 182/7 |  |
| 90 | Alexays/Waybar | cpp | plain | 3 | 3/3 | 3/3 | 1/1 of 2 | –/9.7 | –/1.6 | 427/358 | 6414/3728 | 41/0 | 476/1 | native online realize: builder failed with exit status: N |
| 91 | hyprwm/hyprlock | cpp | plain | 3 | 3/3 | 3/3 | 1/2 of 2 | –/54.4 | –/2.3 | 246/396 | 1045/1563 | 28/4 | 210/5 | native online realize: private build I/O: <path>: <path>: store reference in an  |
| 92 | hyprwm/hyprpaper | cpp | plain | 4 | 4/4 | 4/4 | 1/2 of 2 | –/126 | –/1.5 | 256/805 | 1107/1632 | 41/7 | 247/8 | native online realize: private build I/O: <path>: <path>: store reference in an  |
| 93 | NixOS/nix-eval-jobs | cpp | plain | 5 | 0/5 | 0/5 | 0/2 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: checking flake inputs: unsupported locked source on node <name> |
| 94 | nix-community/nixGL | cpp | flake-utils | 5 | 1/1 | 1/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: attribute 'currentTime' missing |
| 95 | ocaml/dune | ocaml | plain | 8 | 2/8 | 2/8 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: Nix expression exceeds evaluator limits |
| 96 | ocaml/ocaml-lsp | ocaml | flake-utils | 8 | 0/8 | 0/8 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: checking flake inputs: flake node <name>: input <name> does not mat |
| 97 | leanprover/lean4 | lean | plain | 3 | 0/3 | 0/3 | 0/1 of 1 | –/– | –/– | –/– | –/– | – | – | native inputs: private build I/O: source NAR exceeds size limit |
| 98 | jlesquembre/clj-nix | clojure | devshell | 4 | 2/2 | 2/4 | 1/1 of 2 | –/7.9 | –/1.6 | 658/328 | 2269/2766 | 17/15 | 177/17 | native online realize: unsupported derivation: <store-path> is not in the binary |
| 99 | typelevel/typelevel-nix | scala | devshell,flake-utils | 3 | 3/3 | 3/3 | 1/0 of 2 | –/– | –/– | –/– | –/– | – | – | nix realize cold: Cannot build '<store-path>'. |
| 100 | tadfisher/android-nixpkgs | android | devshell,flake-utils | 4 | 1/4 | 1/4 | 0/1 of 1 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: invalid or unsupported output hash |
| 101 | mrcjkb/rustaceanvim | lua | flake-parts | 7 | 7/7 | 7/7 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: builder failed with exit status: N |
| 102 | lumen-oss/lux | lua | crane,flake-parts | 8 | 4/8 | 4/8 | 1/2 of 2 | –/7.3 | –/1.4 | 623/499 | 2973/3506 | 49/3 | 194/4 | native eval: unsupported Nix feature: expected an archive path |
| 103 | nix-community/dream2nix | nix | pyproject-nix | 7 | 0/7 | 0/7 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: import requires a relative path value |
| 104 | numtide/blueprint | nix | plain | 2 | 2/2 | 2/2 | 1/1 of 1 | 597/13.3 | 2.9/1.0 | 237/227 | 416/835 | 6/1 | 95/1 |  |
| 105 | nix-community/nix-unit | nix | plain | 4 | 4/4 | 4/4 | 1/1 of 2 | 800/13.6 | 11.1/1.6 | 340/618 | 2192/2401 | 43/3 | 303/6 | native smoke (Nix too): unrecognised flag '--version' |
| 106 | NixOS/nixos-search | nix | flake-parts | 8 | 8/8 | 8/8 | 1/1 of 2 | –/9.0 | –/1.7 | 594/398 | 2789/3345 | 28/3 | 134/5 | native online realize: binary cache: private store <store-path>: unsupported NAR |

## Rerun

See README.md, "Scoreboard". In short, on Linux x86-64:

```sh
bin=$(bash $tool/prepare.sh "$data")
python3 -I $tool/scoreboard.py "$data" "$bin" enumerate --jobs 8
python3 -I $tool/scoreboard.py "$data" "$bin" compare --jobs 8
# --redo: realizations from another build of the tool are not kept.
python3 -I $tool/scoreboard.py "$data" "$bin" native --redo --jobs 8
python3 -I $tool/scoreboard.py "$data" "$bin" nix --jobs 8
python3 -I $tool/scoreboard.py "$data" "$bin" check
python3 -I $tool/scoreboard.py "$data" "$bin" report --record --revision $(git rev-parse --short HEAD) --output $tool/SCOREBOARD.md
```
