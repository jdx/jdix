---
title: Why jdix?
description: Why we built an MIT-licensed Rust reimplementation of Nix designed for developer machines, rootless stores, and deep mise integration.
---

# Why jdix?

Nix solved a genuinely hard problem: reproducible, declarative developer environments and binary caches backed by nixpkgs — the largest, freshest software repository in the world.

What holds Nix back for most teams is not the model, it is the **operational footprint**:

- Installing Nix requires root access, a system-wide `/nix` mount (and APFS volume plumbing on macOS), dedicated `_nixbld*` users, and a persistent `nix-daemon`.
- Uninstalling or repairing a broken macOS upgrade is notoriously painful.
- Embedding Nix inside another tool (like [mise](https://mise.jdx.dev)) is blocked both operationally (requiring a host Nix install) and legally (upstream Nix is LGPL-2.1 C++).

`jdix` exists to deliver the upside of Nix — **flakes, nixpkgs, exact derivations, and `cache.nixos.org`** — as a portable, single-user Rust tool and embeddable MIT library.

## Core design bets

### 1. Rootless by default, `/nix/store` by choice

Most developers just want to clone a repo and run its tools. Requiring `sudo` before the first command kills adoption.

`jdix` defaults to a private store under `$HOME`, relocating binaries into fixed-width aliases with hard-link/reflink deduplication and in-place Mach-O ad-hoc signing on macOS. When you want zero-relocation performance on huge closures, `jdix store setup` creates a clean, single-user `/nix/store` (including FileVault-encrypted APFS volumes on macOS) without a daemon and without ever touching an existing Nix installation.

### 2. No daemon, no build users

Developer laptops are single-user machines. Dropping `nix-daemon` and multi-user build pools removes an entire class of installation, upgrade, and cross-platform failure modes. Builds run as your user inside a strict sandbox (Bubblewrap on Linux, Seatbelt on macOS), with atomic publication and **automatic live-root garbage collection** — reclaiming stale unrooted outputs after a 7-day grace period (or sooner under `min-free`/`max-free` disk pressure) without ever touching active shells, builds, or `result` links.

### 3. MIT-licensed Rust with zero `unsafe`

Every layer of `jdix` — lexer, parser, lazy evaluator, NAR/narinfo codec, binary relocator, Mach-O ad-hoc signer, store, sandbox runner, and signed catalog — is written in safe Rust (`unsafe_code = "forbid"`).

- **Permissive licensing:** jdix is MIT-licensed, and `cargo-deny` checks dependency licenses in CI. No GPL or LGPL dependencies, so `mise` and other Rust tools can embed it directly.
- **Tested compatibility:** Behavior is pinned against official Nix 2.36 via differential tests and a 106-project real-flake scoreboard.

### 4. First-class integration with `mise`

Developers rarely live in a 100% Nix world. Teams adopt Nix flakes alongside `mise.toml` tasks, Node/Python/Rust version pins, and project-scoped C/C++ libraries.

Because `mise` embeds the `jdix` engine with its automatic garbage collector, you get three workflows (while keeping active `mise` tool installs, `[packages]` libraries, and live flake roots protected automatically):

1. **Flake-only projects** — zero `mise.toml`, zero checkout edits, zero lockfile drift.
2. **`mise` projects** — `nix:` tools and `[packages]` libraries locked reproducibly in `mise.lock` alongside Conda and Homebrew.
3. **Mixed projects** — add a flake's dev shell to `mise.toml` tools, tasks, and environment variables with `--flake`.

### 5. Fast warm paths & fail-closed security

- **Warm shells in milliseconds:** An unchanged local flake is not evaluated again, and file-fingerprint reuse avoids re-hashing gigabytes of store objects on every command.
- **Fail closed everywhere:** Bad signatures, corrupted NARs, network errors, lock mismatches, or missing sandboxes stop immediately rather than silently degrading trust.
- **Trust before a project's hook:** `jdix` has no shell hook of its own, and `jdix env` starts nothing of a project outside of the sandbox before you trust it. Once the environment is applied, [programs started by name can be the project's](/architecture/security#programs-of-a-project-you-do-not-trust).

## How jdix differs from Nix, Lix, Tvix, and Snix

| Project | Implementation | License | Daemon / `/nix` | Primary focus |
|---|---|---|---|---|
| **Nix** | C++ | LGPL-2.1 | Required | Upstream reference implementation & NixOS |
| **Lix** | C++ (Nix fork) | LGPL-2.1 | Required | Community fork focused on Nix correctness & UX |
| **Tvix / Snix** | Rust | GPL-3.0 (protocol definitions MIT) | Custom stores / daemons | Modular Nix evaluator & build infrastructure |
| **jdix** | Rust | MIT | Rootless default; opt-in single-user `/nix/store` | Practical Nix replacement for developer workflows & `mise` |

## What jdix is *not*

`jdix` is built for **developer workflows and CI**, not operating-system administration. It evaluates NixOS system closures, but does not build complete ones yet and does not activate them. NixOS system management (`nixos-rebuild`), multi-user shared build daemons, and legacy `nix-env` profiles are currently out of scope.
