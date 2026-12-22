# jdix

A ground-up, clean-room MIT reimplementation of [Nix](https://nixos.org/) in Rust — evaluator, store, binary relocator, and sandboxed builder. No daemon, no root, no `/nix`, and no Nix installation required.

`jdix` is a standalone CLI and a set of Rust libraries. The `jdix-*` workspace crates also power [mise](https://mise.jdx.dev)'s native Nix (as well as Conda and Homebrew) package engine. Documentation: [jdix.jdx.dev](https://jdix.jdx.dev).

## Install

```sh
mise use -g jdix     # mise 2026.12.15 or later
cargo install jdix   # or build from crates.io
```

Prebuilt binaries for Linux (`x86_64` and `aarch64`, glibc and musl) and Apple Silicon macOS are attached to each [GitHub release](https://github.com/jdx/jdix/releases). See [Installation](https://jdix.jdx.dev/installation) for platform requirements.

## Goals & Design

- **Clean-room MIT Rust:** Reimplemented from published formats and black-box differential tests against upstream Nix 2.36. No Nix, Lix, GPL, or LGPL code or dependencies, and `unsafe_code = "forbid"` across the workspace.
- **Rootless by default:** Installs verified closures into a private store under `$HOME` with fixed-width binary relocation (ELF, Mach-O with in-place ad-hoc signing on macOS, `ar` archives, CPython bytecode, zsh wordcode, terminfo) and hard-link / reflink deduplication.
- **Opt-in `/nix/store` for zero-relocation speed:** Users who want binaries to run verbatim at their original `/nix/store` paths can opt into a single-user store (including FileVault-encrypted APFS volumes on macOS) via interactive `setup`, `status`, and `teardown` commands — no daemon, and never touching an existing Nix installation.
- **Authenticated substitution & sandboxed local builds:** Verifies Ed25519 `cache.nixos.org` signatures and NAR hashes before extraction, and builds cache misses locally in isolated sandboxes (Bubblewrap on Linux, Seatbelt on macOS) with fixed-output derivations, multiple outputs, `__structuredAttrs`, and import-from-derivation.
- **Fail closed:** Signature or hash verification failures, network errors, and lock mismatches stop immediately. Never modifies user profiles or project checkouts, and never executes package code or shell hooks during discovery or activation.
- **Optional signed catalog:** A bucketed, content-addressed package index under a single Ed25519-signed snapshot with rollback floors and provable absence ([catalog/README.md](https://github.com/jdx/jdix/blob/main/catalog/README.md)). Native Nix evaluation works without it when an entry is missing or the catalog is unreachable.

## The `jdix` CLI

The `jdix` binary is built on the workspace libraries and has two faces in one:

- **Native `jdix` CLI** (aligned with `mise`, mirrored 1:1 under `mise nix <cmd>`): `jdix dev`, `x`, `run`, `env`, `build`, `eval`, `info`, `ls`, `lock`, `update`, `prefetch`, `store setup|status|teardown|gc|info`, `trust`, and `doctor`, backed by `jdix.toml` / `config.toml` + `nix.conf` and one shared persistent trust store.
- **Strict Nix 2.36.x compatibility shim** (`argv[0] == "nix"` via an opt-in symlink, or `jdix nix <args...>`): drop-in compatibility for `direnv`, `devenv`, Makefiles, and CI scripts (`build`, `run`, `shell`, `develop`, `print-dev-env`, `flake metadata|show|lock|update|prefetch`, `eval`, `path-info`, `store gc`, `profile wipe-history`).

On crates.io, `jdix` is the CLI, `jdix-lib` is the root library API, and the other `jdix-*` crates cover one subsystem each. They all share one version, so upgrade them together.

## Compatibility & Parity

Real-project compatibility is tracked continuously against official Nix 2.36 over 106 frozen, unchanged developer flakes (Rust, Go, Python, Haskell, C/C++, Zig, Node, Nix tooling, and more — covering `crane`, `naersk`, `rust-overlay`, `gomod2nix`, `uv2nix`, `poetry2nix`, `flake-parts`, `devenv`, and `mkShell`):

- Harness & methodology: [crates/jdix-nix-build/tests/real-flakes/README.md](https://github.com/jdx/jdix/blob/main/crates/jdix-nix-build/tests/real-flakes/README.md)
- Linux (`x86_64-linux`) scoreboard: [SCOREBOARD.md](https://github.com/jdx/jdix/blob/main/crates/jdix-nix-build/tests/real-flakes/SCOREBOARD.md)
- macOS (`aarch64-darwin`) scoreboard: [SCOREBOARD-darwin.md](https://github.com/jdx/jdix/blob/main/crates/jdix-nix-build/tests/real-flakes/SCOREBOARD-darwin.md)
- Differential evaluator & runtime probes: [crates/jdix-nix-runtime/tests/differential/README.md](https://github.com/jdx/jdix/blob/main/crates/jdix-nix-runtime/tests/differential/README.md)

Every selection evaluated natively is checked for exact `.drv` closure and output-path equality against upstream Nix, with zero derivation mismatches recorded in [regressions.tsv](https://github.com/jdx/jdix/blob/main/crates/jdix-nix-build/tests/real-flakes/regressions.tsv).

## Workspace Architecture

| Crate | Role |
|---|---|
| `jdix` | Standalone CLI binary with two faces: native `jdix` UX + strict Nix 2.36 compat shim (`argv[0] == "nix"` / `jdix nix`) |
| `jdix-lib` (root) | Public Rust library API (`nix` installation, `group` locking/installation, `narinfo_path`) |
| `jdix-core` | Shared package request, selection, lock, and group types |
| `jdix-flake` | Shared flake orchestration (`develop`, `build`, `run`, `shell`, activation cache) for `jdix` and `mise` |
| `jdix-http` | Blocking HTTPS-only downloads with `rustls` and system root certificates |
| `jdix-nix-eval` | Native lazy Nix language evaluator: builtins, overlays, flakes, lock graphs, fetchers, IFD, nixpkgs |
| `jdix-nix-build` | Derivation planning, sandboxed local builds (Bubblewrap / Seatbelt), fixed outputs, multiple outputs, `__structuredAttrs`, dev shells ([README](https://github.com/jdx/jdix/blob/main/crates/jdix-nix-build/README.md)) |
| `jdix-nix-runtime` | Flake evaluation with an explicitly trusted Nix executable, plus differential & parity tests ([README](https://github.com/jdx/jdix/blob/main/crates/jdix-nix-runtime/tests/differential/README.md)) |
| `jdix-store` | Binary-cache substitution & NAR verification, private rootless store, opt-in single-user `/nix/store`, deduplication, live roots, safe GC |
| `jdix-relocate` | Fixed-width store-path rewriting for binaries/scripts/bytecode, with in-place ad-hoc Mach-O signing on macOS |
| `jdix-env` | Dev-shell and library environment assembly (`pkg-config`, CMake, runtime paths) |
| `jdix-trust` | Shared persistent trust and grant store used by `jdix` and `mise` |
| `jdix-ui` | Terminal prompts and progress output shared by the `jdix` and `mise-pkg` CLIs |
| `jdix-index` | Signed bucketed client feed, rollback floors, and offline verification ([README](https://github.com/jdx/jdix/blob/main/crates/jdix-index/README.md)) |
| `jdix-catalog` | Catalog staging, verification, and promotion protocol ([README](https://github.com/jdx/jdix/blob/main/crates/jdix-catalog/README.md)) |
| `jdix-conda` | Conda native package provider for `mise` |
| `jdix-brew` | Homebrew native package provider for `mise` |
| `jdix-compat` | Local compatibility probes for staged package trees ([README](https://github.com/jdx/jdix/blob/main/crates/jdix-compat/README.md)) |
| `mise-pkg-cli` | Internal maintainer CLI (`mise-pkg`, built with `usage-rs`) for catalog and system-store management |

## Using the Rust Library (`jdix-lib`)

### Rootless Nix installation

On Linux and macOS, `jdix_lib::nix::install` installs an independently pinned Nix output from a binary cache without a system Nix installation. It verifies the closure, keeps the original objects in a private store, and publishes a relocated copy in a single rename without running package code.

Reserve an empty, short, stable directory with mode `0700` for the prefix, disjoint from the store under trusted user-owned parents (without group or world write access). The prefix filesystem must support directory locks, user extended attributes, and exclusive rename. Names starting with `@` or `.mise-pkg-install-` are reserved for staging.

```rust,no_run
# #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
# fn example(cache: &std::path::Path, store: &std::path::Path, prefix: &std::path::Path)
#     -> Result<(), jdix_lib::nix::InstallError> {
use jdix_lib::nix::{Client, install};
use std::fs::File;

let root = "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin";
let report = install(&Client::default(), root, store, prefix, |key| {
    File::open(cache.join(key))
})?;
let jq = report.objects[0].path.join("bin/jq");
# Ok(())
# }
# fn main() {}
```

On Linux, everything that installs from a binary cache works as an
unprivileged user without user namespaces: `nix:` tools, `[packages]`,
cached flake packages and cached flake apps run without `--sandbox`. These
never start a sandbox. Local builds, development shells and sandboxed apps
run in Bubblewrap (`/usr/bin/bwrap`) and need an unprivileged user namespace.
They work without root on hosts that allow one, including Ubuntu 25.04 and
later, whose AppArmor policy ships a profile for `/usr/bin/bwrap`. They are
refused with the cause and a fix where user namespaces are restricted: stock
Ubuntu 24.04, Docker or rootless Podman with their default profiles, a host
with `user.max_user_namespaces=0`, or inside another sandbox. See
[Linux sandbox requirements](crates/jdix-nix-build/README.md#linux-sandbox-requirements).

The caller authenticates the mapping from a package to its `root` store path (supplying `root` from a trusted source such as the signed catalog or a verified lock); cache signatures authenticate only the store objects and their closure. Keep the installation report local because its paths and digests describe the transformed files. To derive just the cache metadata key for an output, use `narinfo_path`:

```rust
let path = "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin";
let key = jdix_lib::narinfo_path(path).unwrap();
assert_eq!(key, "m3y7hqmy20nd1ps6qy8410a326255bf0.narinfo");
```

### Opt-in `/nix/store`

Rootless relocation is the default. A user who wants zero-relocation performance can opt into a single-user `/nix/store` managed without a daemon:

- `jdix_lib::nix::install_in_system_store` installs verified outputs verbatim at their `/nix/store` paths, with no rewritten bytes and no Mach-O re-signing.
- `ClosurePlan::execute_in_system_store_trusted`, `LocalPackage::in_system_store`, and (on macOS) `DevShellPlan::run_in_system_store_trusted` operate directly against `/nix/store`.
- On Linux, `ClosurePlan::without_sandbox` builds without any sandbox, straight into the system store, for a container or machine that is itself the isolation, such as Docker with its default profiles, where no user namespace can be created. It is never automatic, every build prints a warning, and a private store refuses it. Stop or upgrade every older program that writes to the store first, since only writers that check claims respect them. If mise is killed, a builder process that closed the descriptors it was given is no longer tracked, and what it still writes is unprotected. See [Build without a sandbox](crates/jdix-nix-build/README.md#build-without-a-sandbox-on-linux).
- `jdix_store::system::SystemStore::open` verifies ownership, mode `0700`, and the `/nix/.mise-pkg-store` user marker, and refuses any sign of an existing Nix installation (`/nix/var/nix/db`, daemon socket, or `nix-daemon` service).
- `SystemStore::claim` reserves a store path for a build that writes its output in place. While the claim lasts, every install and import refuses that path, and GC refuses to plan while anything is at it; the next claim cleans up after a holder that crashed. Every writer to the store must honor claims. The holder must stop its builder before it releases or drops the `Claim`, including during a panic, since both remove what is at the path and unlock every duplicate of the marker's descriptor. A builder that might outlive the holder's process can hold a duplicate of `Claim::as_fd()`, which keeps the claim live after that process exits without dropping it, or after `Claim::abandon()`. `Claim::move_out()` moves a finished output out of the store and ends the claim, only after checking that the claim still covers the path. Across file systems it copies the output under the same lock and checks, keeping its modes, and then removes it from the store. See `crates/jdix-store/src/store/claim.rs` for the protocol and crash recovery.
- `SystemStore::import_nar` records each local output, such as a build output, in the store's GC registry if it has one: its NAR hash, the references the caller passes, as a build reports them, and the store entries it names. Until every reference is in the store it is kept with what it names, so objects can be imported in any order. GC then removes it once nothing roots it, as it does signed objects, so root the local outputs you keep. An entry with no current record, as from before records, is kept with everything it names. See `crates/jdix-store/src/gc/registry/local.rs`.

One-time setup inspects the host and builds an explicit plan of `sudo` commands (no shell) that the caller displays and confirms before running:

```sh
jdix store setup --dry-run   # print the plan without making changes
jdix store setup             # review, confirm, and run via sudo
jdix store status
jdix store teardown          # remove the store and undo setup
```

On Linux, setup creates `/nix`, the user marker, `/nix/store`, and its state directory `/nix/.mise-pkg-state-store` (for fingerprints and claims, `0700`). On macOS, setup adds a case-sensitive APFS volume (`mise-pkg-nix`) mounted at `/nix` via `/etc/synthetic.conf` and `/etc/fstab` with Spotlight disabled (also creating `/nix/store` and `/nix/.mise-pkg-state-store`); when FileVault is enabled, setup creates the volume encrypted with a random 256-bit passphrase stored in `/Library/Keychains/System.keychain` (scoped to `diskutil` and `security`) and installs the `dev.jdx.mise-pkg.nix-volume` LaunchDaemon to unlock it at boot. Teardown reverses only what setup attributed to itself.

### Multi-provider package groups & signed catalog

- **Package groups (`jdix_lib::group`):** Configure trusted sources in `group::Sources`, resolve and lock a group with `group::lock` (`GroupPolicy` + optional `GroupLock`), and install with `group::install`. Supported providers include Nix, Conda, and Homebrew; `group::install` returns `Result<Installed, Error>`, with `Installed.environment` providing the `PackageEnvironment` for `jdix-env`.
- **Signed catalog (`mise-pkg catalog --help`):** See [catalog/README.md](https://github.com/jdx/jdix/blob/main/catalog/README.md) for automated discovery, rehearsal, verification, and R2 publication.

## Development

CI runs on Buildkite through `mise` tasks. Run the full suite locally:

```sh
mise run ci          # fmt, clippy (-D warnings), cargo-deny, workspace & bats tests, packaging check
mise run advisories  # RustSec audit across workspace and fuzz/
mise run render      # regenerate CLI usage specs (jdix.usage.kdl, mise-pkg.usage.kdl) and docs/cli
```

## License

MIT — see [LICENSE](https://github.com/jdx/jdix/blob/main/LICENSE). All implementations are written clean-room from published formats and black-box behavioral tests; GPL and LGPL code and dependencies are prohibited and enforced with `cargo-deny`.
