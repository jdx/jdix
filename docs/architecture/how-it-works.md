---
title: How jdix works
description: End-to-end architecture of jdix's Nix evaluator, derivation planner, sandboxed builder, private store, binary relocator, and Rust workspace.
---

# How `jdix` works

What happens when you run `jdix build .#hello`? The name selects one output. To produce it, jdix needs a build plan, a way to obtain each dependency and a place where the finished program can find its libraries.

## Pipeline overview

<figure class="diagram">
  <figcaption>Where does a missing package come from?</figcaption>
  <div class="step"><b>jdix build .#hello</b>Evaluate the locked flake to find the output path.</div>
  <div class="arrow" aria-hidden="true">↓</div>
  <div class="branch">
    <div class="step"><b>Cache hit</b>Check the signature and the archive hash.</div>
    <div class="step"><b>Cache miss</b>Build the recipe in a sandbox if allowed.</div>
  </div>
  <div class="arrow" aria-hidden="true">↓</div>
  <div class="step"><b>Private installation</b>Relocate the files and print the local path.</div>
</figure>

For the [Hello example](/guides/first-flake), a bad signature or archive hash stops the download. It doesn't count as a cache miss.

1. **Evaluate the flake.** jdix reads `flake.nix` with the inputs pinned by `flake.lock`. The evaluator produces a derivation (`.drv`), a recipe that names inputs, a builder and expected outputs. The recipe and all its dependencies form a graph.
2. **Look for existing outputs.** For each required path, jdix checks the store and configured binary caches. A cache supplies signed metadata and a Nix archive (NAR). jdix checks the signature and archive hash. A verification failure stops the operation.
3. **Build missing outputs.** If a cache has no copy, jdix can build locally once the inputs are ready. [Sandbox rules](/architecture/security#build-sandboxing) depend on the platform and kind of build. Pass `--no-build` to prevent local builds. jdix can still download fixed outputs directly and verify them against their pinned hashes.
4. **Make the program runnable.** In the default store, jdix preserves the original objects and [rewrites embedded paths](/reference/relocation) in a local copy. A dedicated `/nix/store` skips that step.
5. **Return the path.** `jdix build` prints the result. With `-o result` it also creates a link that [keeps the output alive](/guides/ci-and-offline#garbage-collection-live-roots).

On a second build, jdix can [reuse the evaluation](/guides/flakes#when-a-flake-is-evaluated-again) and the stored outputs. Changing a file the evaluator read can invalidate the plan even if the eventual package stays the same.

## Key subsystems

### Native lazy Nix evaluator (`jdix-nix-eval`)

Evaluates Nix expressions lazily on a dedicated large-stack worker thread with strict memory and depth bounds:

- Supports Nix's full expression syntax, attribute sets, overlays, string context tracking, builtins, regex matching/splitting, flake lock graphs, `follows`, Git/tarball/FlakeHub fetchers, and import-from-derivation (IFD).
- Evaluates the packages of one `jdix build` concurrently, each in its own evaluator, as far as CPUs and available memory allow. A NixOS system needs over 1 GB. Results keep the order of the command line.
- Emits deterministic `.drv` graphs whose hashes and logical `/nix/store` output paths match upstream Nix 2.36.
- Records a fine-grained **read trace** (exact files, directory entries, and whether the flake used Git metadata or asked if it exists) so later runs can [reuse the evaluation](/guides/flakes#when-a-flake-is-evaluated-again) while everything the flake read is unchanged. `jdix-nix-build` saves and checks these evaluations.

### Sandboxed local builder (`jdix-nix-build`)

When a derivation output is absent from your configured binary caches, `jdix` builds it locally in topological order:

- **Linux:** Mounts the build's own inputs, and nothing else of the store, read-only at `/nix/store` inside a Bubblewrap user/mount/network/PID/IPC namespace (`--unshare-all --unshare-user --die-with-parent --cap-drop ALL`) with cleared environment and closed ambient file descriptors.
- **macOS:** Runs inside a default-deny Seatbelt (`sandbox-exec`) profile where paths enter only as `-D` parameters (never interpolated into profile text), using `/usr/bin/env` as a trampoline to preserve derivation variables across SIP.
- Supports fixed-output derivations (FODs), by downloading them itself or else by running their builder with network access, multiple outputs, `__structuredAttrs`, `allowedReferences`/`disallowedReferences` reference audits, and output-hash verification before publication.

### Private store & binary relocator (`jdix-store`, `jdix-relocate`)

- **Upstream vs. local separation:** Verified upstream NAR extracts remain untouched in the store. Local transformed copies are published atomically via exclusive rename into private prefixes, and upstream identities are never mixed with machine-local paths in lockfiles.
- **Fixed-width rewriting:** Rewrites `/nix/store/<32>-<name>` references into same-length aliases under `$HOME` across ELF, Mach-O, `ar`, CPython `.pyc`, zsh wordcode, compiled OCaml files, compiled Erlang modules, terminfo, and UTF-8 scripts, then signs changed Mach-O binaries in-process and verifies them with Apple's `codesign --verify`.
- **Shared dependencies.** Builds and shells share read-only copies of signed dependencies in `~/.jdix/jdixs`. Changing one affects all its users until a build restores it. Roots longer than 28 bytes, hosts that label new files (such as SELinux) and `jdix build --self-contained` use separate copies. See [how jdix checks shared objects](/architecture/security#objects-shared-between-builds).
- **Downloaded terminals on macOS.** macOS can add `com.apple.provenance` to every file written from a terminal app that was downloaded, such as Ghostty. jdix can't tell such a file from one that was changed later, so new shells, builds and runs relocate their files again and leave another copy each time. A shell that was saved before still opens at once. That also goes for Terminal.app if the label is on files that jdix already has. `jdix store gc` deletes the copies that nothing uses.

- **Fast warm reuse:** Uses `lstat`/`ctime` fingerprints over sealed prefixes and store objects, falling back to full cryptographic NAR verification on any discrepancy.
- **Opt-in `/nix/store`:** Bypasses relocation completely when a user-owned single-user `/nix/store` is configured, using the same verification, claims, leases, and GC registry.

### Reusing a shell after an upgrade

A repeat build compares the contents of shared dependencies. Reopening a shell normally checks only that its dependencies are present. A missing dependency or a change to how jdix relocates files triggers setup again.

If setup can't finish, for example offline, jdix can reopen the previous shell with a warning. It needs a record showing the shared files haven't changed. Any remaining originals must also pass the checks possible with the retained metadata signed by trusted keys. A failed verification during setup, such as a bad signature or hash, blocks that fallback.

## Workspace crates

| Crate | Responsibility |
|---|---|
| `jdix` | Standalone CLI and Nix 2.36 compatibility shim |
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
