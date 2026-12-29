---
title: Using jdix with mise
description: Use flakes in mise with mise nix and --flake, and see how mise's flake support differs from jdix.
---

# Using `jdix` with `mise`

If you already use [mise](https://mise.jdx.dev), you can run a flake without installing jdix. Choose `mise exec --flake` to work in your checkout or `mise nix` for commands such as build and update.

Check the [mise Nix documentation](https://mise.jdx.dev/dev-tools/backends/nix.html) for the latest options. Enable experimental support first.

```sh
mise settings experimental=true
```

## `mise nix`

Choose a command for the task. The last two rows change the lock file.

| Task | Command |
| --- | --- |
| Run a command in a sandboxed shell | `mise nix dev -- cargo test` |
| Build a package | `mise nix build .#server` |
| Run a formatter | `mise nix run .#formatter -- --check` |
| Print a store path | `mise nix eval .#server` |
| Inspect the dedicated store | `mise nix store status` |
| Reclaim unreferenced objects | `mise nix store gc` |
| Create or complete `flake.lock` | `mise nix lock` |
| Refresh the nixpkgs input | `mise nix update nixpkgs` |

See [store setup and removal](/guides/system-store) before using `mise nix store setup` or `mise nix store teardown`.

`mise nix dev` needs a command, and that command runs without network access. For everyday work in your checkout use `mise exec --flake`. `mise nix` has no `info`, `ls`, `check` or `doctor`: use `jdix` for those.

**Two versions of `mise` with one store:** packages that older versions of `mise` can't install can stop the cleanup of an older version. Examples are gcc, clang and docker, and on macOS also python3, git and most others that need Apple's SDK. Once no tool uses such a package, `mise nix store gc` of the older version ends with `unsupported dependency symlink target` or `invalid dependency directory`. It then removes nothing, not even other unused packages, and damages nothing. Update the older `mise`, or run the cleanup with the newer one.

The same goes for packages from a cache that doesn't state the hash and size of its downloads (`FileHash` and `FileSize`), such as `cache.numtide.com`. Older versions of `mise` and `jdix` stop with `missing narinfo field` when they clean up a store that has one, or use it offline.

## Three workflows

### 1. Flake-only projects

A repository with `flake.nix` and `flake.lock` needs no `mise.toml`. Review the flake before granting trust. [mise and jdix keep separate decisions](#trust-and-stores).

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
- **Other providers.** `nix:` works alongside Conda (`conda:`) and Homebrew (`brew:`) in `[packages]` and alongside Aqua/Cargo/core backends in `[tools]`.
- **Opt-in Nix preference:** Set `nix.prefer = true` to prefer the signed Nix catalog for supported registry tools while keeping explicit backends and existing `mise.lock` pins authoritative.

### 3. Mixed projects (`flake.nix` + `mise.toml`)

You can configure a project's flake persistently in `mise.toml` with a `[flake]` section, set `MISE_FLAKE` in your environment, or pass `--flake` to `mise exec` (`mise x`), `mise run`, `mise env` or `mise shell` to add a flake's dev shell to the tools, tasks and variables of `mise.toml`:

```toml
# mise.toml
[flake]
ref = "."
```

```sh
mise exec --flake -- cargo test
mise run --flake check
mise env --flake
mise shell --flake
```

Write another shell or directory after `=`. With a space, `mise` stops with an error:

```sh
mise exec --flake=.#nightly -- cargo test
mise run --flake=.#ci check
```

- Selection priority increases from `[flake]` in `mise.toml`, through `MISE_FLAKE`, to `--flake` on the command line and a task's own `flake` setting.
- Persistent `[flake]` sits below project `[tools]` and `[env]`; an explicit `--flake` overrides them so the flake wins.
- The `shellHook` runs only with `mise exec --flake --hook`.
- `flake.lock` stays authoritative for flake inputs, `mise.lock` for `[tools]` and `[packages]`. Neither edits the other.
- `mise activate` never runs untrusted flake hooks. To load a full dev shell automatically when you enter a directory, you can also use [direnv with `jdix`](/guides/dev-shells#direnv-use-flake-devenv).

## Trust and stores

- **Each tool asks for its own trust.** `mise trust` doesn't count for `jdix`, and `jdix trust` doesn't count for `mise`. The same goes for a no: a project that you ignore with `jdix trust --ignore` still works in `mise` if you trusted it there. To ignore it in both, also run `mise trust --ignore .`.
- **Before you trust a flake, `mise` refuses it.** `jdix env` instead [leaves out some variables](/guides/dev-shells#how-shellhook-and-code-bearing-env-vars-work).
- **Private stores are separate.** `mise` keeps its files in `~/.local/share/mise/nix` or `~/.mpkg`, `jdix` in `~/.jdix`.
- **Sandboxing:** `mise exec` and `mise run` accept `--deny-net`, `--deny-write` and `--deny-all`. `mise nix dev` doesn't, because it always runs in a sandbox.
