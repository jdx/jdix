---
title: CLI reference
description: Complete command reference for jdix's native CLI, its strict Nix 2.36 compatibility shim (nix / jdix nix), and the 1:1 mise nix mirror.
---

# CLI reference

`jdix` ships **two faces in one binary**:

1. **Native `jdix` CLI (`argv[0] == "jdix"`):** A clean, flat CLI aligned with `mise` — no Nix UX baggage (`profile wipe-history`, `--extra-experimental-features`, nested `flake` subcommands, or automatic `./result` symlinks).
2. **Strict Nix 2.36.x compatibility shim (`argv[0] == "nix"` or `jdix nix <args...>`):** Exact flags, stdout, stderr, `--json` schemas, `./result` symlinks, and exit codes for `direnv`, `devenv`, Makefiles, and CI scripts.

When using [mise](https://mise.jdx.dev), the entire native CLI is also built in 1:1 under `mise nix <cmd>` sharing the same store and trust grants.

## Native `jdix` CLI

### `jdix dev` *(alias: `develop`)*

Launch an interactive development shell on the live checkout using `$SHELL` (or `--bash` for `stdenv` phase functions), or run a command inside it.

```sh
jdix dev [ref] [-- <cmd...>]
```

| Flag | Description |
|---|---|
| `--bash` | Launch `bash` with `stdenv` phase functions loaded instead of `$SHELL` |
| `--no-hook` | Skip running the flake's `shellHook` |
| `--with-packages` | Include `[packages]` libraries when invoked via `mise nix dev` |
| `--deny-net` | Block network access during execution |
| `--deny-write` | Run against a disposable copy of the checkout |
| `--deny-all` | Full hermetic sandbox (no network, disposable checkout, clean env) |
| `--offline` | Reuse verified local inputs with zero network access |

---

### `jdix x` *(alias: `exec`)*

Run a command with a flake dev shell or ad-hoc packages on `PATH`.

```sh
jdix x [ref...] -- <cmd...>
```

Accepts `--hook`, `--deny-net`, `--deny-write`, `--deny-all`, `--offline`, and `--no-build`.

---

### `jdix run`

Build (if needed) and run a flake app or package `mainProgram` directly.

```sh
jdix run [ref] [-- <args...>]
```

Accepts `--deny-net`, `--deny-write`, `--deny-all`, `--offline`, `--no-build`, and `--override-input`.

---

### `jdix env`

Emit shell environment exports without starting a subshell. Skips `shellHook` unless `--hook` is passed.

```sh
jdix env [ref] [--json | --bash | --zsh | --fish] [--hook]
```

---

### `jdix build`

Build one or more flake outputs and print their realized paths. **Does not** create a `./result` symlink by default (pass `-o` / `--out-link` when desired).

```sh
jdix build [ref...] [flags]
```

| Flag | Description |
|---|---|
| `-o, --out-link <path>` | Create an output symlink at `<path>` |
| `--json` | Emit JSON array of `{drvPath, outputs}` objects |
| `--dry-run` | Print what would be fetched or built without executing |
| `--offline` | Fail closed on any input missing from the local store/cache |
| `--no-build` | Fail closed if any derivation requires a local build |
| `-L, --print-build-logs` | Stream local build logs to stderr |
| `--keep-going` | Continue building independent derivations after a failure |
| `--override-input <name> <url>` | Temporarily override a flake input without editing `flake.lock` |

Supports multi-output selectors: `.#zlib^dev`, `.#openssl^out,dev`, `.#pkg^*`.

---

### `jdix eval`

Evaluate a flake attribute path, file (`-f`), or inline Nix expression (`--expr`).

```sh
jdix eval [<ref> | -f <file> | --expr <nix>] [--json] [--raw] [--apply <fn>] [--impure]
```

---

### Flake inspection & lockfile commands

| Command | Description |
|---|---|
| `jdix info [ref] [--json]` | Show resolved URL, revision metadata, and locked inputs (replaces `flake metadata`) |
| `jdix ls [ref] [--json] [--all-systems]` | List flake outputs (`packages`, `devShells`, `apps`, `checks`) (replaces `flake show`) |
| `jdix lock [ref]` | Create or fill missing entries in `flake.lock` |
| `jdix update [input...]` | Refresh all or selected inputs in `flake.lock` |
| `jdix prefetch <ref> [--json]` | Download and verify a flake archive into the local store |

---

### Store, trust & diagnostic commands

| Command | Description |
|---|---|
| `jdix store setup [--dry-run] [--yes]` | Set up an opt-in single-user `/nix/store` (FileVault-encrypted on macOS) |
| `jdix store status` | Check health, permissions, and lock status of `/nix/store` |
| `jdix store teardown [--dry-run] [--yes]` | Delete the user-owned `/nix/store` and reverse setup cleanly |
| `jdix store gc [--dry-run]` | Reclaim unreferenced store objects while protecting live roots and leases |
| `jdix store info [ref...] [-S] [-h] [--json]` | Inspect store paths, NAR hashes, references, and closure sizes |
| `jdix trust [path] [--show [kind] \| --allow <grant> \| --revoke <grant> \| --untrust]` | Inspect, grant, or revoke persistent per-project trust grants (`project`, `hook`, `nix-config`, `go-proxy`, `env:<VAR>`) |
| `jdix doctor` | Check sandbox (`bwrap`/Seatbelt), store health, prefix length, caches, and `nix` symlink status |
| `jdix shim install \| remove` | Install or remove the opt-in `nix` symlink pointing at `jdix` |
| `jdix nix <args...>` | Run any command in strict Nix 2.36.x compatibility mode without creating a symlink |

---

## Strict Nix 2.36.x compatibility mode (`nix` / `jdix nix`)

When invoked via an opt-in `nix` symlink (`argv[0] == "nix"`) or explicitly as `jdix nix <args...>`, `jdix` matches upstream Nix 2.36.1's CLI contract verbatim:

- `nix --version` → `nix (Nix) 2.36.1`
- `nix build` (creates `./result` symlink by default, supports `--no-link`, `-o`, `--print-out-paths`, `--json`, `--dry-run`, `-L`, `--keep-going`)
- `nix run`, `nix shell`, `nix develop` (with `-c`/`--command`), `nix print-dev-env`
- `nix flake metadata|show|lock|update|prefetch`
- `nix eval` (`--raw`, `--json`), `nix path-info`, `nix store gc`
- `nix profile wipe-history --profile <path>` (called by `direnv`'s `use flake`)

Commands tied to NixOS system administration, multi-user daemons, or legacy profiles (`nixos-rebuild`, `nix-env`, `nix-daemon`, remote `--builders`, `--store ssh-ng://...`) are refused with a clear `unsupported` error.
