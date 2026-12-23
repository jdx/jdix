---
title: Dev shells & direnv
description: Enter fast interactive Nix dev shells with jdix dev, export shell environments with jdix env, use direnv and devenv unchanged, and manage shellHook and env trust safely.
---

# Dev shells & direnv

`jdix` evaluates `devShells.<system>.default` (and named shells) natively, captures the `stdenv` environment inside a sandbox, and launches your interactive shell or command directly on your live checkout — with sub-second warm startup.

## Interactive development shells

Enter the default dev shell or a named shell using `jdix dev` (alias `develop`):

```sh
jdix dev
jdix dev .#ci
```

`jdix dev` launches your `$SHELL` directly on your live working directory with full TTY support (pass `--bash` when you want `stdenv`'s bash phase functions loaded). To run a single command inside the shell:

```sh
jdix dev -- cargo test
jdix dev .#docs -- npm run build
```

*(To run a command with ad-hoc packages or a dev shell without running `shellHook` by default, use `jdix x`.)*

## Exporting shell environments (`jdix env`)

Emit shell exports for your current shell or scripts without spawning a subshell:

```sh
jdix env --zsh
jdix env --bash
jdix env --fish
jdix env --json
```

`jdix env` is data-only by default — it skips `shellHook` unless you explicitly pass `--hook`, and leaves out [code-bearing and steering variables](#how-shellhook-and-code-bearing-env-vars-work) in every format, including `--json`. For the unfiltered record that Nix prints, use `jdix nix print-dev-env --json`. The values in the JSON are plain text: before you turn them into Bash or zsh code, [leave out the variables that are integers there](/architecture/security#code-bearing-environment-variables).

## How `shellHook` and code-bearing env vars work

A flake's `shellHook` and certain environment variables can trigger arbitrary code execution. `jdix` separates **environment assembly** from **code execution** using its unified per-project trust store (`jdix trust`, shared with `mise trust`):

1. **Sandboxed capture:** `stdenv` setup runs once inside a sandbox with no network, no credentials, and no access to your home directory. The resulting environment is recorded as plain, verifiable data.
2. **Scoped `hook` grant:** `jdix dev` prompts once to approve `shellHook` (with `[v]iew` to inspect it) and pins the grant to the hook's SHA-256. It never re-prompts online or offline unless the hook text changes. Pass `--no-hook` to skip it.
3. **Code-bearing variable filtering:** On data-only paths (`jdix env`, `jdix x`, `mise activate`, `mise shell`), code-bearing variables are dropped by default so entering a directory never runs untrusted code:
   - **Runtime search paths** (`PYTHONPATH`, `RUBYLIB`, `PERL5LIB`, `LD_LIBRARY_PATH`, `NODE_OPTIONS`): can be approved per-project with `jdix trust --allow env:PYTHONPATH`. Grants apply only once the project itself is trusted (`jdix trust`).
   - **Shell/loader injection variables** (`BASH_ENV`, `PROMPT_COMMAND`, `LD_PRELOAD`, `DYLD_INSERT_LIBRARIES`, `BASH_FUNC_*`, `GIT_SSH_COMMAND`, `DIRENV_*`): stay strictly gated behind explicit `--hook` / `dev` or an explicit `env:<VAR>` grant.
   - **Steering variables** (`CI`, `JDIX_*`, `MISE_*`, `NIX_CONFIG`, `GOPROXY`, `HTTPS_PROXY` and [others](/architecture/security#steering-variables)): change what jdix, mise, Nix or Go trust or fetch. Only `jdix env` and `jdix x` leave these out so far, and `jdix trust --allow env:GOPROXY` lets one through. Without a project's own `GOPRIVATE`, Go may ask the public proxy for the names of private modules.
   - **Bash functions**, such as stdenv's `buildPhase`: `jdix env` leaves them out too. To run a build phase, use `jdix dev`. `jdix trust --allow env:BASH_FUNC_buildPhase` lets a single function through, by its exact name, if that has only letters, digits and `_`. An approved `shellHook` with `--hook` lets all of them through.
   - **Numbers of the shells**, such as `SECONDS`, `HISTSIZE` or `TMOUT`: Bash and zsh evaluate them, so they only come in with a plain number like `5000`.
   - Whenever a variable is dropped on a data-only path, `jdix` prints one actionable line on stderr with the exact `trust --allow env:<VAR>` command. A flake that is not a local project has nowhere to record a grant, so the line says that instead.

::: tip Never runs on `cd`
Merely discovering or entering a directory with a `flake.nix` never executes `shellHook` or code-bearing variables unless you have explicitly granted trust.
:::

## `direnv` (`use flake`) & `devenv`

With the [opt-in `nix` symlink](/installation#optional-nix-shim-for-direnv-and-scripts) installed on `PATH` (or with a host Nix installation), `direnv`'s built-in `use flake` works out of the box:

```sh
# .envrc
use flake
```

```sh
direnv allow
```

In Nix-compatibility mode (`argv[0] == "nix"` or `jdix nix`), `jdix` implements the exact `nix print-dev-env`, `nix flake metadata`, and `nix profile wipe-history --profile <path>` stdout, stderr, `--json`, and exit-code contract expected by `direnv`, `nix-direnv`, and `devenv`.

## Fast warm activation

On warm runs, `jdix` avoids both re-evaluation and full-tree re-hashing:

- **Saved evaluations:** Records every file, directory listing, and Git metadata field of your project that the evaluator actually read. If none of them changed (even if you edited unrelated source files or `README.md`), the next run reuses the result: it doesn't start the evaluator or read inputs such as nixpkgs. See [when a flake is evaluated again](/guides/flakes#when-a-flake-is-evaluated-again).
- **Fingerprint-verified store & prefix reuse:** Verifies store objects and relocated inputs via `lstat`/`ctime` fingerprints with automatic fallback to full cryptographic NAR hashing if anything differs.

Together, warm dev-shell startup drops to **~0.2–0.5 s** in rootless mode and **~0.08–0.15 s** with the [opt-in `/nix/store`](/guides/system-store).
