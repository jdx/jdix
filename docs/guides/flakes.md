---
title: Flake projects
description: Build packages, run apps, inspect outputs, and manage flake.lock directly from any Nix flake with zero extra config.
---

# Flake projects

`jdix` treats existing `flake.nix` and `flake.lock` repositories as first-class projects. Clone any flake and run it immediately — no `mise.toml`, no generated files, no edits to the working tree, and no host Nix installation.

## Building packages

Build the default package (`packages.<system>.default`, falling back to `defaultPackage.<system>`):

```sh
jdix build
```

Build a named package or specific derivation outputs with `^`:

```sh
jdix build .#server
jdix build .#zlib^dev
jdix build .#openssl^out,dev
jdix build .#pkg^*
```

Inspect what would be fetched or built without executing anything:

```sh
jdix build --dry-run
jdix build --print-out-paths --no-link
jdix build --json
```

When invoked with `--json`, `jdix` emits upstream-compatible JSON:

```json
[{"drvPath":"/nix/store/...-app.drv","outputs":{"out":"/nix/store/...-app"}}]
```

## Running flake apps

Run the default app (`apps.<system>.default`, falling back to the matching package's `mainProgram`) or a named app:

```sh
jdix run -- --help
jdix run .#formatter -- --check .
jdix run nixpkgs#jq -- '.version' package.json
```

Everything after `--` is forwarded verbatim to the application.

## Ad-hoc package shells

Drop into a shell with one or more packages on `PATH` without modifying your project:

```sh
jdix shell nixpkgs#jq nixpkgs#hyperfine
jdix shell nixpkgs#ripgrep -c rg TODO src/
```

## Inspecting and managing `flake.lock`

`jdix` never mutates `flake.lock` silently during `build`, `run`, or `develop`. Lockfile updates happen only when you ask for them:

```sh
# Inspect locked inputs and revisions
jdix flake metadata
jdix flake metadata --json

# Show flake outputs (packages, devShells, apps, checks)
jdix flake show

# Create or refresh flake.lock
jdix flake lock
jdix flake update
jdix flake update nixpkgs

# Override an input for a single invocation without editing flake.lock
jdix build --override-input nixpkgs github:NixOS/nixpkgs/nixos-unstable

# Prefetch a flake archive into the local store
jdix flake prefetch github:NixOS/nixpkgs/nixos-25.05
```

## Git source selection & fidelity

`jdix` follows upstream Nix's Git snapshot rules so evaluation matches `nix` byte-for-byte:

- **Git repositories:** Includes tracked files (with their current working-tree contents) and ignores untracked files.
- **Dirty metadata:** Clean checkouts receive exact `self.rev`, `self.shortRev`, `self.lastModified`, and `self.revCount`; modified checkouts receive dirty metadata matching Nix.
- **Subdirectory flakes:** `jdix build ./dev` reads `dev/flake.nix` and `dev/flake.lock` while allowing access to tracked files in the repository.
- **Explicit `path:` references:** `jdix build path:.` includes untracked files and omits Git metadata.
- **Submodules:** Handled identically to upstream Nix, including `?submodules=1`, replaced checkouts, and missing submodules.

## Supported flake inputs

`jdix` evaluates arbitrary lock graphs with `follows` overrides, flake-less inputs (`flake = false`), and locked sources including:

- `github:` (branches, tags, commits, and archive tarballs)
- `git+https://`, `git+ssh://`, and `git+file://` (including shallow pins and pinned commits via `builtins.fetchGit`)
- `tarball` URLs and FlakeHub releases
- `path:` and local relative inputs
- Evaluation-time fetches (`builtins.fetchTarball`, `builtins.fetchTree`, `builtins.fetchGit`) and import-from-derivation (IFD)

## Offline & checkout guarantees

- **Zero checkout edits:** Build outputs, receipts, evaluation caches, and relocated prefixes live outside the repository. Only an explicit `jdix build` symlink (`result` or `-o <path>`) touches the working directory — omit it with `--no-link`.
- **Offline replay:** Once evaluated and realized, `jdix build --offline`, `jdix run --offline`, and `jdix develop --offline` verify cached NARs and receipts locally with zero network requests.
