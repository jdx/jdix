---
title: Configuration
description: Configure jdix via jdix.toml, config.toml, nix.conf, environment variables, the shared trust store, and mise.toml.
---

# Configuration

`jdix` works out of the box with zero configuration. It reads native TOML configuration (`jdix.toml` and `$XDG_CONFIG_HOME/jdix/config.toml`) alongside standard `nix.conf` files and `mise.toml`.

## Native configuration (`jdix.toml` / `config.toml`)

Global config lives at `$XDG_CONFIG_HOME/jdix/config.toml` (default `~/.config/jdix/config.toml`), with optional per-project overrides in `jdix.toml`:

```toml
# Additional binary caches (Cachix, Attic, corporate mirror)
extra_substituters = ["https://my-team.cachix.org"]
extra_trusted_public_keys = [
  "my-team.cachix.org-1:BASE64_KEY=",
]

# Use the opt-in single-user /nix/store when available ("auto", "rootless", or "/nix/store")
store = "auto"

# Parallel build jobs and cores
cores = 8
fallback = true
```

## `nix.conf` compatibility

`jdix` also reads `substituters`, `extra-substituters`, `trusted-public-keys`, `extra-trusted-public-keys`, `max-jobs`, `cores`, and `fallback` automatically from:

1. `/etc/nix/nix.conf` (if present)
2. `~/.config/nix/nix.conf` (if present)
3. `NIX_CONFIG` environment variable

```ini
extra-substituters = https://my-team.cachix.org
extra-trusted-public-keys = my-team.cachix.org-1:BASE64_KEY=
max-jobs = 0
```

## Environment variables

| Variable | Description |
|---|---|
| `JDIX_ROOT` | Override the root directory for the private store and prefixes (useful when `$HOME` is long) |
| `JDIX_STORE` | Force `rootless` or `/nix/store` (defaults to `auto`) |
| `JDIX_OFFLINE` | Set to `1` to enforce offline mode across all commands |
| `JDIX_PROMPT` | Set to `false` to never ask a question, even on a terminal (`MISE_PROMPT=false` works too). Commands that need a confirmation fail with the `--yes` command to run instead |
| `JDIX_PROGRESS` | Set to `false` to show no progress at all, for scripts that read stderr. Builder output still goes to stderr |
| `CI` | Any value but empty, `0` or `false` turns questions off and prints progress as plain lines |
| `MISE_FLAKE` | Attach a flake reference to `mise` commands for the current shell |
| `MISE_NIX_ROOT` | Override the private Nix store root when invoked through `mise` |
| `MISE_NIX_INDEX` | Control catalog lookup mode in `mise` (`auto`, `nixpkgs`, or a custom feed URL) |
| `NIX_CONFIG` | Newline-separated `nix.conf` overrides for a single invocation |

## Shared trust store (`jdix trust` / `mise trust`)

`jdix` and `mise` share one persistent per-project trust store outside your repositories. Manage grants anytime with `jdix trust` (or `mise trust`):

```sh
jdix trust --show                  # inspect grants and pinned digests
jdix trust --allow project         # base trust (eval, realization, stdenv env capture)
jdix trust --allow hook            # pin current shellHook SHA-256
jdix trust --allow nix-config      # approve flake.nix substituters & public keys
jdix trust --allow go-proxy        # approve reviewed go.sum SHA-256 or Go modules
jdix trust --allow env:PYTHONPATH  # allow a specific code-bearing env var on data-only paths
jdix trust --revoke hook           # revoke one grant
jdix trust --untrust               # revoke all grants for the project
```

Grants persist across online and offline runs and automatically re-prompt only if the pinned digest or value changes.

## `mise.toml` configuration

When using `jdix` through [mise](https://mise.jdx.dev):

```toml
# Attach a flake's devShell beneath [tools] and [env]
[flake]
ref = "." # or ".#ci"

[settings]
# Prefer signed Nix catalog builds for supported registry tools
nix.prefer = true

# Opt into the single-user /nix/store created by `mise nix store setup`
nix.system_store = true

[tools]
"nix:jq" = "1.8.2"

[packages]
"nix:openssl" = "*"
"nix:zlib" = "*"
```

See [Using jdix with mise](/guides/mise-integration) for full precedence rules (`--flake` > `mise.toml` > `[flake]`) and lockfile behavior.
