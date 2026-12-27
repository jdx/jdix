---
title: Choose a store
description: Choose between the default private store and a dedicated single-user /nix/store on Linux or macOS.
---

# Choose a store

Start with the private store in `~/.jdix`. It works without root access and can coexist with Nix. Consider a dedicated `/nix/store` if a package depends on its original paths or you spend a lot of time relocating large packages.

## Rootless mode (default)

Prebuilt programs can contain absolute paths to their dependencies. jdix replaces each supported path with an alias of the same length under your private root. It shares unchanged files with reflinks or hard links and signs changed Mach-O binaries on macOS.

If a visible path is inside a format that jdix can't safely edit, installation stops. Some paths are invisible to the relocator. For example, compressed ELF sections can preserve the old path through linking. Check [format support and limitations](/reference/relocation) if a program still looks in `/nix/store`.

::: tip Short prefix hint
Run `jdix doctor` to check your path budget. A long home directory leaves less room for package names. Set `JDIX_ROOT` to a shorter, persistent directory owned only by you if necessary. See [prefix limits](/reference/relocation#prefix-length-names-shared-strings).
:::

## Opt-in single-user `/nix/store`

Setup makes system changes with `sudo`. Preview the commands first.

```sh
jdix store setup --dry-run
```

If the plan looks right, confirm setup and check the result.

```sh
jdix store setup
jdix store status
```

mise and jdix share this store. You can also inspect it with `mise nix store status`.

### What `setup` does

Every step is an explicit program with literal arguments (no shell), checked for idempotency so an interrupted setup, reboot, or macOS update simply resumes where it left off.

- **Linux:** Creates `/nix` (`0755`, root-owned), writes `/nix/.mise-pkg-store` naming your user, and creates `/nix/store` owned by you with mode `0700`.
- **macOS:** Because `/` is read-only on macOS, setup:
  1. Adds `LABEL=mise-pkg-nix /nix apfs rw,nobrowse` to `/etc/fstab` (hidden from Finder).
  2. Adds `nix` to `/etc/synthetic.conf` and runs `apfs.util -t` to materialize the `/nix` mount point without a reboot (or prompts for one if macOS requires it).
  3. Creates a case-sensitive APFS volume named `mise-pkg-nix` in the boot container, mounts it at `/nix`, enables ownership, and disables Spotlight indexing (`mdutil -i off` + `.metadata_never_index`).
  4. Sets ownership on `/nix`, writes the user marker, and creates `/nix/store` (`0700`).

### FileVault encryption on macOS

When FileVault is active on macOS, `jdix store setup` **automatically creates the APFS volume encrypted** (with no unencrypted bypass):

1. Generates a random 256-bit passphrase and stores it in `/Library/Keychains/System.keychain` under `dev.jdx.mise-pkg.nix-volume`, restricted via access control to `/usr/sbin/diskutil` and `/usr/bin/security`. The passphrase is passed over stdin and never appears on a command line, in logs, or in error messages.
2. Creates the encrypted volume using that keychain passphrase (storing it first ensures an interrupted setup never strands an unreadable volume).
3. Installs a minimal `root:wheel` (`0644`) LaunchDaemon (`dev.jdx.mise-pkg.nix-volume`) that unlocks and mounts the volume by its validated UUID at boot before login.
4. `jdix store status` verifies ownership and permissions on the plist and every binary it invokes, and reports `Locked` or `Broken` if anything is tampered with.

### Coexistence with upstream Nix

`jdix` **never** writes into or takes over a store managed by upstream Nix or Lix. Before opening `/nix/store`, it checks for `/nix/.mise-pkg-store` matching your user and refuses any sign of a Nix installation (`/nix/var/nix/db`, a daemon socket, or a `nix-daemon` systemd/launchd service).

## When to choose which mode

| Scenario | Recommended mode |
|---|---|
| First try, CI runners, restricted machines, single `nix:` tools | **Rootless (default)** |
| Heavy macOS dev shells, gigabyte closures, non-relocatable binary formats | **Opt-in `/nix/store`** |
| Machine already running upstream Nix / Lix | **Rootless (default)** (coexists cleanly) |

## Remove the store

**`jdix store teardown` deletes every package in the dedicated store**, including packages used by mise. On macOS it also removes the volume, mount configuration and unlock service created during setup. Check `jdix store status` and stop using the store in both tools before running teardown.
