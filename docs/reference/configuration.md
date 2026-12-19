---
title: Configuration
description: Configure jdix via nix.conf, environment variables, flake nixConfig trust grants, and mise.toml settings.
---

# Configuration

`jdix` works out of the box with zero configuration and respects standard `nix.conf` files alongside `mise.toml` settings.

## `nix.conf`

`jdix` reads configuration in order from:

1. `/etc/nix/nix.conf` (if present)
2. `~/.config/nix/nix.conf` (if present)
3. `~/.config/jdix/nix.conf` (highest file precedence)
4. Command-line flags and `NIX_CONFIG`

Common settings:

```ini
# Additional binary caches (e.g. Cachix, Attic, corporate mirror)
extra-substituters = https://my-team.cachix.org
extra-trusted-public-keys = my-team.cachix.org-1:BASE64_KEY=

# Replace default substituters completely
# substituters = https://cache.nixos.org https://my-team.cachix.org

# Disable local builds (fail closed on any cache miss)
max-jobs = 0

# Bound parallel build cores
cores = 8

# Allow fallback to local builds when a substituter is unreachable
fallback = true
```

## Environment variables

| Variable | Description |
|---|---|
| `JDIX_ROOT` | Override the root directory for the private store and prefixes (useful when `$HOME` is long) |
| `JDIX_STORE` | Set to `/nix/store` to use an opted-in single-user system store (or `auto`) |
| `JDIX_OFFLINE` | Set to `1` to enforce offline mode across all commands |
| `MISE_NIX_ROOT` | Override the private Nix store root when invoked through `mise` |
| `MISE_NIX_INDEX` | Control catalog lookup mode in `mise` (`auto`, `nixpkgs`, or a custom feed URL) |
| `NIX_CONFIG` | Newline-separated `nix.conf` overrides for a single invocation |

## Trust grants (`flake.nix` `nixConfig` & hooks)

`jdix` stores per-project trust decisions outside your repositories in `~/.config/jdix/trusted-settings.json`.

- **Substituters & keys (`nixConfig`):** Ignored with a warning until explicitly accepted via `--accept-flake-config` or saved in your trust grants.
- **Shell hooks:** Explicit `jdix develop` or `--hook` on a trusted project runs `shellHook`; passive activation never does.
- **Public Go module proxy:** Scoped by reviewed module version or `go.sum` digest so private Go module paths are never leaked to `proxy.golang.org`.

## `mise.toml` configuration

When using `jdix` through [mise](https://mise.jdx.dev):

```toml
# Attach a flake's devShell as a composable environment layer
flake = "." # or ".#ci"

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

See [Using jdix with mise](/guides/mise-integration) for full precedence rules and lockfile behavior.
