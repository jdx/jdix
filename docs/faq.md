---
title: FAQ
description: Answers to common questions about jdix — coexistence with Nix, mise integration, FileVault, Docker, Cachix, direnv, NixOS, licensing, and the name.
---

# FAQ

## Do I need to install `jdix` separately if I already use `mise`?

Not for building, running and developing flakes: `mise` embeds the `jdix` engine, with `mise nix <cmd>` and `--flake`. You need `jdix` for commands that [`mise nix` doesn't have](/guides/mise-integration), and for a `nix` symlink for `direnv` or Makefiles. The two keep separate private stores and ask for trust separately.

## Can `jdix` coexist with an existing Nix or Lix installation?

Yes. By default `jdix` stores everything under `$HOME` and never touches `/nix` or shadows `nix` on `PATH`. Even if you run `jdix store setup`, it explicitly detects and refuses any existing Nix installation (`/nix/var/nix/db`, daemon sockets, or `nix-daemon` services) so it can never corrupt or take over a Nix-managed store.

## Does `jdix` replace NixOS?

No. `jdix` targets **developer workflows and CI** — flakes, dev shells, packages, apps, and native libraries on Linux and macOS. It can evaluate a NixOS system closure (`jdix build --dry-run .#nixosConfigurations.<host>.config.system.build.toplevel`). It cannot build a complete one yet, and it does not install, activate or switch to one. Operating-system management (`nixos-rebuild`), multi-user build daemons, and legacy `nix-env` profiles are currently out of scope.

## Why does a graphical program fail with `eglInitialize failed`?

Programs from nixpkgs look for GPU drivers where only NixOS puts them. Run the program with `--gpu`, for example `jdix run --gpu nixpkgs#alacritty`, to supply Mesa. See [OpenGL and Vulkan programs on Linux](/guides/flakes#opengl-and-vulkan-programs-on-linux).

## Does it work with `direnv` and `devenv`?

Yes. Install the opt-in `nix` symlink (`jdix shim install`), or invoke `jdix nix <args...>`. In strict Nix-compatibility mode (`argv[0] == "nix"`), `direnv`'s `use flake` (as well as `nix-direnv` and `devenv`) runs directly against `jdix` via `nix print-dev-env`, `nix flake metadata`, and `nix profile wipe-history`.

## Does `/nix/store` work with FileVault on macOS?

Yes. When FileVault is enabled, `jdix store setup` automatically creates an encrypted case-sensitive APFS volume, stores a random 256-bit passphrase in `/Library/Keychains/System.keychain` (scoped to `diskutil` and `security`), and installs a minimal `root:wheel` LaunchDaemon to unlock and mount `/nix` at boot. There is no unencrypted bypass when FileVault is on. See [Rootless & `/nix/store`](/guides/system-store).

## Can I use Cachix, Attic, or a private binary cache?

Yes. Configure `extra-substituters` and `extra-trusted-public-keys` in `~/.config/jdix/config.toml` (or standard `nix.conf`), or allow what a flake's `nixConfig` asks for with the command that the warning prints. For a flake from the internet there is no such command: use your own configuration, or clone the flake. In CI, set `JDIX_EXTRA_SUBSTITUTERS` and `JDIX_EXTRA_TRUSTED_PUBLIC_KEYS`. Every `.narinfo` signature and NAR digest is verified before extraction.

## Why does Linux local building need Bubblewrap?

To match Nix's sandboxed builds without requiring root or a privileged daemon, `jdix` uses Bubblewrap (`/usr/bin/bwrap`) with unprivileged user namespaces to mount your private store read-only at `/nix/store` and isolate the network, filesystem, and environment. Substitution from binary caches does not require Bubblewrap.

## Why write an MIT-licensed implementation instead of wrapping Nix or Lix?

Two reasons:

1. **Zero host dependency:** Users of `mise` and `jdix` shouldn't have to install a system daemon or modify `/nix` just to clone a project and run `cargo test`.
2. **MIT embeddability:** Upstream Nix and Lix are LGPL-2.1 C++. An MIT-licensed Rust library lets `mise` and other developer tools embed the evaluator, store, relocator, and builder directly with no `unsafe` code and no C++ toolchain dependency.

## What about Windows?

`jdix` targets Linux (`x86_64`, `aarch64`) and Apple Silicon macOS (release binaries are not published for Intel Macs) because nixpkgs packages and Nix derivation builders are Unix-native. On Windows, use `jdix` inside WSL2, where rootless Linux mode works natively.

## Why is it called `jdix`?

It's a play on `jdx` (the author's handle) + the `-ix` suffix shared by the Nix ecosystem (`Nix`, `Lix`, `Tvix`, `Snix`). Yes, we know how it sounds out loud.
