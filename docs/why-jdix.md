---
title: Why jdix?
description: Compare jdix, mise and Nix for a team using flakes. See when private storage helps and when to keep a system installation.
---

# Why jdix?

A teammate checks in a `flake.nix` and `flake.lock` so everyone can use the same compiler. You want that compiler for one project. You also want to keep your current shell, your other tools and the machine's setup.

With jdix, run `jdix dev` in the checkout you trust. The compiler is on your path until you type `exit`. The packages stay in your home directory for next time. You can do this without a Nix installation, a daemon or an administrator account on a [supported host](/installation#platform-requirements).

## Which interface fits?

| Your starting point | Try first | Why |
| --- | --- | --- |
| Someone sent you a flake | [jdix](/getting-started) | Inspect the outputs, open a shell or build a package with one binary. |
| Your project already runs tasks through `mise.toml` | [mise](/guides/mise-integration) | Keep your task definitions and add the flake's environment to them. mise embeds the jdix engine. |
| Your team relies on shared Nix stores, remote builders or NixOS | [Nix](https://nix.dev/) | Keep the infrastructure your workflow depends on. |
| You're embedding package installation in a Rust application | [jdix-lib](/reference/rust-api) | Call the MIT-licensed libraries directly. |

## One project, three commands

Suppose a Rust project provides `cargo` through its default dev shell. After reviewing the project, choose **one** way to run the tests.

::: tabs
== jdix
```sh
jdix dev -- cargo test
```

Use the flake's shell environment, including its `shellHook` by default. Drop `-- cargo test` to stay in the shell.
== mise
```sh
mise exec --flake -- cargo test
```

[Enable Nix support and trust the project in mise](/guides/mise-integration) first. The flake's tools take precedence over conflicting mise tools. Add `--hook` before `--` if you need the shell hook.
== Nix
```sh
nix develop -c cargo test
```

Use your configured Nix installation and store. If a script depends on this command, check [which flags the jdix shim supports](/guides/nix-compatibility) before switching.
:::

Installing the standalone CLI through `mise use -g jdix` gives you the `jdix` command. Running `mise exec --flake` uses the engine built into mise. The two maintain [separate project approvals and private stores](/guides/mise-integration#trust-and-stores).

## What you trade for a private store

A prebuilt program can have `/nix/store/…-openssl` embedded in its executable. Simply moving the directory would leave it looking for libraries in the wrong place.

jdix verifies the package, keeps the original and [rewrites paths in a local copy](/reference/relocation). That takes time, and the replacement path has to fit. If a package uses a format that can't be rewritten safely, you may need a [dedicated single-user store](/guides/system-store). That setup requires administrative access.

## Where compatibility ends

If you already use Nix, keep it installed and try jdix with its default private store alongside it. Compare `jdix ls` and `nix flake show`, then run your project's tests. The [compatibility report](/architecture/parity) separates matching build plans from successful builds and smoke tests.

jdix can evaluate NixOS configurations. It can't build a complete system, activate one or manage legacy `nix-env` profiles.

[Try a package](/getting-started#run-a-package) or [write a small flake](/guides/first-flake) before changing an existing project.
