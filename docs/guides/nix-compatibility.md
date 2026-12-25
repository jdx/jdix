---
title: Nix compatibility & migration
description: Command mapping from Nix to jdix, how to use the drop-in nix shim (jdix nix / argv[0] == nix), and which flags and legacy commands are supported or refused.
---

# Nix compatibility & migration

`jdix` ships two interfaces in one binary:

1. **The native `jdix` CLI:** Flat, ergonomic commands (`jdix dev`, `jdix x`, `jdix build`, `jdix ls`, `jdix update`) that never create `./result` symlinks unless asked and never edit `flake.lock` silently.
2. **The Nix 2.36 compatibility shim (`jdix nix` or a `nix` symlink):** Strict stdout, stderr, `--json`, exit-code, and `nix.conf` parity with upstream Nix 2.36.1 so existing tools (`direnv`, `nix-direnv`, `devenv`, Makefiles, and CI scripts) keep working unchanged.

## Command mapping (`nix` → `jdix`)

| Upstream `nix` | Native `jdix` | Key difference |
|---|---|---|
| `nix develop` | `jdix dev` (alias `develop`) | Starts `$SHELL` by default (pass `--bash` for stdenv Bash functions) |
| `nix develop -c CMD` | `jdix dev -- CMD` | Uses `--` separator |
| `nix shell REFS -c CMD` | `jdix x REFS -- CMD` (alias `exec`) | Data-only by default; skips `shellHook` unless `--hook` is passed |
| `nix run REF -- ARGS` | `jdix run REF -- ARGS` | Refuses targets symlinked outside the store |
| `nix print-dev-env` | `jdix env` | Supports `--bash`, `--zsh`, `--fish`, `--json`; filters untrusted code-bearing vars |
| `nix build REF` | `jdix build REF` | Prints store paths; only creates `./result` when `-o` / `--out-link` is passed |
| `nix flake check` | `jdix check` | Evaluates & builds `checks.<system>` only (use `jdix build --all` for packages) |
| `nix eval` | `jdix eval` | Same `--raw`, `--json`, `--expr`, `-f`, `--apply` flags |
| `nix flake metadata` | `jdix info` | Flat top-level command |
| `nix flake show` | `jdix ls` | Flat top-level command (`--all-systems`, `--json`) |
| `nix flake lock` | `jdix lock` | Never auto-stages untracked `flake.lock` in Git (prints a `git add` command instead) |
| `nix flake update` | `jdix update` | Flat top-level command |
| `nix flake prefetch` | `jdix prefetch` | Flat top-level command |
| `nix path-info` | `jdix store info` | Shows verified metadata (`-r`, `--json`) |
| `nix store gc` | `jdix store gc` | Safe lease-aware GC (`--dry-run`, `--max`) |

## Using the drop-in `nix` shim

Invoke the shim explicitly with `jdix nix <args...>`, or install an opt-in `nix` symlink alongside `jdix`:

```sh
jdix shim install
nix --version
# nix (Nix) 2.36.1
```

`jdix shim install` refuses to overwrite an existing `nix` binary on `PATH`. Remove the symlink anytime with `jdix shim remove`.

### Supported `nix` subcommands

| Command | Supported options |
|---|---|
| `nix build` | `--no-link`, `-o`/`--out-link`, `--print-out-paths`, `--json`, `--dry-run` |
| `nix run` | `<installable> [-- args...]` |
| `nix shell` | `<installables...> [-c/--command ...]` |
| `nix develop` | `-i`/`--ignore-environment`, `-k`/`--keep <var>`, `--profile <path>`, `[-c/--command ...]` |
| `nix print-dev-env` | `--json`, `--profile <path>` |
| `nix eval` | `--raw`, `--json`, `--expr`, `-f`/`--file`, `--apply` |
| `nix path-info` | `-r`/`--recursive`, `-s`/`--size`, `-S`/`--closure-size`, `-h`/`--human-readable`, `--json`, `--json-format` |
| `nix flake metadata` | `--json` |
| `nix flake show` | `--json`, `--all-systems`, `--legacy` |
| `nix flake lock` | `[flake]` (stages untracked `flake.lock` with intent-to-add, matching Nix) |
| `nix flake update` | `[--flake <flake>] [inputs...]` |
| `nix flake prefetch` | `--json` |
| `nix store gc` | `--dry-run`, `--max <bytes>` |
| `nix store forget-receipt` | `<selection>` |
| `nix profile wipe-history` | `[--profile <path>]` |

### Supported global `nix` flags

`--extra-experimental-features` / `--experimental-features` (accepted for script compatibility — flakes are always enabled), `--option <name> <value>`, `--override-input <input> <ref>`, `--accept-flake-config` / `--no-accept-flake-config`, `-v`/`--verbose`, `--quiet`, `--debug`, `-L`/`--print-build-logs`, `--offline`, `--refresh`, `--impure`, `--no-warn-dirty`, `-k`/`--keep-going`, `--system <system>`, `-j`/`--max-jobs <n|auto>`, `--cores <n>`, `--version`, `--help`.

### Configuration differences in shim mode

Unlike the native `jdix` CLI, `jdix nix` / `nix` follows `nix.conf` and `NIX_CONFIG` (including `accept-flake-config`, `warn-dirty`, `system`, `connect-timeout`, and `bash-prompt*`) and does **not** read `JDIX_EXTRA_SUBSTITUTERS` or `JDIX_EXTRA_TRUSTED_PUBLIC_KEYS`. It also runs `shellHook` without prompting for project trust (matching upstream `nix`), except when a project is marked ignored with `jdix trust --ignore` or `strict-trust` is enabled.

## Explicitly refused flags & legacy commands

To fail closed instead of silently doing the wrong thing, the shim refuses unsupported flags and legacy Nix 1.x binaries with an explicit explanation:

- **Refused flags:**
  - `--store` (remote store URIs are out of scope)
  - `--eval-store` (`jdix` evaluates in-process)
  - `--builders` and `--max-jobs 0` (remote builders are out of scope)
  - `--repair` (`jdix` does not rewrite store objects in place; remove and rebuild instead)
  - `--check` and `--rebuild` (comparing a fresh build against an existing output is not yet implemented)
- **Refused legacy binaries (`argv[0]`):** `nix-shell`, `nix-build`, `nix-instantiate`, `nix-store`, `nix-env`, `nix-channel`, `nix-collect-garbage`, `nix-daemon`, `nix-hash`, `nix-prefetch-url`, and `nix-copy-closure`.
