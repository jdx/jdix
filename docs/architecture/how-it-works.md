---
title: How jdix works
description: End-to-end architecture of jdix's clean-room Nix evaluator, derivation planner, sandboxed builder, private store, binary relocator, and Rust workspace.
---

# How `jdix` works

`jdix` implements the entire Nix execution pipeline in safe Rust, cleanly split into composable crates so both the standalone `jdix` CLI and `mise` share one engine.

## Pipeline overview

```text
flake.nix + flake.lock
        │
        ▼
┌──────────────────────────────┐
│  1. Trace-cached Evaluation  │  mise-pkg-nix-eval
│  Lazy Nix lang + builtins    │  (skip if read files unchanged)
└──────────────┬───────────────┘
               │ Exact .drv closure (matches Nix 2.36)
               ▼
┌──────────────────────────────┐
│  2. Substitution & Planning  │  mise-pkg-nix-runtime / mise-pkg-store
│  Verify Ed25519 + NAR hash   │  (cache.nixos.org, Cachix, etc.)
└──────────────┬───────────────┘
               │ Cache misses only
               ▼
┌──────────────────────────────┐
│  3. Sandboxed Local Builds   │  mise-pkg-nix-build
│  Bubblewrap (Linux)          │  Fixed outputs, multi-output,
│  Seatbelt (macOS)            │  __structuredAttrs, IFD
└──────────────┬───────────────┘
               │ Verified store objects
               ▼
┌──────────────────────────────┐
│  4. Store & Relocation       │  mise-pkg-store / mise-pkg-relocate
│  Rootless fixed-width alias  │  (or verbatim /nix/store)
│  In-place Mach-O signing     │  Fingerprint-verified warm reuse
└──────────────┬───────────────┘
               │
               ▼
┌──────────────────────────────┐
│  5. Environment & Launch     │  mise-pkg-env / mise-pkg-flake / jdix
│  Composable env layer        │  Interactive shell, direnv, mise run
└──────────────────────────────┘
```

## Key subsystems

### Native lazy Nix evaluator (`mise-pkg-nix-eval`)

Evaluates Nix expressions lazily on a dedicated large-stack worker thread with strict memory and depth bounds:

- Supports Nix's full expression syntax, attribute sets, overlays, string context tracking, builtins, regex matching/splitting, flake lock graphs, `follows`, Git/tarball/FlakeHub fetchers, and import-from-derivation (IFD).
- Emits deterministic `.drv` graphs whose hashes and logical `/nix/store` output paths match upstream Nix 2.36.
- Records a fine-grained **read trace** (exact files, directory entries, and forced Git metadata fields) so subsequent runs skip evaluation whenever inputs the flake actually inspected are unchanged.

### Sandboxed local builder (`mise-pkg-nix-build`)

When a derivation output is absent from your configured binary caches, `jdix` builds it locally in topological order:

- **Linux:** Mounts the private store read-only at `/nix/store` inside a Bubblewrap user/mount/network/PID/IPC namespace (`--unshare-all --unshare-user --die-with-parent --cap-drop ALL`) with cleared environment and closed ambient file descriptors.
- **macOS:** Runs inside a default-deny Seatbelt (`sandbox-exec`) profile where paths enter only as `-D` parameters (never interpolated into profile text), using `/usr/bin/env` as a trampoline to preserve derivation variables across SIP.
- Supports fixed-output derivations (FODs), multiple outputs, `__structuredAttrs`, `allowedReferences`/`disallowedReferences` reference audits, and output-hash verification before publication.

### Private store & binary relocator (`mise-pkg-store`, `mise-pkg-relocate`)

- **Upstream vs. local separation:** Verified upstream NAR extracts remain untouched in the store. Local transformed copies are published atomically via exclusive rename into private prefixes, and upstream identities are never mixed with machine-local paths in lockfiles.
- **Fixed-width rewriting:** Rewrites `/nix/store/<32>-<name>` references into same-length aliases under `$HOME` across ELF, Mach-O, `ar`, CPython `.pyc`, zsh wordcode, terminfo, and UTF-8 scripts, then signs changed Mach-O binaries in-process and verifies them with Apple's `codesign --verify`.
- **Fast warm reuse:** Uses `lstat`/`ctime` fingerprints over sealed prefixes and store objects, falling back to full cryptographic NAR verification on any discrepancy.
- **Opt-in `/nix/store`:** Bypasses relocation completely when a user-owned single-user `/nix/store` is configured, using the same verification, claims, leases, and GC registry.

## Workspace crates

| Crate | Responsibility |
|---|---|
| `jdix` | Standalone CLI binary with two faces: clean native `jdix` UX + strict Nix 2.36 compat shim (`argv[0] == "nix"` / `jdix nix`) |
| `mise-pkg` | Root public Rust library API (`nix` installation, `group` resolution, `narinfo_path`) |
| `mise-pkg-flake` | Shared flake orchestration (`develop`, `build`, `run`, `shell`, activation cache) for `jdix` and `mise` |
| `mise-pkg-http` | Verified HTTP/TLS transport layer (`rustls`) |
| `mise-pkg-core` | Shared request, lock, group selection, and code-bearing env-var rules |
| `mise-pkg-nix-eval` | Native lazy Nix language evaluator, flakes, lock graphs, fetchers, IFD |
| `mise-pkg-nix-build` | Derivation planning, Bubblewrap/Seatbelt sandboxes, local builds, dev shells |
| `mise-pkg-nix-runtime` | Binary-cache substitution, NAR verification, differential & parity tests |
| `mise-pkg-store` | Rootless & opt-in `/nix/store`, claims, leases, deduplication, safe GC |
| `mise-pkg-relocate` | Fixed-width binary/script/bytecode relocator and in-place Mach-O signer |
| `mise-pkg-env` | Composable dev-shell and native library (`pkg-config`, CMake) environment layers |
| `mise-pkg-index` | Signed bucketed client feed, rollback floors, and offline verification |
| `mise-pkg-catalog` | Catalog staging, verification, and promotion protocol |
| `mise-pkg-conda`, `mise-pkg-brew` | Conda and Homebrew native package providers for `mise` |
| `mise-pkg-compat` | Staged package tree compatibility probes |
| `mise-pkg-cli` | Internal maintainer CLI (`mise-pkg`, built with `usage-rs`) |
