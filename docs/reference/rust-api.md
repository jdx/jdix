---
title: Rust libraries
description: Embed jdix's MIT-licensed Rust crates (jdix-lib, jdix-flake, jdix-nix-eval, jdix-store) directly in your own tools.
---

# Rust libraries

For package installation, add `jdix-lib` and import it as `jdix_lib`. For flake commands, start with `jdix-flake`. The `jdix` package installs the standalone CLI.

The libraries are MIT-licensed and the workspace forbids unsafe Rust. The CLI handles argument parsing separately.

## Crate entry points

```sh
cargo add jdix-lib
```

All `jdix-*` crates share one version, so upgrade them together.

| Crate | Docs | Purpose |
|---|---|---|
| `jdix-lib` | [docs.rs](https://docs.rs/jdix-lib) | High-level package installation API (`nix::install`, `nix::refresh`, `nix::install_in_system_store`, `group::lock`, `group::install`, `narinfo_path`) |
| `jdix-flake` | [docs.rs](https://docs.rs/jdix-flake) | Flake orchestration (`develop`, `build`, `run`, `shell`, trust policy hooks) used by `jdix` and `mise` |
| `jdix-nix-eval` | [docs.rs](https://docs.rs/jdix-nix-eval) | Standalone lazy Nix language evaluator, flake lock-graph resolver, and derivation serializer |
| `jdix-nix-build` | [docs.rs](https://docs.rs/jdix-nix-build) | Sandboxed derivation planner and executor (Bubblewrap on Linux, Seatbelt on macOS) |
| `jdix-store` | [docs.rs](https://docs.rs/jdix-store) | Private rootless store, opt-in `/nix/store` setup/teardown/status, claims, leases, and GC |
| `jdix-relocate` | [docs.rs](https://docs.rs/jdix-relocate) | Fixed-width store-path binary relocator and in-place Mach-O ad-hoc signer |
| `jdix-index` | [docs.rs](https://docs.rs/jdix-index) | Signed bucketed catalog feed client with rollback floors and offline verification |
| `jdix-env` | [docs.rs](https://docs.rs/jdix-env) | Composable dev-shell and native library (`pkg-config`, CMake) environment assembly |
| `jdix-trust` | [docs.rs](https://docs.rs/jdix-trust) | Persistent trust and grant store |
| `jdix-core` | [docs.rs](https://docs.rs/jdix-core) | Shared request, lock, group-selection, and code-bearing env-var types |

## Rootless verified installation (`jdix_lib::nix`)

Install a pinned Nix output and its verified closure into a private prefix under `$HOME` without running package code or invoking Nix:

```rust
use jdix_lib::nix::{Client, InstallError, install};
use std::fs::File;
use std::path::Path;

fn install_jq(cache: &Path, store: &Path, prefix: &Path) -> Result<(), InstallError> {
    let root = "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin";
    let report = install(&Client::default(), root, store, prefix, |key| {
        File::open(cache.join(key))
    })?;
    let jq_bin = report.objects[0].path.join("bin/jq");
    println!("installed {}", jq_bin.display());
    Ok(())
}
```

### Caller preconditions

`jdix_lib::nix::install` enforces strict filesystem and path invariants:

- **Authenticated inputs:** The caller must authenticate the choice of `root` and supply a trusted cache reader (`fetch` receives keys relative to your cache origin; restrict HTTP redirects and set timeouts).
- **Reserved `prefix`:** Create `prefix` as a fresh, empty `0700` directory in a private, writable parent (no group/world write). Keep `prefix` stable and short enough for fixed-width relocation (never move it after installation).
- **Disjoint canonical paths:** `store` and `prefix` must be disjoint, canonical absolute paths. The prefix filesystem must support exclusive rename, directory locks, and user extended attributes (`xattr`). Names starting with `@` or `.mise-pkg-install-` are reserved for staging.
- **Keep `Report` local:** Never serialize relocated prefix paths from `Report` into portable lockfiles.

For zero-relocation installs into an opted-in single-user `/nix/store`, call `jdix_lib::nix::install_in_system_store` instead. On Linux, `jdix_lib::nix::gc::Registry::enable_links` opts a store into hard-linking unchanged read-only files where reflinks are unavailable — enable it **only** when your host manages every prefix that can link into the store, publishes prefixes read-only, and removes them whole with their links (making a hard-linked file writable would mutate the shared store inode).

### Correcting an installed package

A later version of jdix can relocate some packages differently, which its `Report::transform_version` shows. `jdix_lib::nix::refresh` relocates an installed package again beside the old copy, compares the two, and returns `Refreshed::Same` or `Refreshed::Replaced`. Save the text of the signed narinfos when you install, as it needs them and never uses the network.

- The old and the new directory are swapped in one step (`RENAME_EXCHANGE` on Linux, `RENAME_SWAP` on macOS). The path stays the same, and programs that run go on.
- On an error the installed package is as it was. `RefreshError::MissingOriginal` and `MissingNarinfo` say that something isn't there, `Original` that a hash or signature is wrong, and `Unsupported` that this package can't be corrected in place. That includes every package that jdix before 1.5 installed, as the folders of its packages, directly in the prefix, have other names. Names further down, such as those of cache folders, are corrected.
- If the process is killed, the next call for the same prefix removes what is left.

### Deriving a cache metadata key

```rust
let path = "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin";
let key = jdix_lib::narinfo_path(path).unwrap();
assert_eq!(key, "m3y7hqmy20nd1ps6qy8410a326255bf0.narinfo");
```

`narinfo_path` only derives the lookup key; callers must verify the returned metadata against the full requested store path (which `jdix_lib::nix::install` does automatically).

## Multi-provider library groups (`jdix_lib::group`)

Use `jdix_lib::group` to solve, lock, and materialize a coherent group of native libraries across Nix, Conda, and Homebrew while keeping upstream lock identities strictly separate from machine-local paths:

```rust
use jdix_lib::group::{self, Artifacts, Error, GroupLock, GroupPolicy, Installed, Sources};
use jdix_lib::{PackageRequest, Provider};
use std::path::Path;

fn lock_and_install(
    requests: &[PackageRequest],
    policy: &GroupPolicy<'_>,
    existing: Option<GroupLock>,
    sources: &Sources<'_>,
    artifacts: &mut dyn Artifacts,
    install_root: &Path,
) -> Result<Result<(GroupLock, Installed), Vec<(Provider, String)>>, Error> {
    // Replays `existing` after verifying pins if compatible; otherwise solves
    // with each configured provider in policy order.
    let (_reason, selection) = group::lock(requests, policy, existing, sources)?;
    let Some((_provider, group_lock)) = selection.selected else {
        // No eligible provider satisfied the group; surface why each was skipped.
        return Ok(Err(selection.skipped));
    };

    // `install_root` must be a fresh, empty, canonical 0700 directory.
    // `installed.environment` is a `PackageEnvironment` ready for `jdix-env`.
    let installed = group::install(&group_lock, sources, artifacts, install_root)?;
    Ok(Ok((group_lock, installed)))
}
```

- **Fail-closed provider selection:** Unconfigured providers in `Sources` are skipped as unsupported (recorded in `Selection::skipped`). A verification, network, or lock-mismatch error stops immediately and never falls back to another provider.
- **Portable locks:** Serialize `GroupLock` into your project lockfile; keep `Installed` (paths and receipts) in machine-local state.

## Subsystem crates

When embedding specific capabilities instead of the high-level package API:

- **`jdix-flake`:** High-level flake operations (`develop`, `build`, `run`, `shell`, `eval`, `lock`, `update`) parameterized by a `TrustPolicy` and `Reporter`. This is the entry point embedded by `mise`.
- **`jdix-nix-eval`:** Pure Nix expression evaluation and flake lock-graph resolution producing deterministic `.drv` graphs. Enable the `nix-eval` feature on `jdix-lib` if you want nixpkgs evaluation fallback alongside the signed catalog.
- **`jdix-nix-build`:** Realizes `.drv` closures via binary-cache substitution and sandboxed local builds (Bubblewrap on Linux, Seatbelt on macOS), plus trace-based evaluation caching.
- **`jdix-store`:** Manages rootless stores, `/nix/store` setup/status/teardown, active leases, live roots, and safe garbage collection.
- **`jdix-index`:** Fetches and verifies the bucketed, Ed25519-signed catalog feed (`nix.jdx.dev`) with monotonic rollback protection.

## Trust & Go proxy hooks

A build that vendors Go modules sends module names to `proxy.golang.org`, so the library crates never transmit names your embedding application did not approve:

- **`jdix-flake`:** A build calls `TrustPolicy::go_proxy` with all discovered modules before requesting any, and only modules returned in `PublicGoProxy` may be fetched. To match the `jdix` CLI (fetching public modules while honoring `GOPRIVATE`/`GONOPROXY`/`GOPROXY`), return `GoSettings::from_env()?.approve(requests, granted)`. Here `granted` is a `(module_path, version)` predicate for modules explicitly approved by name — those granted modules bypass both private-module and `GOPROXY` checks and enter `PublicGoProxy`. For all non-granted modules, `approve` skips unused private modules and fails closed if a private module is required or `GOPROXY` points elsewhere. Refuse ignored local projects and notify the user when names are sent.
- **Legacy hook (`TrustPolicy::go_modules`):** If you do not implement `go_proxy`, `TrustPolicy::go_modules` decides over all modules at once (defaulting to deny) after checking `TrustPolicy::go_settings` (default `GoSettings::from_env()`), where any private module in `go.sum` stops the build.
- **`jdix-nix-build`:** Modules in `PublicGoProxy` (or returned by the `realize_trusted_choosing` callback) are approved as given; `jdix-nix-build` does not read Go environment settings on its own.

`GoSettings` reads `GOPRIVATE`, `GONOPROXY`, and `GOPROXY` from the process environment and the user's `go env -w` file. `GoProxyRequest::required` holds the modules required by `go.mod` (or all modules when that cannot be determined).

## Safety & dependency policy

- `unsafe_code = "forbid"` workspace-wide.
- No dependencies on other Nix implementations and no GPL/LGPL crates.
- All dependencies are continuously audited with `cargo-deny` (licenses, bans, sources, and RustSec advisories).
- Semver compatibility is enforced on published library crates (`mise run semver`) across 1.x releases.
