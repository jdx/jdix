---
layout: home
title: Nix without Nix
description: A ground-up, clean-room MIT reimplementation of Nix in Rust — evaluator, store, relocator, and sandboxed builder. No daemon, no /nix, no Nix required.

hero:
  name: "jdix"
  text: "Nix without Nix."
  tagline: "A ground-up, clean-room MIT reimplementation of Nix in Rust — evaluator, store, relocator, and sandboxed builder. Clone any Nix flake and run its dev shells, packages, and apps with no daemon, no root, and no /nix."
  image:
    src: /logo.svg
    alt: jdix crystalline hexagon logo
  actions:
    - theme: brand
      text: Get started
      link: /getting-started
    - theme: alt
      text: Why jdix?
      link: /why-jdix
    - theme: alt
      text: Using with mise
      link: /guides/mise-integration

features:
  - title: No daemon, no root, no /nix
    details: Installs verified closures into a private store under $HOME with automatic binary relocation and in-place Mach-O signing on macOS. Opt into a single-user /nix/store anytime for zero-relocation speed.
    link: /guides/system-store
    linkText: Rootless vs /nix/store
  - title: Exact upstream parity
    details: Native lazy Nix evaluator producing identical .drv closures and store paths to upstream Nix 2.36 — verified continuously across 106 real developer flakes on Linux and macOS with zero mismatches.
    link: /architecture/parity
    linkText: View parity suite
  - title: Clean CLI + drop-in nix shim
    details: A modern native CLI (jdix dev, x, run, env, build, info, ls, lock, update, store, trust, doctor) plus strict Nix 2.36 compatibility via an opt-in nix symlink or jdix nix for direnv, devenv, and CI scripts.
    link: /cli/
    linkText: CLI reference
  - title: Built into mise
    details: Powers mise's native Nix engine under one unified mise nix namespace — sharing one store and trust model while composing [flake] with mise.toml tools, tasks, and [packages].
    link: /guides/mise-integration
    linkText: mise integration
  - title: Sandboxed builds & fail-closed trust
    details: Substitutes from Ed25519-signed binary caches and builds cache misses in Bubblewrap (Linux) or Seatbelt (macOS). Never runs package code or shell hooks merely by entering a directory.
    link: /architecture/security
    linkText: Security model
  - title: Clean-room MIT Rust
    details: Written from scratch from published formats and black-box behavioral tests — zero Nix, Lix, GPL, or LGPL code or dependencies, with unsafe_code forbidden across the entire workspace.
    link: /architecture/how-it-works
    linkText: How jdix works
---
