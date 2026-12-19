---
title: Dev shells & direnv
description: Enter fast interactive Nix dev shells, run commands, export environments for direnv and devenv, and control shellHook execution safely.
---

# Dev shells & direnv

`jdix` evaluates `devShells.<system>.default` (and named shells) natively, captures the `stdenv` environment inside a sandbox, and launches your shell or command directly on your host checkout — with sub-second warm startup.

## Interactive development shells

Enter the default dev shell or a named shell:

```sh
jdix develop
jdix develop .#ci
```

`jdix develop` preserves your live working directory, terminal TTY, and interactive `$SHELL` (or `bash` with the shell's exported functions), while placing the flake's tools, headers, `PKG_CONFIG_PATH`, and environment variables ahead of your host environment.

Run a one-off command inside the dev shell:

```sh
jdix develop -c cargo test
jdix develop .#docs --command npm run build
```

## How `shellHook` and trust work

A flake's `shellHook` can run arbitrary shell code. `jdix` separates **environment assembly** from **code execution**:

1. **Sandboxed capture:** `stdenv` setup runs once inside a sandbox with no network, no credentials, and no access to your home directory. The resulting environment is recorded as plain, verifiable data.
2. **Code-bearing variable filtering:** Environment variables that cause other programs to execute code — such as `BASH_ENV`, `PROMPT_COMMAND`, `LD_PRELOAD`, `DYLD_INSERT_LIBRARIES`, `GIT_SSH_COMMAND`, `NODE_OPTIONS`, and exported shell functions — are marked as code-bearing and dropped whenever a shell is loaded passively (for example via `mise activate` or `jdix print-dev-env` without `--hook`).
3. **Explicit hook execution:** `jdix develop` enables `shellHook` when you explicitly enter a trusted shell (disable it with `--no-hook`). Non-interactive env commands only run hooks when you opt in with `--hook`.

::: tip Never runs on `cd`
Merely discovering or entering a directory with a `flake.nix` never executes `shellHook` or code-bearing variables unless you explicitly trust the project and opt in.
:::

## `direnv` (`use flake`) & `devenv`

With the [opt-in `nix` symlink](/installation#optional-nix-shim-for-direnv-and-scripts) installed, `direnv`'s built-in `use flake` works out of the box:

```sh
# .envrc
use flake
```

```sh
direnv allow
```

Under the hood, `direnv` invokes `nix print-dev-env`, `nix flake metadata`, and `nix profile wipe-history --profile <path>`. `jdix` implements the exact stdout, stderr, `--json`, and exit-code contract for all three so `.envrc` files, `nix-direnv`, and `devenv` projects work unchanged.

You can also inspect the captured environment directly:

```sh
jdix print-dev-env
jdix print-dev-env --json
```

## Fast warm activation

On warm runs, `jdix` avoids both re-evaluation and full-tree re-hashing:

- **Trace-based activation cache:** Records every file, directory listing, and Git metadata field the evaluator actually read. If nothing read by `flake.nix` changed (even if you edited unrelated source files or `README.md`), evaluation is skipped in under a millisecond.
- **Fingerprint-verified store & prefix reuse:** Verifies store objects and relocated inputs via `lstat`/`ctime` fingerprints with automatic fallback to full cryptographic NAR hashing if anything differs.

Together, warm dev-shell startup drops to **~0.2–0.5 s** in rootless mode and **~0.08–0.15 s** with the [opt-in `/nix/store`](/guides/system-store).
