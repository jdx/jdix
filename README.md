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
single-user store with no daemon, and nothing selects it on its own. A
caller opts in explicitly: package installs call
`mise_pkg::nix::install_in_system_store` instead of `install`, which still
refuses `/nix`, and `ClosurePlan` and the other build APIs take `/nix/store`
as their store directory.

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
- On Linux, `ClosurePlan::without_sandbox` builds without any sandbox,
  straight into the system store, for a container or machine that is
  itself the isolation, such as Docker with its default profiles, where no
  user namespace can be created. It is never automatic, every build prints
  a warning, and a private store refuses it. See
  [Build without a sandbox](crates/mise-pkg-nix-build/README.md#build-without-a-sandbox-on-linux).
- Links, leases and GC planning use the same registry as in a private store.
  Offline reclaim authenticates every store entry from its recorded signed
  narinfo, so it stops, deleting nothing, once the store holds an entry
  without one, such as a local build output. `Registry::install` does not
  install into the system store yet.

`mise_pkg_store::system::SystemStore::open` accepts `/nix/store` only if
mise-pkg set it up for the current user: a real directory owned by the user
with mode 0700, under a `/nix` that only root or the user can change, next
to the `/nix/.mise-pkg-store` marker that names the user. It refuses any sign
of a Nix installation, such as `/nix/var/nix/db`, a daemon socket or a
`nix-daemon` launchd or systemd service. Every installer in mise-pkg-store
and mise-pkg-nix-build runs this check before writing to a store under
`/nix`, so mise-pkg never writes into or takes over a store that Nix manages.

A build that writes its output in place in the system store, as an
unsandboxed one does, first takes `SystemStore::claim(store_path)`. The claim
is a locked marker in `/nix/.mise-pkg-state-store/claims-v1`, never in the
store. Taking or releasing one waits for installations into the store to
finish, as GC does. While it lasts, every installation and import refuses
that path, so nothing can reuse or publish a half-written output, and GC
refuses to plan. `Claim::release` removes whatever is left at the path, so
move a finished output out first, then import it. If a holder crashes, the
next claim finishes its stale claim: it removes what the build left only if
the claim was confirmed, which happens only after the path was found empty.
So a crash while a claim was being taken never costs an existing object.

Setup needs root once. `mise_pkg_store::system::plan(Action::Setup)` and
`plan(Action::Teardown)` only inspect the host and return an ordered list of
steps. Each step is one root command, a program with literal arguments and
optional standard input and no shell, plus a check of whether it is already
done. Show the plan, ask the user, and only after they agree run it with
`Plan::run(&mut Sudo)`. That runs each pending step as one `sudo`
invocation, checks its result, and stops at the first failure. Running a
plan again skips what is done, so an interrupted setup or teardown just
needs another run. `system::status()` reports whether the store is healthy,
absent, partly set up (after an interruption, before a needed reboot, or
after a macOS update reset part of it), broken, or refused because `/nix`
belongs to Nix or to someone else. The internal CLI does exactly that:

```sh
mise-pkg store system setup --dry-run   # prints the plan and changes nothing
mise-pkg store system setup             # prints the plan, asks, then runs it with sudo
mise-pkg store system status
mise-pkg store system teardown          # deletes the store and reverses each step
```

Without a terminal to ask on, setup and teardown refuse unless given
`--yes`.

On Linux, setup creates `/nix` owned by root, the marker, and `/nix/store`
and its state directory `/nix/.mise-pkg-state-store` owned by the user with
mode 0700. The state directory holds fingerprints that let a reuse skip
hashing an unchanged object again; without it every reuse hashes in full. macOS keeps `/` read-only, so setup:

1. adds `LABEL=mise-pkg-nix /nix apfs rw,nobrowse` to `/etc/fstab`, so the
   volume mounts at `/nix` at boot and stays hidden from the Finder. This
   entry comes first and goes last, so it attributes every other change to
   mise-pkg;
2. adds `nix` to `/etc/synthetic.conf` (see `man synthetic.conf`) and runs
   `apfs.util -t` to create the `/nix` mount point. If macOS cannot create it
   without a reboot, setup stops there and asks for one, and running it
   again afterwards finishes;
3. adds the case-sensitive APFS volume `mise-pkg-nix` to the boot volume's
   container, mounts it at `/nix`, and enables ownership on it;
4. turns off Spotlight indexing with `mdutil -i off` and
   `/nix/.metadata_never_index`;
5. makes `/nix` root's, writes the marker and creates `/nix/store` and
   `/nix/.mise-pkg-state-store` for the user.

Teardown deletes only what that entry or the marker attributes to mise-pkg:
the `mise-pkg-nix` volume, the `nix` line in `/etc/synthetic.conf` and then
the fstab entry, leaving other entries alone. Setup adds the `nix` line
only if it is missing when that step runs, and then writes a comment in
fstab saying it did. Teardown removes the line only if that comment is
there, so a `nix` line that someone else added stays. The empty `/nix` mount point disappears at the next reboot.

With FileVault on, setup creates the volume encrypted, so the store stays
inside FileVault's protection:

- It stores a random 256-bit passphrase in the System keychain as
  `dev.jdx.mise-pkg.nix-volume`, readable without a prompt only by
  `/usr/sbin/diskutil` and `/usr/bin/security`. The passphrase reaches those
  commands through standard input. No plan, command line or message shows it.
- It creates the volume with that passphrase, then installs the LaunchDaemon
  `dev.jdx.mise-pkg.nix-volume` (root:wheel, 0644). At boot, before login,
  the daemon runs one fixed command: if `diskutil info` reports the volume
  locked, it pipes the passphrase from the keychain to
  `diskutil apfs unlockVolume <uuid> -stdinpassphrase`, which also mounts
  it at `/nix`. If it reports it unlocked, it does nothing. While the volume
  cannot be inspected or unlocked yet, it retries for up to a minute, then
  fails, and status reports the volume locked. Only the volume's validated
  UUID varies.
- Status reports a locked volume, and reports the store broken when the plist
  or anything the daemon runs or reads could be changed by someone but root.
  Teardown removes the daemon, then the volume, then the keychain item.

The tradeoff: root, and so any administrator of the Mac through `sudo`, can
read the passphrase and unlock the store. At rest the store is as protected
as the System keychain, which FileVault encrypts. It is not protected from
the Mac's administrators. There is no unencrypted option while FileVault is
on. When `fdesetup isactive` gives no answer, setup creates no volume.

A volume that setup created is still checked and repaired. Setup refuses a
`mise-pkg-nix` volume that neither its fstab entry nor its marker attributes
to it, rather than adopting it, and an encrypted one whose passphrase is not
in the keychain.

Before each step, running a plan inspects the host and plans again. It stops
without running anything more if an earlier step was undone or the step's
command is no longer the one shown, as when someone edited `/etc/fstab`
since. Run the command again to review the new plan.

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
