---
title: Installation
description: Install jdix on Linux or macOS via mise, shell installer, Cargo, or Homebrew, plus optional nix symlink and /nix/store setup.
---

# Installation

`jdix` ships as a single static-friendly binary for Linux (`x86_64`, `aarch64`) and macOS (`arm64`, `x86_64`).

::: info Early development
`jdix` is pre-1.0 and under active development. The workspace libraries (`jdix-lib` and `jdix-*`) are live on `main` and integrated with `mise`; the standalone `jdix` CLI crate is reserved on crates.io and rolling out in phases.
:::

## Install methods

::: tabs
== mise (recommended)
```sh
mise use -g jdix
```
== Shell script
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

Verify your installation and host capabilities at any time:

```sh
jdix doctor
```

`jdix doctor` checks sandbox availability (`bwrap` or Seatbelt), store health, relocation prefix length, configured binary caches, and `nix` symlink status.

## Platform requirements

### Linux

- **Substituted packages and catalog tools:** No extra dependencies. Works on any modern Linux distribution with a filesystem supporting extended attributes (`xattr`), file locks, and atomic rename.
- **Sandboxed local builds & isolated shells:** Requires [Bubblewrap](https://github.com/containers/bubblewrap) (`/usr/bin/bwrap`) with unprivileged user namespaces enabled.

::: tabs
== Ubuntu / Debian
```sh
sudo apt-get install -y bubblewrap
```
== Fedora / RHEL
```sh
sudo dnf install -y bubblewrap
```
== Arch Linux
```sh
sudo pacman -S bubblewrap
```
:::

::: tip Ubuntu 24.04+ AppArmor & containers
If unprivileged user namespaces are restricted by AppArmor or container seccomp policy, `jdix` fails closed with an actionable diagnostic rather than running builds unsandboxed. See [CI, sandboxes & offline](/guides/ci-and-offline) for container options.
:::

### macOS

- **Apple Silicon (`aarch64-darwin`) and Intel (`x86_64-darwin`):** Zero extra dependencies. Sandboxed local builds use macOS's built-in Seatbelt (`sandbox-exec`), and relocated Mach-O binaries are ad-hoc signed in-process without invoking Xcode or `/usr/bin/codesign` on the hot path.
- **Optional `/nix/store` for maximum speed:** Run `jdix store setup` to create a single-user APFS volume at `/nix` (automatically encrypted when FileVault is enabled). See [Rootless & `/nix/store`](/guides/system-store).

## Optional `nix` shim for `direnv` and scripts

`jdix` never shadows an existing Nix installation automatically. To expose `jdix` as `nix` for tools like `direnv`, `devenv`, and Makefiles:

```sh
jdix shim install
```

This places a `nix` symlink alongside `jdix` (refusing if another `nix` binary already occupies the target path). Remove it anytime with:

```sh
jdix shim remove
```

## Storage locations

By default, `jdix` keeps everything inside your user directories and never touches `/nix` or your repository checkouts:

| Purpose | Default location |
|---|---|
| Private Nix store | `$XDG_DATA_HOME/jdix/store` (or `~/.mpkg` when `$HOME` is long) |
| Relocated prefixes & live roots | `$XDG_DATA_HOME/jdix/prefixes` |
| Source & evaluation cache | `$XDG_CACHE_HOME/jdix` |
| Configuration & shared trust store | `$XDG_CONFIG_HOME/jdix/config.toml` (plus `nix.conf`) |

Override the root directory with `JDIX_ROOT` (or `MISE_NIX_ROOT` when invoked through `mise`).

## Uninstall

Remove the binary and delete your local data/cache directories. If you opted into `/nix/store`, run `jdix store teardown` first to cleanly remove the store and (on macOS) the `mise-pkg-nix` APFS volume, fstab/synthetic entries, and unlock daemon:

```sh
jdix store teardown   # only if you ran `jdix store setup`
rm -rf ~/.local/share/jdix ~/.cache/jdix ~/.config/jdix
```
