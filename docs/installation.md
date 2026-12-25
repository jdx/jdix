---
title: Installation
description: Install jdix on Linux or macOS via mise, Cargo, or a release binary, plus optional nix symlink and /nix/store setup.
---

# Installation

`jdix` ships as a single binary for Linux (`x86_64`, `aarch64`; glibc and musl) and macOS (`arm64`).

## Install methods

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

- **Apple Silicon (`aarch64-darwin`):** Zero extra dependencies. Sandboxed local builds use macOS's built-in Seatbelt (`sandbox-exec`), and relocated Mach-O binaries are ad-hoc signed in-process without invoking Xcode or `/usr/bin/codesign` on the hot path.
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
| Private Nix store, relocated prefixes & live roots | `~/.jdix` |
| Source & evaluation cache | `$XDG_CACHE_HOME/jdix` |
| Configuration | `$XDG_CONFIG_HOME/jdix/config.toml` (plus `nix.conf`) |
| Trust store | `$XDG_STATE_HOME/jdix/trust` |

Override the root directory with `JDIX_ROOT` (or `MISE_NIX_ROOT` when invoked through `mise`).

## Uninstall

If you opted into `/nix/store`, `jdix store teardown` removes the store and (on macOS) the `mise-pkg-nix` APFS volume, fstab/synthetic entries, and unlock daemon. That deletes every package in it, also those of `mise`, so skip it if `mise` still uses that store. If you installed the `nix` symlink, run `jdix shim remove`. Then delete the directories of `jdix`, and remove the binary the way you installed it:

```sh
jdix store teardown   # only if you ran `jdix store setup`
jdix shim remove      # only if you ran `jdix shim install`
chmod -R u+w ~/.jdix  # packages are read-only, so `rm` alone fails
rm -rf ~/.jdix ~/.cache/jdix ~/.config/jdix ~/.local/state/jdix
```

Before you do:

- These directories belong to `jdix` alone. `~/.local/state/jdix` has the answers that you gave with `jdix trust`. What you trusted with `mise trust` is [separate](/guides/mise-integration#trust-and-stores) and stays.
- If you set `JDIX_ROOT`, `JDIX_CACHE_DIR` or `JDIX_TRUST_DIR`, or `root` or `cache-dir` in `~/.config/jdix/config.toml`, delete those directories instead of the default ones. The root needs the `chmod` as well.
- With an `XDG_*_HOME` variable, it is the `jdix` directory in there.
