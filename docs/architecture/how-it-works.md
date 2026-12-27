---
title: How jdix works
description: End-to-end architecture of jdix's Nix evaluator, derivation planner, sandboxed builder, private store, binary relocator, and Rust workspace.
---

# How `jdix` works

`jdix` implements the entire Nix execution pipeline in safe Rust, cleanly split into composable crates so both the standalone `jdix` CLI and `mise` share one engine.

## Pipeline overview

```text
flake.nix + flake.lock
        │
        ▼
┌──────────────────────────────┐
│  1. Trace-cached Evaluation  │  jdix-nix-eval
│  Lazy Nix lang + builtins    │  (skip if read files unchanged)
└──────────────┬───────────────┘
               │ Exact .drv closure (matches Nix 2.36)
               ▼
┌──────────────────────────────┐
│  2. Substitution & Planning  │  jdix-nix-runtime / jdix-store
│  Verify Ed25519 + NAR hash   │  (cache.nixos.org, Cachix, etc.)
└──────────────┬───────────────┘
               │ Cache misses only
               ▼
┌──────────────────────────────┐
│  3. Sandboxed Local Builds   │  jdix-nix-build
│  Bubblewrap (Linux)          │  Fixed outputs, multi-output,
│  Seatbelt (macOS)            │  __structuredAttrs, IFD
└──────────────┬───────────────┘
               │ Verified store objects
               ▼
┌──────────────────────────────┐
│  4. Store & Relocation       │  jdix-store / jdix-relocate
│  Rootless fixed-width alias  │  (or verbatim /nix/store)
│  In-place Mach-O signing     │  Fingerprint-verified warm reuse
└──────────────┬───────────────┘
               │
               ▼
┌──────────────────────────────┐
│  5. Environment & Launch     │  jdix-env / jdix-flake / jdix
│  Composable env layer        │  Interactive shell, direnv, mise run
└──────────────────────────────┘
```

## Key subsystems

### Native lazy Nix evaluator (`jdix-nix-eval`)

Evaluates Nix expressions lazily on a dedicated large-stack worker thread with strict memory and depth bounds:

- Supports Nix's full expression syntax, attribute sets, overlays, string context tracking, builtins, regex matching/splitting, flake lock graphs, `follows`, Git/tarball/FlakeHub fetchers, and import-from-derivation (IFD).
- Evaluates the packages of one `jdix build` concurrently, each in its own evaluator, as far as CPUs and available memory allow. A NixOS system needs over 1 GB. Results keep the order of the command line.
- Emits deterministic `.drv` graphs whose hashes and logical `/nix/store` output paths match upstream Nix 2.36.
- Records a fine-grained **read trace** (exact files, directory entries, and forced Git metadata fields) so later runs can [reuse the evaluation](/guides/flakes#when-a-flake-is-evaluated-again) while everything the flake read is unchanged. `jdix-nix-build` saves and checks these evaluations.

### Sandboxed local builder (`jdix-nix-build`)

When a derivation output is absent from your configured binary caches, `jdix` builds it locally in topological order:

- **Linux:** Mounts the build's own inputs, and nothing else of the store, read-only at `/nix/store` inside a Bubblewrap user/mount/network/PID/IPC namespace (`--unshare-all --unshare-user --die-with-parent --cap-drop ALL`) with cleared environment and closed ambient file descriptors.
- **macOS:** Runs inside a default-deny Seatbelt (`sandbox-exec`) profile where paths enter only as `-D` parameters (never interpolated into profile text), using `/usr/bin/env` as a trampoline to preserve derivation variables across SIP.
- Supports fixed-output derivations (FODs), by downloading them itself or else by running their builder with network access, multiple outputs, `__structuredAttrs`, `allowedReferences`/`disallowedReferences` reference audits, and output-hash verification before publication.

### Private store & binary relocator (`jdix-store`, `jdix-relocate`)

- **Upstream vs. local separation:** Verified upstream NAR extracts remain untouched in the store. Local transformed copies are published atomically via exclusive rename into private prefixes, and upstream identities are never mixed with machine-local paths in lockfiles.
- **Fixed-width rewriting:** Rewrites `/nix/store/<32>-<name>` references into same-length aliases under `$HOME` across ELF, Mach-O, `ar`, CPython `.pyc`, zsh wordcode, compiled OCaml files, compiled Erlang modules, terminfo, and UTF-8 scripts, then signs changed Mach-O binaries in-process and verifies them with Apple's `codesign --verify`.
- **Shared dependencies:** Local builds and development shells refer to one relocated copy of each signed dependency in `~/.jdix/jdixs`. Only what was built here is relocated for each of them. These files are read-only. Whoever changes one anyway changes it for every build and shell in that root, and the next build that uses it restores it. Building the same thing again compares every byte. Opening a shell again only looks whether each dependency is in its place, and sets the shell up again if one is not. A new version of jdix that relocates files differently sets it up again once. If that fails, for example offline, the shell opens as the earlier version made it, with a warning, but only if the record of these dependencies' files is there and shows that none has changed since, and if no original that is still there is damaged, as far as signed metadata of it is kept that a trusted key signed. If a check fails while the shell is set up again, for example because no trusted key signed what a cache sent or a hash is wrong, and the setup can't be finished, that is an error. With a root of more than 28 bytes, on hosts that label new files (such as SELinux), or with `jdix build --self-contained`, each has copies of its own.
- **Fast warm reuse:** Uses `lstat`/`ctime` fingerprints over sealed prefixes and store objects, falling back to full cryptographic NAR verification on any discrepancy.
- **Opt-in `/nix/store`:** Bypasses relocation completely when a user-owned single-user `/nix/store` is configured, using the same verification, claims, leases, and GC registry.

## Workspace crates

| Crate | Responsibility |
|---|---|
| `jdix` | Standalone CLI binary with two faces: clean native `jdix` UX + strict Nix 2.36 compat shim (`argv[0] == "nix"` / `jdix nix`) |
| `jdix-lib` | Root public Rust library API (`nix` installation, `group` resolution, `narinfo_path`) |
| `jdix-flake` | Flake orchestration (`develop`, `build`, `run`, `shell`) for `jdix` |
| `jdix-http` | Verified HTTP/TLS transport layer (`rustls`) |
| `jdix-core` | Shared request, lock, group selection, and code-bearing env-var rules |
| `jdix-nix-eval` | Native lazy Nix language evaluator, flakes, lock graphs, fetchers, IFD |
| `jdix-nix-build` | Derivation planning, Bubblewrap/Seatbelt sandboxes, local builds, dev shells, saved evaluations |
| `jdix-nix-runtime` | Binary-cache substitution, NAR verification, differential & parity tests |
| `jdix-store` | Rootless & opt-in `/nix/store`, claims, leases, deduplication, safe GC |
| `jdix-relocate` | Fixed-width binary/script/bytecode relocator and in-place Mach-O signer |
| `jdix-env` | Composable dev-shell and native library (`pkg-config`, CMake) environment layers |
| `jdix-trust` | Persistent trust and grant store |
| `jdix-ui` | Terminal prompts and progress output shared by the `jdix` and `mise-pkg` CLIs |
| `jdix-index` | Signed bucketed client feed, rollback floors, and offline verification |
| `jdix-catalog` | Catalog staging, verification, and promotion protocol |
| `jdix-conda`, `jdix-brew` | Conda and Homebrew native package providers for `mise` |
| `jdix-compat` | Staged package tree compatibility probes |
| `mise-pkg-cli` | Internal maintainer CLI (`mise-pkg`, built with `usage-rs`) |
