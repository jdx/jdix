# Real-project scoreboard

jdix 1.7.0 (the released `jdix` command) beside official Nix 2.36.0 on `x86_64-linux`, run on 2026-12-26: 106 projects, 465 selections from [selections.tsv](selections.tsv).

<!-- begin totals: released.py report -->
| Measure | jdix 1.7.0 | Nix 2.36.0 |
|---|---|---|
| Selections that evaluate, of 465 | 438 | 434 |
| Same derivation as Nix, of the 434 that Nix evaluates | 434 | – |
| Other derivation than Nix | 0 | – |
| Built selections that work, of 213 | 178 | 165 (199 tried, 2 of them failed in the harness) |
| **Of the 165 that work with Nix, also work with jdix** | **157 (95%)** | – |
| Work with only one of the two | 21 | 8 |
<!-- end totals -->

"Works" means that the package, app or shell builds within 3 hours and its smoke command succeeds. A few packages have no command to run without their project's files, so they are only built.

## What still fails in jdix and works in Nix

| Selections | Cause |
|---|---|
| 4 shells | jdix wants you to trust the project first, because a link in it leads to nothing. After `jdix trust`, all four work. They count as failures here, because the run didn't do that. |
| 2 shells | A source they use has a binary test file with a store path in it, and jdix can't rewrite that format. |
| 1 package | OCaml 5.5.2's own program has a store path in a place that jdix can't rewrite. |
| 1 shell | Emscripten's static WebAssembly libraries contain store paths, and jdix can't rewrite them. |

Main already has fixes for the first and the third row: links that lead to nothing (#1133, #1137) and OCaml 5.5 (#1126). They come with the next release and aren't counted here.

## How this compares with the page for 1.4.0

The method changed, so don't read the difference as progress alone.

- **1.4.0 was measured through the library, 1.7.0 through the released command.** The library built what evaluation reads and ran shells in a sandbox without relocating them. The command relocates everything and asks for trust.
- Measured the same way as 1.7.0, 1.6.0 had 134 of the same 165. Nix's results are the same in both runs. 1.7.0 gained 23 of them, 21 because the command now builds what evaluation reads, and lost none.
- The page for 1.4.0 said 149 for jdix and 149 for Nix, and 134 worked with both.
- The time limit was 30 minutes for each phase of jdix and is now 3 hours for each build. Nothing reached it. On the 1.4.0 page 19 selections did.
- 14 of the built selections got another smoke command, because the old one didn't fit the program, such as `--version` where it has no such option. That raised the numbers of both sides.

## What this run doesn't show

- **No times.** Nix's 149 earlier successes were kept from the run of 2026-12-23 and 24, which built on one core. The others and jdix had 4 CPUs.
- **No offline audit.** The check that warm runs use neither the network nor a host's Nix was last made with 1.4.0: 163 of 163 passed.
- **Test container.** It has no `/dev/net/tun`, so 6 selections stopped at a download that needs it. None of them works with Nix in this run. `builds.zigtools.org` was not on the list of allowed hosts, which stopped 2 selections in jdix; they fail with Nix too.
- Shells and apps of jdix were tested outside a further sandbox, Nix's without network.
- One evaluation (jgm/pandoc `nix develop`) failed once because of a bad download and was right when repeated.

## Projects

Selections that Nix doesn't manage either are marked. `released/released.py report` makes this table and the first one; [README.md](README.md#a-released-command) says how to run it all again.

<!-- begin projects: released.py report -->
| # | Project | Evaluates, jdix / Nix | Works, jdix / Nix | What stops jdix |
|---|---|---|---|---|
| 02 | nix-community/nix-direnv | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 03 | oxalica/nil | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 04 | zigtools/zls | 3 / 3 of 3 | 2 / 0 of 2 |  |
| 05 | cachix/cachix | 3 / 3 of 5 | 1 / 1 of 2 | shell: doesn't evaluate (Nix fails too) |
| 07 | helix-editor/helix | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 08 | pyproject-nix/uv2nix | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 09 | nix-community/gomod2nix | 2 / 2 of 2 | 2 / 2 of 2 |  |
| 10 | hercules-ci/flake-parts | 1 / 1 of 1 | 1 / 1 of 1 |  |
| 11 | nix-community/nixd | 8 / 8 of 8 | 1 / 2 of 2 | shell: relocation: binary test file in a source |
| 12 | ghostty-org/ghostty | 8 / 8 of 8 | 2 / 1 of 2 |  |
| 13 | ipetkov/crane | 6 / 6 of 6 | 2 / 2 of 2 |  |
| 14 | cachix/git-hooks.nix | 5 / 5 of 5 | 2 / 1 of 2 |  |
| 15 | nix-community/poetry2nix | 6 / 6 of 6 | 2 / 3 of 3 | shell: relocation: binary test file in a source |
| 16 | jj-vcs/jj | 3 / 3 of 3 | 2 / 1 of 2 |  |
| 17 | maralorn/nix-output-monitor | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 18 | Mic92/sops-nix | 7 / 7 of 7 | 2 / 2 of 2 |  |
| 19 | numtide/devshell | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 20 | hyprwm/Hyprland | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 21 | NixOS/nixfmt | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 22 | cachix/devenv | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 23 | nix-community/nixvim | 5 / 5 of 5 | 1 / 1 of 2 | package.docs: needs `/dev/net/tun` in the test container (Nix fails too) |
| 24 | oxalica/rust-overlay | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 25 | haskell/haskell-language-server | 5 / 5 of 5 | 1 / 1 of 2 | package.docs: a build fails (Nix fails too) |
| 26 | nix-community/disko | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 27 | nix-community/naersk | 1 / 1 of 2 | 1 / 1 of 1 |  |
| 28 | nix-community/fenix | 2 / 2 of 5 | 0 / 0 of 2 | package: doesn't evaluate (Nix fails too); shell: doesn't evaluate (Nix fails too) |
| 29 | zed-industries/zed | 4 / 4 of 4 | 2 / 1 of 2 |  |
| 30 | sxyazi/yazi | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 31 | eza-community/eza | 5 / 5 of 5 | 1 / 2 of 2 | shell: asks for trust (dangling link) |
| 32 | atuinsh/atuin | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 33 | nushell/nushell | 7 / 7 of 7 | 2 / 1 of 2 |  |
| 34 | DioxusLabs/dioxus | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 35 | lldap/lldap | 4 / 4 of 4 | 2 / 2 of 3 | app: the app's program doesn't exist (Nix fails too) |
| 36 | nickel-lang/nickel | 6 / 6 of 6 | 3 / 3 of 3 |  |
| 37 | topiary/topiary | 7 / 7 of 7 | 2 / 2 of 2 |  |
| 38 | orhun/git-cliff | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 39 | casey/just | 2 / 2 of 2 | 2 / 2 of 2 |  |
| 40 | niri-wm/niri | 4 / 1 of 4 | 2 / 1 of 2 |  |
| 41 | nix-community/comma | 4 / 4 of 4 | 3 / 2 of 3 |  |
| 42 | flox/flox | 6 / 6 of 6 | 2 / 0 of 2 |  |
| 43 | DeterminateSystems/flake-checker | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 44 | NixOS/nix-index | 6 / 6 of 6 | 3 / 3 of 3 |  |
| 45 | nix-community/nh | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 46 | nix-community/nurl | 2 / 2 of 2 | 2 / 1 of 2 |  |
| 47 | serokell/deploy-rs | 5 / 5 of 5 | 3 / 3 of 3 |  |
| 48 | tailscale/tailscale | 3 / 3 of 3 | 2 / 0 of 2 |  |
| 49 | direnv/direnv | 2 / 2 of 2 | 2 / 2 of 2 |  |
| 50 | jesseduffield/lazygit | 3 / 3 of 3 | 1 / 1 of 2 | package: a build fails (Nix fails too) |
| 51 | charmbracelet/gum | 2 / 2 of 2 | 0 / 0 of 2 | package: a fixed output needs a newer Go than its builder has (Nix fails too); shell: a fixed output needs a newer Go than its builder has (Nix fails too) |
| 52 | jetify-com/devbox | 2 / 2 of 2 | 2 / 2 of 2 |  |
| 53 | numtide/treefmt | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 54 | peterldowns/nix-search-cli | 5 / 5 of 5 | 3 / 3 of 3 |  |
| 55 | elves/elvish | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 56 | yorukot/superfile | 5 / 5 of 5 | 3 / 3 of 3 |  |
| 57 | a-h/templ | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 58 | Mic92/nixpkgs-review | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 59 | Mic92/nix-fast-build | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 60 | nix-community/vulnix | 3 / 3 of 3 | 2 / 1 of 2 |  |
| 61 | element-hq/synapse | 0 / 0 of 1 | 0 / 0 of 1 | shell: doesn't evaluate (Nix fails too) |
| 62 | amperser/proselint | 8 / 8 of 8 | 3 / 3 of 3 |  |
| 63 | sshuttle/sshuttle | 1 / 1 of 3 | 1 / 1 of 2 | package: doesn't evaluate (Nix fails too) |
| 64 | kainctl/isd | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 65 | laixintao/flameshow | 1 / 1 of 3 | 1 / 1 of 2 | package: doesn't evaluate (Nix fails too) |
| 66 | sdaqo/anipy-cli | 3 / 3 of 3 | 3 / 3 of 3 |  |
| 67 | pyproject-nix/build-system-pkgs | 1 / 1 of 1 | 1 / 1 of 1 |  |
| 68 | Effect-TS/effect | 1 / 1 of 1 | 1 / 1 of 1 |  |
| 69 | oven-sh/bun | 1 / 1 of 1 | 0 / 1 of 1 | shell: asks for trust (dangling link) |
| 70 | nix-community/cache-nix-action | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 71 | numtide/llm-agents.nix | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 72 | gitbutlerapp/gitbutler | 1 / 1 of 1 | 1 / 1 of 1 |  |
| 73 | tree-sitter/tree-sitter | 8 / 8 of 8 | 0 / 1 of 3 | app: a build fails (Nix fails too); package: a build fails (Nix fails too); shell: relocation: static library |
| 74 | NixOS/nixos-homepage | 5 / 5 of 5 | 2 / 0 of 2 |  |
| 75 | jgm/pandoc | 6 / 5 of 6 | 1 / 0 of 2 | shell: needs `/dev/net/tun` in the test container (Nix fails too) |
| 76 | PostgREST/postgrest | 5 / 5 of 5 | 2 / 2 of 3 | shell: relocation: static library (Nix fails too) |
| 77 | hercules-ci/arion | 7 / 7 of 7 | 2 / 2 of 2 |  |
| 78 | srid/emanote | 8 / 8 of 8 | 3 / 3 of 3 |  |
| 79 | srid/haskell-template | 5 / 5 of 5 | 3 / 3 of 3 |  |
| 80 | tweag/ormolu | 0 / 0 of 7 | 0 / 0 of 3 | app: needs `/dev/net/tun` in the test container (Nix fails too); package: needs `/dev/net/tun` in the test container (Nix fails too); shell: needs `/dev/net/tun` in the test container (Nix fails too) |
| 81 | simplex-chat/simplex-chat | 1 / 1 of 4 | 0 / 1 of 2 | package.aarch64-android_lib_simplex-chat.d718c04e: needs `/dev/net/tun` in the test container (Nix fails too); shell: asks for trust (dangling link) |
| 82 | nmattia/niv | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 83 | mitchellh/libxev | 3 / 3 of 3 | 1 / 1 of 2 | package: a build fails (Nix fails too) |
| 84 | mitchellh/zig-overlay | 7 / 7 of 7 | 3 / 3 of 3 |  |
| 85 | rockorager/libvaxis | 1 / 1 of 1 | 1 / 1 of 1 |  |
| 86 | natecraddock/zf | 1 / 1 of 1 | 1 / 1 of 1 |  |
| 87 | Cloudef/zig2nix | 10 / 10 of 10 | 1 / 1 of 3 | app: download refused by the test proxy (Nix fails too); shell: download refused by the test proxy (Nix fails too) |
| 88 | NixOS/nix | 9 / 9 of 9 | 1 / 2 of 2 | shell: asks for trust (dangling link) |
| 89 | NixOS/patchelf | 7 / 7 of 7 | 2 / 2 of 2 |  |
| 90 | Alexays/Waybar | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 91 | hyprwm/hyprlock | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 92 | hyprwm/hyprpaper | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 93 | NixOS/nix-eval-jobs | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 94 | nix-community/nixGL | 1 / 1 of 5 | 0 / 0 of 2 | package: doesn't evaluate (Nix fails too); shell: doesn't evaluate (Nix fails too) |
| 95 | ocaml/dune | 8 / 8 of 8 | 1 / 1 of 2 | shell: relocation: OCaml (Nix fails too) |
| 96 | ocaml/ocaml-lsp | 8 / 8 of 8 | 0 / 1 of 2 | package: relocation: OCaml; shell: relocation: OCaml (Nix fails too) |
| 97 | leanprover/lean4 | 3 / 3 of 3 | 1 / 1 of 1 |  |
| 98 | jlesquembre/clj-nix | 2 / 2 of 4 | 2 / 1 of 2 |  |
| 99 | typelevel/typelevel-nix | 3 / 3 of 3 | 2 / 1 of 2 |  |
| 100 | tadfisher/android-nixpkgs | 4 / 4 of 4 | 1 / 1 of 1 |  |
| 101 | mrcjkb/rustaceanvim | 7 / 7 of 7 | 2 / 2 of 2 |  |
| 102 | lumen-oss/lux | 8 / 8 of 8 | 2 / 2 of 2 |  |
| 103 | nix-community/dream2nix | 7 / 7 of 7 | 2 / 2 of 2 |  |
| 104 | numtide/blueprint | 2 / 2 of 2 | 1 / 1 of 1 |  |
| 105 | nix-community/nix-unit | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 106 | NixOS/nixos-search | 8 / 8 of 8 | 2 / 1 of 2 |  |
<!-- end projects -->
