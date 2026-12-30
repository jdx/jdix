//! Copy an already verified and extracted closure into a private store.
//!
//! The caller owns verification, exclusive access to both trees, publication,
//! and cleanup on failure. No package code runs during relocation.
#![cfg(unix)]

mod binary;
mod fhs;
mod fingerprint;
mod paths;
mod pool;
mod purity;
mod restore;
mod shared;
mod shell;
mod source;
mod terminfo;
#[cfg(test)]
mod tests;
mod threads;
mod tree;

use jdix_core::progress::Task;
use std::collections::BTreeSet;
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[doc(hidden)]
pub use fhs::{IsObject, adapted as adapted_fhs_start, is_old as is_old_fhs_start};
pub use fingerprint::Check;
pub use pool::StorePool;
pub use restore::{Restored, restore_store};
pub use shared::{SharedObject, SharedObjects, refused_trees};
#[doc(hidden)]
pub use tree::{NameChanges, racket::AddedLink};

/// Maximum byte length of a relocation prefix guaranteed to fit every valid
/// store path, including any dangling reference (`/nix/store/<32>-x`).
pub const MAX_PREFIX_LEN: usize = paths::MAX_PREFIX_LEN;

/// Fail closed if `prefix` is too long for any path in `store_paths` or for
/// the shortest possible dangling store reference ([MAX_PREFIX_LEN]).
/// Callers should run this before fetching or realizing a closure.
pub fn check_prefix_len<'a>(
    prefix: &Path,
    store_paths: impl IntoIterator<Item = &'a str>,
) -> io::Result<()> {
    let len = prefix.as_os_str().as_bytes().len();
    for path in store_paths {
        if path.len() <= len + 1 {
            return Err(unsupported(format!(
                "prefix cannot fit {path} (maximum {} bytes; at most {MAX_PREFIX_LEN} bytes fits every store path), use a shorter prefix",
                path.len().saturating_sub(2)
            )));
        }
    }
    if len > MAX_PREFIX_LEN {
        return Err(unsupported(format!(
            "prefix ({len} bytes) exceeds the {MAX_PREFIX_LEN}-byte maximum guaranteed to fit every store reference, use a shorter prefix"
        )));
    }
    Ok(())
}

/// Check only the character set of a prospective relocation prefix.
/// Paths are embedded verbatim in shebangs, shell fragments and runpaths.
/// Accept Unicode letters and numbers plus common decomposed accents, but
/// keep punctuation restricted and never normalize the original bytes.
/// Callers must still check location, byte budget and filesystem safety.
/// A non-ASCII prefix can break ASCII-only literals in text; see [relocate].
pub fn has_safe_prefix_chars(path: &Path) -> bool {
    path.to_str().is_some_and(|text| {
        text.chars().all(|c| {
            c.is_alphanumeric()
                || matches!(
                    c,
                    '/' | '.' | '_' | '-' | '+' | '\u{0300}'..='\u{036f}' | '\u{3099}' | '\u{309a}'
                )
        })
    })
}

/// Internal entry points for the cargo-fuzz targets in fuzz/. Not a stable API.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing {
    use super::{Report, StoreObject, binary, paths::Paths};
    use std::io;
    use std::path::Path;

    /// Rewrite store references in one file's bytes in place, as relocation
    /// does, including the ELF and Mach-O checks. Returns whether to sign.
    pub fn rewrite(prefix: &Path, closure: &[StoreObject], bytes: &mut [u8]) -> io::Result<bool> {
        let paths = Paths::new(prefix, closure)?;
        binary::rewrite(bytes, &paths, &mut Report::default())
    }

    /// The paths for a relocation into `prefix`, or for renaming the store
    /// directory to it when `rename`.
    fn paths(prefix: &Path, closure: &[StoreObject], rename: bool) -> io::Result<Paths> {
        if rename {
            Paths::store(prefix, closure)
        } else {
            Paths::new(prefix, closure)
        }
    }

    /// Rewrite store references in a zsh wordcode dump (`.zwc`) in place,
    /// whatever its leading bytes, as relocation does once it recognizes
    /// one. Returns whether any changed, or `None` if it is not a dump.
    pub fn zsh_wordcode(
        prefix: &Path,
        closure: &[StoreObject],
        rename: bool,
        bytes: &mut [u8],
    ) -> io::Result<Option<bool>> {
        let paths = paths(prefix, closure, rename)?;
        binary::zsh::rewrite(bytes, |text| paths.rewrite(text))
    }

    /// A dump's bytes with zsh's tokens read back as text, and the same
    /// rewritten as a whole by the plain reference scan: what a rewrite of
    /// every reference in the dump must give.
    pub fn zsh_detokenized(
        prefix: &Path,
        closure: &[StoreObject],
        rename: bool,
        bytes: &[u8],
    ) -> io::Result<(Vec<u8>, Vec<u8>)> {
        let paths = paths(prefix, closure, rename)?;
        let text = binary::zsh::detokenized(bytes);
        let mut rewritten = text.clone();
        paths.rewrite(&mut rewritten)?;
        Ok((text, rewritten))
    }

    /// The ranges of a zsh wordcode dump that no rewrite may change: its
    /// preludes, header words and instructions.
    pub fn zsh_instructions(bytes: &[u8]) -> io::Result<Vec<std::ops::Range<usize>>> {
        binary::zsh::instructions(bytes)
    }

    /// Sign a Mach-O image's plain ad hoc signatures again in place, as
    /// relocation does after changing it. Returns false, with nothing
    /// changed, for any other image.
    pub fn adhoc_resign(bytes: &mut [u8]) -> bool {
        binary::adhoc::resign(bytes)
    }
}

/// Change when the naming scheme or transformation changes. The start scripts of
/// `buildFHSEnv`, which jdix 1.8.1 and earlier left as they were, are the exception: whoever
/// reuses files without comparing them asks [is_old_fhs_start].
pub const TRANSFORM_VERSION: u32 = 29;

/// Original identity from verified cache metadata, independent of this host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreObject {
    /// Complete absolute path, including the output name.
    pub store_path: String,
    /// SHA-256 of the original NAR, in Nix's `sha256:<base32>` format.
    pub nar_hash: String,
}

/// A local receipt. Never put these host-specific paths into a portable lock.
#[derive(Debug, Eq, PartialEq)]
pub struct RelocatedObject {
    pub source: StoreObject,
    /// Absolute path after publication, also embedded in other objects.
    pub path: PathBuf,
    /// SHA-256 over the relocated tree, including names, executable bits,
    /// link targets and final file contents. This is not a NAR hash.
    pub tree_sha256: [u8; 32],
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Report {
    pub transform_version: u32,
    pub objects: Vec<RelocatedObject>,
    pub text_files_changed: usize,
    pub elf_files_changed: usize,
    pub terminfo_files_changed: usize,
    pub python_bytecode_changed: usize,
    /// Checked CPython bytecode whose source's hash changed with the source.
    pub python_source_hashes_changed: usize,
    pub macho_files_signed: usize,
    pub archives_changed: usize,
    /// zsh wordcode (`.zwc`) from `zcompile`.
    pub zsh_wordcode_changed: usize,
    /// GObject introspection typelibs (`.typelib`).
    pub typelib_files_changed: usize,
    /// GHC binary interface files (`.hi`, `.dyn_hi`, `.p_hi`, `.hie`, etc.).
    pub ghc_iface_files_changed: usize,
    /// GHC binary package databases (`package.conf.d/package.cache`).
    pub ghc_pkg_db_files_changed: usize,
    /// OpenJDK `jimage` module archives (`lib/modules`).
    pub jimage_files_changed: usize,
    /// Compiled OCaml files (`.cmt`, `.cmti`, `.cmi`, `.cmx`, `.cmxa`, `.cmo`,
    /// `.cma`), and bytecode programs and `runtime-launch-info` files except
    /// when only the store directory is renamed.
    pub ocaml_files_changed: usize,
    /// Compiled Erlang modules (`.beam`).
    pub beam_files_changed: usize,
    /// PHP archives (`.phar`), with their checksums and valid signatures.
    pub phar_files_changed: usize,
    pub links_changed: usize,
    /// Store paths that name no object of the closure, which relocation
    /// pointed at nonexistent paths in the prefix's reserved namespace.
    /// They are never dependencies themselves. Nix scans for hash parts, so
    /// one with an object's hash part counts as a reference to that object.
    pub dangling: BTreeSet<String>,
}

impl Report {
    /// Create a report with the given transform version and relocated objects,
    /// with all change counts zeroed and no dangling paths.
    #[must_use]
    pub fn new(transform_version: u32, objects: Vec<RelocatedObject>) -> Self {
        Self {
            transform_version,
            objects,
            ..Self::default()
        }
    }

    /// Set [Self::dangling].
    #[must_use]
    pub fn with_dangling(mut self, dangling: BTreeSet<String>) -> Self {
        self.dangling = dangling;
        self
    }

    /// Add the counts of `other`, the report of one file or object.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn add(&mut self, other: &Self) {
        // Names every field, so that a new one is not forgotten.
        let Self {
            transform_version: _,
            objects: _,
            dangling: _,
            text_files_changed,
            elf_files_changed,
            terminfo_files_changed,
            python_bytecode_changed,
            python_source_hashes_changed,
            macho_files_signed,
            archives_changed,
            zsh_wordcode_changed,
            typelib_files_changed,
            ghc_iface_files_changed,
            ghc_pkg_db_files_changed,
            jimage_files_changed,
            ocaml_files_changed,
            beam_files_changed,
            phar_files_changed,
            links_changed,
        } = other;
        self.text_files_changed += text_files_changed;
        self.elf_files_changed += elf_files_changed;
        self.terminfo_files_changed += terminfo_files_changed;
        self.python_bytecode_changed += python_bytecode_changed;
        self.python_source_hashes_changed += python_source_hashes_changed;
        self.macho_files_signed += macho_files_signed;
        self.archives_changed += archives_changed;
        self.zsh_wordcode_changed += zsh_wordcode_changed;
        self.typelib_files_changed += typelib_files_changed;
        self.ghc_iface_files_changed += ghc_iface_files_changed;
        self.ghc_pkg_db_files_changed += ghc_pkg_db_files_changed;
        self.jimage_files_changed += jimage_files_changed;
        self.ocaml_files_changed += ocaml_files_changed;
        self.beam_files_changed += beam_files_changed;
        self.phar_files_changed += phar_files_changed;
        self.links_changed += links_changed;
    }

    /// Check a completed relocation at its final private prefix against
    /// this trusted report. Recompute aliases and hash every reported tree
    /// without following symlinks, and check that nothing exists in the
    /// reserved namespace, where dangling references point. Hold exclusive
    /// access throughout. The caller authenticates the report and the
    /// original selection.
    pub fn verify_at(&self, prefix: &Path) -> io::Result<()> {
        let sources = self
            .objects
            .iter()
            .map(|object| object.source.clone())
            .collect::<Vec<_>>();
        self.verify_with(prefix, &paths::Paths::new(prefix, &sources)?)
    }

    fn verify_with(&self, prefix: &Path, paths: &paths::Paths) -> io::Result<()> {
        if self.transform_version != TRANSFORM_VERSION {
            return Err(invalid("unexpected relocation version"));
        }
        tree::check_prefix(prefix)?;
        for entry in std::fs::read_dir(prefix)? {
            let name = entry?.file_name();
            if paths::is_reserved(name.as_encoded_bytes()) {
                return Err(invalid(format!(
                    "reserved name {} in relocation prefix",
                    name.display()
                )));
            }
        }
        for object in &self.objects {
            let path = &paths.by_source[&object.source.store_path];
            if object.path.as_os_str() != path.as_os_str()
                || tree::digest(path, 0)? != object.tree_sha256
            {
                return Err(invalid(format!(
                    "relocation mismatch for {}",
                    object.source.store_path
                )));
            }
        }
        Ok(())
    }
}

/// Copy each `extracted/<hash>-<name>` to `output/<local name>`, embedding
/// `prefix/<local name>` in files and symlinks. Pass the same directory for
/// `output` and `prefix` to install directly into an unpublished private tree.
/// For staged installs, publish the whole output at the reserved prefix only
/// on success. Discard the output on any error, as it may be partially written.
///
/// On success every object tree is read-only: directories are 0555 and files
/// 0444, or 0555 if executable. `output` itself stays 0700, so it can still be
/// renamed into place. Programs therefore cannot write caches back into a
/// verified tree. Remove trees and partial output with [remove_tree], which
/// restores the owner's access to each directory on the way down.
///
/// Both directories must already exist, be empty, private (0700), user-owned
/// and exclusively held by the caller. Use a short, stable absolute prefix
/// such as `$HOME/.p`. No fallback to shared locations is attempted. On
/// macOS, relocation removes any ACL from the output directory and from
/// everything it creates there, which could otherwise inherit entries
/// granting access its modes do not show.
///
/// The prefix may contain the Unicode characters [has_safe_prefix_chars]
/// accepts. Its bytes replace store references verbatim, including in text
/// whose syntax allows only ASCII at that point, such as Python bytes
/// literals. Relocation cannot tell source languages apart and still
/// succeeds, but such a file no longer parses. Use an ASCII prefix for
/// closures that may contain one. A compiled Erlang module with a reference
/// in a list of characters is refused with any other prefix.
///
/// Only verbatim references are rewritten. A value a compiler derived from a
/// path keeps its original form, such as a C character or a CPython constant
/// folded from indexing a path literal. A checked CPython cache then records
/// the relocated source's hash although recompiling would fold differently.
///
/// A complete store path whose hash part names no object of the closure is
/// plain text to Nix, which finds references by hash. A path with an object's
/// hash part that neither matches nor extends that object's path names nothing
/// that exists. Relocation points either one
/// at `prefix/_<digest>`, a path of the same length that depends only on the
/// reference. Relocation never creates a name starting with `_` in the prefix,
/// so the path never exists, and it lists each one in [Report::dangling]. Its
/// name may be any length. One relocation rewrites at most 4096 distinct
/// dangling paths of at most about 16 MiB in total, and fails past that. A
/// symlink to a missing object and any such path in [relocate_store] still
/// fail.
///
/// Reserve a separate prefix for each complete closure. Every store path must
/// leave room for a slash and at least one alias byte after the prefix,
/// including dangling ones that are not in the closure. The shortest store
/// path has 45 bytes, so a prefix of at most 43 bytes always fits.
///
/// A local name ends with the name in the store path, from its dash on, because
/// a linker lets a string share the bytes of a path that ends with it, as
/// `16.2.0` in `gcc-16.2.0`. Before that are the first base32 digits of a digest
/// or, with fewer than 8 bytes for them, a number in store path order. Numbers
/// can change with closure membership. Use the full source identities in the
/// report for comparisons. With a prefix of over 41 bytes, or 40 for more than
/// 32 objects and 39 for more than 1024, there may be no room for the start of
/// the names. An x86 or arm64 ELF program where another string shares that start
/// is then refused.
///
/// This version handles UTF-8 text (and NUL-free non-UTF-8 text whose store
/// references sit between ASCII boundaries), lists of printable strings with a
/// NUL after each whose store references are whole strings, GNU Info files with
/// the NULs of their image and index directives, classic terminfo tabset paths,
/// strings in
/// hash-based CPython 3.10 to 3.15 bytecode (checked files record the
/// relocated source's hash and must match the original source; a source
/// that relocates may be reached through one relative link to a file of its
/// object, but not through other links, a linked cache or a linked
/// `__pycache__`),
/// the stub and uncompressed text files of PHP archives without a signature
/// or signed with SHA-1, SHA-256 or SHA-512, whose checksums and signature are
/// recorded again (a signature that did not match before is kept, so PHP
/// still refuses the archive; one with a reference anywhere else, GZIP files
/// included, or with bytes the format does not explain is refused),
/// ELF64 of either byte order, little-endian ELF32 for x86 and ARM and little-endian
/// Mach-O 64, either thin or universal with an arm64 slice, an x86_64 slice or
/// one of each. A universal file can only change if it is an executable, dylib or
/// bundle, and two slices must have identical entitlement blobs. Changed Mach-O
/// images require ad hoc signing on macOS.
/// The V8 startup snapshot of Node.js 18, 19 or 20 in an ELF or Mach-O program
/// has its checksum recorded again if it matched before. A big-endian program
/// with one is refused.
/// In static archives only references in object string literals can change:
/// in GNU archives, uncompressed read-only merged string sections of x86-64
/// and arm64 ELF relocatable objects, and the strings in the data of units
/// compiled by `ocamlopt`, when the whole unit reads as OCaml blocks and no
/// relocation touches the string, with the source file names in the frame
/// table after such a unit, when the table points at them; in BSD archives,
/// the C string section of unsigned arm64 Mach-O objects. One text is also
/// changed that GCC copies from constants of 16 bytes: Clang's resource
/// directory, in its function `GetResourcesPath`. In Janet's `libjanet.a`, the
/// strings of the image `janet_core_image_bytes` change, on Linux and macOS. A
/// GNU archive read whole can also hold WebAssembly objects, in which only the
/// folders and files of DWARF 4 line tables change. These members are
/// linker inputs and are never individually signed. Compressed sections, including GCC's LTO
/// bytecode in fat objects, keep the original paths: a link that uses that
/// bytecode compiles them in. An ELF relocatable object outside an archive
/// follows the same rules, and is refused if it is a signed kernel module.
/// A file up to 512 MiB is read whole. A larger one, up to 4 GiB, is streamed
/// if it is an ELF image with segments, a static archive with no member over
/// 512 MiB or UTF-8 text, or in any format but CPython bytecode if it has no
/// store reference. Any other is refused, including a Mach-O image that needs
/// signing again. So is a checked CPython file of any size whose source is over
/// 512 MiB, because its source hash needs the whole source; renaming the store
/// directory instead keeps the hash. A streamed archive may have up to
/// 1,048,576 members, and an ELF member with references as many sections. A
/// signed Mach-O image may grow to 528 MiB. Verification streams files of up to
/// 4 GiB.
/// A ZIP or tar archive whose bytes would change is refused, as its checksums
/// cover them. A script before a ZIP, as in an Erlang escript or a Python
/// zipapp, is rewritten if the store paths are only in the script, which no
/// checksum covers: members are inflated to look for others, but an archive or
/// compressed data in a member is not read. So is an ELF image that has one ZIP
/// in its data or after it, if every store path is outside that archive. It is
/// refused if a member is an archive or compressed itself.
/// Bazel's program on Linux is one with store paths inside the archive. Those in
/// ELF files and texts, and in Java class files of an unsigned JAR file in it,
/// are rewritten, the members that change are compressed again, and the key
/// that names the directory Bazel unpacks to is replaced by one for the new
/// contents. It is refused if a file that changes has a checksum or signature
/// in the archive.
/// In a FAT12 or FAT16 disk image, ELF files in one piece are rewritten, and so
/// are ELF files in a DOS program and the strings of an unsigned UEFI image
/// without a checksum. A store path anywhere else in one is refused.
/// The names of files in the uncompressed dumps of TeX and Metafont in TeX Live
/// are rewritten. The formats of its other engines are compressed and keep the
/// original names.
/// Fontconfig's caches of versions 7, 8, 9, 11 and 12 for 64-bit little-endian
/// machines are rewritten and named after the relocated directories. In a
/// closure with one, directories get the modification time 1, as in a Nix
/// store, which the caches record. Not if the local names are numbers: a later
/// prefix can use such a name for something else. Fontconfig then reads the
/// fonts without the cache.
/// A snapshot of Dart's VM, such as `flutter_tools.snapshot`, stays as it is, with the
/// addresses of the source files it was made from. They are the one kind of store path that
/// is found, can't be changed and is kept anyway: `file:///nix/store/<hash>-pub-<name>/`
/// and the path of a `.dart` file, as a whole string of the heap or the name of a source
/// file in the kernel. They only name libraries, for example in the debugger. With any other
/// store path it is refused. Only [`relocate_store`] renames them.
/// Unrecognized binaries without store references are copied unchanged.
/// In a ConTeXt cache that nixpkgs' TeX Live wrote into `share/texmf-var`, the
/// configuration's directory and the file databases in it are named after the
/// relocated paths, and a database compiled for one Lua engine is left out
/// where the same one is there as Lua text, which ConTeXt then reads.
/// Symlinks inside an object that target `/etc`, `/run` or `/dev/null`
/// (either directly or by climbing out of `/nix/store/<object>/…` with
/// leading `..` components, as systemd's `lib/environment.d/99-environment.conf`
/// does) are kept as absolute links, and so is a link to exactly
/// `/proc/mounts` or `/var/lib/cups`, as NixOS writes for `/etc/mtab` and
/// `/etc/cups`; other external targets are refused.
///
/// [ErrorKind::Unsupported] indicates a relocation limitation. Invalid inputs,
/// signing failures and I/O errors must stop the install.
pub fn relocate(
    extracted: &Path,
    output: &Path,
    prefix: &Path,
    closure: &[StoreObject],
) -> io::Result<Report> {
    let paths = paths::Paths::new(prefix, closure)?;
    check_targets(output, prefix)?;
    walk_store(extracted, output, prefix, &paths, closure, None)
}

/// Like [relocate], but on Linux hard-link each unchanged file that the
/// filesystem cannot clone instead of copying it. Linked files share their
/// inode, mode and timestamps with the input, so an edit through `output`
/// changes `extracted` too. Use only for a private store that records the
/// link and checks its contents, with prefixes that stay read-only and are
/// removed whole. Only regular inputs this user owns, already read-only in
/// their final mode and byte-identical to the relocated result, are
/// linked. Files relocation changed, signed images and anything on another
/// filesystem are written. Only the objects named in `linkable`, by store
/// path, are linked. Other platforms copy as [relocate] does.
///
/// Pass inputs whose files have the modification time 1, as in a Nix store: a linked file
/// keeps the time of its input, also where a copy would get that of the store.
pub fn relocate_linked(
    extracted: &Path,
    output: &Path,
    prefix: &Path,
    closure: &[StoreObject],
    linkable: &[&str],
) -> io::Result<Report> {
    let paths = paths::Paths::new(prefix, closure)?;
    check_targets(output, prefix)?;
    let state = linking(linkable);
    walk_store_with(extracted, output, prefix, &paths, closure, state)
}

/// Like [relocate_linked], for a `prefix` that has a package already, which the caller
/// compares with `output` or replaces by it. The one difference is that `prefix` need not
/// be empty. Nothing in it is read or changed, and `output` must be another directory,
/// which must be empty. With nothing in `linkable`, every file is copied as by [relocate].
pub fn relocate_beside(
    extracted: &Path,
    output: &Path,
    prefix: &Path,
    closure: &[StoreObject],
    linkable: &[&str],
) -> io::Result<Report> {
    let paths = paths::Paths::new(prefix, closure)?;
    tree::check_private(output)?;
    tree::check_prefix(prefix)?;
    if output.starts_with(prefix) || prefix.starts_with(output) {
        return Err(invalid("expected an output beside the relocation prefix"));
    }
    let state = linking(linkable);
    walk_store_with(extracted, output, prefix, &paths, closure, state)
}

/// A copy that can hard-link the files of the objects `linkable`, on Linux.
#[cfg(target_os = "linux")]
fn linking(linkable: &[&str]) -> tree::CopyState {
    let mut state = tree::CopyState::default();
    state.linkable = Some(linkable.iter().map(|path| (*path).to_owned()).collect());
    state
}

#[cfg(not(target_os = "linux"))]
fn linking(_linkable: &[&str]) -> tree::CopyState {
    tree::CopyState::default()
}

/// The names that a copy of [relocate] or [relocate_linked] has, for a caller that compares
/// them with the original. The code that makes the copy decides them.
#[doc(hidden)]
pub struct CopiedNames(paths::Paths);

impl CopiedNames {
    /// For a copy of `closure` at `prefix`.
    pub fn new(prefix: &Path, closure: &[StoreObject]) -> io::Result<Self> {
        paths::Paths::new(prefix, closure).map(Self)
    }

    /// The path of the copy of each object in the prefix.
    pub fn objects(&self) -> impl Iterator<Item = &Path> {
        self.0.by_source.values().map(PathBuf::as_path)
    }

    /// The path of the copy of `store_path` in the prefix.
    pub fn object(&self, store_path: &str) -> Option<&Path> {
        self.0.by_source.get(store_path).map(PathBuf::as_path)
    }

    /// What the copy changes in the extracted `directory`, which is `depth` levels below
    /// the object `store_path` and still what was relocated.
    pub fn changes(
        &self,
        directory: &Path,
        depth: usize,
        store_path: &str,
    ) -> io::Result<NameChanges> {
        NameChanges::new(directory, depth, &self.0, store_path)
    }
}

/// Remove a relocated tree, a prefix or partial output, including read-only
/// directories. Never follows links inside the tree, and a final link in
/// `path` is removed itself. Restores owner access only to `path` and the
/// directories below it. A missing path is not an error. The ancestors of
/// `path` are resolved as usual, so pass a canonical path when one of them
/// could be a link someone else controls. The caller holds exclusive
/// access, as for relocation.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    jdix_core::tree::remove(path)
}

/// On Linux and macOS, verify an existing private prefix against an
/// independently verified, immutable verbatim store. Returns the same report
/// as [relocate] without creating or changing files in the prefix or
/// trusting a previously stored report.
///
/// Hold exclusive access to both trees and keep the result immutable while
/// using it. The caller authenticates the complete ordered closure and its
/// source trees, and ensures stable, trusted mounts. Checks every alias,
/// directory entry, link target, file mode and byte against the transformation
/// for this exact prefix. On macOS each image that relocation signs is signed
/// again as a private copy, which ad hoc signing reproduces byte for byte.
///
/// A program with V8 startup snapshots whose checksums [relocate] records
/// again is also accepted with all of them as they were, as jdix 1.2 and 1.3
/// wrote it. The report has the hash of the bytes that are there.
///
/// Requires Linux statx mount IDs or macOS device numbers, and inspectable
/// extended attributes. Nested mounts, additional links to files, extended
/// attributes, macOS ACLs and macOS file flags are rejected. An
/// automatically assigned SELinux label or macOS provenance attribute,
/// which a NAR cannot authenticate, returns [io::ErrorKind::Unsupported],
/// but only after every byte matched: an edit under a label is still
/// [io::ErrorKind::InvalidData]. Use fresh [relocate] into a separate empty
/// prefix on unsupported hosts.
pub fn verify_relocated(
    extracted: &Path,
    prefix: &Path,
    closure: &[StoreObject],
) -> io::Result<Report> {
    let paths = paths::Paths::new(prefix, closure)?;
    let existing = tree::Existing::open(prefix, &paths)?;
    let report = walk_store(
        extracted,
        prefix,
        prefix,
        &paths,
        closure,
        Some(existing.clone()),
    )?;
    existing.finish()?;
    Ok(report)
}

/// Like [verify_relocated], reading every byte only when `check` says to,
/// or when the prefix changed since its fingerprint was recorded. See
/// [Check::Fingerprint] for what that does not notice.
pub fn verify_relocated_with(
    extracted: &Path,
    prefix: &Path,
    closure: &[StoreObject],
    check: Check<'_>,
) -> io::Result<Report> {
    fingerprint::reuse(prefix, closure, check, || {
        verify_relocated(extracted, prefix, closure)
    })
}

/// Like [verify_relocated_trees], reading every byte only when `check` says
/// to, as for [verify_relocated_with].
pub fn verify_relocated_trees_with(
    objects: &[(StoreObject, PathBuf)],
    prefix: &Path,
    check: Check<'_>,
) -> io::Result<Report> {
    let closure: Vec<_> = objects.iter().map(|(object, _)| object.clone()).collect();
    fingerprint::reuse(prefix, &closure, check, || {
        verify_relocated_trees(objects, prefix)
    })
}

/// Check an empty `prefix`, before a durable relocation into it, for what
/// would make every later [verify_relocated_trees] of it fail however
/// unchanged it is: a mode other than 0700, extended attributes, or a host
/// label (SELinux on Linux, provenance on macOS), which returns
/// `Unsupported`. Files that gain a label the prefix does not have are
/// caught by [check_reusable_tree] once relocated.
pub fn check_reusable_prefix(prefix: &Path) -> io::Result<()> {
    tree::check_host(prefix, &[])
}

/// Check a `prefix` that [relocate_trees] has just written, before its
/// first use, for what would make every later [verify_relocated_trees] of
/// it fail however unchanged it is: what [check_reusable_prefix] refuses,
/// for the prefix and for every entry under it, such as a label the host
/// gave the new files.
pub fn check_reusable_tree(prefix: &Path) -> io::Result<()> {
    tree::check_host(prefix, &fingerprint::entries(prefix)?)
}

/// Like [verify_relocated], reading each object from its own tree as for
/// [relocate_trees]. Verifies a prefix that [relocate_trees] wrote.
pub fn verify_relocated_trees(
    objects: &[(StoreObject, PathBuf)],
    prefix: &Path,
) -> io::Result<Report> {
    let closure: Vec<_> = objects.iter().map(|(object, _)| object.clone()).collect();
    let paths = paths::Paths::new(prefix, &closure)?;
    let existing = tree::Existing::open(prefix, &paths)?;
    let mut sources = Vec::with_capacity(objects.len());
    for (source, tree) in objects {
        let tree = canonical_object(tree)?;
        check_overlap(&tree, prefix, prefix)?;
        if tree.starts_with(prefix) {
            return Err(invalid("relocation contains its source tree"));
        }
        sources.push((source, tree));
    }
    let mut state = tree::CopyState::default();
    state.existing = Some(existing.clone());
    let report = copy_all(&sources, &paths, prefix, state)?;
    existing.finish()?;
    Ok(report)
}

fn walk_store(
    extracted: &Path,
    output: &Path,
    prefix: &Path,
    paths: &paths::Paths,
    closure: &[StoreObject],
    existing: Option<tree::Existing>,
) -> io::Result<Report> {
    let mut state = tree::CopyState::default();
    state.existing = existing;
    walk_store_with(extracted, output, prefix, paths, closure, state)
}

fn walk_store_with(
    extracted: &Path,
    output: &Path,
    prefix: &Path,
    paths: &paths::Paths,
    closure: &[StoreObject],
    state: tree::CopyState,
) -> io::Result<Report> {
    let extracted = extracted.canonicalize()?;
    check_overlap(&extracted, output, prefix)?;
    if state.existing.is_some() && extracted.starts_with(prefix) {
        return Err(invalid("relocation contains its source tree"));
    }
    let sources = closure
        .iter()
        .map(|source| {
            let input = extracted.join(source.store_path.trim_start_matches("/nix/store/"));
            (source, input)
        })
        .collect::<Vec<_>>();
    copy_all(&sources, paths, output, state)
}

/// Like [relocate], but read each object from its own unrelocated tree rather
/// than from one shared extracted directory. Use it for closures that mix
/// verified cached objects with local build outputs. Each tree is the object
/// root itself: a directory, a regular file for a file object, or a symlink.
/// The same requirements apply to `output` and `prefix`, and to the tree
/// contents.
pub fn relocate_trees(
    objects: &[(StoreObject, PathBuf)],
    output: &Path,
    prefix: &Path,
) -> io::Result<Report> {
    copy_trees(objects, output, prefix, tree::CopyState::default())
}

/// Record the fingerprint of `prefix` at `manifest` for a later reuse
/// with [Check::Fingerprint], as a passing full check does. Call it only
/// with the report of the relocation that has just written and sealed
/// `prefix` directly (`output` and `prefix` the same), before anything else
/// may change it. The manifest's directory must be private to the owner,
/// outside the prefix. When this fails, the next reuse reads every byte.
pub fn record_fingerprint(prefix: &Path, report: &Report, manifest: &Path) -> io::Result<()> {
    fingerprint::sealed(prefix, manifest, report, None)
}

/// Remove the fingerprint manifest at `manifest`, as when its prefix is
/// emptied or replaced. A file there that is not a manifest, or one in a
/// directory not private to its owner, is left alone. Best effort: a
/// manifest left behind never matches a prefix made again.
pub fn forget_fingerprint(manifest: &Path) {
    fingerprint::forget(manifest);
}

/// Relocate for one macOS command in a fresh, exclusively held private
/// directory. The caller must authenticate the input trees as for
/// [relocate_trees] and discard the destination after use or interruption.
/// Never publish or reuse it. Files are synced to the OS without requesting
/// a device cache flush per file. Recheck the final bytes against the
/// in-memory report before returning the paths to the caller.
#[cfg(target_os = "macos")]
pub fn relocate_scratch(
    objects: &[(StoreObject, PathBuf)],
    prefix: &Path,
) -> io::Result<Vec<RelocatedObject>> {
    let mut state = tree::CopyState::default();
    state.scratch = true;
    let report = copy_trees(objects, prefix, prefix, state)?;
    report.verify_at(prefix)?;
    Ok(report.objects)
}

/// Copy verified objects into `store`, an ASCII store directory exactly as
/// long as `/nix/store` (such as `/tmp/` and five more letters), keeping each
/// object's own `<hash>-<name>`. Only the store directory changes in files and links,
/// so names, hash parts and byte offsets stay exactly as Nix wrote them.
/// Read the requirements of [relocate_trees] for the trees.
///
/// `store` may pass through root-owned links such as macOS `/tmp`. Its
/// canonical directory must already exist, be empty, private (0700),
/// user-owned and exclusively held. Files go there; `store` is embedded.
/// Like [relocate_scratch], this is for one sandboxed build or command:
/// discard the directory afterwards and never publish or reuse it. The
/// final trees are checked against the returned report before returning.
pub fn relocate_store(objects: &[(StoreObject, PathBuf)], store: &Path) -> io::Result<Report> {
    let physical = store_directory(store)?;
    let closure: Vec<_> = objects.iter().map(|(object, _)| object.clone()).collect();
    let paths = paths::Paths::store_at(store, &physical, &closure)?;
    tree::check_private(&physical)?;
    let mut sources = Vec::with_capacity(objects.len());
    for (source, tree) in objects {
        let tree = canonical_object(tree)?;
        check_overlap(&tree, &physical, &physical)?;
        sources.push((source, tree));
    }
    copy_store(&sources, &paths, &physical, None)
}

/// Copy `sources` into the directory `physical`, whose files embed the names of `paths`,
/// and check the copies against the returned report. Those of `shared` are copied each
/// with its own closure.
fn copy_store(
    sources: &[(&StoreObject, PathBuf)],
    paths: &paths::Paths,
    physical: &Path,
    shared: Option<&SharedObjects>,
) -> io::Result<Report> {
    #[cfg(target_os = "macos")]
    let report = copy_apart(sources, paths, physical, shared)?;
    #[cfg(not(target_os = "macos"))]
    let report = match shared {
        None => copy_all(sources, paths, physical, tree::CopyState::default())?,
        Some(_) => copy_some(sources, paths, physical, tree::CopyState::default(), shared)?,
    };
    let copies: Vec<_> = (report.objects.iter())
        .map(|object| physical.join(object.path.file_name().unwrap()))
        .collect();
    #[cfg(test)]
    COPIED.with_borrow_mut(|then| then.iter_mut().for_each(|then| then(&copies)));
    // Renaming streams files of any size.
    let digests = tree::digests(&copies, u64::MAX)?;
    if digests.len() != report.objects.len() {
        return Err(io::Error::other("a relocated object was not read again"));
    }
    let failed = report
        .objects
        .iter()
        .zip(digests)
        .filter_map(|(object, digest)| {
            let mismatch = || {
                invalid(format!(
                    "relocation mismatch for {}",
                    object.source.store_path
                ))
            };
            match digest {
                Ok(digest) => (digest != object.tree_sha256).then(mismatch),
                Err(error) => Some(error),
            }
        });
    let failed: Vec<_> = failed.collect();
    threads::note(failed.iter().skip(1));
    match failed.into_iter().next() {
        Some(first) => Err(first),
        None => Ok(report),
    }
}

#[cfg(test)]
type Copied = Box<dyn FnMut(&[PathBuf])>;

#[cfg(test)]
thread_local! {
    /// Runs in [relocate_store] before it reads the copies again.
    static COPIED: std::cell::RefCell<Option<Copied>> = const { std::cell::RefCell::new(None) };
}

/// [copy_all] into the store directory of one build, several objects at a
/// time. Of several failures the one of the first object is reported.
#[cfg(target_os = "macos")]
fn copy_apart(
    sources: &[(&StoreObject, PathBuf)],
    paths: &paths::Paths,
    output: &Path,
    shared: Option<&SharedObjects>,
) -> io::Result<Report> {
    let roots: std::sync::Arc<std::collections::BTreeMap<_, _>> = (sources.iter())
        .map(|(source, input)| (source.store_path.clone(), input.clone()))
        .collect::<std::collections::BTreeMap<_, _>>()
        .into();
    // Nothing created in the private output inherits an ACL from it.
    tree::clear_acl(output)?;
    let none = vec![threads::Job::default(); sources.len()];
    let jobs = threads::each(&none, |at| Ok(tree::copying(&sources[at].1)))?;
    let task = Task::counted("relocating store paths", sources.len() as u64);
    let copied = threads::each(&jobs, |at| {
        let (source, input) = &sources[at];
        task.message(source.store_path.clone());
        let path = &paths.by_source[&source.store_path];
        let name = path.file_name().unwrap();
        // Dangling references point into this namespace. Never create it.
        if paths::is_reserved(name.as_encoded_bytes()) {
            return Err(invalid(format!("reserved name for {}", source.store_path)));
        }
        let mut state = tree::CopyState::default();
        state.scratch = true;
        state.stage = output.to_owned();
        let own = shared.map(|shared| shared.closure(source)).transpose()?;
        state.roots = own.as_ref().map_or(&roots, |own| &own.roots).clone();
        let names = own.as_ref().map_or(paths, |own| &own.paths);
        let target = output.join(name);
        let object = tree::copy(input, &target, names, &source.store_path, &mut state)
            .and_then(tree::Copied::digest)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", input.display())))?;
        let font_caches = std::mem::take(&mut state.font_caches);
        // Its signatures, before anything seals the files.
        let counts = state.finish(output, |_| Ok(()))?;
        task.advance(1);
        Ok((object, counts, font_caches))
    })?;
    let mut report = Report {
        transform_version: TRANSFORM_VERSION,
        dangling: paths.dangling(),
        ..Report::default()
    };
    let mut font_caches = tree::CopyState::default().font_caches;
    for ((source, _), (tree_sha256, counts, links)) in sources.iter().zip(copied) {
        report.add(&counts);
        font_caches.append(links);
        report.objects.push(RelocatedObject {
            source: (*source).clone(),
            path: paths.by_source[&source.store_path].clone(),
            tree_sha256,
        });
    }
    // A link can lead to a cache in any of the objects.
    match shared {
        None => font_caches.check()?,
        Some(_) => font_caches.check_alone(paths)?,
    }
    let copy = |at: usize| output.join(report.objects[at].path.file_name().unwrap());
    if font_caches.has_caches() {
        let time = tree::directory_time(paths);
        threads::each(&none, |at| tree::set_times(&copy(at), time))?;
    }
    threads::each(&none, |at| tree::seal(&copy(at)))?;
    task.finish();
    Ok(report)
}

/// The canonical directory behind a store directory as long as `/nix/store`.
/// Only root-owned links may lead there, such as `/tmp` on macOS.
fn store_directory(store: &Path) -> io::Result<PathBuf> {
    if !store.is_absolute() || store.as_os_str().len() != "/nix/store".len() {
        return Err(invalid("expected a store directory as long as /nix/store"));
    }
    let mut checked = PathBuf::from("/");
    for part in store.components().skip(1) {
        checked.push(part);
        let meta = checked.symlink_metadata()?;
        if meta.file_type().is_symlink() && std::os::unix::fs::MetadataExt::uid(&meta) != 0 {
            return Err(invalid(format!(
                "store directory passes through a link not owned by root: {}",
                checked.display()
            )));
        }
    }
    store.canonicalize()
}

fn copy_trees(
    objects: &[(StoreObject, PathBuf)],
    output: &Path,
    prefix: &Path,
    state: tree::CopyState,
) -> io::Result<Report> {
    let closure: Vec<_> = objects.iter().map(|(object, _)| object.clone()).collect();
    let paths = paths::Paths::new(prefix, &closure)?;
    check_targets(output, prefix)?;
    let mut sources = Vec::with_capacity(objects.len());
    for (source, tree) in objects {
        let tree = canonical_object(tree)?;
        check_overlap(&tree, output, prefix)?;
        sources.push((source, tree));
    }
    copy_all(&sources, &paths, output, state)
}

fn canonical_object(tree: &Path) -> io::Result<PathBuf> {
    if tree.symlink_metadata()?.is_symlink() {
        let (Some(parent), Some(name)) = (tree.parent(), tree.file_name()) else {
            return Err(invalid("expected a named store object path"));
        };
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        return Ok(parent.canonicalize()?.join(name));
    }
    tree.canonicalize()
}

fn check_targets(output: &Path, prefix: &Path) -> io::Result<()> {
    tree::check_private(output)?;
    if output.as_os_str() != prefix.as_os_str() {
        tree::check_private(prefix)?;
    }
    Ok(())
}

fn check_overlap(source: &Path, output: &Path, prefix: &Path) -> io::Result<()> {
    if output.starts_with(source) || prefix.starts_with(source) {
        return Err(invalid("relocation directories overlap the source tree"));
    }
    Ok(())
}

fn copy_all(
    sources: &[(&StoreObject, PathBuf)],
    paths: &paths::Paths,
    output: &Path,
    mut state: tree::CopyState,
) -> io::Result<Report> {
    state.roots = (sources.iter())
        .map(|(source, input)| (source.store_path.clone(), input.clone()))
        .collect::<std::collections::BTreeMap<_, _>>()
        .into();
    copy_some(sources, paths, output, state, None)
}

/// What a copy of one object can refer to.
struct Closure {
    paths: paths::Paths,
    /// The unrelocated tree of each object, by store path.
    roots: std::sync::Arc<std::collections::BTreeMap<String, PathBuf>>,
}

/// [copy_all] for `sources` that need not be a whole closure. Those of `shared` are
/// copied each with its own closure, others with `paths` and the roots in `state`.
fn copy_some(
    sources: &[(&StoreObject, PathBuf)],
    paths: &paths::Paths,
    output: &Path,
    mut state: tree::CopyState,
    shared: Option<&SharedObjects>,
) -> io::Result<Report> {
    state.report.transform_version = TRANSFORM_VERSION;
    let alone = shared.is_some() || state.roots.len() != sources.len();
    // The caller checked that the output is private.
    #[cfg(target_os = "macos")]
    {
        state.stage = output.to_owned();
    }
    // Go on after a difference, to find out whether an object is refused.
    let goes_on = shared.is_some() || state.only_refusals;
    let sealing = state.existing.is_none();
    // Only a copy that writes probes how to sync. Checking an existing
    // installation reads it and syncs nothing.
    #[cfg(target_os = "linux")]
    if sealing {
        state.begin(output)?;
    }
    // Nothing created in the private output inherits an ACL from it. Its
    // contents are cleared again when sealed.
    #[cfg(target_os = "macos")]
    if sealing {
        tree::clear_acl(output)?;
    }
    let count = sources.len() as u64;
    let task = match (sealing, goes_on) {
        (true, _) => Task::counted("relocating store paths", count),
        (false, false) => Task::counted("verifying store paths", count),
        // One of several at once, which the caller reports.
        (false, true) => Task::none(),
    };
    let mut nodes = Vec::with_capacity(sources.len());
    for (source, input) in sources {
        task.message(source.store_path.clone());
        state.r_work = Default::default();
        #[cfg(target_os = "linux")]
        if let Some(linkable) = &state.linkable {
            state.link = linkable.contains(&source.store_path);
        }
        let path = &paths.by_source[&source.store_path];
        let name = path.file_name().unwrap();
        // Dangling references point into this namespace. Never create it.
        if paths::is_reserved(name.as_encoded_bytes()) {
            let reserved = invalid(format!("reserved name for {}", source.store_path));
            return state.synced(paths, Err(reserved));
        }
        #[cfg(target_os = "linux")]
        state.object(input);
        let target = output.join(name);
        // An existing tree's files are compared on other threads. The first
        // mismatch in walk order is the one reported, as when comparing each
        // in turn, before any error the walk met later. But if this version refuses
        // a shared object, it can't write another one, so that comes first.
        if state.existing.is_some() {
            state.checks = Some(match goes_on {
                false => tree::Checks::new(),
                true => tree::Checks::of_several(),
            });
        }
        let own = shared.map(|shared| shared.closure(source)).transpose()?;
        if let Some(own) = &own {
            state.roots = own.roots.clone();
        }
        let names = own.as_ref().map_or(paths, |own| &own.paths);
        let mut copied = tree::copy(input, &target, names, &source.store_path, &mut state);
        let checks = state.checks.take();
        let (checked, refused) = checks.map_or((Ok(()), None), tree::Checks::finish);
        if copied.is_ok()
            && let Some(refusal) = refused
        {
            copied = Err(refusal);
        }
        // Without a difference, this comes after the walk.
        if goes_on && checked.is_err() && copied.is_ok() {
            let caches = &state.font_caches;
            // The rest of a closure can still show more, but here nothing that is fine.
            let checked = match shared {
                Some(_) => caches.check_alone(paths),
                None => caches.check(),
            };
            if let Err(refusal) = checked {
                copied = Err(refusal);
            }
        }
        let refused = |e: &io::Error| goes_on && e.kind() == ErrorKind::Unsupported;
        let named = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", input.display()));
        let copied = match (checked, copied) {
            (Err(difference), Err(refusal)) if refused(&refusal) => {
                let (refusal, difference) = (named(refusal), named(difference));
                let both = RefusedDifferent {
                    refusal,
                    difference,
                };
                Err(io::Error::new(ErrorKind::Unsupported, both))
            }
            (checked, copied) => checked.and(copied).map_err(named),
        };
        match copied {
            Ok(node) => nodes.push(node),
            Err(error) => return state.synced(paths, Err(error)),
        };
        state.report.objects.push(RelocatedObject {
            source: (*source).clone(),
            path: path.clone(),
            tree_sha256: [0; 32],
        });
        task.advance(1);
    }
    // Before anything seals the files or vouches for them.
    state.synced(paths, Ok(()))?;
    for (object, node) in state.report.objects.iter_mut().zip(nodes) {
        object.tree_sha256 = node.digest()?;
    }
    match alone {
        true => state.font_caches.check_alone(paths)?,
        false => state.font_caches.check()?,
    }
    state.report.dangling = paths.dangling();
    // Seal before the device cache flush, which then covers the sealed
    // modes and cleared ACLs too.
    // An object that is copied for later prefixes too can't know whether one of
    // them has a cache.
    let font_caches = shared.is_some() || state.font_caches.has_caches();
    let report = state.finish(output, |report| {
        if sealing {
            let names = || (report.objects.iter()).map(|object| object.path.file_name().unwrap());
            // All times first. A reused prefix is checked for its modes, not
            // for its times, and a clone has its final mode from the start.
            // The caches, which are no clones, don't until they are sealed.
            for object in report.objects.iter().filter(|_| !paths.renames_store()) {
                let copy = output.join(object.path.file_name().unwrap());
                tree::racket::set_times(&copy, &object.source.store_path)?;
            }
            if font_caches {
                let time = tree::directory_time(paths);
                for name in names() {
                    tree::set_times(&output.join(name), time)?;
                }
            }
            for name in names() {
                tree::seal(&output.join(name))?;
            }
        }
        Ok(())
    })?;
    task.finish();
    Ok(report)
}

/// This version refuses a shared object, and the one that is there differs from the part
/// of it that was compared.
#[derive(Debug)]
struct RefusedDifferent {
    refusal: io::Error,
    difference: io::Error,
}

impl std::fmt::Display for RefusedDifferent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.refusal.fmt(f)
    }
}

impl std::error::Error for RefusedDifferent {}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message.into())
}

fn unsupported(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::Unsupported, message.into())
}
