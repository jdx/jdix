---
title: FAQ
description: Find answers about using jdix alongside Nix, mise, direnv, private caches and WSL.
---

# FAQ

## Do I need to install `jdix` separately if I already use `mise`?

[mise](https://mise.jdx.dev) embeds the jdix engine. You can build packages, run apps and use a dev shell through mise. Install jdix for an interactive `jdix dev` shell, `jdix doctor`, `jdix ls` or the `nix` shim. The tools keep [separate trust decisions and private stores](/guides/mise-integration#trust-and-stores).

## Can `jdix` coexist with an existing Nix or Lix installation?

Yes. Keep the default private store and leave the `nix` command alone. To compare behavior, try `jdix nix flake show` alongside `nix flake show`. The [optional store setup](/guides/system-store#coexistence-with-upstream-nix) refuses an existing Nix installation.

## Does `jdix` replace NixOS?

No. You can evaluate a system configuration with `jdix build --dry-run .#nixosConfigurations.myhost.config.system.build.toplevel`. Replace `myhost` with the host name in your flake. Building a complete system, installing it and switching configurations are [outside the current scope](/why-jdix#where-compatibility-ends).

## Why does a graphical program fail with `eglInitialize failed`?

The program may be looking for GPU drivers in a NixOS-specific location. On Linux, try `jdix run --gpu nixpkgs#alacritty` to supply Mesa. See [OpenGL and Vulkan](/guides/flakes#opengl-and-vulkan-programs-on-linux).

## Does it work with `direnv` and `devenv`?

Yes, through the [`nix` shim](/guides/dev-shells#direnv-use-flake-devenv). Review the flake as well as `.envrc` before running `direnv allow`. The hook can change without triggering another direnv prompt.

## Does `/nix/store` work with FileVault on macOS?

Yes. If FileVault is active, setup creates an encrypted APFS volume. The system keychain holds its passphrase and a LaunchDaemon unlocks it at boot. [Review the setup steps](/guides/system-store#filevault-encryption-on-macos) before making system changes.

## Can I use Cachix, Attic, or a private binary cache?

Yes. [Configure the URL and signing key](/guides/caches-and-catalog) together. Trusting a project alone doesn't authorize its cache. In CI, set both values in the job configuration.

## Why does Linux local building need Bubblewrap?

Bubblewrap isolates the build and mounts its inputs at the paths the builder expects. Downloading a prebuilt package doesn't require Bubblewrap. [`jdix build --no-build`](/cli/build) refuses local builds but still allows direct downloads pinned by hash.

## Why write an MIT-licensed implementation instead of wrapping Nix or Lix?

Tools such as mise can call the [Rust libraries](/reference/rust-api) directly. Their users don't need a separate Nix installation.

## What about Windows?

Use the Linux release inside WSL2. The project publishes binaries for x86-64 and ARM64 Linux and for Apple Silicon Macs.

## Why is it called `jdix`?

It combines `jdx`, the author's handle, with the `-ix` in Nix.
