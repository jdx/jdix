---
title: Why jdix?
description: Decide whether to use the standalone CLI, mise or the Rust libraries, and understand the limits of a private store.
---

# Why jdix?

Suppose your team already has a `flake.nix` that pins the compiler, libraries and tools for a project. You want to use that environment on a laptop where you can't create `/nix`. With jdix you can keep the project's files and run `jdix dev` as your own user.

## What you install

jdix implements the Nix language, package store and builder in Rust. The CLI runs with no persistent daemon or dedicated build accounts. A binary cache can supply a prebuilt package. A local build needs [sandbox support](/installation#platform-requirements).

The default store lives under your home directory. You can keep an existing Nix installation and [compare commands](/guides/nix-compatibility) before changing any scripts.

## What you trade for a private store

Many programs have paths like `/nix/store/…-openssl` embedded in the executable. Moving the files alone would leave the program looking for its libraries in the wrong place.

jdix verifies the original package, then rewrites those paths in a local copy. This takes time and requires a short enough path. Some [binary formats](/reference/relocation) can't be rewritten safely. On a machine you administer, a [dedicated single-user store](/guides/system-store) lets packages use their original paths.

## Which interface fits?

| Goal | Start here |
| --- | --- |
| Run a tool once or use an existing flake | [Standalone CLI](/getting-started) |
| Combine a flake with `mise.toml` tasks and version pins | [mise integration](/guides/mise-integration) |
| Keep a script that invokes `nix` | [Supported shim commands](/guides/nix-compatibility#supported-nix-subcommands) |
| Add package installation to a Rust tool | [MIT-licensed libraries](/reference/rust-api) |

## Where compatibility ends

jdix targets development and CI on Linux and macOS. It can evaluate NixOS configurations but can't build a complete system or activate one. Shared multi-user stores, remote builders and legacy `nix-env` profiles are outside its scope.

The [compatibility tests](/architecture/parity) report evaluation, builds and smoke tests separately. Matching the build plan is only the first of those checks.
