---
title: Getting started
description: Clone an existing Nix flake and run its dev shell, packages, and apps in minutes — without installing Nix or configuring /nix.
---

# Getting started

`jdix` lets you work with existing Nix flakes immediately. You do not need to install Nix, run `nix-daemon`, grant root privileges, or create `/nix`.

## 1. Install `jdix`

::: tabs
== mise
```sh
mise use -g jdix
```
== Shell
```sh
curl -fsSL https://jdix.jdx.dev/install.sh | sh
```
== Cargo
```sh
cargo install jdix
```
== Homebrew
```sh
brew install jdx/tap/jdix
```
:::

Verify the installation:

```sh
jdix --version
```

## 2. Clone any Nix project and enter its dev shell

Clone a repository with a `flake.nix` and `flake.lock` and launch its development shell:

```sh
git clone https://github.com/oxalica/nil
cd nil
jdix develop
```

Or run a single command inside the shell without leaving your terminal:

```sh
jdix develop -c cargo test
```

What happens under the hood:

1. `jdix` evaluates `flake.nix` natively using your pinned `flake.lock` inputs — without modifying your checkout or touching `flake.lock`.
2. Prebuilt dependencies are downloaded from `cache.nixos.org` (and any configured substituters), verified against Ed25519 signatures and NAR hashes, and stored in your private store under `$HOME`.
3. Anything missing from the binary cache builds locally inside a sandbox (Bubblewrap on Linux, Seatbelt on macOS).
4. On subsequent runs, trace-based evaluation caching and file-fingerprint reuse skip unchanged work so warm dev shells start in a fraction of a second.

## 3. Build packages and run flake apps

Build the default package (or a named package/output):

```sh
jdix build
jdix build .#docs
jdix build .#zlib^dev
```

Run a flake app directly without installing it globally:

```sh
jdix run
jdix run nixpkgs#jq -- --version
```

Launch a temporary shell with ad-hoc packages:

```sh
jdix shell nixpkgs#ripgrep nixpkgs#fd -c rg --version
```

## 4. Optional: drop-in `nix` compatibility

If your workflow relies on `direnv` (`use flake`), `devenv`, Makefiles, or CI scripts that invoke `nix` directly, enable the opt-in `nix` symlink:

```sh
jdix shim install
nix --version
# nix (Nix) 2.36.1
```

When invoked as `nix` through `argv[0]`, `jdix` presents Nix's CLI contract (`print-dev-env`, `build`, `develop`, `flake metadata`, `eval`, `path-info`, and `profile wipe-history`) so upstream tooling works unchanged.

## 5. Next steps

- **[Using jdix with mise](/guides/mise-integration)** — combine flakes with `mise.toml` tools, tasks, and native `[packages]` libraries.
- **[Rootless vs `/nix/store`](/guides/system-store)** — understand private relocation and when to opt into a single-user `/nix/store` (including FileVault-encrypted APFS volumes on macOS).
- **[Caches & signed catalog](/guides/caches-and-catalog)** — configure Cachix/Attic substituters and see how the signed R2 catalog speeds up tool installs.
- **[Security & trust model](/architecture/security)** — learn how sandboxes, `shellHook` trust, and fail-closed verification protect your machine.
