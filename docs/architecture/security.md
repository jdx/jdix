---
title: Security & trust model
description: How jdix isolates builds, authenticates binary caches and the signed catalog, guards shellHook and code-bearing env vars, and fails closed.
---

# Security & trust model

`jdix` is built around **fail-closed verification**, **explicit trust boundaries**, and **zero ambient side effects**.

## Core invariants

1. **Fail closed everywhere:** Any signature failure, NAR hash mismatch, unexpected network failure, sandbox initialization error, or lock mismatch aborts immediately rather than falling back to unverified bytes or unsandboxed execution.
2. **Never execute code during discovery or activation:** Entering a directory, running `mise activate`, or calling `jdix flake show` / `jdix flake metadata` never executes package code, `shellHook`, or code-bearing environment variables.
3. **Immutable upstream identities:** Lockfiles (`flake.lock` and `mise.lock`) record only immutable upstream identities and full cryptographic hashes — never credentials, tokens, or machine-local paths.
4. **Zero `unsafe` & clean-room MIT:** `unsafe_code = "forbid"` is enforced across the entire Rust workspace, and `cargo-deny` enforces permissive licensing and RustSec advisory checks on every build.

## Single-user store model

`jdix` deliberately runs without `nix-daemon` or multi-user `_nixbld*` accounts:

- Stores are owned exclusively by the current user (`0700`) and guarded with advisory locks, leases, and per-output build claims.
- Multiple users do not share a writable store.
- When opting into `/nix/store`, `jdix` verifies ownership, permissions, and the `/nix/.mise-pkg-store` user marker, and refuses any store managed by Nix or owned by another user.

## Build sandboxing

### Linux (Bubblewrap)

Every local build runs under `/usr/bin/bwrap` with:

- `--unshare-all --unshare-user --uid 1000 --gid 100 --hostname localhost`
- `--die-with-parent --new-session --cap-drop ALL`
- Cleared environment (`env_clear`) and closed ambient file descriptors (`fdguard`)
- Only declared inputs mounted read-only at `/nix/store/<path>`, plus a private writable build directory and `/dev` + `/proc`

### macOS (Seatbelt)

Every local build runs under `/usr/bin/sandbox-exec` with:

- Default-deny profile blocking network access, IPC, Mach services (except narrowly scoped derivations requesting `configd`), host files, and process-table sysctls (`kern.proc`)
- All filesystem paths supplied strictly as `-D` parameters rather than interpolated into profile text
- `/usr/bin/env` trampoline to pass derivation variables safely across SIP
- Outputs moved into a write-protected `.done` staging directory immediately upon exit before auditing and publication

::: info Known macOS single-user boundary
Because macOS builds run as your user UID without a daemon, a malicious builder process that deliberately detaches from its process group and closes inherited descriptors cannot be distinguished from your own processes by the kernel. Moving outputs to `.done` protects output integrity; treat untrusted local builds with the same caution you would apply to `cargo build` or `npm install`.
:::

## Explicit trust boundaries

| Feature | Default behavior | How to opt in |
|---|---|---|
| `flake.nix` `shellHook` | Skipped in passive/env commands | Explicit `jdix develop` or `--hook` on a trusted project |
| Code-bearing env vars (`BASH_ENV`, `PROMPT_COMMAND`, `LD_PRELOAD`, `DYLD_INSERT_LIBRARIES`, `GIT_SSH_COMMAND`, `NODE_OPTIONS`, exported bash functions) | Dropped and reported in activation / passive env layers | Explicit trusted `--hook` or `develop` |
| `flake.nix` `nixConfig` substituters & keys | Ignored with stderr warning | `--accept-flake-config` or saved trust grant |
| Public Go module proxy (`proxy.golang.org`) | Blocked by default to prevent leaking private module names | Explicit approval of reviewed modules / `go.sum` |

## Signed binary caches & catalog

- **Binary caches:** Every `.narinfo` is checked against pinned Ed25519 public keys, and both compressed transfer hashes and uncompressed NAR hashes are verified while streaming.
- **Hosted catalog (`nix.jdx.dev`):** Clients pin the publisher's Ed25519 key and a monotonic rollback floor (`sequence` + snapshot digest). Every level of the bucketed tree (`snapshot → root → bucket → shard`) is bounded in size and hash-verified before parsing. Signing happens only from green `main` in an isolated GitHub Actions environment.
- **FileVault `/nix/store` on macOS:** On FileVault-enabled Macs, setup refuses unencrypted volumes, generates a 256-bit passphrase stored in `/Library/Keychains/System.keychain` scoped to `diskutil` and `security`, and installs a `root:wheel` (`0644`) boot unlock LaunchDaemon whose permissions and targets are audited by `jdix store status`.
