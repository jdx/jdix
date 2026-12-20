---
title: Configuration
description: Configure jdix via config.toml, jdix.toml, jdix.local.toml, nix.conf, environment variables, the shared trust store, and mise.toml.
---

# Configuration

`jdix` works out of the box with zero configuration. Settings are declared in one typed registry (`usage_rs::config`) and resolved with full origin tracking across command-line flags, `JDIX_*` environment variables, native TOML files, and `nix.conf`.

## Precedence

Settings resolve from lowest to highest precedence (later wins):

1. Built-in defaults
2. `nix.conf` (`substituters`, `extra-substituters`, `trusted-public-keys`, and `extra-trusted-public-keys`)
3. System XDG config: `$XDG_CONFIG_DIRS/jdix/config.toml` (default `/etc/xdg/jdix/config.toml`)
4. User global config: `$XDG_CONFIG_HOME/jdix/config.toml` (default `~/.config/jdix/config.toml`)
5. Project TOML files from farthest ancestor to the current directory, and within each directory:
   - `.config/jdix.toml`
   - `.config/jdix.local.toml`
   - `jdix.toml`
   - `jdix.local.toml`
6. `JDIX_*` environment variables
7. Command-line flags (`--offline`, `--system`, `--no-warn-dirty`)

Use `jdix.local.toml` or `.config/jdix.local.toml` (typically gitignored) for personal per-checkout overrides without modifying tracked project files.

## Native TOML configuration (`config.toml` / `jdix.toml`)

Canonical keys use `kebab-case` (matching `nix.conf`), and `snake_case` aliases (`extra_substituters`, `connect_timeout`, `warn_dirty`, etc.) are accepted without warnings. Unknown keys, type mismatches, and global-only settings placed in a project file fail closed.

```toml
# Additional binary caches (Cachix, Attic, corporate mirror)
extra-substituters = ["https://my-team.cachix.org"]
extra-trusted-public-keys = [
  "my-team.cachix.org-1:BASE64_KEY=",
]

# Network and evaluation defaults
offline = false
connect-timeout = 10
warn-dirty = true
# system = "aarch64-linux"

# Global-only paths ($XDG_CONFIG_HOME/jdix/config.toml only; refused in project files)
# root = "/Users/me/.jdix"
# cache-dir = "/Users/me/.cache/jdix"
```

### Settings reference

| Key | Type | Default | Scope | CLI / Env | Description |
|---|---|---|---|---|---|
| `substituters` | `list<string>` | `["https://cache.nixos.org"]` | any* | `JDIX_SUBSTITUTERS` | Binary cache URLs (`https://` or `file://`) consulted in order |
| `extra-substituters` | `list<string>` | `[]` | any* | `JDIX_EXTRA_SUBSTITUTERS` | Additional binary cache URLs appended after `substituters` |
| `trusted-public-keys` | `list<string>` | `["cache.nixos.org-1:..."]` | any* | `JDIX_TRUSTED_PUBLIC_KEYS` | Ed25519 keys (`name:base64`) trusted to sign binary cache narinfos |
| `extra-trusted-public-keys` | `list<string>` | `[]` | any* | `JDIX_EXTRA_TRUSTED_PUBLIC_KEYS` | Additional Ed25519 public keys appended after `trusted-public-keys` |
| `offline` | `bool` | `false` | any | `--offline`, `JDIX_OFFLINE` | Disable network access and fail on uncached inputs or store objects |
| `system` | `option<string>` | host system | any | `--system`, `JDIX_SYSTEM` | Nix system triple to evaluate for |
| `connect-timeout` | `uint` | `10` | any | `JDIX_CONNECT_TIMEOUT` | Connection timeout in seconds for binary cache and source fetches |
| `warn-dirty` | `bool` | `true` | any | `--no-warn-dirty`, `JDIX_WARN_DIRTY` | Warn when evaluating a flake from a dirty Git working tree |
| `root` | `option<path>` | `~/.jdix` | `global` | `JDIX_ROOT` | Private store root (must be an absolute directory outside `/nix`) |
| `cache-dir` | `option<path>` | `$XDG_CACHE_HOME/jdix` | `global` | `JDIX_CACHE_DIR` | Source and lock resolution cache directory |

\* Project files (`jdix.toml`, `.config/jdix.toml`, `jdix.local.toml`, `.config/jdix.local.toml`) can never replace operator caches or keys: their cache and key entries apply additively only when covered by a `nix-config` trust grant.

## Inspecting and editing settings (`jdix config`)

`jdix config` (aliased as `jdix settings`) inspects effective values, explains provenance across every layer, lists active files, and updates TOML configuration files:

```sh
jdix config                                   # list every setting and its effective value
jdix config --json                            # machine-readable JSON with types, defaults, and origins
jdix config get substituters                  # print one setting's value
jdix config explain substituters              # show which file, env var, or grant produced the value
jdix config files                             # list active nix.conf and TOML files in load order
jdix config set offline true --local          # write to jdix.local.toml (or .config/jdix.local.toml)
jdix config set connect-timeout 20 --global   # write to $XDG_CONFIG_HOME/jdix/config.toml
jdix config unset offline --local             # remove a setting from a file
```

## `nix.conf` compatibility

The native `jdix` CLI inherits `substituters`, `extra-substituters`, `trusted-public-keys`, and `extra-trusted-public-keys` from `nix.conf` before overlaying TOML settings. The `nix` shim (`jdix nix ...` or a `nix` symlink) additionally reads `accept-flake-config`, `warn-dirty`, `system`, `connect-timeout`, and `bash-prompt*` from:

1. `$NIX_CONF_DIR/nix.conf` (default `/etc/nix/nix.conf`)
2. `$XDG_CONFIG_DIRS/nix/nix.conf` (default `/etc/xdg/nix/nix.conf`) and `$XDG_CONFIG_HOME/nix/nix.conf` (or `$NIX_USER_CONF_FILES`)
3. `NIX_CONFIG` environment variable

```ini
extra-substituters = https://my-team.cachix.org
extra-trusted-public-keys = my-team.cachix.org-1:BASE64_KEY=
```

## Environment variables

| Variable | Description |
|---|---|
| `JDIX_ROOT` | Override the root directory for the private store and prefixes (useful when `$HOME` is long) |
| `JDIX_CACHE_DIR` | Override the directory for downloaded sources and lock resolutions |
| `JDIX_OFFLINE` | Set to `1` or `true` to enforce offline mode across all commands |
| `JDIX_SYSTEM` | Default Nix system triple to evaluate for |
| `JDIX_CONNECT_TIMEOUT` | Connection timeout in seconds for binary cache and source fetches |
| `JDIX_WARN_DIRTY` | Set to `false` or `0` to suppress dirty Git tree warnings |
| `JDIX_SUBSTITUTERS` | Comma-separated binary cache URLs, replacing lower-precedence lists (empty disables substitution) |
| `JDIX_EXTRA_SUBSTITUTERS` | Comma-separated binary cache URLs appended after `substituters` |
| `JDIX_TRUSTED_PUBLIC_KEYS` | Comma-separated Ed25519 keys (`name:base64`), replacing lower-precedence keys |
| `JDIX_EXTRA_TRUSTED_PUBLIC_KEYS` | Comma-separated Ed25519 keys appended after `trusted-public-keys` |
| `JDIX_TRUST_DIR` | Override the directory holding the shared trust grant store |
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
jdix trust --allow nix-config      # approve flake.nix or project TOML substituters & public keys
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
