---
title: Getting started
description: Clone an existing Nix flake and run its dev shell, packages, and apps in minutes — without installing Nix or configuring /nix.
---

# Getting started

`jdix` lets you work with existing Nix flakes immediately. You do not need to install Nix, run `nix-daemon`, grant root privileges, or create `/nix`.

## 1. Install `jdix`

::: tabs
== mise (recommended)
```sh
mise use -g jdix
```
== Cargo
```sh
cargo install jdix
```
== Release binary
Download the archive for your platform and `SHA256SUMS` from the
[latest release](https://github.com/jdx/jdix/releases/latest), check it, and put
`jdix` on your `PATH`.
:::

`mise use -g jdix` needs mise 2026.12.15 or later.

Check your environment (sandbox, store, prefix length, caches):

```sh
jdix doctor
```

*(Already using `mise`? `mise` embeds the same engine under `mise nix <cmd>` with no separate `jdix` install required.)*

## 2. Clone any Nix project and enter its dev shell

Clone a repository with a `flake.nix` and `flake.lock` and launch its development shell:

```sh
git clone https://github.com/oxalica/nil
cd nil
jdix dev
```

Or run a single command inside the dev shell without leaving your terminal:

```sh
jdix dev -- cargo test
```

What happens under the hood:

1. `jdix` trusts the project because you typed the command there, and says so. Its `shellHook` then runs without a question, and its variables also apply when you enter the directory. `jdix trust --untrust` takes that back, and after `jdix trust --ignore`, `jdix` runs nothing of the project outside of the sandbox by itself: `jdix dev` and `jdix run` fail. `jdix build` still builds it in the sandbox, and `jdix x -- CMD` still runs the command that you name.
2. `flake.nix` evaluates natively against `flake.lock` without modifying your checkout or touching `flake.lock`.
3. Prebuilt dependencies download from `cache.nixos.org` (and any configured substituters), verify against Ed25519 signatures and NAR hashes, and land in your private store under `$HOME`.
4. Anything missing from the binary cache builds locally inside a sandbox (Bubblewrap on Linux, Seatbelt on macOS).
5. On subsequent runs, trace-based evaluation caching and file-fingerprint reuse skip unchanged work so warm dev shells start in a fraction of a second.

## 3. Build packages, execute tools, and run flake apps

Build the default package (or a named package/output) — `jdix build` prints realized store paths and keeps your checkout clean without creating a `./result` symlink unless you pass `-o`:

```sh
jdix build
jdix build .#docs
jdix build .#zlib^dev -o ./result-dev
```

Run a flake app directly without installing it globally:

```sh
jdix run
jdix run nixpkgs#jq -- --version
```

Execute any command with ad-hoc Nix packages on `PATH`:

```sh
jdix x nixpkgs#ripgrep nixpkgs#fd -- rg --version
```

Inspect flake metadata, outputs, and lockfile inputs with flat top-level commands:

```sh
jdix info
jdix ls
jdix update nixpkgs
```

## 4. Optional: drop-in `nix` compatibility

`jdix` carries two faces in one binary: the clean native `jdix` CLI above, plus a strict Nix 2.36.x compatibility shim via `jdix nix <args...>` or an opt-in `nix` symlink (`argv[0] == "nix"`):

```sh
jdix shim install
nix --version
# nix (Nix) 2.36.1
```

With the symlink enabled, `direnv` (`use flake`), `devenv`, Makefiles, and CI scripts that shell out to `nix` keep working unchanged.

## 5. Next steps

- **[Using jdix with mise](/guides/mise-integration)** — combine flakes with `mise.toml` tools, tasks, and native `[packages]` libraries under one unified `mise nix` namespace.
- **[Rootless vs `/nix/store`](/guides/system-store)** — understand private relocation and when to opt into a single-user `/nix/store` (including FileVault-encrypted APFS volumes on macOS).
- **[Caches & signed catalog](/guides/caches-and-catalog)** — configure Cachix/Attic substituters and see how the signed R2 catalog speeds up tool installs.
- **[Security & trust model](/architecture/security)** — learn how sandboxes and the unified persistent `trust` store protect your machine.
