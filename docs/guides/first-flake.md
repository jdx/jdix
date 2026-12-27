---
title: Your first flake
description: Create a flake with one package, one app and a development shell. Run the same program four ways.
---

# Your first flake

Turn GNU Hello into a small project you can run, build and open in a shell. You'll write one file and let jdix generate the lock file. No existing repository is required.

[Install jdix](/installation) first. You'll need an internet connection for the initial downloads and [sandbox support](/installation#platform-requirements) for the development shell.

## Start in an empty directory

Create a new directory outside any Git checkout. This keeps Git's [source selection rules](/guides/flakes#git-source-selection-fidelity) out of the way.

```sh
mkdir hello-jdix
cd hello-jdix
```

Save the following as `flake.nix`, or <a href="/hello/flake.nix" download>download the file</a> and place it in this directory.

<<< @/public/hello/flake.nix

The input selects a branch of nixpkgs. The `each` helper repeats the definitions for each supported platform. All three outputs use the same `pkgs.hello` package.

- **Packages** give you files. `hello` and `default` name the same directory.
- **Apps** tell jdix which executable to launch. `greet` points to `bin/hello` inside the package.
- **Dev shells** put tools on your path. This one includes `hello` and has no custom `shellHook`.

## Pin the inputs

```sh
jdix lock
jdix info
jdix ls
```

Look for a new `flake.lock`. It records the specific revision of nixpkgs that `jdix info` reports. In the list of outputs, find `hello` under packages, `greet` under apps and `default` under dev shells for your platform.

If you put this project in Git later, commit **both** files. Another machine can then use the same revision without resolving the branch again.

## Run the app

Read the file before continuing. Direct terminal commands can [record project trust](/architecture/security#one-answer-for-each-project). The app runs with your user permissions.

```sh
jdix run .#greet
```

Expect a greeting such as `Hello, world!`. The dot selects this directory, and `#greet` selects the app. Try passing a different greeting after `--`.

```sh
jdix run .#greet -- --greeting=Hi
```

## Pick the executable yourself

```sh
jdix x .#hello -- hello --version
```

The first `hello` names a package. The second names the executable you want from its `bin` directory. Look for the GNU Hello version. After the command exits, your original shell's path stays the same.

## Use the development shell

```sh
jdix dev -- hello --version
```

You should see the same version. This time `hello` comes from the tools listed in `mkShell`. To work interactively, run `jdix dev`, try `hello` at the new prompt, then type `exit`.

## Keep a link to the files

```sh
jdix build .#hello -o result
```

The printed path points to a directory. The new `result` symlink points there too. Run `./result/bin/hello` to check the program directly. Remove just the link with `unlink result` when you're done.

Try changing `greet` to `welcome` in `flake.nix`. Run `jdix ls` again, then `jdix run .#welcome`. The app name changed, but the selected package and locked input stayed the same.

Next, [choose a command](/getting-started#choose-a-command) for your own project or [learn how packages reach the private store](/architecture/how-it-works).
