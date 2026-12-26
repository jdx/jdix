---
title: Using jdix with mise
description: Use flakes in mise with mise nix and --flake, and see how mise's flake support differs from jdix.
---

# Using `jdix` with `mise`

[mise](https://mise.jdx.dev) embeds the `jdix` engine, so you can use flakes in `mise` without installing `jdix`. This page describes mise 2026.12.18. The [Nix page of mise](https://mise.jdx.dev/dev-tools/backends/nix.html) has all details.

Nix support in `mise` is experimental. Turn it on first:

```sh
mise settings experimental=true
```

## `mise nix`

`mise nix` has part of the commands of `jdix`:

```sh
mise nix dev -- cargo test    # run a command in a sandboxed dev shell (alias: develop)
mise nix build .#server       # build a package
mise nix run .#formatter -- --check
mise nix eval .#server        # print the store path of a package, app or dev shell
mise nix lock                 # create or complete flake.lock
mise nix update nixpkgs       # refresh inputs in flake.lock
mise nix store setup          # opt into single-user /nix/store
mise nix store status         # show whether /nix/store is set up and used
mise nix store teardown       # remove opt-in /nix/store
mise nix store gc             # reclaim unreferenced objects
```

`mise nix dev` needs a command, and that command runs without network access. For everyday work in your checkout use `mise exec --flake`. `mise nix` has no `info`, `ls`, `check` or `doctor`: use `jdix` for those.

**Two versions of `mise` with one store:** packages such as gcc, clang and docker, which older versions of `mise` can't install, can stop the cleanup of an older version. Once no tool uses such a package, `mise nix store gc` of the older version ends with `unsupported dependency symlink target` and removes nothing. No package is damaged. Update the older `mise`, or run the cleanup with the newer one.

## Three workflows

### 1. Flake-only projects

A repository with `flake.nix` and `flake.lock` needs no `mise.toml`. Trust the directory once:

```sh
mise trust .
mise exec --flake -- cargo test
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

Pass `--flake` to `mise exec` (`mise x`), `mise run` or `mise env` to add a flake's dev shell to the tools, tasks and variables of `mise.toml`:

```sh
mise exec --flake -- cargo test
mise run --flake check
mise env --flake
```

Write another shell or directory after `=`. With a space, `mise` stops with an error:

```sh
mise exec --flake=.#nightly -- cargo test
mise run --flake=.#ci check
```

- Where the flake and `mise.toml` both have a variable or a program, the flake wins.
- The `shellHook` runs only with `mise exec --flake --hook`.
- `flake.lock` stays authoritative for flake inputs, `mise.lock` for `[tools]` and `[packages]`. Neither edits the other.

::: warning Not in `mise` yet
`mise` 2026.12.18 has no `[flake]` section in `mise.toml` and warns about an unknown field. It ignores `MISE_FLAKE`, and `mise shell` and `mise activate` have no `--flake`. `mise activate` never loads a flake. To load a dev shell when you enter a directory, use [direnv with `jdix`](/guides/dev-shells#direnv-use-flake-devenv).
:::

## Trust and stores

- **Each tool asks for its own trust.** `mise trust` doesn't count for `jdix`, and `jdix trust` doesn't count for `mise`. The same goes for a no: a project that you ignore with `jdix trust --ignore` still works in `mise` if you trusted it there. To ignore it in both, also run `mise trust --ignore .`.
- **Before you trust a flake, `mise` refuses it.** `jdix env` instead [leaves out some variables](/guides/dev-shells#how-shellhook-and-code-bearing-env-vars-work).
- **Private stores are separate.** `mise` keeps its files in `~/.local/share/mise/nix` or `~/.mpkg`, `jdix` in `~/.jdix`.
- **Sandboxing:** `mise exec` and `mise run` accept `--deny-net`, `--deny-write` and `--deny-all`. `mise nix dev` doesn't, because it always runs in a sandbox.
