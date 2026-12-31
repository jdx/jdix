# Real-project scoreboard

jdix 1.12.0 (the released `jdix` command) beside official Nix 2.36.0 on `x86_64-linux`, run on 2026-12-30 and 31: 106 projects, 465 selections from [selections.tsv](selections.tsv).

<!-- begin totals: released.py report -->
| Measure | jdix 1.12.0 | Nix 2.36.0 |
|---|---|---|
| Selections that evaluate, of 465 | 438 | 445 |
| Same derivation as Nix, of the 435 that both evaluate | 435 | – |
| Other derivation than Nix | 0 | – |
| **Built selections that work, of 213** | **187** | **192** |
| Work with both | 184 (96% of Nix's 192) | – |
| Work with only one of the two | 3 | 8 |
<!-- end totals -->

Nix builds slightly more of these selections than jdix does.

"Works" means that the package, app or shell builds within 3 hours and its smoke command succeeds. A few packages have no command to run without their project's files, so they are only built.

## Correction: the page for 1.7.0 counted too little for Nix

The page for 1.7.0 said that 165 of the 213 built selections work with Nix, and that 21 work only with jdix. **Both numbers were wrong, because of our test harness.** It ran Nix with `sandbox = false` and without network inside a sandbox of its own, since Nix's sandbox can't run inside that one. Some projects fail that way and work with Nix as people install it.

We repeated all 48 selections that had no success with Nix, this time with plain Nix 2.36.0 and its own sandbox on. 27 of them work:

> 12 package, 14 shell, 16 package, 23 package.docs, 29 shell, 33 package, 41 app, 42 package and shell, 46 package, 48 package and shell, 60 package, 74 package and shell, 75 package and shell, 76 shell, 80 package, app, shell, 81 package.aarch64-android, 95 shell, 96 shell, 98 package.babashka, 99 shell.application, 106 package.

With these results, 1.7.0 had 175 of Nix's 192, and 3 selections worked only with jdix, not 21.

The number of evaluations was too low as well: we repeated the 31 that had failed with Nix, and 11 of them work with plain Nix (one of project 75, seven of project 80, three of project 81).

## What works with Nix and not with jdix

| Selections | Cause |
|---|---|
| 11 shell (nixd), 15 shell (poetry2nix) | A source they use has a binary test file with a store path in it. jdix doesn't know that format, so it refuses to move the file. No fix yet. |
| 23 package.docs (nixvim), 75 shell (pandoc), 80 app, package and shell (ormolu), 81 package (simplex-chat for Android) | **Can't be measured in our container.** They need a build with network access. jdix wants `/dev/net/tun` for that, and the container doesn't have it. We don't know whether they work with jdix elsewhere. They count as not working here. |

The 10 evaluations that work only with Nix (all 7 of project 80, 3 of project 81) stop at such a network build, too.

## What works with jdix and not with Nix in this run

Three selections, and none of them shows that jdix builds better:

- **04 package and shell (zls):** a download by Nix didn't find its host. The container has no DNS, only a proxy, so this is probably our container and not Nix.
- **40 package (niri):** Nix stops during the evaluation, because it doesn't find the commit of a Git dependency on the branch where it looks for it. jdix fetches that commit. This depends on the dependency's repository today, not on the build.

## How both were measured

- **jdix:** all 465 selections were evaluated again with the released 1.12.0, and the 213 chosen for building were built and run, as an ordinary user, with 4 CPUs and 16 GB. Two built selections and two evaluations failed at first because a server closed the connection; they worked when repeated.
- **Nix, 165 of the successes:** kept from the runs for 1.4.0 and 1.7.0 with our harness: Nix's sandbox off, no network while building, 1 core for 149 of them and 4 for the others.
- **Nix, the 48 others:** run again on 2026-12-31 with plain Nix 2.36.0 from its official archive, as root of the container, with `sandbox = true` and no fallback, 4 cores, 16 GB, 3 hours for each selection and cache.nixos.org. A test build confirmed that the sandbox was on.
- **A check the other way:** a random sample of 10 of the 165 with plain Nix. All 10 work.
- The same smoke commands for both, and the same list of allowed hosts except for Nix's 149 successes from the run for 1.4.0, which is older than that list.

## What changed since 1.7.0

- jdix: 187 of 213, up from 178. New: the shells of 31, 69, 73, 76, 81, 88, 95 and 96, and the package of 96. Nothing that worked with 1.7.0 fails now.
- Four of those shells asked for `jdix trust` with 1.7.0. They work without it now.
- Evaluation is as before: 438.

## Offline audit

All 187 built selections that work were run again under `strace` with `--offline`: none opened a network connection, and none ran a host's Nix (the container has none). The 83 packages gave the same output paths, and the 91 shells and 13 apps ran their command again without an error.

**Without `--offline`, 93 of the 187 opened one connection**, although everything was already there. Where the proxy's log could be matched (44 of them), it went to cache.nixos.org and moved about 5 KB. These are packages and apps that were built here: `jdix` asks the binary caches for the package each time before it uses its own finished build. Development shells don't do this.

## What this run doesn't show

- **No times.** Part of Nix's results come from earlier runs with other settings.
- **The harness results of Nix weren't all repeated.** They are successes, so they can't make Nix's number too high unless plain Nix fails there; the sample above is the only check of that.
- **Test container.** It has no `/dev/net/tun` and no DNS of its own, only a proxy with a list of allowed hosts. `builds.zigtools.org` isn't on that list, which stopped the app and shell of 87 (zig2nix) with both.
- Shells and apps of jdix ran without a further sandbox and with the network of the container.
- One machine, x86-64 Linux. The macOS page is separate and isn't affected by the correction: Nix only evaluated there and built nothing.

## Projects

Selections that Nix doesn't manage either are marked. `released/released.py` makes the tables of a run of the harness; for this page, the results of plain Nix were added to them. [README.md](README.md#a-released-command) says how to run the harness.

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
| 12 | ghostty-org/ghostty | 8 / 8 of 8 | 2 / 2 of 2 |  |
| 13 | ipetkov/crane | 6 / 6 of 6 | 2 / 2 of 2 |  |
| 14 | cachix/git-hooks.nix | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 15 | nix-community/poetry2nix | 6 / 6 of 6 | 2 / 3 of 3 | shell: relocation: binary test file in a source |
| 16 | jj-vcs/jj | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 17 | maralorn/nix-output-monitor | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 18 | Mic92/sops-nix | 7 / 7 of 7 | 2 / 2 of 2 |  |
| 19 | numtide/devshell | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 20 | hyprwm/Hyprland | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 21 | NixOS/nixfmt | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 22 | cachix/devenv | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 23 | nix-community/nixvim | 5 / 5 of 5 | 1 / 2 of 2 | package.docs: can't be measured in our container (network build) |
| 24 | oxalica/rust-overlay | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 25 | haskell/haskell-language-server | 5 / 5 of 5 | 1 / 1 of 2 | package.docs: a build fails (Nix fails too) |
| 26 | nix-community/disko | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 27 | nix-community/naersk | 1 / 1 of 2 | 1 / 1 of 1 |  |
| 28 | nix-community/fenix | 2 / 2 of 5 | 0 / 0 of 2 | package: doesn't evaluate (Nix fails too); shell: doesn't evaluate (Nix fails too) |
| 29 | zed-industries/zed | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 30 | sxyazi/yazi | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 31 | eza-community/eza | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 32 | atuinsh/atuin | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 33 | nushell/nushell | 7 / 7 of 7 | 2 / 2 of 2 |  |
| 34 | DioxusLabs/dioxus | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 35 | lldap/lldap | 4 / 4 of 4 | 2 / 2 of 3 | app: the app's program doesn't exist (Nix fails too) |
| 36 | nickel-lang/nickel | 6 / 6 of 6 | 3 / 3 of 3 |  |
| 37 | topiary/topiary | 7 / 7 of 7 | 2 / 2 of 2 |  |
| 38 | orhun/git-cliff | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 39 | casey/just | 2 / 2 of 2 | 2 / 2 of 2 |  |
| 40 | niri-wm/niri | 4 / 1 of 4 | 2 / 1 of 2 |  |
| 41 | nix-community/comma | 4 / 4 of 4 | 3 / 3 of 3 |  |
| 42 | flox/flox | 6 / 6 of 6 | 2 / 2 of 2 |  |
| 43 | DeterminateSystems/flake-checker | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 44 | NixOS/nix-index | 6 / 6 of 6 | 3 / 3 of 3 |  |
| 45 | nix-community/nh | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 46 | nix-community/nurl | 2 / 2 of 2 | 2 / 2 of 2 |  |
| 47 | serokell/deploy-rs | 5 / 5 of 5 | 3 / 3 of 3 |  |
| 48 | tailscale/tailscale | 3 / 3 of 3 | 2 / 2 of 2 |  |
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
| 60 | nix-community/vulnix | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 61 | element-hq/synapse | 0 / 0 of 1 | 0 / 0 of 1 | shell: doesn't evaluate (Nix fails too) |
| 62 | amperser/proselint | 8 / 8 of 8 | 3 / 3 of 3 |  |
| 63 | sshuttle/sshuttle | 1 / 1 of 3 | 1 / 1 of 2 | package: doesn't evaluate (Nix fails too) |
| 64 | kainctl/isd | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 65 | laixintao/flameshow | 1 / 1 of 3 | 1 / 1 of 2 | package: doesn't evaluate (Nix fails too) |
| 66 | sdaqo/anipy-cli | 3 / 3 of 3 | 3 / 3 of 3 |  |
| 67 | pyproject-nix/build-system-pkgs | 1 / 1 of 1 | 1 / 1 of 1 |  |
| 68 | Effect-TS/effect | 1 / 1 of 1 | 1 / 1 of 1 |  |
| 69 | oven-sh/bun | 1 / 1 of 1 | 1 / 1 of 1 |  |
| 70 | nix-community/cache-nix-action | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 71 | numtide/llm-agents.nix | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 72 | gitbutlerapp/gitbutler | 1 / 1 of 1 | 1 / 1 of 1 |  |
| 73 | tree-sitter/tree-sitter | 8 / 8 of 8 | 1 / 1 of 3 | app: a build fails (Nix fails too); package: a build fails (Nix fails too) |
| 74 | NixOS/nixos-homepage | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 75 | jgm/pandoc | 6 / 6 of 6 | 1 / 2 of 2 | shell: can't be measured in our container (network build) |
| 76 | PostgREST/postgrest | 5 / 5 of 5 | 3 / 3 of 3 |  |
| 77 | hercules-ci/arion | 7 / 7 of 7 | 2 / 2 of 2 |  |
| 78 | srid/emanote | 8 / 8 of 8 | 3 / 3 of 3 |  |
| 79 | srid/haskell-template | 5 / 5 of 5 | 3 / 3 of 3 |  |
| 80 | tweag/ormolu | 0 / 7 of 7 | 0 / 3 of 3 | app: can't be measured in our container (network build); package: can't be measured in our container (network build); shell: can't be measured in our container (network build) |
| 81 | simplex-chat/simplex-chat | 1 / 4 of 4 | 1 / 2 of 2 | package.aarch64-android_lib_simplex-chat.d718c04e: can't be measured in our container (network build) |
| 82 | nmattia/niv | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 83 | mitchellh/libxev | 3 / 3 of 3 | 1 / 1 of 2 | package: a build fails (Nix fails too) |
| 84 | mitchellh/zig-overlay | 7 / 7 of 7 | 3 / 3 of 3 |  |
| 85 | rockorager/libvaxis | 1 / 1 of 1 | 1 / 1 of 1 |  |
| 86 | natecraddock/zf | 1 / 1 of 1 | 1 / 1 of 1 |  |
| 87 | Cloudef/zig2nix | 10 / 10 of 10 | 1 / 1 of 3 | app: download refused by the test proxy (Nix fails too); shell: download refused by the test proxy (Nix fails too) |
| 88 | NixOS/nix | 9 / 9 of 9 | 2 / 2 of 2 |  |
| 89 | NixOS/patchelf | 7 / 7 of 7 | 2 / 2 of 2 |  |
| 90 | Alexays/Waybar | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 91 | hyprwm/hyprlock | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 92 | hyprwm/hyprpaper | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 93 | NixOS/nix-eval-jobs | 5 / 5 of 5 | 2 / 2 of 2 |  |
| 94 | nix-community/nixGL | 1 / 1 of 5 | 0 / 0 of 2 | package: doesn't evaluate (Nix fails too); shell: doesn't evaluate (Nix fails too) |
| 95 | ocaml/dune | 8 / 8 of 8 | 2 / 2 of 2 |  |
| 96 | ocaml/ocaml-lsp | 8 / 8 of 8 | 2 / 2 of 2 |  |
| 97 | leanprover/lean4 | 3 / 3 of 3 | 1 / 1 of 1 |  |
| 98 | jlesquembre/clj-nix | 2 / 2 of 4 | 2 / 2 of 2 |  |
| 99 | typelevel/typelevel-nix | 3 / 3 of 3 | 2 / 2 of 2 |  |
| 100 | tadfisher/android-nixpkgs | 4 / 4 of 4 | 1 / 1 of 1 |  |
| 101 | mrcjkb/rustaceanvim | 7 / 7 of 7 | 2 / 2 of 2 |  |
| 102 | lumen-oss/lux | 8 / 8 of 8 | 2 / 2 of 2 |  |
| 103 | nix-community/dream2nix | 7 / 7 of 7 | 2 / 2 of 2 |  |
| 104 | numtide/blueprint | 2 / 2 of 2 | 1 / 1 of 1 |  |
| 105 | nix-community/nix-unit | 4 / 4 of 4 | 2 / 2 of 2 |  |
| 106 | NixOS/nixos-search | 8 / 8 of 8 | 2 / 2 of 2 |  |
<!-- end projects -->
