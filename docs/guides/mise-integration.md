---
title: Using jdix with mise
description: Use the unified mise nix namespace alongside [tools], [packages], [flake], and --flake with predictable precedence and a shared store and trust model.
---

# Using `jdix` with `mise`

[mise](https://mise.jdx.dev) embeds the `jdix` engine (`jdix-lib` and `jdix-flake`) directly — you do not need to install `jdix` separately. If you install both, `mise` and `jdix` share the exact same store, opt-in `/nix/store` state, and trust grants so objects and approvals are never duplicated.

## One unified namespace: `mise nix`

Standalone Nix operations inside `mise` live under `mise nix <cmd>`, mirroring the native `jdix <cmd>` CLI 1:1:

```sh
mise nix dev                  # interactive dev shell (alias: develop)
mise nix build .#server       # build package outputs
mise nix run .#formatter -- --check
mise nix eval .#packages.x86_64-linux.default.version --raw
mise nix info                 # flake metadata
mise nix ls                   # flake outputs
mise nix lock                 # create/update missing lock entries
mise nix update nixpkgs       # refresh inputs in flake.lock
mise nix store setup          # opt into single-user /nix/store
mise nix store status         # check store health
mise nix store teardown       # remove opt-in /nix/store
mise nix store gc             # reclaim unreferenced objects
mise nix doctor               # check sandbox, store, prefix & caches
```

## Three first-class workflows

### 1. Flake-only projects

Clone any repository with `flake.nix` and `flake.lock` and use it directly through `mise` — no `mise.toml`, no generated `mise.lock`, and no checkout edits:

```sh
mise nix dev
mise nix dev -- cargo test
mise x --flake . -- cargo test
mise nix build .#server
```

### 2. `mise` projects (`nix:` tools & `[packages]`)

In a `mise.toml` project, use Nix for CLI tools (`[tools]`) and native C/C++/system libraries (`[packages]`):

```toml
# mise.toml
[tools]
"nix:jq" = "1.8.2"
"nix:ripgrep" = "14"

[packages]
"nix:openssl" = "*"
"nix:zlib" = "*"

[tasks.test]
packages = { "nix:sqlite" = "*" }
run = "cargo test"
```

Lock and install reproducibly across Linux and macOS with one `mise.lock`:

```sh
mise lock --platform linux-x64,macos-arm64
mise install --locked
mise run test
```

- **Tools and libraries stay separate:** `[tools]` populate `PATH`; `[packages]` expose `PKG_CONFIG_PATH`, `CMAKE_PREFIX_PATH`, headers, and library rpaths (without global `LD_LIBRARY_PATH` overrides or host `.pc` leaks) scoped to the project or task.
- **Multi-provider harmony:** `nix:` works alongside Conda (`conda:`) and Homebrew (`brew:`) in `[packages]` and alongside Aqua/Cargo/core backends in `[tools]`.
- **Opt-in Nix preference:** Set `nix.prefer = true` to prefer the signed Nix catalog for supported registry tools while keeping explicit backends and existing `mise.lock` pins authoritative.

### 3. Mixed projects (`flake.nix` + `mise.toml`)

Extend an existing Nix flake with `mise` tools, tasks, `[packages]`, and `[env]` settings using `[flake]` in `mise.toml` (or `MISE_FLAKE`):

```toml
# mise.toml alongside an existing flake.nix + flake.lock
[flake]
ref = "."          # or ".#ci"

[tools]
just = "latest"
hk = "latest"

[env]
RUST_LOG = "debug"

[tasks.check]
run = "cargo clippy --all-targets && cargo test"
```

Every standard `mise` command composes the flake layer automatically — and you can override or attach any flake ad hoc with `--flake[=ref]` on `mise x`, `mise run`, `mise shell`, `mise env`, and `mise activate`:

```sh
mise x -- cargo test
mise run check
mise x --flake .#nightly -- cargo test
mise run --flake .#ci check
```

## Predictable precedence

Precedence follows `mise`'s universal rule (**explicit CLI flag > project `mise.toml` > base layers**):

- **Persistent `[flake]` in `mise.toml`** sits **below** `[tools]` and `[env]`, so your `mise.toml` cleanly extends or overrides the flake's environment.
- **Explicit `--flake` on the command line** (`mise x --flake .#nightly`, `mise run --flake .#ci`) sits **above** `mise.toml` `[tools]` and `[env]` (just like `mise x node@24` overrides `[tools] node = "20"`).
- **`mise nix dev`** puts the flake shell on top as the primary interactive environment (add `--with-packages` to opt in `[packages]` libraries).
- **Independent lock authority:** `flake.lock` stays authoritative for flake inputs; `mise.lock` stays authoritative for `mise.toml` `[tools]` and `[packages]`. Neither edits the other.
- **Zero cross-task leakage:** Task-scoped `packages`, `tools`, and `env` never bleed into sibling tasks or interactive shells.

## Shared trust & sandboxing

- **Unified trust:** `mise trust` and `jdix trust` share one store with the grants of each project. `jdix` also keeps [one answer for each project](/architecture/security#one-answer-for-each-project) there: trusted, not trusted or ignored. Releases of `mise` that don't know this answer yet use only the grants, and none are left after `jdix trust --untrust` or `--ignore`. When a data-only path (`mise activate`, `mise env`, `mise x` without `--hook`) drops a code-bearing variable like `PYTHONPATH`, `mise` prints the exact `mise trust --allow env:PYTHONPATH` command on stderr.
- **Sandboxing:** Use `mise`'s existing `--deny-net`, `--deny-write`, and `--deny-all` flags whenever you want hermetic execution.
