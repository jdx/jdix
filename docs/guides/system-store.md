---
title: Rootless & /nix/store
description: How jdix relocates binaries into a private store under $HOME by default, and how to opt into a zero-relocation single-user /nix/store with FileVault support.
---

# Rootless & `/nix/store`

`jdix` gives you two storage modes backed by the same verified closures and garbage collector:

1. **Rootless private store (default):** Lives under `$HOME`. Requires no root, no daemon, and no `/nix`.
2. **Opt-in single-user `/nix/store`:** Runs binaries verbatim at their original `/nix/store` paths with zero relocation and zero Mach-O re-signing — still with no daemon and without touching any existing Nix installation.

## Rootless mode (default)

Nix binaries embed `/nix/store/<32-char-hash>-<name>` paths in ELF `RPATH`/interpreters, Mach-O load commands, scripts, bytecode, and libraries. To run them from `$HOME` without `/nix`, `jdix` rewrites store paths into fixed-width aliases of the exact same byte length under your private prefix:

- **Supported formats:** UTF-8 scripts/text, lists of NUL-ended strings (such as `printf '%s\0'` output, when each store path is a whole string), GNU Info files (including the NUL bytes of their image and index directives), ELF binaries (64-bit, and 32-bit x86 and little-endian ARM), Mach-O binaries (single-arch and universal), GNU/BSD `ar` static archives (string literals, including those and the source file names of native OCaml code, and those of DMD, on Linux, and in ELF objects named read-only character arrays; x86-64, AArch64 and i386 ELF or arm64 Mach-O objects), hash-based CPython 3.10 to 3.15 `.pyc` bytecode (updating source hashes automatically), zsh wordcode dumps, PHP `.phar` archives (updating their checksums and valid SHA-1, SHA-256 or SHA-512 signature, and refusing an archive that names a store path anywhere but in its stub and uncompressed text files), terminfo databases, compiled OCaml files (typed trees, interfaces, native and bytecode libraries, and bytecode programs), compiled Erlang and Elixir modules (`.beam`), and the file names in the uncompressed dumps of TeX and Metafont (`tex.fmt`, `mf.base`).
- **ELF object files:** A relocatable object (`.o`) outside an archive, such as the one DMD's `libphobos2.so` comes with, is relocated and refused under the same rules as a member of a static archive. That includes the 512 MiB limit on one member. Compressed sections, such as GCC's LTO bytecode, are not read, in either kind of file: store paths in them stay as they are, and a link that uses the bytecode compiles them in. Use `/nix/store` mode for a package that depends on such paths. A signed Linux kernel module that names a store path is refused.
- **Erlang and Elixir modules:** Store paths are rewritten in the uncompressed strings of a module's literals (`LitT`), file names (`Line`), attributes and compile information (`Attr`, `CInf`), debug information (`Dbgi`), documentation (`Docs`) and Elixir data (`ExCk`, `Meta`). The Erlang 24 to 27 compilers compress a module's literals, including strings in its code. Store paths there **keep pointing at `/nix/store`, without an error**, and code that uses one fails on a machine that does not have it. Use the `/nix/store` mode for a package that depends on such paths. A visible store path anywhere else, such as in an atom, in the module's shared binary data (`StrT`) or in another chunk, stops the install instead. So does one in a string that also holds a NUL byte, because such a string can be binary data with its own checksum, and one in a character list when the private store's own path has characters beyond ASCII. Use the `/nix/store` mode for those packages too.
- **ConTeXt in TeX Live:** ConTeXt finds its files through databases in `share/texmf-var/*-cache/context`, whose names are hashes of the paths they are for. The private store has them under the names for its own paths. It leaves out the compiled copy of each database (`.luc`, `.lub`, `.lud`), and ConTeXt reads the Lua text next to it. A cache whose names don't match its paths stops the install, and so does a link into one from elsewhere.
- **Fontconfig caches:** A cache from `fc-cache`, as every NixOS system with fonts has, is named after a hash of the font directory's path. The private store has it under the name for its own path, with the paths in it rewritten. Fontconfig uses it if the store's prefix has at most 34 bytes, as with the default `~/.jdix` below `/home` and a user name of up to 17 letters. In a longer prefix, or if two objects of an installation have the same name and the same start of their digests, a name can stand for another package in a later installation at the same path, where Fontconfig could then take your own cache of the old fonts as valid. So Fontconfig reads the fonts itself there and, as the cache directory belongs to you, makes it writable and writes its own caches. Supported are the caches of Fontconfig 2.13 to 2.18 for 64-bit little-endian machines. An unknown version, a cache whose name doesn't match its directory, and a link to a cache from elsewhere or through another link stop the install.
- **Large files:** Files up to 512 MiB are read whole. Larger ones, up to 4 GiB, are streamed when they are ELF binaries, static archives or UTF-8 text, or have no store paths to rewrite. Other formats, including Mach-O, are refused above 512 MiB, as are CPython bytecode of any content, checked CPython bytecode of any size whose source is over 512 MiB, and archives with a member over 512 MiB.
- **Names and shared strings:** A relocated path keeps the name of its package, such as `gcc-16.2.0`, because a linker can store another string, such as the version `16.2.0`, as the end of the path. The prefix is the store root and five more bytes. With up to 41 bytes the whole name fits (40 with more than 32 packages in an installation, 39 with more than 1024). A longer prefix keeps as much of the end of the name as fits. An ELF binary that refers to the lost start of a name is refused there with an error that names the longest prefix that keeps that string. In ARM32 binaries and in code for processors other than x86 and AArch64, this is only noticed for addresses in the data.
- **Split constants in ELF binaries:** Compilers can store a string as 16-byte constants, the last one overlapping the one before it. When the last one starts inside a store name, it is rewritten if it directly follows a store path of the closure, repeats the end of the constants before it, and either completes the store name or continues a path the same file also names whole. Without this, Clang 21's libraries look for their resource directory in a path that does not exist, and compiling fails with `'stddef.h' file not found`. In static archives, only the copy of its resource directory in `clang::driver::Driver::GetResourcesPath`, or `clang::GetResourcesPath` in Clang 22, is read and rewritten as a whole, on x86-64. Clang's source shows that this function only passes the text on. An archive where a whole store path can be read in such constants of any other function is refused.
- **Known limits of split constants:** A constant the file gives no such evidence of keeps the original bytes, so the program may look for a path that does not exist, such as a plugin or data directory. Known cases are the default plugin directory in libheif and one configuration path in libcamera; `heif-info` was only run on a file that is not an image, where nothing differs. The same goes for constants of 8 bytes or less inside x86-64 and aarch64 instructions, in programs and in static archives, for ELF files over 512 MiB, and for Mach-O binaries. In turn, unrelated text that meets all of these conditions is rewritten too. If a package fails this way, use a single-user `/nix/store`.
- **In-place Mach-O ad-hoc signing (macOS):** Rewritten Mach-O images are re-signed in-process in Rust and verified with Apple's strict `codesign --verify --strict --all-architectures` before publication.
- **Deduplication:** Unchanged files are cloned with reflinks (`FICLONE` / `clonefile`) or hard-linked from the private store, minimizing disk usage across projects.
- **Linked CPython caches:** A Python environment can link to the `.pyc` caches of another object, as a whole `__pycache__` directory or file by file. A link is accepted when it reaches a cache of the same name and the environment's own `.py` file for that cache is either absent or a link to that cache's source. For a linked directory, this must hold for every cache in it. A link to a single cache is also accepted when relocation leaves the environment's `.py` file unchanged.
- **Safety:** Checksummed archives (ZIP, JAR, tar) whose checksums would be invalidated by byte rewriting are detected and refused rather than silently corrupted. A script followed by a ZIP, such as an Erlang escript or a Python zipapp, is accepted when only the script names store paths: no checksum covers the script, and `jdix` inflates the members to check that none names one. That check reads one level: an archive or compressed file inside a member isn't unpacked. An ELF program or library with one ZIP in its data, such as MuPDF's hyphenation patterns, is accepted under the same condition, but refused if it has a second ZIP, or if a member is itself an archive or compressed file or names a store path in UTF-16.

::: tip Short prefix hint
Fixed-width rewriting requires your prefix path to be shorter than the shortest store path in the closure (~45 bytes). `jdix` uses `~/.jdix` by default. If your `$HOME` is long, set `JDIX_ROOT` / `MISE_NIX_ROOT` to any short private directory.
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
