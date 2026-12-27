---
title: Dev shells and direnv
description: Choose between an interactive shell, a single command and shell exports. Understand when project hooks run.
---

# Dev shells and direnv

A development shell gives you the tools and variables a project declares in `flake.nix`. Your editor and build commands still work on the same checkout.

::: warning Review the flake first
jdix prepares the environment in a sandbox. The interactive shell, its `shellHook` and the commands you run normally have your user permissions. Typing `jdix dev` can [trust the project](/architecture/security#one-answer-for-each-project) even after the hook changes.
:::

## Interactive development shells

In [your first flake](/guides/first-flake), `jdix dev -- hello --version` uses the package listed in `mkShell`. For another project, run `jdix ls` and look under `devShells` for your system. If it lists `default`, open it with the following command. Type `exit` to return to your original shell.

```sh
jdix dev
```

Use `jdix dev .#ci` for a shell named `ci`. Both commands start `$SHELL`. Choose `--bash` if you need build functions from the Nix standard environment (`stdenv`).

For one command, put it after `--`. The exit status belongs to the command.

```sh
jdix dev -- cargo test
```

Use `jdix dev --no-hook` to skip the hook. [`jdix x -- cargo test`](/cli/x) also skips it by default and filters some variables for untrusted projects.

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

`jdix env` skips `shellHook` unless you pass `--hook` (Bash only). JSON follows the same filtering rules as shell exports. For the unfiltered Nix record use `jdix nix print-dev-env --json`. Treat that output as data. Shells can [evaluate strings assigned to integer variables](/architecture/security#code-bearing-environment-variables).

## How `shellHook` and code-bearing env vars work

**Changing directories** does nothing on its own. jdix installs no automatic hook. If your shell calls `jdix env` on entry, that call normally uses existing trust decisions. In [CI](/guides/ci-and-offline#trust-in-ci), it can apply all project variables for that run without saved approval, unless strict trust or another exception applies. [direnv works differently](#direnv-use-flake-devenv).

**Preparing the environment** runs `stdenv` setup in a sandbox without your home, credentials or network. On macOS, setup can [leave a process running in the sandbox](/architecture/security#macos-seatbelt).

**Applying the environment** changes which programs your shell can find. Without project approval, `jdix env` and `jdix x` filter variables such as `BASH_ENV`, `LD_PRELOAD`, `PYTHONPATH`, `GOPROXY` and `JDIX_*`. They report omissions on stderr. Earlier grants for individual variables can still apply. Check the [complete filtering rules](/architecture/security#code-bearing-environment-variables) before relying on them.

Even with filtering, `PATH` can point to the project's programs. A prompt that calls `git` by name could run the project's copy. Avoid applying an environment you don't trust.

**Running a hook** depends on how the command starts. A [direct terminal command](/architecture/security#what-counts-as-typed) can record approval. A script may prompt or fail without a terminal. [CI](/guides/ci-and-offline#trust-in-ci) normally grants approval for one run. Use `jdix trust --show` to inspect the saved decision, or enable [strict trust](/architecture/security#strict-trust) to review changes.

## `direnv` (`use flake`) & `devenv`

If your `.envrc` uses `use flake`, direnv needs a `nix` command on `PATH`. Install the [compatibility shim](/guides/nix-compatibility) if you want jdix to handle those calls.

::: warning Review both .envrc and flake.nix before granting access
`direnv allow` authorizes loading the full environment, including `shellHook`. direnv asks again when `.envrc` changes. Editing `flake.nix` alone doesn't trigger another prompt. Ignored projects still fail, and [strict trust](/architecture/security#strict-trust) requires approval for the shell.
:::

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

The shim supports calls such as `nix print-dev-env`, `nix flake metadata` and `nix profile wipe-history`. Check the [supported options](/guides/nix-compatibility#supported-nix-subcommands) if your integration uses additional flags.

::: tip Note on network builders in `.envrc`
Entering a directory via `direnv` never starts [networked fixed-output builders](/architecture/security#fixed-outputs-with-network-access) for an untrusted project. Run `jdix trust` (or `jdix dev`) once in the repo if your dev shell requires them.
:::

## Fast warm activation

jdix records the files, directory entries and Git metadata the evaluator read. Editing an unrelated file can leave that record valid, so [the next shell can reuse the evaluation](/guides/flakes#when-a-flake-is-evaluated-again). The store also tracks file metadata to avoid hashing unchanged files on each run.
