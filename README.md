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

The caller authenticates the mapping from a package to its store path. Cache
signatures authenticate the objects. Keep the installation report local
because its paths and digests describe the transformed files.

### Opt-in system store

Rootless relocation stays the default: it needs no root, daemon or `/nix`.
A user who prefers speed can instead give mise-pkg a `/nix/store` of their
own. Objects then install and run at their original store paths, with no
relocation, no rewritten bytes and no re-signed Mach-O binaries. It is a
single-user store with no daemon, and nothing selects it on its own: a
caller opts in by passing `/nix/store` as the store directory.

- `mise_pkg::nix::install_in_system_store` installs a catalog output and its
  closure verbatim, verified against the signed NAR hashes.
- A `ClosurePlan` whose store is `/nix/store` publishes the outputs it builds
  or fetches there too, checked against the NAR hash of the audited output.
  `ClosurePlan::execute_in_system_store_trusted` and
  `LocalPackage::in_system_store` report the closure in place instead of
  relocating it. On macOS, `DevShellPlan::run_in_system_store_trusted` runs a
  dev shell over its inputs in place. Linux dev shells already see their
  inputs at their original paths. macOS builds still run in a relocated
  copy of their inputs under Seatbelt, and their outputs are restored to
  their original paths before publication.
- GC, links and leases use the same registry as in a private store.

`mise_pkg_store::system::SystemStore::open` accepts `/nix/store` only if
mise-pkg set it up for the current user: a real directory owned by the user
with mode 0700, under a `/nix` that only root or the user can change, next
to the `/nix/.mise-pkg-store` marker that names the user. It refuses any sign
of a Nix installation, such as `/nix/var/nix/db`, a daemon socket or a
`nix-daemon` launchd or systemd service. Every installer in mise-pkg-store
and mise-pkg-nix-build runs this check before writing to a store under
`/nix`, so mise-pkg never writes into or takes over a store that Nix manages.

Setup needs root once. `mise_pkg_store::system::setup` and `teardown` only
inspect the host and return a plan of root commands, each a program with
literal arguments and optional standard input. Show the plan, ask the user,
and run it only after they agree. The internal CLI does exactly that:

```sh
mise-pkg system-store setup      # prints the commands, asks, then runs them with sudo
mise-pkg system-store status
mise-pkg system-store teardown   # deletes the store and reverses each step
```

On Linux, setup creates `/nix` owned by root, the marker, and `/nix/store`
owned by the user. macOS keeps `/` read-only, so setup:

1. adds `nix` to `/etc/synthetic.conf` (see `man synthetic.conf`) and runs
   `apfs.util -t` to create the `/nix` mount point without a reboot;
2. adds `LABEL=mise-pkg-nix /nix apfs rw,nobrowse` to `/etc/fstab`, so the
   volume mounts at `/nix` at boot and stays hidden from the Finder;
3. adds the APFS volume `mise-pkg-nix` to the boot volume's container,
   mounted at `/nix`, and enables ownership on it;
4. turns off Spotlight indexing with `mdutil -i off` and
   `/nix/.metadata_never_index`;
5. writes the marker and creates `/nix/store` for the user.

Teardown deletes the `mise-pkg-nix` volume, removes the fstab entry and the
`nix` line from `/etc/synthetic.conf` and leaves other entries alone. The
empty `/nix` mount point disappears at the next reboot. With FileVault on,
setup refuses: an unencrypted volume would sit outside FileVault's
protection, and an encrypted one needs an unlock at every boot that
mise-pkg does not install yet.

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
