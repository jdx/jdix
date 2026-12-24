---
title: Rootless & /nix/store
description: How jdix relocates binaries into a private store under $HOME by default, and how to opt into a zero-relocation single-user /nix/store with FileVault support.
---

# Rootless & `/nix/store`

`jdix` gives you two storage modes backed by the same verified closures and garbage collector:

1. **Rootless private store (default):** Lives under `$HOME` (`~/.jdix`). Requires no root, no daemon, and no `/nix`.
2. **Opt-in single-user `/nix/store`:** Runs binaries verbatim at their original `/nix/store` paths with zero relocation and zero Mach-O re-signing — still with no daemon and without touching any existing Nix installation.

## Rootless mode (default)

Nix binaries embed `/nix/store/<32-char-hash>-<name>` paths in ELF `RPATH`/interpreters, Mach-O load commands, scripts, bytecode, and libraries. To run them from `$HOME` without `/nix`, `jdix` rewrites store paths into fixed-width aliases of the exact same byte length under your private prefix:

- **Wide format coverage:** Rewrites UTF-8 scripts/text, ELF binaries and `.o` objects, Mach-O binaries (single-arch and universal), `ar` static archives, CPython 3.10–3.15 `.pyc` bytecode, zsh wordcode, PHP `.phar` archives, terminfo databases, compiled OCaml and Erlang/Elixir (`.beam`) modules, TeX/Metafont dumps, ConTeXt databases, and Fontconfig caches.
- **In-place Mach-O ad-hoc signing (macOS):** Rewritten Mach-O images are re-signed in-process in Rust and verified with Apple's strict `codesign --verify --strict --all-architectures` before publication.
- **Deduplication:** Unchanged files are cloned with reflinks (`FICLONE` / `clonefile`) or hard-linked from the private store, minimizing disk usage across projects.
- **Fail-closed safety:** Checksummed archives (ZIP, JAR, tar) and unsupported binary layouts that contain visible store paths are detected and refused rather than silently corrupted. Compressed ELF object sections (such as GCC LTO bytecode) are not read or refused — their `/nix/store` paths remain unchanged and linking with them compiles those paths in, so use `/nix/store` mode for packages that depend on them.

See [Binary relocation](/reference/relocation) for the full format-by-format rules, size limits, split-constant caveats, Fontconfig/ConTeXt/Erlang edge cases, and when a package requires `/nix/store` mode.

::: tip Short prefix hint
Fixed-width rewriting uses an alias prefix of your store root plus 5 bytes, which must stay shorter than the shortest store path in the closure (~45 bytes). Keeping the alias prefix at **41 bytes or less** (40 above 32 packages, 39 above 1,024 — i.e. a store root of ~34–36 bytes) preserves full package names; keeping it at **34 bytes or less** (store root ≤ 29 bytes, with no name/digest-prefix collision) also preserves prebuilt Fontconfig caches. `jdix` uses `~/.jdix` by default. If your `$HOME` is long, set `JDIX_ROOT` / `MISE_NIX_ROOT` to a short private directory (such as `/tmp/jdix-$USER` or `/var/tmp/j`).
:::

## Opt-in single-user `/nix/store`

If you work with large macOS dev shells or packages containing formats that cannot be relocated, opt into a dedicated single-user `/nix/store`:

```sh
jdix store setup --dry-run   # inspect the exact root commands first
jdix store setup             # confirm and run via sudo
jdix store status            # check health at any time
jdix store teardown          # remove the store and reverse setup
```

*(When using `mise`, run `mise nix store setup|status|teardown` — both tools share the exact same store and state, and `jdix doctor` / `mise nix doctor` verifies store health.)*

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
