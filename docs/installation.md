---
title: Installation
description: Install jdix on Linux or macOS via mise, Cargo, or a release binary, plus optional nix symlink and /nix/store setup.
---

# Installation

Install the standalone CLI on Linux (x86-64 or ARM64, glibc or musl) or macOS (Apple Silicon). To use flakes entirely through mise, skip this step and [enable its Nix support](/guides/mise-integration).

## Install methods

Choose one method. All three put the same command on your machine.

::: tabs
== mise
With mise 2026.12.15 or later, install jdix globally.

```sh
mise use -g jdix
```
== Cargo
Build the CLI from crates.io with a Rust toolchain.

```sh
cargo install jdix
```
== Release binary
1. Download the archive for your platform and `SHA256SUMS` from the [latest release](https://github.com/jdx/jdix/releases/latest).
2. Compare the archive's SHA-256 digest with its entry in `SHA256SUMS`. Use `sha256sum` on Linux or `shasum -a 256` on macOS. Stop if they differ.
3. Extract the archive and put `jdix` in a directory on your `PATH`.
:::

Check the store location, sandbox support, binary caches and shim status.

```sh
jdix doctor
```

If you only need a prebuilt tool, you can [run your first package](/getting-started#run-a-package) now.

## Platform requirements

### Linux

- **Substituted packages and catalog tools:** No extra dependencies. Works on any modern Linux distribution with a filesystem supporting extended attributes (`xattr`), file locks, and atomic rename.
- **Sandboxed local builds & isolated shells:** Requires [Bubblewrap](https://github.com/containers/bubblewrap) (`/usr/bin/bwrap`, or on NixOS the one in `environment.systemPackages`) with unprivileged user namespaces enabled. `jdix` never uses a `bwrap` from `PATH`.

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
== NixOS
```nix
# In your configuration, then run: sudo nixos-rebuild switch
environment.systemPackages = [ pkgs.bubblewrap ];
```
:::

::: tip Ubuntu 24.04+ AppArmor & containers
If unprivileged user namespaces are restricted by AppArmor or container seccomp policy, `jdix` fails closed with an actionable diagnostic rather than running builds unsandboxed. See [CI, sandboxes & offline](/guides/ci-and-offline) for container options.
:::

### macOS

Local builds use the built-in Seatbelt sandbox. jdix signs relocated Mach-O binaries itself. The default installation needs no extra volume. See [store options](/guides/system-store) if you need packages at their original paths.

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

The default private installation uses these directories. Check `jdix doctor` and `jdix config files` for your machine.

| Purpose | Default location |
|---|---|
| Private Nix store, relocated prefixes & live roots | `~/.jdix` |
| Source & evaluation cache | `~/.cache/jdix` or `$XDG_CACHE_HOME/jdix` |
| Configuration | `~/.config/jdix/config.toml` or `$XDG_CONFIG_HOME/jdix/config.toml` (plus `nix.conf`) |
| Trust store | `~/.local/state/jdix/trust` or `$XDG_STATE_HOME/jdix/trust` |

Override the root directory with `JDIX_ROOT` (or `MISE_NIX_ROOT` when invoked through `mise`).

## Uninstall

Before removing the binary, undo any optional setup.

- If you installed the `nix` symlink, run `jdix shim remove`.
- If you set up a dedicated `/nix/store`, [check who uses it before teardown](/guides/system-store#remove-the-store). Removing it deletes packages used by mise too.

Remove jdix with the tool you used to install it, or delete the downloaded binary. To reclaim space, remove only the jdix directories you identified above. Private packages are read-only, so you may need `chmod -R u+w ~/.jdix` on the default root first.

Check for `JDIX_ROOT`, `JDIX_CACHE_DIR`, `JDIX_TRUST_DIR`, XDG overrides and the `root` and `cache-dir` settings before deleting anything. Removing the trust directory clears saved approvals **and ignored projects**. It leaves [mise's decisions](/guides/mise-integration#trust-and-stores) intact.
