---
title: Configuration
description: Configure jdix via config.toml, jdix.toml, jdix.local.toml, nix.conf, environment variables, the trust store, and mise.toml.
---

# Configuration

Start with defaults. When a command behaves differently between projects, ask jdix which files it read and where the effective value came from.

```sh
jdix config files
jdix config explain offline
```

For example, if `offline` is unexpectedly enabled, look for `JDIX_OFFLINE` before editing a file. `JDIX_OFFLINE` takes precedence over TOML. [Strict trust](/architecture/security#strict-trust) has a special rule. `JDIX_STRICT_TRUST` can enable it but cannot turn off `strict-trust = true` in a file. See [all settings and defaults](/cli/configuration).

## Precedence

Settings resolve from lowest to highest precedence (later wins):

1. Built-in defaults
2. `nix.conf` (`substituters`, `extra-substituters`, `trusted-public-keys`, `extra-trusted-public-keys`, `min-free`, and `max-free`)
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

# Global-only paths and automatic GC ($XDG_CONFIG_HOME/jdix/config.toml only; refused in project files)
# root = "/Users/me/.jdix"
# cache-dir = "/Users/me/.cache/jdix"
# auto-gc = true
# gc-grace-days = 7
# gc-interval-hours = 24
# min-free = 0
# max-free = 0

# Supply Mesa to the programs `run`, `x` and `dev` start on Linux (also global-only)
# gpu = true

# Global-only, off by default: trust exact contents instead of projects
# strict-trust = true
```

### Settings reference

See the [generated settings reference](/cli/configuration) for the full list of settings, types, aliases, defaults, scopes, and CLI/environment bindings generated directly from `jdix.usage.kdl`.

Project files (`jdix.toml`, `.config/jdix.toml`, `jdix.local.toml`, `.config/jdix.local.toml`) can never replace operator caches or keys: their cache and key entries apply additively only when covered by a `nix-config` trust grant.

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

The native `jdix` CLI inherits `substituters`, `extra-substituters`, `trusted-public-keys`, `extra-trusted-public-keys`, `min-free`, and `max-free` from `nix.conf` before overlaying TOML settings. The `nix` shim (`jdix nix ...` or a `nix` symlink) additionally reads `accept-flake-config`, `warn-dirty`, `system`, `connect-timeout`, and `bash-prompt*` from:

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
| `JDIX_AUTO_GC` | Set to `false` or `0` to disable automatic garbage collection |
| `JDIX_GC_GRACE_DAYS` | Days to keep unrooted store prefixes and local builds since last use before routine auto-GC (default `7`) |
| `JDIX_GC_INTERVAL_HOURS` | Minimum hours between routine auto-GC checks (default `24`) |
| `JDIX_MIN_FREE` | Minimum free bytes on the store filesystem before auto-GC evicts oldest unrooted prefixes (`0` disables) |
| `JDIX_MAX_FREE` | Target free bytes when `min-free` triggers auto-GC (`0` frees up to `min-free`) |
| `JDIX_GPU` | Set to `true` to supply Mesa to `run`, `x` and `dev`, like [`--gpu`](/guides/flakes#opengl-and-vulkan-programs-on-linux) |
| `JDIX_OFFLINE` | Set to `1` or `true` to enforce offline mode across all commands |
| `JDIX_SYSTEM` | Default Nix system triple to evaluate for |
| `JDIX_CONNECT_TIMEOUT` | Connection timeout in seconds for binary cache and source fetches |
| `JDIX_WARN_DIRTY` | Set to `false` or `0` to suppress dirty Git tree warnings |
| `JDIX_SUBSTITUTERS` | Comma-separated binary cache URLs, replacing lower-precedence lists (empty disables substitution) |
| `JDIX_EXTRA_SUBSTITUTERS` | Comma-separated binary cache URLs appended after `substituters`. With `JDIX_EXTRA_TRUSTED_PUBLIC_KEYS`, this allows [caches in CI](../guides/ci-and-offline.md#caches-in-ci). Not for `jdix nix` |
| `JDIX_TRUSTED_PUBLIC_KEYS` | Comma-separated Ed25519 keys (`name:base64`), replacing lower-precedence keys |
| `JDIX_EXTRA_TRUSTED_PUBLIC_KEYS` | Comma-separated Ed25519 keys appended after `trusted-public-keys`. Not for `jdix nix` |
| `JDIX_TRUST_DIR` | Override the directory holding the trust store. It must be an absolute path: with any other, `jdix` starts no program of a project, since it could not tell whether you ignore it |
| `JDIX_STRICT_TRUST` | Set to `1` or `true` to turn on [strict trust](/architecture/security#strict-trust). It can't turn off `strict-trust` in `config.toml` |
| `JDIX_SHARE_BUILD_INPUTS` | macOS only. Set to `false` or `0` to give every local build its own directory with private copies of its inputs, instead of [sharing them](/architecture/security#macos-seatbelt) between builds. Changing this can change linker IDs in what is built. Also works in `mise` |
| `JDIX_PROMPT` | Set to `false` to never ask a question, even on a terminal (`MISE_PROMPT=false` works too). Commands that need a confirmation fail with the `--yes` command to run instead |
| `JDIX_PROGRESS` | Set to `false` to show no progress at all, for scripts that read stderr. Builder output still goes to stderr |
| `GOPRIVATE`, `GONOPROXY`, `GOPROXY`, `GOENV`, `GONOSUMDB`, `GOSUMDB` | Your Go settings. They can keep Go modules from the public proxy, and the last two only matter for builders with network access, see [Go modules](../architecture/security.md#go-modules) |
| `CI` | Any value but empty, `0` or `false` turns questions off and prints progress as plain lines |
| `MISE_NIX_ROOT` | Override the private Nix store root when invoked through `mise` |
| `MISE_NIX_INDEX` | Control catalog lookup mode in `mise` (`auto`, `nixpkgs`, or a custom feed URL) |
| `NIX_CONFIG` | Newline-separated `nix.conf` overrides for a single invocation |

## Trust store (`jdix trust`)

`jdix` keeps its answers and grants for each project outside your repositories. `mise trust` is [separate](/guides/mise-integration#trust-and-stores). Manage them anytime with `jdix trust`:

```sh
jdix trust                         # trust the project's code; caches still need a grant
jdix trust --show                  # inspect the answer, grants and pinned digests
jdix trust --allow nix-config      # allow the caches and keys that the project asks for now
jdix trust --allow project         # let every recorded grant count, but trust nothing else
jdix trust --show go-proxy         # list the Go modules of the project, and which are private
jdix trust --allow go-proxy        # let the public Go proxy learn private ones too, by the SHA-256 of go.sum
jdix trust --allow 'go-proxy:module=github.com/acme/*'  # the same by path, in any version (or one: path@version)
jdix trust --attribute hello        # with strict-trust: show the current code of one attribute, and ask
jdix trust --attribute hello --digest <SHA256>  # trust only that code, also without a terminal
jdix trust --revoke nix-config     # remove a grant
jdix trust --untrust               # take trust back, until you type jdix dev there or CI runs it
jdix trust --ignore                # take trust back for good
```

`--allow project` also activates grants for a `shellHook` and for variables that were recorded earlier, so look at `jdix trust --show` first.

`--allow hook` and `--allow env:<VAR>` are deprecated: `jdix trust` covers both. With [strict trust](/architecture/security#strict-trust) it covers only the default dev shell as it is now, and neither kind of grant counts. For another one, run `jdix trust --attribute <ATTR>`, without a terminal with the `--digest` that the refusal prints. A no from `--untrust` or `--ignore` beats every grant. See [one answer for each project](/architecture/security#one-answer-for-each-project).

`--allow` with `nix-config` or `go-proxy` alone shows what it is about and asks, so it needs a terminal. Messages print the form with the digest, which works everywhere.

Grants persist across online and offline runs and, unless the project is ignored, automatically re-prompt only if the pinned digest or value changes.

## `mise.toml` configuration

When using `jdix` through [mise](https://mise.jdx.dev):

```toml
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

See [Using jdix with mise](/guides/mise-integration) for flakes in `mise`.
