---
title: CLI reference
description: Complete command reference for the jdix CLI and its drop-in nix compatibility mode.
---

# CLI reference

`jdix` implements the modern Nix flake command surface with matching flags, `--json` schemas, and exit codes. When invoked through a `nix` symlink (`argv[0] = nix`), the same commands run in drop-in Nix compatibility mode.

## Core flake commands

### `jdix build`

Build one or more flake packages or store-path installables.

```sh
jdix build [installable...] [flags]
```

| Flag | Description |
|---|---|
| `--no-link` | Do not create a `result` symlink in the working directory |
| `-o, --out-link <path>` | Write the output symlink to `<path>` instead of `result` |
| `--print-out-paths` | Print realized output paths to stdout |
| `--json` | Emit JSON array of `{drvPath, outputs}` objects |
| `--dry-run` | Print what would be fetched or built without executing |
| `-L, --print-build-logs` | Stream local build logs to stderr |
| `--keep-going` | Continue building independent derivations after a failure |
| `--offline` | Fail closed on any input missing from the local store/cache |
| `--override-input <name> <url>` | Temporarily override a flake input without modifying `flake.lock` |

Supports multi-output selectors such as `.#zlib^dev`, `.#openssl^out,dev`, and `.#pkg^*`.

---

### `jdix develop`

Launch an interactive development shell or run a command inside it.

```sh
jdix develop [installable] [-c|--command <cmd> [args...]] [flags]
```

| Flag | Description |
|---|---|
| `-c, --command <cmd> [args...]` | Execute `<cmd>` inside the dev shell instead of starting an interactive shell |
| `--no-hook` | Skip running the flake's `shellHook` |
| `--deny-net` | Block network access inside the shell |
| `--deny-write` | Run against a disposable copy of the checkout |
| `--deny-all` | Full hermetic sandbox (no network, disposable checkout, clean env) |
| `--offline` | Reuse verified local inputs with zero network access |
| `--accept-flake-config` | Prompt to trust `nixConfig` settings declared in `flake.nix` |

---

### `jdix run`

Build (if needed) and execute a flake app or package `mainProgram`.

```sh
jdix run [installable] [flags] [-- args...]
```

Accepts `--deny-net`, `--deny-write`, `--deny-all`, `--offline`, and `--override-input`. Arguments after `--` are passed straight to the app.

---

### `jdix shell`

Start a shell or run a command with ad-hoc packages added to `PATH`.

```sh
jdix shell <installable...> [-c|--command <cmd> [args...]]
```

---

### `jdix print-dev-env`

Print a shell script (or `--json` structure) that applies a flake's development environment — used by `direnv`'s `use flake` and shell integrations.

```sh
jdix print-dev-env [installable] [--json] [--hook]
```

---

### `jdix eval`

Evaluate a Nix expression or flake attribute path.

```sh
jdix eval [installable | --expr <nix>] [--raw] [--json] [--apply <fn>]
```

---

## Flake management (`jdix flake`)

| Command | Description |
|---|---|
| `jdix flake metadata [ref] [--json]` | Display resolved URL, revision metadata, and locked inputs |
| `jdix flake show [ref] [--json]` | List flake outputs (`packages`, `devShells`, `apps`, `checks`) |
| `jdix flake lock [ref]` | Create or update missing entries in `flake.lock` |
| `jdix flake update [input...]` | Refresh all or selected inputs in `flake.lock` |
| `jdix flake prefetch <ref> [--json]` | Download and verify a flake archive into the local store |

---

## Store, shim & utility commands

| Command | Description |
|---|---|
| `jdix store setup [--dry-run] [--yes]` | Set up an opt-in single-user `/nix/store` (FileVault-encrypted on macOS) |
| `jdix store status` | Inspect health, permissions, and lock status of `/nix/store` |
| `jdix store teardown [--dry-run] [--yes]` | Delete the user-owned `/nix/store` and reverse setup cleanly |
| `jdix store gc [--dry-run]` | Reclaim unreferenced store objects while protecting live roots and leases |
| `jdix path-info [installable...] [-S] [-h] [--json]` | Inspect store paths, NAR hashes, references, and closure sizes |
| `jdix profile wipe-history --profile <path>` | History cleanup compatibility subcommand called by `direnv` |
| `jdix shim install \| remove` | Install or remove the opt-in `nix` symlink pointing at `jdix` |
| `jdix --version` | Prints `jdix <version> (compatible with Nix 2.36.1)` (or `nix (Nix) 2.36.1` when invoked as `nix`) |

## Out-of-scope Nix commands

Commands tied to NixOS system administration, multi-user daemons, or legacy profiles (`nixos-rebuild`, `nix-env`, `nix-daemon`, remote `--builders`, `--store ssh-ng://...`) are intentionally refused with a clear `unsupported` error message.
