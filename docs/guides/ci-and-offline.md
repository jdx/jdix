---
title: CI, sandboxes & offline
description: Run jdix in GitHub Actions, Buildkite, Docker containers, hermetic sandboxes, and air-gapped offline environments, and reclaim space with safe GC.
---

# CI, sandboxes & offline

`jdix` is designed to work identically on laptops and CI runners without privileged daemons, host Nix installations, or dirty checkouts.

## Using `jdix` in CI

Because `jdix` is a single user-space binary with a self-contained store under `$HOME`, adding it to GitHub Actions or Buildkite takes one step:

```yaml
- uses: jdx/mise-action@v3
- run: |
    mise use -g jdix
    jdix develop -c cargo test
```

Cache `~/.local/share/jdix/store` and `~/.cache/jdix` across runs for fast warm builds. On self-hosted runners where you control the host, running `jdix store setup` once unlocks zero-relocation `/nix/store` speed.

### Linux containers & Bubblewrap

On Linux, local builds run inside Bubblewrap (`/usr/bin/bwrap`) with unprivileged user namespaces (`--unshare-all --unshare-user`).

- **Standard Linux hosts:** Works out of the box once `bubblewrap` is installed.
- **Ubuntu 24.04+ AppArmor:** If `kernel.apparmor_restrict_unprivileged_userns=1` blocks `bwrap`, install or enable Ubuntu's standard `bwrap` AppArmor profile.
- **Docker / Podman containers:** Enable user namespaces (`--security-opt seccomp=unconfined --security-opt apparmor=unconfined` or rootless Podman) when local builds are needed. If all dependencies come from signed binary caches, substitution works without user namespaces.

`jdix` always fails closed when a sandbox cannot be initialized — it never silently falls back to unsandboxed builds.

## Hermetic execution flags

For reproducible scripts, tests, or untrusted projects, isolate commands with explicit denial flags:

```sh
# Block network access during execution
jdix develop --deny-net -c ./scripts/build.sh

# Run against a disposable copy of the checkout (writes disappear on exit)
jdix develop --deny-write -c make check

# Full hermetic sandbox (no network, disposable checkout, clean environment)
jdix run --deny-all .#tool -- --version
```

In `mise`, the same `--deny-net`, `--deny-write`, and `--deny-all` flags apply seamlessly across `mise flake develop`, `mise x --flake .`, and `mise run --flake .`.

## Offline workflows

Once a flake's inputs and closure have been realized once, every operation works completely offline with zero network calls:

```sh
jdix build --offline
jdix develop --offline -c cargo test
jdix run --offline .#app -- --version
```

`jdix` re-verifies receipts, source digests, and cached store objects locally. Any missing uncached input fails closed immediately with the exact store path or flake input that is missing.

## Garbage collection & live roots

`jdix` tracks every active prefix, build result, and running shell/app with **shared leases and live roots**, so garbage collection never deletes objects in use by another terminal or background build:

```sh
# Reclaim unreferenced store objects past the grace period
jdix store gc

# Preview what would be removed without deleting anything
jdix store gc --dry-run

# Inspect store paths and closure sizes
jdix path-info -Sh .#default
```

When used through `mise`, `mise prune` automatically collects unused Nix store objects while preserving active tool installs, `[packages]` library groups, and live flake roots.
