# mise-pkg

A native package manager for [mise](https://mise.jdx.dev), in early development.

Use `mise-pkg catalog --help` in a development build to inspect the signed
[index publication commands](catalog/README.md). The release workflow and
the index update schedule are independent.

On Linux and macOS, `mise_pkg::nix::install` installs an independently pinned
Nix output from a binary cache without a system Nix installation. It verifies
the closure, keeps the original objects in a private store and publishes a
relocated copy in a single rename. The installer does not run package code.

For example, use a trusted local cache and the pinned jq output for x86-64 Linux.
Reserve an empty, short, stable directory with mode `0700` for the prefix.
The store and prefix must have separate canonical paths under trusted parents.
Keep exclusive access to both paths during installation. Use a user-owned
prefix parent without group or world write access. The prefix filesystem
must support directory locks, user extended attributes and exclusive rename
(no replacement of an existing destination). Reserve names starting with
`@` or `.mise-pkg-install-` for staging. A one-byte prefix uses the single
`@` slot, so install one such prefix at a time per parent. After interruption,
retry with the same empty prefix.

```rust,no_run
# #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
# fn example(cache: &std::path::Path, store: &std::path::Path, prefix: &std::path::Path)
#     -> Result<(), mise_pkg::nix::InstallError> {
use mise_pkg::nix::{Client, install};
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
[Linux sandbox requirements](crates/mise-pkg-nix-build/README.md#linux-sandbox-requirements).

The caller authenticates the mapping from a package to its store path. Cache
signatures authenticate the objects. Keep the installation report local
because its paths and digests describe the transformed files.

To derive just the cache metadata key for an output, use `narinfo_path`.

```rust
let path = "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin";
let key = mise_pkg::narinfo_path(path).unwrap();
assert_eq!(key, "m3y7hqmy20nd1ps6qy8410a326255bf0.narinfo");
```

To install a whole package group with one provider, configure the trusted
sources you support in `mise_pkg::group::Sources`, call `group::lock` with a
`GroupPolicy` and any saved `GroupLock`, then pass the selected lock to
`group::install`. Locking replays a compatible lock after verifying its pins.
Otherwise it tries each preferred provider in order, skipping providers that
are unconfigured or cannot solve the group. Verification and installation
failures stop immediately. Installation returns a `PackageEnvironment` for the
activation and build-flag helpers in `mise-pkg-env`.
