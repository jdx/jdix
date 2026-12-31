---
title: Binary relocation
description: Exact format support, size limits, prefix-length math, and edge-case rules for jdix's rootless binary relocator.
---

# Binary relocation

In the [private store](/guides/system-store), jdix replaces each supported `/nix/store/<32-char-hash>-<name>` reference with a local path of exactly the same byte length. This keeps the offsets of surrounding data intact.

<figure class="diagram">
  <figcaption>One path changes. The next byte stays put.</figcaption>
  Original file in the store
  <div class="bytes"><span>…</span><span>/nix/store/…-hello</span><span>…</span></div>
  <div class="arrow" aria-hidden="true">↓</div>
  Local copy in the private prefix
  <div class="bytes"><span>…</span><span>/home/…/.jdix/…</span><span>…</span></div>
</figure>

The vertical marks show the start and end of the reference. Both paths are abbreviated. A longer home directory leaves fewer bytes for the rest of the alias.

If `jdix doctor` reports a long prefix, check the [path budget](#prefix-length-names-shared-strings) first. If a file format prevents rewriting, a [dedicated single-user store](/guides/system-store#opt-in-single-user-nix-store) lets the program use its original paths.

## Supported formats

| Format | Support & details |
|---|---|
| **UTF-8 scripts & text** | Rewritten directly; streamed up to 4 GiB. |
| **NUL-delimited string lists** | Lists of NUL-ended strings (such as `printf '%s\0'` output), when each store path is a whole string. |
| **GNU Info files** | Rewritten including the NUL bytes of their image and index directives. |
| **ELF binaries** | 64-bit, plus 32-bit x86 and little-endian ARM; streamed up to 4 GiB. |
| **ELF relocatable objects (`.o`)** | Standalone `.o` files (such as DMD's `libphobos2.so` companion object) follow the same rules and 512 MiB limit as `ar` archive members. |
| **Mach-O binaries** | Single-arch and universal binaries (up to 512 MiB), re-signed in-process in Rust and verified with `codesign --verify --strict --all-architectures`. On Linux, only files that name no object of the installation (see [Mach-O files on Linux](#mach-o-files-on-linux)). |
| **GNU/BSD `ar` static archives** | String literals (including native OCaml strings/source file names and DMD strings on Linux, plus named read-only character arrays in ELF objects and the strings of debug information in Mach-O objects) in x86-64, AArch64, and i386 ELF or arm64 Mach-O objects, and the image of its core library in Janet's `libjanet.a`. |
| **WebAssembly objects** | 32-bit ones in GNU `ar` static archives, such as Emscripten's: the folders and files in DWARF 4 line tables (see [WebAssembly objects](#webassembly-objects-in-static-archives)). |
| **LLVM bitcode** | In static archives (`clang -flto`, such as PostgreSQL's `libpgcommon.a` on Linux and macOS) and loose files (such as PostGIS' `.bc` files for PostgreSQL's JIT): string constants, the strings of debug information and, in archives, the names of source files, stored in 7 or 8 bits a character. |
| **Compiled packages of Go 1.16 to 1.19** | The store paths that nixpkgs compiles into `mime`, `net`, `time`, `internal/buildcfg` and `runtime/cgo`, with the hashes Go records for them. |
| **CPython `.pyc` bytecode** | CPython 3.10 to 3.15 bytecode, updating source hashes automatically (see [timestamp-based caches](#timestamp-based-cpython-caches)). |
| **zsh wordcode dumps** | Rewritten in place. |
| **PHP `.phar` archives** | Updates checksums and valid SHA-1, SHA-256, or SHA-512 signatures; refuses archives that name a store path anywhere outside their stub and uncompressed text files. |
| **R's lazy-load databases** | The functions and data of R packages (`.rdb` with its `.rdx`), in records that are compressed with zlib or not at all (see [R packages](#r-packages)). |
| **terminfo databases** | Rewritten in place. |
| **Compiled OCaml files** | Typed trees, interfaces, native and bytecode libraries, and bytecode programs. |
| **Compiled Erlang & Elixir (`.beam`)** | Rewritten in uncompressed chunks (see [Erlang & Elixir caveats](#erlang-and-elixir-modules)). |
| **TeX / Metafont dumps** | File names in uncompressed dumps (`tex.fmt`, `mf.base`). |
| **Dart snapshots** | Kept as they are, with the addresses of the source files they were made from (see [Dart snapshots](#dart-snapshots)). |
| **wrap-buddy files** | The dynamic linker and library path in the `.<program>.wrapbuddy` file beside a program for x86-64 or 64-bit ARM Linux and the path of the loader in wrap-buddy's own `stub.bin` and `stub32.bin` (see [wrap-buddy](#programs-patched-by-wrap-buddy)). |
| **ConTeXt & Fontconfig caches** | Rehashed for the private store paths (see below). |

Unchanged files are deduplicated via reflinks (`FICLONE` / `clonefile`) or hard links from the private store.

## Prefix length, names & shared strings

A relocated path keeps the name of its package, such as `gcc-16.2.0`, because a linker can store another string (such as the version `16.2.0`) as the trailing suffix of that path.

- The alias prefix is the store root plus five more bytes.
- Up to **41 bytes** keeps the entire package name (**40** with more than 32 packages in an installation; **39** with more than 1,024; **38** with more than 32,768).
- A longer prefix keeps as much of the end of the name as fits. An ELF binary that refers to the lost start of a name is refused with an error naming the longest prefix that preserves that string.
- In ARM32 binaries and code for architectures other than x86 and AArch64, this is only detected for addresses in data sections.

## Large files

- Files up to **512 MiB** are read whole.
- Files from **512 MiB to 4 GiB** are streamed when they are ELF binaries, static archives, UTF-8 text, or contain no store paths to rewrite.
- Refused above 512 MiB: all other formats (including Mach-O), CPython `.pyc` bytecode of any content, checked CPython bytecode whose source file exceeds 512 MiB, static archives with any member over 512 MiB, and Go archives with store paths.

## Format-specific rules & caveats

### ELF object files & kernel modules

- Compressed sections (such as GCC's LTO bytecode) are not read in either standalone `.o` files or static archive members: store paths inside them stay unchanged, and linking with that bytecode compiles the original `/nix/store` paths in. Use `/nix/store` mode for packages that depend on such paths.
- A signed Linux kernel module that names a store path is refused.

### Mach-O objects in static archives

- **Native OCaml strings:** read as OCaml 5.5 for Apple silicon writes them, in units named `caml<Unit>$data_begin`. Source file names that start with a store path in the unit's frame table, which follows `caml<Unit>$data_end`, are rewritten too. An archive with a store path in any other data is refused.
- **Debug information:** the strings in `__debug_str` are rewritten. An archive is refused if a path is part of a name in the object's index of names (`__apple_*`, `__debug_names`), because the index has hashes of the names, or if it has a path in another part of the debug information.
- **Split paths:** in packages built below `/nix`, a DWARF 4 line table names a header as the folder `/nix` and the file `store/<hash>-...`. That can't be relocated in place, so `jdix` replaces the hash with 32 `e`, for every store path named this way. A debugger doesn't find those headers. An archive is refused if such a name is below another folder, in another version of DWARF or anywhere else, or if the hash of a store path that it names whole is left in any other place.
- **Sources compiled in `/nix/store`:** Clang names those as the folder `/nix/store` and the file or folder `<hash>-...`. An archive with the 32 characters of a store path's hash and a dash, but not after a folder `store/`, is refused, and the error names the hash.
- Split paths are only looked for in an archive with a store path in `__debug_str`, in OCaml strings or in Janet's image. Such an archive is refused if it is over 512 MiB or has bitcode as well.
- **Known limit:** in any other archive, split paths and the names of such sources in line tables go unnoticed and stay.
- **Stripped objects:** the `strip` that nixpkgs uses removes debug information from an object, but leaves the addresses of the sections behind it as they were. Such gaps are accepted in an object with a store path if the addresses of its sections still rise and end inside the segment, and no two sections overlap, neither in addresses nor in the file. Two sections may not be further apart in the file than their addresses are. Every symbol, relocation, linker hint and range of data in code must then be inside the section it belongs to. Such an address in a gap stops the install, and so does a store path in OCaml strings or Janet's image in an object with a gap.

### WebAssembly objects in static archives

- Only the names of folders and files in `.debug_line` are rewritten. An archive with a store path in any other section, such as the data or `.debug_str`, or in another version of DWARF is refused.
- An archive is also refused if one of its WebAssembly objects has the name of a store object (32 characters of a hash and a dash) apart from `/nix/store/`, as Clang writes it for sources compiled there.
- An archive over 512 MiB with a store path is refused.

### LLVM bitcode

- An archive or a loose file is read bit by bit once a store path is visible in it. In an archive, the name of the source file is rewritten too, in the module and in the file's table of strings, where it has to follow the name of the target. A path in any other place is refused: symbol names, inline assembly, or numbers that hold a part of it. A C string with a character outside ASCII is also stored in another form, so one with a store path is refused. So is an archive whose bitcode has a hash of itself (`-flto=thin`).
- Strings in 7 bits a character need a prefix with only ASCII characters. With another one, the archive is refused with an error that says so.
- An archive with bitcode, or a loose file, over 512 MiB with a visible store path is refused.
- **Loose files:** a changed file loses the hash of its contents: jdix writes zeros, which LLVM takes as no hash. An index beside it (`*.index.bc`) keeps the old hash. PostgreSQL doesn't check it, but a ThinLTO link that uses such an index together with a cache isn't supported. A loose file with a store path in the name of its source file is refused, because an index can have identifiers made from it. A file with several hashes, or with one in another form, is refused.
- **macOS:** Clang puts bitcode for Apple silicon in a wrapper: a header of 20 bytes, the bitcode, and zeros up to a multiple of 16 bytes. BSD archives need that wrapper and GNU archives can't have it. Any other wrapper, such as that for Intel Macs, is refused if a store path is visible in the archive or file. Neither the wrapper nor the archive is signed.
- **Split paths:** in packages built below `/nix`, as on macOS, Clang splits the path of a header in debug information into the folder `/nix` and the name `store/<hash>-...`. That can't be relocated in place, so jdix replaces the hash with 32 `e`, as nixpkgs does to remove a reference. A debugger doesn't find those headers, such as Apple's SDK, through this debug information. Such a name goes unnoticed and stays if no whole store path is visible in the archive or loose file, or if `/nix` is only in another function's block and the hash isn't visible anywhere else in the archive or file. If it is, the archive or file is refused.
- **Known limit:** Clang makes the identifiers that a profile (PGO) finds a file's own functions by from the name of the source file. Those stored in bitcode for link-time optimization stay as they are, so they no longer match the rewritten name and the linker can skip that optimization for them. The program works the same.
- **Known limit:** Store paths in 7 bits go unnoticed only if no store path at all is visible in the archive or loose file. It then keeps the `/nix/store` paths, and so does a program that you link from it. As soon as one is visible, all bitcode in it is read, also the members without a visible path. Bitcode inside an ELF section is never read this way.
- Every bitcode member of such an archive is also searched for parts of the hashes of all store paths visible in the archive, and the archive is refused if one is left. A part is at least 8 characters of a hash, as fewer occur by chance in checksums and tables. A path that the compiler turned into numbers goes unnoticed if its hash isn't visible anywhere in the archive or loose file, or if the numbers have only one or two bytes each and aren't in an array.

### Split constants in ELF binaries

Compilers sometimes emit a path string as 16-byte constants. The last one can overlap the one before it, and on x86-64 an instruction can hold the end of the string.

- When the last constant starts inside a store name, `jdix` rewrites it if it directly follows a store path of the closure, repeats the end of the preceding constants, and either completes the store name or continues a path the same file also names whole. The path can start inside a constant, as in `-L/nix/store/...`. Without this, Clang 21 libraries fail to locate their resource directory (`'stddef.h' file not found`).
- When the constants end inside a store name of the closure and the code of an x86-64 program has the rest of the name in an instruction, `jdix` rewrites the constants. The instruction stays as it is, because the local path has the same end. Known cases are `bazel_7` (the path of its settings), `gdb` (its `auto-load safe-path`), `gegl`, `gimp`, `latte-integrale`, `ldc`, `nest` and `ppl`.
- In static archives (x86-64), only the resource-directory copy in `clang::driver::Driver::GetResourcesPath` (or `clang::GetResourcesPath` in Clang 22) is read and rewritten as a whole. An archive where a whole store path appears in split constants of any other function is refused.
- In the static library `libSystem.Security.Cryptography.Native.OpenSsl.a` of .NET's SDK (Linux on x86-64 and AArch64), the OpenSSL path that one function copies is rewritten if the whole function has the known machine code, as in nixpkgs' SDKs 10.0.302 (x86-64), 10.0.404 (AArch64) and 11.0.100 (both). Otherwise the SDK is refused.
- In Go archives (`mime.a` and the like of Go 1.16 to 1.19), a path must be a whole string constant that one place uses from its start, or the loader path in the directives for the linker. An archive that uses a path in any other way is refused, and so is any other path, such as one that you compile into a package of your own with these versions. On AArch64, only Go 1.19 of nixpkgs relocates: the C objects in `net.a` of 1.16 to 1.18 name folders in DWARF 4 line tables, which are not rewritten.
- **Known limits:** In these cases the program looks for a path that does not exist, and `jdix` reports no error:
  - The constants have the whole hash and part of the name, but `jdix` does not find the rest. They get a path that never exists, like a reference to an unknown object.
  - A constant ends inside the hash, or the last one starts inside it and is not a 16-byte constant directly behind the others. They keep their original bytes. This can happen with names of up to 4 characters, with names of up to 14 if other text is before the path, and with constants of 32 bytes (AVX). The only known case is a comparison in `mysqld` on AArch64.
  - The path is only in instructions, in parts of 8 bytes or less, or in the constants of an ELF file over 512 MiB or of a Mach-O file.
  - The prefix is so long that local paths lose the start of the names, and the last constant or the instruction has some of that start.

  Conversely, unrelated text matching all of the conditions above is also rewritten. If a package fails this way, use `/nix/store` mode.

### Erlang and Elixir modules

- Store paths are rewritten in uncompressed strings of `LitT` (literals), `Line` (file names), `Attr`/`CInf` (attributes and compile info), `Dbgi` (debug info), `Docs`, and Elixir `ExCk`/`Meta` chunks.
- **Compressed literals (Erlang 24–27):** Compilers in Erlang 24–27 compress module literals, including strings in code. Store paths inside compressed literals **keep pointing at `/nix/store` without an error**, and code using them fails on a machine without `/nix/store`.
- **Refused cases:** A visible store path in an atom, shared binary data (`StrT`), another chunk, a string containing a NUL byte (which may be binary data with its own checksum), or a character list when the private store path contains non-ASCII characters stops the install. Use `/nix/store` mode for those packages.

### R packages

- `jdix` compresses a record of an `.rdb` file again in its old place if it has a store path, such as the path of `which` in R's own base package. The `.rdx` index stays as it is.
- If the new record is too long for its place, `jdix` compresses it again more slowly and densely. This is limited to 128 KiB of contents per record, 256 KiB per file and 1 MiB per package, and a package that needs more than 1 MiB stops the install.
- If a record still doesn't fit, it stays unchanged if its only store paths are ones outside the installation, the folder in the package's namespace (R sets it again when it loads the package), or the file name in a `srcfile` object, which R only reads as text, to show source code. This only applies to the package's own environments, not to a list with the same names. Any other store path stops the install. R doesn't replace a path in a function or variable.
- A database with an index that `jdix` can't read, also a damaged or empty one, stops the install if a record has a store path of the installation. So does such a path in compressed data that the index doesn't name, in a record with more than 64 MiB of contents, or if the records to change have more than 256 MiB in one file. Without such a path, the database is copied as it is, unless the records can't be told apart: if the index can't be read and the first record can, whatever follows has to be whole records too, so other or cut-off data after them stops the install.
- An `.rdb` file that is also a ZIP or tar archive stops the install if a record would change, as the checksums of the archive would be wrong then.
- `jdix` also searches data that the index doesn't name for compressed store paths. What only looks like zlib data counts towards a limit of 1 GiB per file, with its compressed and its unpacked size. The install stops if that is used up, or if a single valid stream needs more than what is left of it, with or without a store path. The limit doesn't apply to whole records, which have their length in front, even if the index can't be read.
- If the `.rdx` file doesn't look like R's at all, for example because it is damaged at its start, only a compressed store path of the installation or the limit of 1 GiB above stops the install.
- Store paths in records that are compressed with bzip2 or xz stay unchanged **without an error**, and so do those in an `.rdb` file over 512 MiB. R packages use them for large data sets.
- An `.rdb` file is only read with an `.rdx` file of the same name beside it. If it is a link to a file with another extension, or to one without an `.rdx` beside it, compressed store paths in that file stay unchanged **without an error**.
- Checking an existing installation compares the contents of the changed records, not their compressed bytes, as these can differ between versions of `jdix`.

### Dart snapshots

A snapshot of Dart's VM, such as Flutter's `flutter_tools.snapshot`, has the address of every source file it was made from: `file:///nix/store/<hash>-pub-<name>/<path>.dart`. `jdix` leaves these addresses and the file as they are. This is an exception to the rule that a visible store path is either rewritten or refused:

- **Why they can stay:** they are only names. Dart shows them in its debugger and finds libraries by them. In tests with Flutter 3.29 and 3.50 on Linux, no command opened a file through such an address.
- **Why they aren't rewritten:** Dart's table of symbols is in the order of the hashes of its strings, and the rest of the file refers to them by their place in it.
- **What you can notice:** the debugger shows paths that don't exist on a computer without `/nix/store`. On one with Nix, such a path can lead to the original source file. It never leads into the private store.
- **Refused:** any other store path in a snapshot, such as another scheme, a package whose name doesn't start with `pub-`, a file that doesn't end in `.dart`, or an address in another place than a whole string or the snapshot's list of source files. So is a kernel file (`.dill`) with store paths. Flutter 3.29 is refused because it has addresses in `dart-sdk-_macros`.

### Programs patched by wrap-buddy

[wrap-buddy](https://github.com/Mic92/wrap-buddy) lets programs that were not made for a Nix store run from one, such as `claude-code` and `opencode` in `llm-agents.nix`. It puts a small loader at the program's start and writes `.<program>.wrapbuddy` beside it, with the dynamic linker, the library path and the code that the loader puts back in memory.

- **Rewritten:** the dynamic linker and the library path. Every path keeps its length, so the sizes in the file stay right.
- **Checked first:** the file has no format mark, so all of its sizes, paths and names have to add up, and the program beside it has to start at the recorded address with code that names a `loader.bin` in a store object. With the original code back in its place, no store path may go over the border between that code and the rest of the program, because neither file would have the whole path. Any other binary file with a store path is refused as before, and so are files for 32-bit x86.
- **`stub.bin` and `stub32.bin`:** the package of wrap-buddy itself has the code that it puts into programs. This is machine code without any format, so `jdix` can't check what the code does with the path. It changes only `lib/wrap-buddy/stub.bin` and `lib/wrap-buddy/stub32.bin`, and only if the file has at most 4 KB, its one store path is that of the matching loader in the same package, at the very end, and that loader is a regular file. The path keeps its length. If a later wrap-buddy uses the path in another way but keeps this layout, `jdix` doesn't notice, and programs that it patches might not start.

### Java's `jlink` and `jpackage`

- Programs made with `jlink` or `jpackage` from a relocated JDK need the original store path of the C library, so they don't start on a machine without it. The compressed `.jmod` files that these commands read stay unchanged.

### CA certificates on macOS

OpenSSL from nixpkgs looks for certificate authorities in `NIX_SSL_CERT_FILE`, `SSL_CERT_FILE`, `/etc/ssl/certs/ca-certificates.crt` and, last, in Nix's default profile. A Mac without Nix has neither file. Programs that use this OpenSSL, such as Git, curl, Wget and Python, would then refuse every HTTPS server.

On macOS, jdix therefore replaces the last path in relocated programs and libraries with `/etc/ssl/cert.pem`, the file that comes with macOS. The variables and `/etc/ssl/certs/ca-certificates.crt` still come first. No variable is set, so other programs in the shell don't change.

- **Certificates in the keychain:** This OpenSSL doesn't read the keychain. For a company's own certificate authority, set `NIX_SSL_CERT_FILE` to a PEM file that has it together with the public ones.
- **Macs with Nix:** These programs no longer read the file in Nix's default profile by themselves. They still do where Nix's shell setup sets `NIX_SSL_CERT_FILE`.
- **Not covered:** Programs that find certificates in another way, such as with GnuTLS, and a store at `/nix/store`, whose files jdix doesn't change. Set `NIX_SSL_CERT_FILE=/etc/ssl/cert.pem` for those that read it.

### Mach-O files on Linux

Linux can't run or sign Mach-O files, but a project may have some in its sources.

- If none of a file's store paths belongs to the installation, `jdix` redirects them to paths that never exist, as in any other file. The file's signature then no longer matches its contents, so don't copy it to a Mac: macOS checks signatures and can refuse to run it.
- If a file names an object of the installation, as a package built for macOS does, or is cut off, the install stops. (An object that several installations share is relocated on its own: there, only its own dependencies count.)

### Timestamp-based CPython caches

A `.pyc` file that records its source's modification time and size, instead of a hash, keeps that header. Its store paths are rewritten.

- If relocation copied the source, the copy has a newer modification time. Python then ignores the cache and compiles the module in memory each time it starts.
- If the source is unchanged and still has the store's modification time, Python loads the relocated cache.

### Racket's compiled files

`racket` and `racket-minimal` from nixpkgs keep compiled files in `lib/racket/compiled`, below the full path of their sources in `/nix/store`. Racket would not find them after relocation, and would compile the modules in memory at every start.

- `jdix` adds a relative link there, from the new path to the old one. Nothing else in the package is added or renamed.
- Everything in the copied package gets the modification time that it has in a Nix store, since Racket ignores a compiled file that is older than its source.
- **Not covered:** a build on macOS that runs Racket. Its inputs keep the names that they have in the store, so Racket starts slowly there.

### Linked CPython caches

A Python environment may symlink to the `.pyc` caches of another object, either as a whole `__pycache__` directory or file by file:

- Accepted when the link reaches a cache of the same name and the environment's own `.py` file is absent or links to that cache's source (for a linked directory, this must hold for every cache in it).
- `jdix` follows links to their end for this, also through folders that are links themselves, as pybind11's `share` is, and into other objects of the closure. At most 40 links count. A path that leaves the closure is refused. These limits apply until the environment's `.py` link reaches the cache's own source file; `jdix` doesn't follow that file further, wherever it leads.
- A link to a single cache is also accepted when relocation leaves the environment's `.py` file unchanged.

### ConTeXt in TeX Live

ConTeXt locates files via databases under `share/texmf-var/*-cache/context`, named after hashes of the paths they describe.

- `jdix` stores them under hashes of the relocated paths and omits the compiled copies (`.luc`, `.lub`, `.lud`) so ConTeXt reads the Lua text beside them.
- A cache whose names do not match its paths, or a symlink into one from elsewhere, stops the install.

### Fontconfig caches

`fc-cache` databases (used on NixOS font packages) are named after hashes of their font directory paths:

- `jdix` rewrites the paths inside each cache and renames it for the relocated directory.
- Fontconfig uses the relocated cache when the store prefix is **at most 34 bytes** (the default `~/.jdix` under `/home` with a username up to 17 characters) and no two objects in the installation collide on name and digest prefix.
- With a longer prefix or a collision, a shorter relocated name could be reused by a different package later; `jdix` drops the prebuilt cache so Fontconfig builds its own cache in the user-owned cache directory instead.
- Supports Fontconfig 2.13–2.18 caches for 64-bit little-endian hosts. Unknown versions, mismatched cache names, and symlinks to caches from elsewhere or through another symlink stop the install.

### Boot disks and boot programs

SYSLINUX and iPXE from nixpkgs have files for computers that start from a disk or the network. Their build tools leave store paths in some, which nothing reads at boot. `jdix` rewrites them at the same length:

- **Disk images** with a FAT12 or FAT16 file system, such as `ipxe-efi.usb`: store paths in ELF files on the disk are rewritten. The install stops if there is one anywhere else, such as in a text file or deleted data, if one is in UTF-16, if the file isn't in one piece, or if the file system is damaged or has an archive or compressed file that `jdix` recognizes by its first bytes. A disk without a visible store path isn't checked and stays unchanged, also if a compressed file on it has one.
- **UEFI programs**, such as `syslinux.efi`: store paths that are whole strings in a section are rewritten, unless the file is signed or has a checksum. If it has a store path, another one anywhere else stops the install, also in UTF-16. One in pieces, as compilers copy them, is rewritten or stops the install. A file with paths only in UTF-16 or pieces stays unchanged and isn't noticed. Programs for Windows and Linux kernels for x86, which have a checksum at their end, are refused as well.
  - They are refused with a prefix that is too long to [keep the whole name](#prefix-length-names-shared-strings) of a package, so with more than 41 bytes. Large installations need longer names for their packages, so the limit is 40 bytes for more than 32 packages, 39 for more than 1,024 and 38 for more than 32,768. The error names the limit.
- **DOS programs**, such as `syslinux.com`: store paths in little-endian 32-bit ELF files inside the program are rewritten if the file ends with its section headers, directly behind its sections. The program's own header must have no relocations and no checksum, and must say that DOS loads the whole file. Others are refused.
- **Not covered:** FAT32, disks with partitions, and other file systems such as ISO 9660. They stop the install if they have a visible store path. As in other files, a path in compressed data of a boot program isn't noticed.

### Checksummed archives & embedded ZIPs

- Checksummed archives (ZIP, JAR, tar) whose checksums would break under byte rewriting are detected and refused rather than silently corrupted.
- **NuGet packages** (`.nupkg`, such as the native compiler in .NET's SDK): accepted if the package isn't signed and store paths occur only in texts that are stored uncompressed. `jdix` rewrites those and their checksums, so the package's hash depends on the prefix. A `packages.lock.json` that was written with the original package fails with `NU1403`, and one written with `jdix` only fits the same prefix. If such a package also has a store path in a compressed member, in UTF-16 or at the very end of a text, it is refused, and so is a package in a folder that NuGet unpacked it to, with a `.nupkg.sha512` or `.nupkg.metadata` file, also if only a link to the package is there. A store path in a compressed archive inside a package isn't noticed. A package without an uncompressed store path stays unchanged, without a warning about paths in compressed members.
- **Script + ZIP** (such as an Erlang escript or Python zipapp): accepted when only the script prefix names store paths. `jdix` inflates ZIP members (one level deep; nested archives are not unpacked) to verify none contains a store path.
  - Members that were written as a stream, as in most JAR files, have their checksum and sizes in a data descriptor behind the data. `jdix` accepts them if they are deflated, and if the descriptor has its signature and agrees with the archive's directory. Such a member is refused if its local header has a ZIP64 extra field or extra fields that `jdix` can't read.
- **ELF + embedded ZIP** (such as MuPDF's hyphenation patterns): accepted under the same condition when the ELF contains at most one ZIP, and refused if there is a second ZIP or if a member is itself an archive/compressed file or embeds a store path in UTF-16.
- **Bazel on Linux**: its program has a ZIP archive behind it with the server and tools that it unpacks to `~/.cache/bazel` and runs. `jdix` rewrites store paths in the ELF files there, in the ELF and Java class files of the server's JAR file, and in texts in both, such as scripts and `.bzl` files. It compresses the members that change again and records their checksums, so the program's size can change.
  - Bazel names the directory it unpacks to after a key in the archive, and doesn't unpack again if that directory is there. If a file in the archive changes, `jdix` replaces the key by a digest of all of them, so every prefix has a directory of its own, and none is shared with a Bazel in `/nix/store`. If none changes, the key stays, as every prefix unpacks the same files.
  - A text is UTF-8 without control characters other than tabs and ends of lines. Its lines keep their lengths, so a script's first line doesn't exceed the kernel's limit if it didn't before.
  - A store path anywhere else in the archive stops the install, and so does a signed JAR file, UTF-16, or a file that could hide a path because it is compressed. A file in the server's JAR file that has to change must be stored there without compression, as in nixpkgs. A Java class with a string that changes is refused if it also uses `hashCode`, as a `switch` on strings does: the hash code in it would be wrong.
  - `jdix` only reads the archive if a store path is visible in the program: in the launcher or in an uncompressed file. A Bazel whose only store paths are in compressed files stays unchanged, **without an error**.
  - A file that would change stops the install if its digest is in the archive as text, also in the name of a file or a comment: MD5, SHA-1, SHA-256, SHA-384 or SHA-512, in hexadecimal digits or either alphabet of base64. The first 16 characters are enough. Digests as raw bytes, of other kinds or in UTF-16 aren't found, and are wrong afterwards **without an error**. A search of `bazel_7`, `bazel_8` and `bazel_9` of nixpkgs found none as raw bytes.
  - A text that would change stops the install if it has a PGP, SSH or PKCS #7 (CMS) signature block. So does any file that would change if one with the same name and `.asc`, `.minisig`, `.p7s`, `.sig`, `.sign`, `.sigstore` or `.sigstore.json` is beside it, or if it is such a signature itself. `install_base_key` counts as a file that would change. Other signatures aren't found.
  - More than 65,536 files that would change stop the install.
  - A disk image in QCOW2 format, as Bazel 7 has for Android tests, is accepted if `jdix` can account for all of it. It must have no store path, compressed clusters, encryption, backing or external file, snapshot, bitmap or unknown feature, every cluster must have one use or be empty, and no sector may start like a compressed file or an archive. A compressed file at another place in the disk, or data that a file system in it compresses, isn't found.
  - **Not covered:** Bazel on macOS, and `parser_deploy.jar`, which `bazel-execlog` uses. A library in it has a store path in a compressed member, which stays **without an error**.
  - Checking an existing installation compares the contents of the changed members, not their compressed bytes, as these can differ between versions of `jdix`.
