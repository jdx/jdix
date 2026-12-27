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

**No project yet?** [Create your first flake](/guides/first-flake) with one file and follow along with the examples below.

In a checkout with both files, inspect the inputs and list the outputs for your system.

```sh
jdix info
jdix ls
```

Look for a name under `devShells`, `packages` or `apps`. In `.#hello`, the dot means the current project and `hello` is the output name. Omit the reference to use the default.

::: warning Before running project code
Review the project first. By default, typing a command such as `jdix dev` or `jdix build` directly in your terminal can save trust for the project. A dev shell can run its `shellHook` as your user, including after the hook changes. [See what counts as approval](/architecture/security#what-counts-as-typed).
:::

## Choose a command

These examples use the [Hello project](/guides/first-flake). In another checkout, substitute names from `jdix ls`.

<CommandChooser>
<template #run>

```sh
jdix run .#greet -- --greeting=Hi
```

[`run`](/cli/run) launches the executable selected by the flake. Here `greet` points to GNU Hello. The program receives `--greeting=Hi` and prints `Hi`. If there's no app with that name, jdix looks for a package.

</template>
<template #x>

```sh
jdix x .#hello -- hello --version
```

[`x`](/cli/x) puts a package on `PATH` for one command. You choose the program after `--`. Omit `.#hello` to use the default dev shell instead. Its hook is off unless you pass `--hook`.

</template>
<template #dev>

```sh
jdix dev -- hello --version
```

[`dev`](/guides/dev-shells) loads the project's development environment and normally runs its `shellHook`. Omit everything after `dev` to open an interactive shell. Type `exit` to leave.

</template>
<template #build>

```sh
jdix build .#hello -o result
```

[`build`](/guides/flakes#building-packages) prints the package directory without starting its main program. Look for `result/bin/hello`. Omit `-o result` if you don't want a symlink.

</template>
</CommandChooser>

For projects that define `checks`, [`jdix check`](/guides/flakes#running-checks) runs them for your system. To change pinned inputs, see [managing `flake.lock`](/guides/flakes#inspecting-and-managing-flake-lock).
