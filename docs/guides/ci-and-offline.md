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
    mise trust --allow project
    mise nix dev -- cargo test
```

Or with standalone `jdix`:

```sh
jdix trust --allow project
jdix dev --no-hook -- cargo test
```

Cache `~/.local/share/jdix/store` and `~/.cache/jdix` across runs for fast warm builds. On self-hosted runners where you control the host, running `jdix store setup` once unlocks zero-relocation `/nix/store` speed.

### Non-interactive trust grants

In non-interactive shells and CI, `jdix` never prompts and always fails closed if a required grant (`project`, `hook`, `nix-config`, or `go-proxy`) is missing, printing the exact `jdix trust --allow <grant>` (or `mise trust --allow <grant>`) command needed. Without an `env:<VAR>` grant, `jdix env` and `jdix x` leave that variable out, print the command that allows it, and go on.

A project with Go dependencies needs a `go-proxy` grant, because `proxy.golang.org` and, for large modules, `storage.googleapis.com` learn the names of its modules. The error prints the command for the current `go.sum`, for example `jdix trust --allow go-proxy=sha256:<digest> .`, and the digest changes with that file. To keep one command in CI, allow the module paths instead: `jdix trust --allow 'go-proxy:module=github.com/acme/*'`. A remote flake cannot get this grant: clone it and build the clone. If the job sets `GOPRIVATE`, `GONOPROXY` or `GOPROXY`, the build also stops for a module without a grant that these keep from the public proxy ([details](../architecture/security.md#go-modules)).

With [`strict-trust`](../architecture/security.md#strict-trust), a yes covers only the current code, so a job needs a new one after each change to its dev shell. For CI, leave it off, unless that is what you want.

`jdix` asks a question only when stdin and stderr are both terminals, `CI` is unset or `0`/`false`, no AI coding agent runs the command, and `JDIX_PROMPT` (or `MISE_PROMPT`) is not `false`. CI systems such as Buildkite give steps a pseudo-terminal that nobody types into, which is why `CI` alone turns questions off. A command that needs a confirmation it cannot get fails with the exact command to run, such as `jdix store setup --yes`. No variable ever approves a trust question. In CI and for agents, progress is printed as plain lines instead of spinners.

### Linux containers & Bubblewrap

On Linux, local builds run inside Bubblewrap (`/usr/bin/bwrap`) with unprivileged user namespaces (`--unshare-all --unshare-user`).

- **Standard Linux hosts:** Works out of the box once `bubblewrap` is installed (verify with `jdix doctor`).
- **Ubuntu 24.04+ AppArmor:** If `kernel.apparmor_restrict_unprivileged_userns=1` blocks `bwrap`, install or enable Ubuntu's standard `bwrap` AppArmor profile.
- **Docker / Podman containers:** Enable user namespaces and unmasked `/proc` (`--security-opt seccomp=unconfined --security-opt apparmor=unconfined --security-opt systempaths=unconfined`, or rootless Podman) when local builds are needed — note that relaxing these security options weakens isolation between the container and the host. If all dependencies come from signed binary caches, substitution (`--no-build`) works without user namespaces.

`jdix` always fails closed when a sandbox cannot be initialized — it never silently falls back to unsandboxed builds.

## Hermetic execution flags

For reproducible scripts, tests, or untrusted projects, isolate commands with `--deny-*` flags (matching `mise`):

```sh
# Block network access during execution
jdix dev --deny-net -- ./scripts/build.sh

# Run against a disposable copy of the checkout (writes disappear on exit)
jdix dev --deny-write -- make check

# Full hermetic sandbox (no network, disposable checkout, clean environment)
jdix run --deny-all .#tool -- --version
```

In `mise`, the exact same `--deny-net`, `--deny-write`, and `--deny-all` flags apply across `mise nix dev`, `mise x --flake .`, and `mise run --flake .`.

## Busy servers

Shared CI addresses often hit rate limits. When a source host or binary cache answers with a temporary error (HTTP 408, 429, 500, 502, 503 or 504), `jdix` sends the request up to five times, waiting 1, 2, 4 and 8 seconds, or as long as `Retry-After` asks if that is a minute or less. If several binary caches are configured, it asks each of them once, then repeats the request only to those that gave a temporary error. Failed connections, other errors and failed verification are never retried.

## Offline workflows

Once a flake's inputs, closure, and trust grants are in place, every operation works completely offline with zero network calls and without re-supplying approval flags:

```sh
jdix build --offline
jdix dev --offline -- cargo test
jdix run --offline .#app -- --version
```

`jdix` re-verifies receipts, source digests, and cached store objects locally. Any missing uncached input fails closed immediately with the exact store path or flake input that is missing.

## Garbage collection & live roots

`jdix` tracks every active prefix, build result, and running shell/app with **shared leases and live roots**, so garbage collection never deletes objects in use by another terminal or background build.

**Automatic garbage collection** is enabled by default across both standalone `jdix` and `mise`:

- **Throttled & non-blocking:** Routine collection checks at most once every 24 hours (`gc-interval-hours`) and skips silently if another process is using the store. Low-space collection triggered when free space drops below `min-free` bypasses `gc-interval-hours`.
- **Grace period (LRU):** Keeps unrooted outputs for 7 days since last use (`gc-grace-days`) so recently reused `jdix run`, `jdix x`, and `jdix dev` closures stay warm.
- **Disk-space thresholds:** Honors `min-free` and `max-free` (from `config.toml` or `nix.conf`), evicting oldest unrooted outputs when free space drops below `min-free`.
- **Opt-out:** Set `auto-gc = false` in `$XDG_CONFIG_HOME/jdix/config.toml` or export `JDIX_AUTO_GC=false`.

You can also run collection manually at any time:

```sh
# Reclaim unreferenced store objects immediately
jdix store gc

# Preview what would be removed without deleting anything
jdix store gc --dry-run

# Inspect store paths, NAR hashes, references, and closure sizes
jdix store info .#default
```

When used through `mise`, automatic GC, `mise prune`, and `mise nix store gc` operate on the same shared store while preserving active tool installs, `[packages]` library groups, and live flake roots.
