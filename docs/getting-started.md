---
title: Getting started
description: Run jq without a project, then inspect a local flake and choose a shell, package or app.
---

# Getting started

You can run a package with jdix even if you've never written a Nix expression. Try `jq`, a command-line tool for reading JSON, on Linux or an Apple Silicon Mac. The first package download needs an internet connection.

## Install jdix

With mise 2026.12.15 or later, run the following command to put `jdix` on your `PATH`.

```sh
mise use -g jdix
```

You can also [install with Cargo or a release binary](/installation). If you only want to work with flakes through mise, [use its built-in commands](/guides/mise-integration).

First, check the evaluator. This expression needs no downloads.

```sh
jdix eval --expr '6 * 7'
```

You should see `42`. If the command fails, run [`jdix doctor`](/guides/troubleshooting) to check your installation.

## Run a package

Try this in any directory. You don't need a project or a configuration file.

```sh
jdix run nixpkgs#jq -- -n '{"answer": 6 * 7}'
```

After the first download, look for this JSON on standard output.

```json
{
  "answer": 42
}
```

- `nixpkgs` is the package collection. The `#jq` part selects a package.
- `run` starts that package's main program. Everything after `--` goes to `jq`.
- `-n` tells `jq` to evaluate the expression without reading a file.

jdix keeps the package and its dependencies in a private store under `~/.jdix` by default. Your shell's `PATH` stays the same. To choose the executable yourself, use [`jdix x`](/cli/x).

```sh
jdix x nixpkgs#jq -- jq --version
```

## Explore a project

A **flake** is a project with a `flake.nix` file. It declares inputs, such as nixpkgs, and outputs, such as packages and development shells. A `flake.lock` pins the inputs to specific versions.

In a checkout with both files, inspect the inputs and list the outputs for your system.

```sh
jdix info
jdix ls
```

Look for a name under `devShells`, `packages` or `apps`. In `.#server`, the dot means the current project and `server` is the output name. Omit the reference to use the default.

::: warning Before running project code
Review the project first. By default, typing a command such as `jdix dev` or `jdix build` directly in your terminal can save trust for the project. A dev shell can run its `shellHook` as your user, including after the hook changes. [See what counts as approval](/architecture/security#what-counts-as-typed).
:::

| If the project provides… | Try | What happens |
| --- | --- | --- |
| `devShells` → `default` | [`jdix dev`](/guides/dev-shells) | Open a shell with the project's tools. Type `exit` to leave. |
| `packages` → `server` | [`jdix build .#server`](/guides/flakes#building-packages) | Print the output path. Add `-o result` to create a link. |
| `apps` → `formatter` | [`jdix run .#formatter -- --help`](/cli/run) | Ask the formatter for its help text. |
| `checks` | [`jdix check`](/guides/flakes#running-checks) | Run the checks for your system. |

These commands use the existing lock file. To change the pinned inputs, see [managing `flake.lock`](/guides/flakes#inspecting-and-managing-flake-lock).
