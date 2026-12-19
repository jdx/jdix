---
title: Using jdix with mise
description: Use jdix inside mise across flake-only repos, mise projects with nix tools and [packages], and mixed flake + mise.toml workspaces.
---

# Using `jdix` with `mise`

`jdix` and [mise](https://mise.jdx.dev) share the same Rust engine (`mise-pkg` and `mise-pkg-flake`) and the same local store. You get three first-class workflows that work both independently and together.

## Workflow 1: Flake-only projects

Clone any repository with `flake.nix` and `flake.lock` and use it directly through `mise` — no `mise.toml`, no generated `mise.lock`, and no checkout edits:

```sh
# Run a command inside the flake's devShell
mise x --flake . -- cargo test

# Enter an interactive devShell (with shellHook enabled)
mise flake develop
mise flake develop .#ci

# Build packages or run flake apps
mise flake build .#server
mise flake run .#formatter -- --check
```

`mise` keeps caches, receipts, and local preferences outside the repository and respects Git tracked-file selection and `flake.lock` pins.

## Workflow 2: `mise` projects (`nix:` tools & `[packages]`)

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

Lock and install reproducibly across Linux and macOS with a single `mise.lock`:

```sh
mise lock --platform linux-x64,macos-arm64
mise install --locked
mise run test
```

Key guarantees:

- **Tools and libraries stay separate:** `[tools]` go onto `PATH`. `[packages]` expose `PKG_CONFIG_PATH`, `CMAKE_PREFIX_PATH`, headers, and library rpaths (without global `LD_LIBRARY_PATH` overrides or host `.pc` leaks) and stay scoped to the project or the specific task that declared them.
- **Multi-provider harmony:** `nix:` works alongside Conda (`conda:`) and Homebrew (`brew:`) providers in `[packages]` and alongside Aqua/Cargo/core backends in `[tools]`.
- **Opt-in Nix preference:** Set `nix.prefer = true` in your mise settings to prefer the signed Nix catalog automatically for supported registry tools while letting explicit backends and existing `mise.lock` pins keep precedence.
- **Catalog speedup with native fallback:** Lookups hit the signed [R2 catalog](/guides/caches-and-catalog) first (instant, zero evaluation) and fall back cleanly to pinned nixpkgs evaluation when a tool isn't listed or the catalog is offline.

## Workflow 3: Mixed projects (`flake.nix` + `mise.toml`)

Extend an existing Nix flake with `mise` tools, tasks, `[packages]`, and `[env]` settings — without migrating away from `flake.nix`:

```toml
# mise.toml alongside an existing flake.nix + flake.lock
flake = "."              # or ".#ci"

[tools]
just = "latest"
hk = "latest"

[env]
RUST_LOG = "debug"

[tasks.check]
run = "cargo clippy --all-targets && cargo test"
```

Now every standard `mise` command composes the flake's dev shell as a layer automatically:

```sh
mise x -- cargo test
mise run check
mise env
mise shell
```

You can also layer any flake ad hoc with `--flake` on `mise x`, `mise run`, `mise shell`, or `mise env` (matching the exact precedence of the `flake` key):

```sh
mise run --flake .#ci check
```

### Predictable precedence & lock authority

| Layer (lowest → highest) | Source |
|---|---|
| 1. Host environment | Inherited shell |
| 2. Flake devShell layer | `flake.nix` + `flake.lock` (path prepends + exported vars, code-bearing vars filtered unless `--hook`) |
| 3. `mise.toml` `[packages]` | Project or task native libraries (`PKG_CONFIG_PATH`, `CMAKE_PREFIX_PATH`) |
| 4. `mise.toml` `[tools]` & `[env]` | Explicit project tools and environment variables |
| 5. Task overrides | Task-specific `env`, `tools`, and `packages` (never leak across tasks) |

- **`flake.lock`** remains authoritative for all flake inputs. Running `mise lock` or `mise pkg add` never edits `flake.lock`.
- **`mise.lock`** remains authoritative for `mise.toml` `[tools]` and `[packages]`. Updating `flake.lock` never rewrites `mise.lock`.
- **Sandboxed runs:** Fold sandboxing into `mise`'s existing flags (`--deny-net`, `--deny-write`, `--deny-all`) whenever you want hermetic execution.
