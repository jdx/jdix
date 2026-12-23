---
title: Rust libraries
description: Embed jdix's MIT-licensed Rust crates (jdix-lib, jdix-flake, jdix-nix-eval, jdix-store) directly in your own tools.
---

# Rust libraries

Every subsystem of `jdix` is published as an independent, MIT-licensed Rust crate with `unsafe_code = "forbid"` and zero CLI dependencies in the libraries.

## Crate entry points

```sh
cargo add jdix-lib
```

All `jdix-*` crates share one version, so upgrade them together.

| Crate | Purpose |
|---|---|
| `jdix-lib` | High-level package installation API (`nix::install`, `nix::install_in_system_store`, `group::lock`, `group::install`, `narinfo_path`) |
| `jdix-flake` | Flake orchestration (`develop`, `build`, `run`, `shell`) used by `jdix` |
| `jdix-nix-eval` | Standalone lazy Nix language evaluator, flake lock-graph resolver, and derivation serializer |
| `jdix-nix-build` | Sandboxed derivation planner and executor (Bubblewrap on Linux, Seatbelt on macOS) |
| `jdix-store` | Private rootless store, opt-in `/nix/store` setup/teardown/status, claims, leases, and GC |
| `jdix-relocate` | Fixed-width store-path binary relocator and in-place Mach-O ad-hoc signer |
| `jdix-index` | Signed bucketed catalog feed client with rollback floors and offline verification |
| `jdix-env` | Composable dev-shell and native library (`pkg-config`, CMake) environment assembly |

## Example: rootless verified installation

Install a pinned Nix output and its verified closure into a private prefix under `$HOME` without running package code or invoking Nix:

```rust
use jdix_lib::nix::{Client, install};
use std::fs::File;
use std::path::Path;

fn install_jq(cache: &Path, store: &Path, prefix: &Path) -> Result<(), jdix_lib::nix::InstallError> {
    let root = "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin";
    let report = install(&Client::default(), root, store, prefix, |key| {
        File::open(cache.join(key))
    })?;
    let jq_bin = report.objects[0].path.join("bin/jq");
    println!("installed {}", jq_bin.display());
    Ok(())
}
```

For zero-relocation installs into an opted-in single-user `/nix/store`, call `jdix_lib::nix::install_in_system_store` instead.

## Example: deriving a cache metadata key

```rust
let path = "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin";
let key = jdix_lib::narinfo_path(path).unwrap();
assert_eq!(key, "m3y7hqmy20nd1ps6qy8410a326255bf0.narinfo");
```

## Example: multi-provider library groups

Use `jdix_lib::group` to solve, lock, and install a coherent set of native libraries (Nix, Conda, or Homebrew) and pass `Installed.environment` (`PackageEnvironment`) into `jdix-env`:

- Configure trusted sources with `jdix_lib::group::Sources`.
- Resolve and lock with `jdix_lib::group::lock(&requests, &policy, existing_lock, &sources)` (compatible locks replay deterministically after verifying every pin).
- Materialize with `jdix_lib::group::install(&lock, &sources, &mut artifacts, &root)` (returns `Result<Installed, Error>`, with `Installed.environment` holding the `PackageEnvironment`).

## Go modules and the public proxy

A build that vendors Go modules sends their names to `proxy.golang.org`, so the libraries send none that your code did not approve:

- **`jdix-flake`:** a build calls `TrustPolicy::go_proxy` with all modules before it requests one, and only those in the `PublicGoProxy` that it returns can be requested. To get public modules without a question, as `jdix` does, return `GoSettings::from_env()?.approve(requests, granted)`. This leaves out private modules that the build doesn't seem to need, and fails if it needs one, or if `GOPROXY` names another proxy. `granted` tells for which modules the user overruled the settings. Refuse a local project that the user ignores, and tell the user that names are sent.
- **Without `go_proxy`**, `TrustPolicy::go_modules` decides about all modules at once, and allows nothing unless you implement it. Before that they are checked against `TrustPolicy::go_settings`, by default `GoSettings::from_env()`: a private module anywhere in a `go.sum` stops the build.
- **`jdix-nix-build`:** the modules in a `PublicGoProxy`, and the ones that the callback of `realize_trusted_choosing` returns, are approved as they are. This crate doesn't look at the user's settings by itself.

`GoSettings` reads `GOPRIVATE`, `GONOPROXY` and `GOPROXY` from the environment of your process and from the user's `go env -w` file. `GoProxyRequest::required` has the modules that `go.mod` requires, or all if that is unknown.

## Safety & dependency policy

- `unsafe_code = "forbid"` workspace-wide.
- No dependencies on other Nix implementations and no GPL/LGPL crates.
- All dependencies are continuously audited with `cargo-deny` (licenses, bans, sources, and RustSec advisories).
