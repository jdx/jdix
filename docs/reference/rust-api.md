---
title: Rust libraries
description: Embed jdix's clean-room MIT Rust crates (mise-pkg, mise-pkg-flake, mise-pkg-nix-eval, mise-pkg-store) directly in your own tools.
---

# Rust libraries

Every subsystem of `jdix` is published as an independent, MIT-licensed Rust crate with `unsafe_code = "forbid"` and zero CLI dependencies in the libraries.

## Crate entry points

| Crate | Purpose |
|---|---|
| `mise-pkg` | High-level package installation API (`nix::install`, `nix::install_in_system_store`, `group::lock`, `group::install`, `narinfo_path`) |
| `mise-pkg-flake` | Shared flake orchestration (`develop`, `build`, `run`, `shell`, activation cache) used by `jdix` and `mise` |
| `mise-pkg-nix-eval` | Standalone lazy Nix language evaluator, flake lock-graph resolver, and derivation serializer |
| `mise-pkg-nix-build` | Sandboxed derivation planner and executor (Bubblewrap on Linux, Seatbelt on macOS) |
| `mise-pkg-store` | Private rootless store, opt-in `/nix/store` setup/teardown/status, claims, leases, and GC |
| `mise-pkg-relocate` | Fixed-width store-path binary relocator and in-place Mach-O ad-hoc signer |
| `mise-pkg-index` | Signed bucketed catalog feed client with rollback floors and offline verification |
| `mise-pkg-env` | Composable dev-shell and native library (`pkg-config`, CMake) environment assembly |

## Example: rootless verified installation

Install a pinned Nix output and its verified closure into a private prefix under `$HOME` without running package code or invoking Nix:

```rust
use mise_pkg::nix::{Client, install};
use std::fs::File;
use std::path::Path;

fn install_jq(cache: &Path, store: &Path, prefix: &Path) -> Result<(), mise_pkg::nix::InstallError> {
    let root = "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin";
    let report = install(&Client::default(), root, store, prefix, |key| {
        File::open(cache.join(key))
    })?;
    let jq_bin = report.objects[0].path.join("bin/jq");
    println!("installed {}", jq_bin.display());
    Ok(())
}
```

For zero-relocation installs into an opted-in single-user `/nix/store`, call `mise_pkg::nix::install_in_system_store` instead.

## Example: deriving a cache metadata key

```rust
let path = "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin";
let key = mise_pkg::narinfo_path(path).unwrap();
assert_eq!(key, "m3y7hqmy20nd1ps6qy8410a326255bf0.narinfo");
```

## Example: multi-provider library groups

Use `mise_pkg::group` to solve, lock, and install a coherent set of native libraries (Nix, Conda, or Homebrew) and pass `Installed.environment` (`PackageEnvironment`) into `mise-pkg-env`:

- Configure trusted sources with `mise_pkg::group::Sources`.
- Resolve and lock with `mise_pkg::group::lock(&requests, &policy, existing_lock, &sources)` (compatible locks replay deterministically after verifying every pin).
- Materialize with `mise_pkg::group::install(&lock, &sources, &mut artifacts, &root)` (returns `Result<Installed, Error>`, with `Installed.environment` holding the `PackageEnvironment`).

## Clean-room & dependency policy

- `unsafe_code = "forbid"` workspace-wide.
- No dependencies on other Nix implementations and no GPL/LGPL crates.
- All dependencies are continuously audited with `cargo-deny` (licenses, bans, sources, and RustSec advisories).
