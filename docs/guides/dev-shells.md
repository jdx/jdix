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

### Programs you build in a shell

A program that you link in a dev shell on Linux finds the shell's libraries by itself, also when you start it outside the shell. As with Nix, it names their directories, so it stops working once `jdix store gc` removes that shell. Open the shell and link it again.

`NIX_STORE` is not exported: `nix` would take it for its own store directory. In the shell's Bash it is an ordinary variable with the directory below which the shell's packages are, for functions such as `patchShebangs`. A project that sets `NIX_STORE` itself keeps its value.

## Exporting shell environments (`jdix env`)

Emit shell exports for your current shell or scripts without spawning a subshell:

::: tabs
== zsh
```sh
eval "$(jdix env --zsh)"
```
== Bash
```sh
eval "$(jdix env --bash)"
```
== fish
```fish
jdix env --fish | source
```
== JSON
```sh
jdix env --json
```
:::

`jdix env` is data-only by default — it skips `shellHook` unless you explicitly pass `--hook` (Bash only), and without a yes to the project it leaves out [code-bearing and steering variables](#how-shellhook-and-code-bearing-env-vars-work), except those with an earlier `env:<VAR>` grant, in every format, including `--json`. For the unfiltered record that Nix prints, use `jdix nix print-dev-env --json`. The values in the JSON are plain text: before you turn them into Bash or zsh code, [leave out the variables that are integers there](/architecture/security#code-bearing-environment-variables).

## How `shellHook` and code-bearing env vars work

A flake's `shellHook` and certain environment variables can trigger arbitrary code execution. `jdix` separates **environment assembly** from **code execution** using its unified per-project trust store (`jdix trust`):

1. **Sandboxed capture:** `stdenv` setup runs once inside a sandbox with no network, no credentials, and no access to your home directory. The resulting environment is recorded as plain, verifiable data. This works on Linux and macOS and needs no trust yet. On macOS a setup can [leave a process running](/architecture/security#macos-seatbelt) in that sandbox.
2. **One answer for the project:** when you type `jdix dev` in a project of your own, `jdix` trusts it, says so, and runs its `shellHook`. After that nothing asks again, also when the hook changes. In CI it runs without recording anything. If `make` or most scripts run it on your terminal, it asks ([what counts as typed](/architecture/security#what-counts-as-typed)). Without a terminal, `jdix dev` fails with the command to run until the project is trusted. Pass `--no-hook` to skip the hook. The [security page](/architecture/security#one-answer-for-each-project) has the whole table.
3. **Code-bearing variable filtering:** without a yes to the project, data-only paths (`jdix env`, `jdix x`) leave these variables out. That limits what the project can change, but [its programs are still on `PATH`](/architecture/security#programs-of-a-project-you-do-not-trust). (`mise` [refuses an untrusted flake](/guides/mise-integration#trust-and-stores) instead, and `mise activate` loads none.) Two exceptions: a variable that you allowed earlier with a single `env:<VAR>` grant still comes through, and in CI `jdix env` and `jdix x` apply them all, for that run:
   - **Runtime search paths** (`PYTHONPATH`, `RUBYLIB`, `PERL5LIB`, `LD_LIBRARY_PATH`, `NODE_OPTIONS`).
   - **Shell/loader injection variables** (`BASH_ENV`, `PROMPT_COMMAND`, `LD_PRELOAD`, `DYLD_INSERT_LIBRARIES`, `BASH_FUNC_*`, `GIT_SSH_COMMAND`, `DIRENV_*`).
   - **Steering variables** (`CI`, `CLAUDECODE`, `JDIX_*`, `MISE_*`, `NIX_CONFIG`, `GOPROXY`, `HTTPS_PROXY` and [others](/architecture/security#steering-variables)): change what jdix, mise, Nix or Go trust or fetch. Only `jdix env` and `jdix x` leave these out so far. Without a project's own `GOPRIVATE`, Go may ask the public proxy for the names of private modules.
   - **Bash functions**, such as stdenv's `buildPhase`, and the shell's own `BASH`. To run a build phase, trust the project or use `jdix dev`.
   - **Numbers of the shells**, such as `SECONDS`, `COLUMNS` or `TMOUT`: Bash and zsh evaluate them, so without a yes they only come in with a plain number like `80`.
   - **Your shell history** (`HISTFILE`, `HISTFILESIZE`, `HISTSIZE`, `SAVEHIST`).
   - `jdix` names them in one line on stderr, with the `jdix trust` command that lets them through.

On macOS, `DEVELOPER_DIR`, `SDKROOT`, `TOOLCHAINS`, `COMPILER_PATH`, `CCC_OVERRIDE_OPTIONS` and `CFFIXED_USER_HOME` are not passed on before trust either.

::: tip What happens on `cd`
`jdix` has no shell hook of its own, so entering a directory does nothing unless your shell or another tool loads the environment there. With `jdix env`, `jdix` then starts nothing of the project outside of the sandbox before you trust it: it doesn't run the `shellHook`, doesn't ask whether to run it, and doesn't trust the project. [`direnv`](#direnv-use-flake-devenv) works differently. The project's code-bearing variables and shell functions apply only if you trust the project, by `jdix trust` or by typing a command such as `jdix dev` there, or one by one with an earlier `env:<VAR>` grant. In CI they apply for that run. After `jdix trust --ignore`, `jdix` starts nothing of the project outside of the sandbox by itself, so `jdix dev` and `jdix run` fail. `jdix build` in the sandbox and `jdix x -- CMD`, which runs the command that you name, still work.
:::

::: warning Projects you don't trust
Once a project's environment is applied, a program that is started by name can be the project's, also one that your prompt or another tool starts. If you don't trust a project, don't work in its shell, and don't run builds there either.
:::

## `direnv` (`use flake`) & `devenv`

With the [opt-in `nix` symlink](/installation#optional-nix-shim-for-direnv-and-scripts) installed on `PATH`, `direnv`, `nix-direnv`, and `devenv` work out of the box without installing upstream Nix:

```sh
jdix shim install
```

::: tabs
== direnv (`.envrc`)
```sh
# .envrc
use flake
```
```sh
direnv allow
```
== Named dev shell
```sh
# .envrc
use flake .#ci
```
== devenv
```sh
# .envrc (standard devenv flake setup)
use flake . --impure
```
:::

In Nix-compatibility mode (`argv[0] == "nix"` or `jdix nix`), `jdix` implements the exact `nix print-dev-env`, `nix flake metadata`, and `nix profile wipe-history --profile <path>` stdout, stderr, `--json`, and exit-code contract expected by `direnv`, `nix-direnv`, and `devenv`. See [Nix compatibility & migration](/guides/nix-compatibility) for full shim details.

::: warning `direnv allow` is your answer for the project
`use flake` loads the whole environment, as with Nix: it runs the `shellHook` and applies every variable and function, also without `jdix trust`. `direnv` asks again when the `.envrc` changes, not when `flake.nix` does. So run `direnv allow` only for a project that you trust. After `jdix trust --ignore`, `use flake` fails. With [strict trust](/architecture/security#strict-trust), it fails until you approve the shell.
:::

::: tip Note on network builders in `.envrc`
Entering a directory via `direnv` never starts [networked fixed-output builders](/architecture/security#fixed-outputs-with-network-access) for an untrusted project. Run `jdix trust` (or `jdix dev`) once in the repo if your dev shell requires them.
:::

## Fast warm activation

On warm runs, `jdix` avoids both re-evaluation and full-tree re-hashing:

- **Saved evaluations:** Records every file, directory listing, and Git metadata field of your project that the evaluator actually read. If none of them changed (even if you edited unrelated source files or `README.md`), the next run reuses the result: it doesn't start the evaluator or read inputs such as nixpkgs. See [when a flake is evaluated again](/guides/flakes#when-a-flake-is-evaluated-again).
- **Fingerprint-verified store & prefix reuse:** Verifies store objects and relocated inputs via `lstat`/`ctime` fingerprints with automatic fallback to full cryptographic NAR hashing if anything differs.

Together, warm dev-shell startup drops to **~0.2–0.5 s** in rootless mode and **~0.08–0.15 s** with the [opt-in `/nix/store`](/guides/system-store).
