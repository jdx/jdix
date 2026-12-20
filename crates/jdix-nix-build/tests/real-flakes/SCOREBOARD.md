# Real-project scoreboard

Generated 2026-12-19 on linux-x86_64 for `x86_64-linux`: 106 projects, 465 selections from [selections.tsv](selections.tsv), official Nix 2.36.0, mise-pkg at 83d5e465. Bulk results stay in the data directory.

| Measure | Native | Nix |
|---|---|---|
| Selections that evaluate (of 465 Nix has) | 356 | 437 |
| Identical `.drv` closures | 356 (76%) | – |
| Identical output paths | 356 | – |
| Derivation mismatches | 0 | – |
| Realized selections that work, smoke included (of 213) | 86 | 126 (tried 200) |
| Warm offline runs with no network or host program use | 90 of 90 audited | network blocked by namespace |
| Audited runs that executed a host Nix binary | 0 of 90 | – |
| Median cold seconds, over the 86 selections both sides realized with comparable times (a shell's include its smoke command on both sides) | 43.9 | 11.6 |
| Median warm seconds, same selections | 6.2 | 1.2 |
| Median share of native cold time spent substituting (the plan step) | 67% | – |
| Checkouts unchanged at the final check | 106 of 106 | – |
| Host has `/nix` or `nix` on PATH | no | – |

Bucket counts by stage:

- native eval: 66
- native online realize: 54
- both eval: 28
- native online plan: 17
- native inputs: 15
- native online: 4
- native smoke (Nix too): 4
- nix realize smoke: 3
- nix realize cold: 3
- native online develop-local: 1
- nix realize prime: 1

## Failure buckets

Each selection stops at its first failure. Ranked by selections, then projects. The example error is exact, from the first project listed.

| # | Bucket | Selections | Projects | Example | Exact error |
|---|---|---|---|---|---|
| 1 | native eval: unsupported builtin | 14 | 4 | zed-industries/zed `nix build` | invalid build input: flake package: unsupported Nix feature: builtins.fetchGit of a tree with submodules while evaluating the binding at /nix/store/m0dpgchv5lkb294k4m1s7mm9c9rhsfkq-source/lib/downloadCargoPackageFromGit.nix:30:3 |
| 2 | native online realize: builder failed with exit status: N | 10 | 9 | cachix/cachix `nix build` | builder failed with exit status: 1 |
| 3 | native inputs: invalid build input: source node <name>: source archive exceeds entry limit | 10 | 2 | NixOS/nixos-homepage `nix build` | invalid build input: source node "nixpkgs_2": source archive exceeds entry limit |
| 4 | native eval: unsupported Nix feature: a generated import is also required by the build graph | 7 | 2 | nickel-lang/nickel `nix build` | invalid build input: flake package: unsupported Nix feature: a generated import is also required by the build graph |
| 5 | native eval: unsupported Nix feature: import requires a relative path value | 7 | 1 | nix-community/dream2nix `nix develop` | invalid build input: flake dev shell: unsupported Nix feature: import requires a relative path value while evaluating the binding at /nix/store/wmhbrlihk4gx6lqr9dv4gf8f3kgqy0zg-source/dev-flake/flake-compat.nix:232:11 |
| 6 | native online realize: private build I/O: <path>: <path>: store reference in an unsupported binary format | 6 | 6 | oxalica/rust-overlay `nix build` | private build I/O: ~/.cache/rf7d/24s0/on/s/nvqlhhcmmad83s14w869vipbr5g1g1pn-libsecret-0.21.6: ~/.cache/rf7d/24s0/on/s/nvqlhhcmmad83s14w869vipbr5g1g1pn-libsecret-0.21.6/lib/girepository-1.0/Secret-1.typelib: store reference in an unsupported |
| 7 | native eval: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-source.drv: mirror:// URLs need mirrorsListF | 6 | 2 | haskell/haskell-language-server `nix develop .#debug-shell-ghc914` | unsupported derivation: /nix/store/iv55yqkh9kdi9d6ffar1lbpbv2r5cv5k-source.drv is not in the binary cache: fixed-output derivation iv55yqkh9kdi9d6ffar1lbpbv2r5cv5k-source.drv: mirror:// URLs need mirrorsListFile among the sources |
| 8 | native inputs: private build I/O: source NAR exceeds size limit | 5 | 3 | oven-sh/bun `nix develop` | private build I/O: source NAR exceeds size limit |
| 9 | native eval: unsupported Nix feature: invalid or unsupported output hash | 5 | 2 | jetify-com/devbox `nix build` | invalid build input: flake package: unsupported Nix feature: invalid or unsupported output hash while evaluating the binding at /nix/store/vgmdc5mrvn9byp027m0pyj4rixgciw5r-source/lib/customisation.nix:423:11 |
| 10 | native online realize: binary cache: private store <store-path>: unsupported NAR root | 4 | 4 | sxyazi/yazi `nix build` | binary cache: private store /nix/store/3wiwqvg8ncrs84wx5iwm3hfpgjq3abc4-replace-workspace-values: unsupported NAR root |
| 11 | native online: timeout after 30 min | 4 | 4 | jj-vcs/jj `nix build` | exit 124: 74s] jj-cli::runner test_bookmark_command::test_bookmark_track_conflict PASS [ 1.628s] jj-cli::runner test_bookmark_command::test_bookmark_track_untrack PASS [ 0.311s] jj-cli::runner test_bookmark_command::test_bookmark_track_untr |
| 12 | native online realize: relocation failed | 4 | 3 | atuinsh/atuin `nix build` | output ~/.cache/rf7d/32s0/on/b/dfce638b23694fc7ec7e0d969862489b998e4b5372a407215ab93c8328b7c15c/g2ifw7kk4zkx3mf0vxzsh645bpyaf19v-atuin-deps-18.29.0 references /nix/store/5kf8f5xb1s3ag4h1xcg7w6rdqrvgbkss-vendor--deps, which relocation cannot |
| 13 | native eval: Nix expression exceeds evaluator limits | 4 | 2 | ghostty-org/ghostty `nix run .#wayland-gnome` | invalid build input: flake app: Nix expression exceeds evaluator limits while evaluating the binding at /nix/store/0ya4nbmac3fw13w4hmqyc41svdf7z352-source/pkgs/desktops/gnome/extensions/default.nix:10:3 |
| 14 | native eval: checking flake inputs: flake node <name>: checking flake declarations: unsupported Nix feature: nixConfig setting | 4 | 1 | nix-community/cache-nix-action `nix develop` | invalid build input: flake dev shell: checking flake inputs: flake node "root": checking flake declarations: unsupported Nix feature: nixConfig setting |
| 15 | native eval: import from derivation refused | 4 | 1 | srid/emanote `nix build` | unsupported derivation: import from derivation limit exceeded |
| 16 | native eval: unsupported Nix feature: pathExists on a store path string | 4 | 1 | NixOS/nix `nix develop` | invalid build input: flake dev shell: unsupported Nix feature: pathExists on a store path string while evaluating the binding at /nix/store/9kzzxscf8q3by8484xmy0i1c9d23fr79-source/doc/manual/package.nix:145:13 |
| 17 | native online plan: unsupported derivation: <store-path> is not in the binary cache: <hash>-sys_v0.N.drv: public Go proxy fetch requires host approval | 3 | 3 | nix-community/gomod2nix `nix develop` | unsupported derivation: /nix/store/6sp9wj0bi8mllvwwl31fifrrdsx8vfvi-sys_v0.14.0.drv is not in the binary cache: 6sp9wj0bi8mllvwwl31fifrrdsx8vfvi-sys_v0.14.0.drv: public Go proxy fetch requires host approval |
| 18 | native online realize: invalid private output: <path> | 3 | 3 | numtide/devshell `nix build` | invalid private output: ~/.cache/rf7d/19s0/on/b/e39b1a9052608c322615194ba0c9167b78d261f26b1ff4b73fa3332678ba5c45/47q5pfw79fc1qkbs59mscfym7kgxhh07-devshell |
| 19 | native online realize: private build I/O: <path>: <path>: linked __pycache__ directory | 3 | 2 | nix-community/poetry2nix `nix build` | private build I/O: ~/.cache/rf7d/15s0/on/s/0ml5zp9j2rqkj0p5sh8wwid7p081i4j2-python3-3.12.6-env: ~/.cache/rf7d/15s0/on/s/0ml5zp9j2rqkj0p5sh8wwid7p081i4j2-python3-3.12.6-env/lib/python3.12/__pycache__: linked __pycache__ directory |
| 20 | native eval: checking flake inputs: flake node <name>: checking flake declarations: unsupported Nix feature: unquoted URI | 3 | 1 | mitchellh/libxev `nix build` | invalid build input: flake package: checking flake inputs: flake node "root": checking flake declarations: unsupported Nix feature: unquoted URI |
| 21 | native eval: missing attribute <name> | 3 | 1 | mitchellh/zig-overlay `nix build .#0.10.0` | invalid build input: flake package: missing attribute "packages.x86_64-linux.0.10.0 or legacyPackages.x86_64-linux.0.10.0 or 0.10.0" |
| 22 | native online plan: binary cache: private store <store-path>: unsupported NAR root | 2 | 2 | eza-community/eza `nix develop` | binary cache: private store /nix/store/1989j2pqwv1qkmxrq9fr89f706g5a5jh-chromium-145.0.7632.75-sandbox: unsupported NAR root |
| 23 | native online plan: unsupported derivation: expected one output named out | 2 | 2 | sdaqo/anipy-cli `nix develop` | unsupported derivation: expected one output named out |
| 24 | native online realize: unsupported derivation: source <store-path> of <store-path> is not in the binary cache | 2 | 2 | maralorn/nix-output-monitor `nix build` | unsupported derivation: source /nix/store/1qyxd2bb309c96blvcr7xzbk8y5dn9la-build-fail.drv of /nix/store/idh2rm5mqnxg5faikaflc7mzaskyk86w-nix-output-monitor-2.2.0.drv is not in the binary cache |
| 25 | native eval: fetching git+https://gitlab.com/gabmus/tree-sitter-blueprint?rev=<hash>: fetching https://gitlab.com/gabmus/tree-sitter-blueprint/git-upload | 2 | 1 | helix-editor/helix `nix build` | invalid build input: flake package: fetching git+https://gitlab.com/gabmus/tree-sitter-blueprint?rev=355ef84ef8a958ac822117b652cf4d49bac16c79: fetching https://gitlab.com/gabmus/tree-sitter-blueprint/git-upload-pack: curl https://gitlab.com |
| 26 | native eval: unsupported Nix feature: JSON float formatting | 2 | 1 | nix-community/nixvim `nix build .#docs` | invalid build input: flake package: unsupported Nix feature: JSON float formatting while evaluating the binding at /nix/store/mg8lglsyag6qik6lpcdqv7y9llc5ppj8-source/lib/options.nix:589:11 |
| 27 | native online realize: unsupported derivation: <store-path> is not in the binary cache: <hash>-term_v0.N.drv: public Go proxy fetch requires host approval | 2 | 1 | yorukot/superfile `nix build` | unsupported derivation: /nix/store/r21pwx94h36g35wq8vwnyfhmk8sc0861-term_v0.2.2.drv is not in the binary cache: r21pwx94h36g35wq8vwnyfhmk8sc0861-term_v0.2.2.drv: public Go proxy fetch requires host approval |
| 28 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-levenshtein-N.N-cp313-cp313-manylinux_2_24_x | 2 | 1 | sdaqo/anipy-cli `nix build` | unsupported derivation: /nix/store/5rj6drsq9kgvg8klgpc2cispflz7dz1g-levenshtein-0.27.3-cp313-cp313-manylinux_2_24_x86_64.manylinux_2_28_x86_64.whl.drv is not in the binary cache: fixed-output derivation 5rj6drsq9kgvg8klgpc2cispflz7dz1g-leve |
| 29 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-nix-search-v0.N--go-modules.drv: unsupported | 2 | 1 | peterldowns/nix-search-cli `nix build` | unsupported derivation: /nix/store/2abhcscra5d8kkk11hs9az028zz6s37l-nix-search-v0.3--go-modules.drv is not in the binary cache: fixed-output derivation 2abhcscra5d8kkk11hs9az028zz6s37l-nix-search-v0.3--go-modules.drv: unsupported fetcher wi |
| 30 | native eval: unsupported Nix feature: non-UTF-N substring | 1 | 1 | nix-community/disko `nix build .#disko-doc` | invalid build input: flake package: unsupported Nix feature: non-UTF-8 substring while evaluating the binding at /nix/store/y5hl3ck4w4slkh1r9bcy3rkazs79m5kb-source/lib/types/bcachefs_filesystem.nix:104:17 |
| 31 | native online develop-local: exit status: N: /bin/sh: line N: git: command not found | 1 | 1 | cachix/git-hooks.nix `nix develop` | exit status: 127: /bin/sh: line 1: git: command not found |
| 32 | native online plan: binary cache: private store <store-path>: NAR tree exceeds limits | 1 | 1 | flox/flox `nix develop` | binary cache: private store /nix/store/bgqxv8zfvfq6p2845f6j80n13fk1y7bg-source: NAR tree exceeds limits |
| 33 | native online plan: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-nix-bindings-rust-bae083c.drv: unsupported f | 1 | 1 | cachix/devenv `nix develop` | unsupported derivation: /nix/store/g1ji4rfagg0yw802ys5cmzwmmwc3a115-nix-bindings-rust-bae083c.drv is not in the binary cache: fixed-output derivation g1ji4rfagg0yw802ys5cmzwmmwc3a115-nix-bindings-rust-bae083c.drv: unsupported fetcher withou |
| 34 | native online plan: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-pflag_v1.N.drv: unsupported fetcher without  | 1 | 1 | elves/elvish `nix develop` | unsupported derivation: /nix/store/nzgqz38kfi17r1svhgjixbwnc5khijxi-pflag_v1.0.5.drv is not in the binary cache: fixed-output derivation nzgqz38kfi17r1svhgjixbwnc5khijxi-pflag_v1.0.5.drv: unsupported fetcher without structured fetchurl attr |
| 35 | native online plan: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-pynixutil-N.N.tar.gz.drv: unsupported fetche | 1 | 1 | nix-community/poetry2nix `nix develop` | unsupported derivation: /nix/store/ynq75issjpasnxiylji5g1n55kz6qasc-pynixutil-0.5.0.tar.gz.drv is not in the binary cache: fixed-output derivation ynq75issjpasnxiylji5g1n55kz6qasc-pynixutil-0.5.0.tar.gz.drv: unsupported fetcher without stru |
| 36 | native online plan: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-version-go-modules.drv: unsupported fetcher  | 1 | 1 | a-h/templ `nix develop` | unsupported derivation: /nix/store/gyzpna9zdch4xpj03vzpsbfvi0709y4h-version-go-modules.drv is not in the binary cache: fixed-output derivation gyzpna9zdch4xpj03vzpsbfvi0709y4h-version-go-modules.drv: unsupported fetcher without structured f |
| 37 | native online plan: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-zig-x86_64-linux-N.N.tar.xz.drv: unsupported | 1 | 1 | Cloudef/zig2nix `nix develop` | unsupported derivation: /nix/store/l2lpr3kn2qfpsjywdarvwkm4cq556pxr-zig-x86_64-linux-0.17.1.tar.xz.drv is not in the binary cache: fixed-output derivation l2lpr3kn2qfpsjywdarvwkm4cq556pxr-zig-x86_64-linux-0.17.1.tar.xz.drv: unsupported fetc |
| 38 | native online plan: unsupported derivation: disallowedReferences | 1 | 1 | charmbracelet/gum `nix develop` | unsupported derivation: disallowedReferences |
| 39 | native online plan: unsupported derivation: disallowedRequisites | 1 | 1 | nix-community/nixd `nix develop` | unsupported derivation: disallowedRequisites |
| 40 | native online plan: unsupported derivation: source <store-path> of <store-path> is not in the binary cache | 1 | 1 | mrcjkb/rustaceanvim `nix develop` | unsupported derivation: source /nix/store/mkiiyqp1mn99z57ga7bgwzxf4lgwv7pf-source of /nix/store/7gl8i7yz12c43cxrwclhp7krwcpxxfsw-vimcats-1.2.0.drv is not in the binary cache |
| 41 | native online plan: unsupported derivation: structured development shell attributes | 1 | 1 | Mic92/nix-fast-build `nix develop` | unsupported derivation: structured development shell attributes |
| 42 | native online realize: binary cache: private store <store-path>: NAR tree exceeds limits | 1 | 1 | flox/flox `nix build` | binary cache: private store /nix/store/bgqxv8zfvfq6p2845f6j80n13fk1y7bg-source: NAR tree exceeds limits |
| 43 | native online realize: private build I/O: <path>: <path>: CPython bytecode does not match its source's hash | 1 | 1 | Mic92/nixpkgs-review `nix build` | private build I/O: ~/.cache/rf7d/58s0/on/s/ywd2y2hbddk18mj7hc9mq5iiz3qw790r-python3.14-argcomplete-3.7.2: ~/.cache/rf7d/58s0/on/s/ywd2y2hbddk18mj7hc9mq5iiz3qw790r-python3.14-argcomplete-3.7.2/lib/python3.14/site-packages/argcomplete/scripts |
| 44 | native online realize: private build I/O: <path>: invalid dependency symlink | 1 | 1 | nix-community/disko `nix build` | private build I/O: ~/.cache/rf7d/26s0/on/s/n33w496givjhnhbz9k4175n2cj6sqwaq-systemd-262.2: invalid dependency symlink |
| 45 | native online realize: unsupported derivation: <store-path> is not in the binary cache: <hash>-go-isatty_v0.N.drv: public Go proxy fetch requires host approval | 1 | 1 | direnv/direnv `nix build` | unsupported derivation: /nix/store/61s2szndsndk4cnakb9jk3wc5hrqmsah-go-isatty_v0.0.24.drv is not in the binary cache: 61s2szndsndk4cnakb9jk3wc5hrqmsah-go-isatty_v0.0.24.drv: public Go proxy fetch requires host approval |
| 46 | native online realize: unsupported derivation: <store-path> is not in the binary cache: <hash>-sys_v0.N.drv: public Go proxy fetch requires host approval | 1 | 1 | nix-community/gomod2nix `nix build` | unsupported derivation: /nix/store/6sp9wj0bi8mllvwwl31fifrrdsx8vfvi-sys_v0.14.0.drv is not in the binary cache: 6sp9wj0bi8mllvwwl31fifrrdsx8vfvi-sys_v0.14.0.drv: public Go proxy fetch requires host approval |
| 47 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-cloverage-9b8f3a4.drv: unsupported fetcher w | 1 | 1 | jlesquembre/clj-nix `nix build .#babashka` | unsupported derivation: /nix/store/q5a1898zg7gsay31c75j3iy1syfqjcgl-cloverage-9b8f3a4.drv is not in the binary cache: fixed-output derivation q5a1898zg7gsay31c75j3iy1syfqjcgl-cloverage-9b8f3a4.drv: unsupported fetcher without fetchurl's url |
| 48 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-gum-N.N-go-modules.drv: unsupported fetcher  | 1 | 1 | charmbracelet/gum `nix build` | unsupported derivation: /nix/store/hiqlpgl0ypgrhqixrilgds3c0flag9l2-gum-0.15.2-go-modules.drv is not in the binary cache: fixed-output derivation hiqlpgl0ypgrhqixrilgds3c0flag9l2-gum-0.15.2-go-modules.drv: unsupported fetcher without struct |
| 49 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-nix-bindings-rust-bae083c.drv: unsupported f | 1 | 1 | cachix/devenv `nix build` | unsupported derivation: /nix/store/g1ji4rfagg0yw802ys5cmzwmmwc3a115-nix-bindings-rust-bae083c.drv is not in the binary cache: fixed-output derivation g1ji4rfagg0yw802ys5cmzwmmwc3a115-nix-bindings-rust-bae083c.drv: unsupported fetcher withou |
| 50 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-source.drv: unsupported fetcher without fetc | 1 | 1 | ocaml/dune `nix build` | unsupported derivation: /nix/store/90z70b4c2mkziww0b4mfa6v3n9xsdq5p-source.drv is not in the binary cache: fixed-output derivation 90z70b4c2mkziww0b4mfa6v3n9xsdq5p-source.drv: unsupported fetcher without fetchurl's urls |
| 51 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-tailscale-go-modules.drv: unsupported fetche | 1 | 1 | tailscale/tailscale `nix build` | unsupported derivation: /nix/store/qm672xsgakxb9770jnlrk4rx1adcdgaq-tailscale-go-modules.drv is not in the binary cache: fixed-output derivation qm672xsgakxb9770jnlrk4rx1adcdgaq-tailscale-go-modules.drv: unsupported fetcher without structur |
| 52 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-templ-N.N-go-modules.drv: unsupported fetche | 1 | 1 | a-h/templ `nix build` | unsupported derivation: /nix/store/xpsvm71n5bzq2zqf6m0r23bzavip6pkz-templ-0.3.1123-go-modules.drv is not in the binary cache: fixed-output derivation xpsvm71n5bzq2zqf6m0r23bzavip6pkz-templ-0.3.1123-go-modules.drv: unsupported fetcher withou |
| 53 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-toml_v1.N.drv: unsupported fetcher without s | 1 | 1 | elves/elvish `nix build` | unsupported derivation: /nix/store/lg6wnscmi0jny0nrwkshxs91zl307icn-toml_v1.4.0.drv is not in the binary cache: fixed-output derivation lg6wnscmi0jny0nrwkshxs91zl307icn-toml_v1.4.0.drv: unsupported fetcher without structured fetchurl attrib |
| 54 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-tree-sitter-json.drv: unsupported fetcher wi | 1 | 1 | topiary/topiary `nix build` | unsupported derivation: /nix/store/i4ipgl5bjqy544gld0lmr8z0lqss9i4b-tree-sitter-json.drv is not in the binary cache: fixed-output derivation i4ipgl5bjqy544gld0lmr8z0lqss9i4b-tree-sitter-json.drv: unsupported fetcher without fetchurl's urls |
| 55 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-treefmt-c97ebc5-go-modules.drv: unsupported  | 1 | 1 | numtide/treefmt `nix build` | unsupported derivation: /nix/store/fnmkzs98m3zwbqzw38k359cksgy9hzxm-treefmt-c97ebc5-go-modules.drv is not in the binary cache: fixed-output derivation fnmkzs98m3zwbqzw38k359cksgy9hzxm-treefmt-c97ebc5-go-modules.drv: unsupported fetcher with |
| 56 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-zig-linux-x86_64-N.N.tar.xz.drv: unsupported | 1 | 1 | Cloudef/zig2nix `nix build .#zig-0_10_0` | unsupported derivation: /nix/store/ci3ddxhpfzl1slqh7axyk3yir2s94mi5-zig-linux-x86_64-0.10.0.tar.xz.drv is not in the binary cache: fixed-output derivation ci3ddxhpfzl1slqh7axyk3yir2s94mi5-zig-linux-x86_64-0.10.0.tar.xz.drv: unsupported fetc |
| 57 | native online realize: unsupported derivation: <store-path> is not in the binary cache: fixed-output derivation <hash>-zig-x86_64-linux-N.N.tar.xz.drv: unsupported | 1 | 1 | Cloudef/zig2nix `nix run` | unsupported derivation: /nix/store/l2lpr3kn2qfpsjywdarvwkm4cq556pxr-zig-x86_64-linux-0.17.1.tar.xz.drv is not in the binary cache: fixed-output derivation l2lpr3kn2qfpsjywdarvwkm4cq556pxr-zig-x86_64-linux-0.17.1.tar.xz.drv: unsupported fetc |

Official Nix fails as well on 32 selections, which are not counted above: Cannot build '<store-path>'. (10); attribute 'currentTime' missing (4); attribute '<attribute>' does not exist (3); Failed assertions: (2); attribute 'riscv64' missing (2); function 'anonymous lambda' called with unexpected argument 'default-groups' (2); info: Usage: zig [command] [options] (2); devenv was not able to determine the current directory. (1); enumerating outputs: packages could not be enumerated (1); expected flake output attribute '<attribute>' to be a derivation or path but found a function: «lambda @ /project/extra-pkgs/bbenv/lib/bbenv (1); expected flake output attribute '<attribute>' to be a derivation or path but found a set: { __functionArgs = «thunk»; __functor = «thunk»; o (1); expected flake output attribute '<attribute>' to be a derivation or path but found a set: { all = «thunk»; cargo-config = «thunk»; cargo-wil (1); unrecognised flag '--version' (1); usage: nix-fast-build [-h] [--nix NIX] [--nix-eval-jobs NIX_EVAL_JOBS] (1).

Official Nix failed to realize 7 selections where the native side had no failure (it may not have realized them), also not counted above: nix realize smoke: bwrap: execvp <store-path>: No such file or directory (3); nix realize cold: home directory "/homeless-shelter" exists; please remove it to assure purity of builds without sandboxing (2); nix realize cold: Cannot build '<store-path>'. (1); nix realize prime: fetch outside the root lock (1).

## Regression cases

Every derivation mismatch, recorded in [regressions.tsv](regressions.tsv). `report` fails when a fixed case mismatches again.

None: every selection both sides evaluate has identical derivations.

## Projects

Eval: selections that evaluate, native/Nix. Match: identical `.drv` closures. Works: realized selections whose build, app or shell worked with its smoke command, native/Nix. Times are medians over selections both sides realized, in seconds; peak memory and disk in MiB. Hits/builds count cache hits and local builds in the cold run.

| # | Project | Eco | Style | Sel | Eval N/X | Match | Works N/X | Cold N/X | Warm N/X | Peak N/X | Disk N/X | Hits/builds N | Hits/builds X | First stop |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 01 | numtide/flake-utils | nix | plain | 0 | 0/0 | 0/0 | 0/0 of 0 | –/– | –/– | –/– | –/– | – | – |  |
| 02 | nix-community/nix-direnv | nix | flake-parts | 5 | 5/5 | 5/5 | 2/2 of 2 | 12.2/2.0 | 3.1/1.0 | 324/300 | 826/1154 | 32/15 | 251/16 |  |
| 03 | oxalica/nil | rust | plain | 4 | 4/4 | 4/4 | 2/2 of 2 | 311/220 | 19.4/1.6 | 568/486 | 3416/3820 | 394/111 | 699/112 |  |
| 04 | zigtools/zls | zig | plain | 3 | 3/3 | 3/3 | 2/2 of 2 | 156/79.5 | 3.2/0.5 | 224/1198 | 1068/1085 | 10/5 | 76/6 |  |
| 05 | cachix/cachix | haskell | devenv | 5 | 3/3 | 3/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: Failed assertions: |
| 06 | numtide/treefmt-nix | nix | plain | 0 | 0/0 | 0/0 | 0/0 of 0 | –/– | –/– | –/– | –/– | – | – |  |
| 07 | helix-editor/helix | rust | rust-overlay | 3 | 1/3 | 1/3 | 1/1 of 2 | 73.8/29.5 | 26.1/1.4 | 419/391 | 4675/5180 | 27/11 | 169/12 | native eval: fetching git+https://gitlab.com/gabmus/tree-sitter-blueprint?rev=<h |
| 08 | pyproject-nix/uv2nix | python | pyproject-nix | 4 | 4/4 | 4/4 | 2/2 of 2 | 15.1/2.2 | 3.3/0.9 | 314/272 | 1045/1553 | 29/7 | 349/8 |  |
| 09 | nix-community/gomod2nix | go | flake-utils | 2 | 2/2 | 2/2 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 10 | hercules-ci/flake-parts | nix | plain | 1 | 1/1 | 1/1 | 1/1 of 1 | 37.0/15.5 | 6.1/1.7 | 830/899 | 1486/1510 | 21/2 | 172/4 |  |
| 11 | nix-community/nixd | cpp | flake-parts | 8 | 8/8 | 8/8 | 1/2 of 2 | 325/256 | 12.4/1.3 | 266/774 | 2278/2461 | 16/3 | 144/3 | native online plan: unsupported derivation: disallowedRequisites |
| 12 | ghostty-org/ghostty | zig | zig-overlay,zon2nix | 8 | 7/8 | 7/8 | 1/1 of 2 | 239/128 | 55.3/2.8 | 1022/868 | 6606/7067 | 177/9 | 688/12 | native online realize: builder failed with exit status: N |
| 13 | ipetkov/crane | rust | crane | 6 | 6/6 | 6/6 | 2/2 of 2 | 6.7/1.3 | 2.3/0.7 | 436/280 | 374/380 | 17/3 | 155/4 |  |
| 14 | cachix/git-hooks.nix | nix | plain | 5 | 5/5 | 5/5 | 1/1 of 2 | 6.2/1.7 | 3.6/1.2 | 388/380 | 1104/864 | 1/0 | 65/0 | native online develop-local: exit status: N: /bin/sh: line N: git: command not f |
| 15 | nix-community/poetry2nix | python | flake-utils | 6 | 6/6 | 6/6 | 0/1 of 3 | –/– | –/– | –/– | –/– | – | – | native online realize: private build I/O: <path>: <path>: linked __pycache__ dir |
| 16 | jj-vcs/jj | rust | rust-overlay,flake-utils | 3 | 3/3 | 3/3 | 1/1 of 2 | 88.9/37.3 | 11.6/1.3 | 459/409 | 4951/5414 | 37/12 | 208/13 | native online: timeout after 30 min |
| 17 | maralorn/nix-output-monitor | haskell | flake-utils | 3 | 3/3 | 3/3 | 1/1 of 2 | 197/48.8 | 99.5/4.8 | 1536/651 | 10025/11028 | 239/7 | 919/11 | native online realize: unsupported derivation: source <store-path> of <store-pat |
| 18 | Mic92/sops-nix | nix | plain | 7 | 7/7 | 7/7 | 2/2 of 2 | 10.7/2.1 | 3.5/1.1 | 362/341 | 1697/1396 | 16/1 | 291/2 |  |
| 19 | numtide/devshell | nix | plain | 4 | 4/4 | 4/4 | 1/1 of 2 | 23.5/1.6 | 2.7/0.6 | 178/209 | 845/1291 | 19/6 | 122/8 | native online realize: invalid private output: <path> |
| 20 | hyprwm/Hyprland | cpp | plain | 5 | 5/5 | 5/5 | 1/1 of 2 | 793/113 | 23.0/1.8 | 520/808 | 5073/5656 | 71/13 | 425/14 | native online: timeout after 30 min |
| 21 | NixOS/nixfmt | haskell | plain | 4 | 4/4 | 4/4 | 2/2 of 2 | 132/15.8 | 79.6/2.4 | 726/596 | 13456/9317 | 58/4 | 378/7 |  |
| 22 | cachix/devenv | nix | rust-overlay,flake-parts,crate2nix | 5 | 5/5 | 5/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 23 | nix-community/nixvim | nix | flake-parts | 5 | 3/5 | 3/5 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: JSON float formatting |
| 24 | oxalica/rust-overlay | rust | plain | 5 | 5/5 | 5/5 | 1/2 of 2 | 38.3/22.6 | 7.8/2.4 | 1685/738 | 2248/2675 | 13/6 | 81/7 | native online realize: private build I/O: <path>: <path>: store reference in an  |
| 25 | haskell/haskell-language-server | haskell | flake-utils | 5 | 4/5 | 4/5 | 1/1 of 2 | 200/28.2 | 74.9/2.6 | 711/1347 | 10402/10893 | 174/4 | 851/8 | native eval: unsupported derivation: <store-path> is not in the binary cache: fi |
| 26 | nix-community/disko | nix | plain | 5 | 4/5 | 4/5 | 1/2 of 2 | 26.1/5.6 | 23.7/2.1 | 821/562 | 1286/1848 | 13/2 | 174/9 | native online realize: private build I/O: <path>: invalid dependency symlink |
| 27 | nix-community/naersk | rust | fenix | 2 | 1/1 | 1/2 | 1/1 of 1 | 50.7/8.5 | 3.8/1.1 | 485/357 | 2081/2552 | 10/18 | 109/18 | both eval: expected flake output attribute '<attribute>' to be a derivation or p |
| 28 | nix-community/fenix | rust | plain | 5 | 2/2 | 2/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: attribute '<attribute>' does not exist |
| 29 | zed-industries/zed | rust | crane,rust-overlay,flake-parts | 4 | 0/4 | 0/4 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported builtin |
| 30 | sxyazi/yazi | rust | rust-overlay,flake-utils | 4 | 4/4 | 4/4 | 1/1 of 2 | 98.9/39.3 | 14.1/1.2 | 365/408 | 4696/5261 | 37/11 | 482/12 | native online realize: binary cache: private store <store-path>: unsupported NAR |
| 31 | eza-community/eza | rust | naersk,rust-overlay,flake-utils | 5 | 5/5 | 5/5 | 0/2 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: builder failed with exit status: N |
| 32 | atuinsh/atuin | rust | crane,fenix,flake-parts | 3 | 3/3 | 3/3 | 1/1 of 2 | 248/53.5 | 10.0/1.5 | 435/392 | 3202/3800 | 27/9 | 87/10 | native online realize: relocation failed |
| 33 | nushell/nushell | rust | rust-overlay | 7 | 7/7 | 7/7 | 1/1 of 2 | 76.6/34.6 | 35.5/0.9 | 344/392 | 4456/4915 | 25/9 | 115/10 | native online realize: binary cache: private store <store-path>: unsupported NAR |
| 34 | DioxusLabs/dioxus | rust | crane,rust-overlay,flake-parts | 3 | 3/3 | 3/3 | 1/2 of 2 | 77.0/37.3 | 8.6/2.0 | 452/391 | 3436/4355 | 22/9 | 324/10 | native online: timeout after 30 min |
| 35 | lldap/lldap | rust | crane,rust-overlay,flake-utils | 4 | 4/4 | 4/4 | 1/2 of 3 | 65.6/62.5 | 8.2/4.8 | 361/402 | 4492/5015 | 26/12 | 211/13 | native online realize: relocation failed |
| 36 | nickel-lang/nickel | rust | crane,rust-overlay,flake-utils | 6 | 1/6 | 1/6 | 0/1 of 3 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: a generated import is also required by the |
| 37 | topiary/topiary | rust | crane,rust-overlay | 7 | 5/7 | 5/7 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: a generated import is also required by the |
| 38 | orhun/git-cliff | rust | rust-overlay,flake-utils | 4 | 4/4 | 4/4 | 2/2 of 2 | 656/514 | 16.9/1.3 | 420/744 | 3217/4082 | 441/121 | 622/122 |  |
| 39 | casey/just | rust | flake-utils | 2 | 2/2 | 2/2 | 2/2 of 2 | 154/75.7 | 11.2/0.7 | 364/604 | 4120/3189 | 156/100 | 302/101 |  |
| 40 | niri-wm/niri | rust | plain | 4 | 4/4 | 4/4 | 1/2 of 2 | 57.0/15.4 | 10.8/1.6 | 507/257 | 9520/5278 | 23/0 | 403/1 | native online realize: binary cache: private store <store-path>: unsupported NAR |
| 41 | nix-community/comma | rust | naersk,flake-utils | 4 | 4/4 | 4/4 | 3/2 of 3 | 176/76.5 | 6.4/0.9 | 497/420 | 2842/2888 | 74/120 | 306/124 | nix realize smoke: bwrap: execvp <store-path>: No such file or directory |
| 42 | flox/flox | rust | crane,fenix | 6 | 6/6 | 6/6 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: binary cache: private store <store-path>: NAR tree exceed |
| 43 | DeterminateSystems/flake-checker | rust | crane,fenix | 3 | 3/3 | 3/3 | 1/2 of 2 | 344/116 | 24.3/2.3 | 583/566 | 5144/5721 | 74/113 | 262/114 | native online realize: relocation failed |
| 44 | NixOS/nix-index | rust | plain | 6 | 6/6 | 6/6 | 3/3 of 3 | 286/307 | 5.7/0.6 | 410/545 | 2822/3187 | 497/76 | 774/77 |  |
| 45 | nix-community/nh | rust | plain | 3 | 3/3 | 3/3 | 1/2 of 2 | 27.4/11.6 | 6.9/0.9 | 437/219 | 8534/4802 | 15/0 | 112/1 | native online realize: builder failed with exit status: N |
| 46 | nix-community/nurl | rust | plain | 2 | 2/2 | 2/2 | 2/1 of 2 | 211/138 | 11.8/1.4 | 394/374 | 2908/2322 | 205/38 | 380/39 | nix realize smoke: bwrap: execvp <store-path>: No such file or directory |
| 47 | serokell/deploy-rs | rust | flake-utils | 5 | 5/5 | 5/5 | 3/3 of 3 | 187/171 | 6.2/0.8 | 335/675 | 2312/2632 | 357/54 | 604/55 |  |
| 48 | tailscale/tailscale | go | plain | 3 | 3/3 | 3/3 | 1/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 49 | direnv/direnv | go | gomod2nix | 2 | 2/2 | 2/2 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 50 | jesseduffield/lazygit | go | flake-parts | 3 | 3/3 | 3/3 | 1/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: builder failed with exit status: N |
| 51 | charmbracelet/gum | go | flake-utils | 2 | 2/2 | 2/2 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 52 | jetify-com/devbox | go | flake-utils | 2 | 0/2 | 0/2 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: invalid or unsupported output hash |
| 53 | numtide/treefmt | go | blueprint | 5 | 5/5 | 5/5 | 1/2 of 2 | 101/27.8 | 13.0/1.8 | 605/449 | 7757/8292 | 31/5 | 285/4 | native online realize: unsupported derivation: <store-path> is not in the binary |
| 54 | peterldowns/nix-search-cli | go | flake-utils | 5 | 5/5 | 5/5 | 1/1 of 3 | 22.9/1.9 | 1.9/0.6 | 172/182 | 1992/1457 | 11/0 | 61/1 | native online realize: unsupported derivation: <store-path> is not in the binary |
| 55 | elves/elvish | go | gomod2nix | 3 | 3/3 | 3/3 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 56 | yorukot/superfile | go | gomod2nix,flake-utils | 5 | 5/5 | 5/5 | 0/2 of 3 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 57 | a-h/templ | go | plain | 5 | 5/5 | 5/5 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 58 | Mic92/nixpkgs-review | python | flake-parts | 4 | 4/4 | 4/4 | 1/2 of 2 | 25.5/11.7 | 6.2/1.3 | 335/324 | 1267/1792 | 33/1 | 224/3 | native online realize: private build I/O: <path>: <path>: CPython bytecode does  |
| 59 | Mic92/nix-fast-build | python | flake-parts | 3 | 3/3 | 3/3 | 0/1 of 2 | 19.7/2.9 | 5.7/0.5 | 232/163 | 1436/1269 | 21/1 | 134/1 | native smoke (Nix too): usage: nix-fast-build [-h] [--nix NIX] [--nix-eval-jobs  |
| 60 | nix-community/vulnix | python | flake-parts | 3 | 3/3 | 3/3 | 1/1 of 2 | 21.4/2.6 | 5.1/1.4 | 332/307 | 1720/1352 | 15/0 | 177/1 | native online realize: private build I/O: <path>: <path>: store reference in an  |
| 61 | element-hq/synapse | python | rust-overlay,devenv | 1 | 0/0 | 0/1 | 0/0 of 1 | –/– | –/– | –/– | –/– | – | – | both eval: devenv was not able to determine the current directory. |
| 62 | amperser/proselint | python | uv2nix,pyproject-nix | 8 | 8/8 | 8/8 | 3/2 of 3 | 19.7/5.4 | 2.8/0.3 | 195/114 | 1014/1082 | 36/28 | 168/28 | nix realize cold: home directory "/homeless-shelter" exists; please remove it to |
| 63 | sshuttle/sshuttle | python | uv2nix,flake-utils,pyproject-nix | 3 | 1/1 | 1/3 | 1/1 of 2 | 5.9/1.7 | 1.6/0.8 | 241/208 | 1106/1050 | 4/0 | 55/1 | both eval: function 'anonymous lambda' called with unexpected argument 'default- |
| 64 | kainctl/isd | python | uv2nix,pyproject-nix | 5 | 5/5 | 5/5 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: private build I/O: <path>: <path>: linked __pycache__ dir |
| 65 | laixintao/flameshow | python | poetry2nix,flake-utils | 3 | 0/1 | 0/3 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: attribute 'riscv64' missing |
| 66 | sdaqo/anipy-cli | python | poetry2nix | 3 | 3/3 | 3/3 | 0/3 of 3 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 67 | pyproject-nix/build-system-pkgs | python | uv2nix,pyproject-nix | 1 | 1/1 | 1/1 | 1/1 of 1 | 19.9/2.3 | 3.7/1.3 | 383/370 | 1048/1570 | 6/1 | 201/2 |  |
| 68 | Effect-TS/effect | node | plain | 1 | 1/1 | 1/1 | 1/1 of 1 | 19.4/3.6 | 4.6/1.0 | 586/238 | 5610/3316 | 11/0 | 110/2 |  |
| 69 | oven-sh/bun | node | flake-utils | 1 | 0/1 | 0/1 | 0/1 of 1 | –/– | –/– | –/– | –/– | – | – | native inputs: private build I/O: source NAR exceeds size limit |
| 70 | nix-community/cache-nix-action | node | devshell,flake-parts | 4 | 0/4 | 0/4 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: checking flake inputs: flake node <name>: checking flake declaratio |
| 71 | numtide/llm-agents.nix | node | flake-parts,bun2nix | 5 | 5/5 | 5/5 | 1/2 of 2 | 30.9/14.6 | 9.4/1.6 | 377/390 | 1444/1966 | 49/5 | 270/7 | native online realize: unsupported derivation: source <store-path> of <store-pat |
| 72 | gitbutlerapp/gitbutler | node | rust-overlay,flake-utils | 1 | 1/1 | 1/1 | 1/1 of 1 | 144/43.5 | 17.5/6.8 | 624/447 | 7960/9377 | 80/10 | 644/12 |  |
| 73 | tree-sitter/tree-sitter | c | plain | 8 | 8/8 | 8/8 | 1/1 of 3 | 60.8/33.5 | 14.7/2.3 | 743/430 | 8272/8795 | 29/1 | 283/3 | native online realize: builder failed with exit status: N |
| 74 | NixOS/nixos-homepage | node | flake-parts | 5 | 0/5 | 0/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native inputs: invalid build input: source node <name>: source archive exceeds e |
| 75 | jgm/pandoc | haskell | haskell-flake,flake-parts | 6 | 0/5 | 0/6 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native inputs: invalid build input: source node <name>: source archive exceeds e |
| 76 | PostgREST/postgrest | haskell | plain | 5 | 0/5 | 0/5 | 0/1 of 3 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported derivation: <store-path> is not in the binary cache: fi |
| 77 | hercules-ci/arion | haskell | haskell-flake,flake-parts | 7 | 7/7 | 7/7 | 1/1 of 2 | 156/24.5 | 79.7/4.0 | 1182/595 | 16149/12221 | 164/3 | 544/4 | native online realize: invalid private output: <path> |
| 78 | srid/emanote | haskell | haskell-flake,flake-parts | 8 | 1/8 | 1/8 | 0/3 of 3 | –/– | –/– | –/– | –/– | – | – | native eval: import from derivation refused |
| 79 | srid/haskell-template | haskell | haskell-flake,flake-parts | 5 | 5/5 | 5/5 | 3/3 of 3 | 97.0/32.0 | 33.3/3.0 | 493/559 | 4561/4563 | 174/8 | 1007/9 |  |
| 80 | tweag/ormolu | haskell | haskell.nix,flake-utils | 7 | 0/0 | 0/7 | 0/0 of 3 | –/– | –/– | –/– | –/– | – | – | both eval: Cannot build '<store-path>'. |
| 81 | simplex-chat/simplex-chat | haskell | haskell.nix,flake-utils | 4 | 0/1 | 0/4 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: Cannot build '<store-path>'. |
| 82 | nmattia/niv | haskell | flake-utils | 5 | 5/5 | 5/5 | 0/2 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: private build I/O: <path>: <path>: store reference in an  |
| 83 | mitchellh/libxev | zig | flake-utils,zig-overlay | 3 | 0/3 | 0/3 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: checking flake inputs: flake node <name>: checking flake declaratio |
| 84 | mitchellh/zig-overlay | zig | plain | 7 | 4/7 | 4/7 | 1/1 of 3 | 12.6/5.1 | 3.2/0.3 | 269/538 | 1760/1293 | 12/2 | 182/3 | native eval: missing attribute <name> |
| 85 | rockorager/libvaxis | zig | plain | 1 | 1/1 | 1/1 | 1/1 of 1 | 40.5/3.6 | 5.4/0.9 | 301/282 | 4900/2936 | 6/0 | 148/1 |  |
| 86 | natecraddock/zf | zig | plain | 1 | 1/1 | 1/1 | 1/1 of 1 | 32.8/3.5 | 3.0/0.7 | 234/217 | 4436/2716 | 4/0 | 58/1 |  |
| 87 | Cloudef/zig2nix | zig | flake-utils | 10 | 10/10 | 10/10 | 0/0 of 3 | –/– | –/– | –/– | –/– | – | – | native online realize: unsupported derivation: <store-path> is not in the binary |
| 88 | NixOS/nix | cpp | flake-parts | 9 | 5/9 | 5/9 | 1/1 of 2 | 7.6/4.3 | 5.3/2.9 | 560/572 | 342/1267 | 1/0 | 58/0 | native eval: unsupported Nix feature: pathExists on a store path string |
| 89 | NixOS/patchelf | cpp | flake-parts | 7 | 7/7 | 7/7 | 2/2 of 2 | 25.4/6.5 | 5.5/1.9 | 366/341 | 1442/1832 | 32/6 | 182/7 |  |
| 90 | Alexays/Waybar | cpp | plain | 3 | 3/3 | 3/3 | 1/1 of 2 | 49.6/10.3 | 14.5/2.1 | 428/356 | 6414/3728 | 41/0 | 476/1 | native online realize: builder failed with exit status: N |
| 91 | hyprwm/hyprlock | cpp | plain | 3 | 3/3 | 3/3 | 1/2 of 2 | 185/44.6 | 10.9/0.9 | 244/397 | 1045/1563 | 28/4 | 210/5 | native online realize: private build I/O: <path>: <path>: store reference in an  |
| 92 | hyprwm/hyprpaper | cpp | plain | 4 | 4/4 | 4/4 | 1/2 of 2 | 537/123 | 4.8/1.4 | 255/807 | 1107/1632 | 41/7 | 247/8 | native online realize: private build I/O: <path>: <path>: store reference in an  |
| 93 | NixOS/nix-eval-jobs | cpp | plain | 5 | 5/5 | 5/5 | 2/2 of 2 | 40.2/27.6 | 4.6/0.6 | 238/653 | 1878/2306 | 48/2 | 346/4 |  |
| 94 | nix-community/nixGL | cpp | flake-utils | 5 | 1/1 | 1/5 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | both eval: attribute 'currentTime' missing |
| 95 | ocaml/dune | ocaml | plain | 8 | 6/8 | 6/8 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported builtin |
| 96 | ocaml/ocaml-lsp | ocaml | flake-utils | 8 | 1/8 | 1/8 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported builtin |
| 97 | leanprover/lean4 | lean | plain | 3 | 0/3 | 0/3 | 0/1 of 1 | –/– | –/– | –/– | –/– | – | – | native inputs: private build I/O: source NAR exceeds size limit |
| 98 | jlesquembre/clj-nix | clojure | devshell | 4 | 2/2 | 2/4 | 1/1 of 2 | 21.8/7.3 | 5.3/1.6 | 658/326 | 2269/2766 | 17/15 | 177/17 | native online realize: unsupported derivation: <store-path> is not in the binary |
| 99 | typelevel/typelevel-nix | scala | devshell,flake-utils | 3 | 3/3 | 3/3 | 1/0 of 2 | –/– | –/– | –/– | –/– | – | – | nix realize cold: Cannot build '<store-path>'. |
| 100 | tadfisher/android-nixpkgs | android | devshell,flake-utils | 4 | 1/4 | 1/4 | 0/1 of 1 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: invalid or unsupported output hash |
| 101 | mrcjkb/rustaceanvim | lua | flake-parts | 7 | 7/7 | 7/7 | 0/0 of 2 | –/– | –/– | –/– | –/– | – | – | native online realize: builder failed with exit status: N |
| 102 | lumen-oss/lux | lua | crane,flake-parts | 8 | 8/8 | 8/8 | 1/2 of 2 | 23.7/12.3 | 7.5/2.6 | 623/499 | 2973/3506 | 49/3 | 194/4 | native online: timeout after 30 min |
| 103 | nix-community/dream2nix | nix | pyproject-nix | 7 | 0/7 | 0/7 | 0/1 of 2 | –/– | –/– | –/– | –/– | – | – | native eval: unsupported Nix feature: import requires a relative path value |
| 104 | numtide/blueprint | nix | plain | 2 | 2/2 | 2/2 | 1/1 of 1 | 12.9/3.0 | 2.3/0.7 | 237/227 | 416/835 | 6/1 | 95/1 |  |
| 105 | nix-community/nix-unit | nix | plain | 4 | 4/4 | 4/4 | 1/1 of 2 | 24.8/17.2 | 4.4/1.2 | 340/605 | 2192/2401 | 43/3 | 303/6 | native smoke (Nix too): unrecognised flag '--version' |
| 106 | NixOS/nixos-search | nix | flake-parts | 8 | 8/8 | 8/8 | 1/1 of 2 | 22.3/10.0 | 7.3/1.8 | 592/397 | 2789/3345 | 28/3 | 134/5 | native online realize: binary cache: private store <store-path>: unsupported NAR |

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
