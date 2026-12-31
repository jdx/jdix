#[cfg(any(target_os = "macos", feature = "fuzzing", test))]
pub(crate) mod adhoc;
mod archive;
pub(crate) mod bazel;
mod beam;
mod bitcode;
mod boot;
mod certificates;
mod constants;
mod dart;
pub(crate) mod digests;
mod fat;
pub(crate) mod fontconfig;
mod gaps;
mod go;
mod info;
mod janet;
mod jimage;
mod ocaml;
pub(crate) mod openssl_shim;
pub(crate) mod phar;
pub(crate) mod python;
pub(crate) mod qcow2;
pub(crate) mod rdb;
mod shared;
pub(crate) mod snapshot;
mod split;
mod tex;
mod wasm;
pub(crate) mod wrapbuddy;
mod zipapp;
pub(crate) mod zsh;

use crate::{
    Report, invalid,
    paths::{self, Paths},
    source::{Ranges, Source},
    unsupported,
};
use memchr::memmem;
use object::read::elf::{Dyn, FileHeader, ProgramHeader, SectionHeader};
use object::read::macho::{FatArch, LoadCommandVariant, MachHeader, MachOFatFile};
use object::{BigEndian, LittleEndian, elf, macho, pod};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::fs::File;
use std::io;
use std::path::Path;

/// Rewrites one file read whole. Returns true when the changed file must
/// be signed before publication.
#[cfg(any(test, feature = "fuzzing"))]
pub fn rewrite(bytes: &mut [u8], paths: &Paths, report: &mut Report) -> io::Result<bool> {
    Ok(rewrite_file(bytes, paths, report, || Ok(None))?.sign)
}

/// Rewrite one file read whole, then record the relocated hash of a checked
/// CPython cache's source, which `python_source` reads when needed.
///
/// A ZIP or tar archive's checksums cover the bytes a rewrite changes, so a
/// file that is also one is refused if anything changed, whatever its
/// leading bytes made of it. The kind comes from the original bytes, which
/// a rewrite could make look like an archive. Only a script before a ZIP
/// ([zipapp::script]) and an ELF image around one ([zipapp::in_elf]) are
/// outside its checksums. Those of texts in a NuGet package
/// ([zipapp::nuget]) are recorded again. [bazel::rewrite] comes before this,
/// as it changes the length of the file. The checksum of a V8 startup snapshot in a program
/// is recorded again.
pub(crate) fn rewrite_file(
    bytes: &mut [u8],
    paths: &Paths,
    report: &mut Report,
    python_source: impl FnOnce() -> io::Result<Option<Vec<u8>>>,
) -> io::Result<Rewritten> {
    let archive = archive_in(bytes)?;
    if archive == Some("ZIP")
        && (paths.renames_store() || paths::next_reference(bytes, 0).is_some())
        && let Some(end) = zipapp::script(bytes)
    {
        let (changed, words) = rename_text(&mut bytes[..end], paths)?;
        report.text_files_changed += usize::from(changed);
        return Ok(Rewritten {
            words,
            ..Rewritten::changed(changed)
        });
    }
    if archive == Some("ZIP")
        && !paths.renames_store()
        && let Some(texts) = zipapp::nuget(bytes)
    {
        let changed = zipapp::rewrite(bytes, texts, paths)?;
        report.text_files_changed += usize::from(changed);
        return Ok(Rewritten {
            package: changed,
            ..Rewritten::changed(changed)
        });
    }
    // The archive must stay as it is, byte for byte.
    let embedded = if archive == Some("ZIP") && paths::next_reference(bytes, 0).is_some() {
        zipapp::in_elf(bytes).map(|range| (Sha256::digest(&bytes[range.clone()]), range))
    } else {
        None
    };
    let snapshots = if is_program(bytes) && paths::next_reference(bytes, 0).is_some() {
        snapshot::find(bytes)
    } else {
        Vec::new()
    };
    let caches = report.python_bytecode_changed;
    let mut rewritten = if paths.renames_store() {
        rename_store(bytes, paths, report)?
    } else {
        relocate(bytes, paths, report)?
    };
    if rewritten.changed {
        rewritten.checksums = snapshots
            .into_iter()
            .filter_map(|snapshot| snapshot::record(bytes, snapshot))
            .collect();
    }
    // [old_python_bytecode] keeps its hash unless its strings changed.
    let old = report.python_bytecode_changed > caches
        && !paths.renames_store()
        && old_python_bytecode(bytes);
    if (python_bytecode(bytes) || old)
        && word(bytes, 4) == 3
        && let Some(source) = python_source()?
        && python_source_hash(bytes, &source, paths)?
    {
        report.python_source_hashes_changed += 1;
        rewritten.changed = true;
    }
    if let (true, Some(kind)) = (rewritten.changed, archive)
        && !embedded.is_some_and(|(digest, range)| Sha256::digest(&bytes[range]) == digest)
    {
        return Err(stale_archive(kind));
    }
    Ok(rewritten)
}

/// [relocate] for CPython bytecode with a store reference.
fn relocate_python(bytes: &mut [u8], paths: &Paths, report: &mut Report) -> io::Result<Rewritten> {
    if !python::rewrite(bytes, |string| paths.rewrite(string))? {
        return Ok(Rewritten::UNCHANGED);
    }
    // The header keeps its flags. The tree records a relocated source's
    // hash in checked files. A timestamp-based file keeps the time and
    // size it records. The copy of a source that relocation changes has a
    // new time, so CPython compiles that in memory. One that shares its
    // file with the store keeps its time and its text, and this cache,
    // whose constants now name the prefix, still belongs to it.
    // PEP 552 does not define a check of the source without a hash.
    if word(bytes, 4) == 2 {
        return Err(unsupported(
            "CPython bytecode with undefined flags and store references",
        ));
    }
    report.python_bytecode_changed += 1;
    Ok(Rewritten::changed(true))
}

/// Whether a file starts like an ELF or Mach-O image, which can hold a V8
/// startup snapshot.
pub(crate) fn is_program(head: &[u8]) -> bool {
    head.starts_with(b"\x7fELF") || is_macho(head)
}

/// What a rewrite did to a file.
#[derive(Clone, Default)]
pub(crate) struct Rewritten {
    pub(crate) changed: bool,
    /// The file is a changed Mach-O image, to be signed before publication.
    pub(crate) sign: bool,
    /// The file is a shell script with renamed words, to be written with the
    /// modification time [RENAMED_MTIME].
    pub(crate) words: bool,
    /// The file is a changed [NuGet package](zipapp::nuget).
    pub(crate) package: bool,
    /// The snapshot checksums that were recorded again.
    pub(crate) checksums: Vec<snapshot::Replaced>,
}

impl Rewritten {
    const UNCHANGED: Self = Self {
        changed: false,
        sign: false,
        words: false,
        package: false,
        checksums: Vec::new(),
    };

    pub(crate) fn changed(changed: bool) -> Self {
        Self {
            changed,
            ..Self::UNCHANGED
        }
    }
}

/// Rewrite references to the closure into the prefix's aliases.
fn relocate(bytes: &mut [u8], paths: &Paths, report: &mut Report) -> io::Result<Rewritten> {
    if is_archive(bytes) {
        let changed = if go::is_archive(bytes) {
            go::rewrite(bytes, paths)?
        } else {
            archive::rewrite(bytes, paths)?
        };
        report.archives_changed += usize::from(changed);
        return Ok(Rewritten::changed(changed));
    }
    if python_bytecode(bytes) {
        if paths::next_reference(bytes, 0).is_none() {
            return Ok(Rewritten::UNCHANGED);
        }
        return relocate_python(bytes, paths, report);
    }
    if zsh::is_wordcode(bytes)
        && let Some(rewritten) = wordcode(bytes, paths, report)?
    {
        return Ok(rewritten);
    }
    if bytes.starts_with(TYPELIB_MAGIC) {
        let Some(first) = paths::next_reference(bytes, 0) else {
            return Ok(Rewritten::UNCHANGED);
        };
        check_typelib(bytes)?;
        if first.start < TYPELIB_HEADER_LEN {
            return Err(invalid("store reference in GObject typelib header"));
        }
        let changed = paths.rewrite(&mut bytes[TYPELIB_HEADER_LEN..])?;
        report.typelib_files_changed += usize::from(changed);
        return Ok(Rewritten::changed(changed));
    }
    if is_ghc_iface(bytes) {
        let Some(first) = paths::next_reference(bytes, 0) else {
            return Ok(Rewritten::UNCHANGED);
        };
        let header_len = check_ghc_iface(bytes)?;
        if first.start < header_len {
            return Err(invalid("store reference in GHC interface header"));
        }
        let changed = paths.rewrite(&mut bytes[header_len..])?;
        report.ghc_iface_files_changed += usize::from(changed);
        return Ok(Rewritten::changed(changed));
    }
    if is_ghc_hie(bytes) && !is_relocatable_text(bytes) {
        let Some(first) = paths::next_reference(bytes, 0) else {
            return Ok(Rewritten::UNCHANGED);
        };
        let header_len = check_ghc_hie(bytes)?;
        if first.start < header_len {
            return Err(invalid("store reference in GHC HIE header"));
        }
        let changed = paths.rewrite(&mut bytes[header_len..])?;
        report.ghc_iface_files_changed += usize::from(changed);
        return Ok(Rewritten::changed(changed));
    }
    if bytes.starts_with(GHC_PKG_DB_MAGIC) {
        let Some(first) = paths::next_reference(bytes, 0) else {
            return Ok(Rewritten::UNCHANGED);
        };
        let payload_start = check_ghc_pkg_db(bytes)?;
        if first.start < payload_start {
            return Err(invalid("store reference in GHC package database header"));
        }
        let changed = paths.rewrite(&mut bytes[payload_start..])?;
        report.ghc_pkg_db_files_changed += usize::from(changed);
        return Ok(Rewritten::changed(changed));
    }
    if jimage::is_jimage(bytes) {
        let changed = jimage::rewrite(bytes, paths)?;
        report.jimage_files_changed += usize::from(changed);
        return Ok(Rewritten::changed(changed));
    }
    // Also without a whole reference, which its memory can spell otherwise.
    if tex::is_dump(bytes) {
        let changed = tex::rewrite(bytes, |name| paths.rewrite(name))?;
        return Ok(Rewritten::changed(changed));
    }
    if paths::next_reference(bytes, 0).is_none() {
        return Ok(Rewritten::UNCHANGED);
    }
    if dart::is_snapshot(bytes) {
        dart::check(bytes)?;
        return Ok(Rewritten::UNCHANGED);
    }
    if fontconfig::is_cache(bytes) {
        let changed = fontconfig::rewrite(bytes, |name| paths.rewrite(name))?;
        return Ok(Rewritten::changed(changed));
    }
    // It always has zeros. Text in GBK can start with the same bytes.
    if (bytes.starts_with(bitcode::MAGIC) || bitcode::is_wrapped(bytes))
        && !is_relocatable_text(bytes)
    {
        return bitcode::rewrite_file(bytes, paths).map(Rewritten::changed);
    }
    if archive::is_object(bytes) {
        let changed = archive::rewrite_object(bytes, paths)?;
        report.elf_files_changed += usize::from(changed);
        return Ok(Rewritten::changed(changed));
    }
    if let Some(format) = ocaml::format(bytes) {
        let changed = ocaml::rewrite(
            bytes,
            format,
            |string| paths.rewrite(string),
            |program| rewrite_program(program, paths),
        )?;
        report.ocaml_files_changed += usize::from(changed);
        return Ok(Rewritten::changed(changed));
    }
    if beam::is_module(bytes) {
        let changed = beam::rewrite(bytes, |string| paths.rewrite(string))?;
        report.beam_files_changed += usize::from(changed);
        return Ok(Rewritten::changed(changed));
    }
    if let Some(changed) = phar::rewrite(bytes, paths)? {
        report.phar_files_changed += usize::from(changed);
        return Ok(Rewritten::changed(changed));
    }
    // The caller refuses a change if the image is also an archive.
    let mut inner = |program: &mut [u8]| {
        // A damaged one is a kind of file that can't be changed, like any other
        // on the disk.
        let rewritten = rewrite_file(program, paths, report, || Ok(None))
            .map_err(|error| unsupported(error.to_string()))?;
        if !rewritten.checksums.is_empty() {
            return Err(unsupported("V8 startup snapshot in a disk image"));
        }
        Ok(rewritten.changed)
    };
    if let Some(changed) = fat::rewrite(bytes, &mut inner)? {
        return Ok(Rewritten::changed(changed));
    }
    if let Some(changed) = boot::rewrite(bytes, paths, &mut inner)? {
        return Ok(Rewritten::changed(changed));
    }
    if old_python_bytecode(bytes) {
        return relocate_python(bytes, paths, report);
    }
    let text = !bytes.starts_with(b"\x7fELF")
        && !is_macho(bytes)
        && (is_relocatable_text(bytes) || is_nul_list(bytes) || info::is_info(bytes));
    let foreign = cfg!(not(target_os = "macos")) && is_macho(bytes) && only_foreign(bytes, paths);
    let changed = if bytes.starts_with(b"\x7fELF") {
        rewrite_program(bytes, paths)?
    } else {
        paths.rewrite(bytes)?
    };
    if !changed {
        return Ok(Rewritten::UNCHANGED);
    }
    if bytes.starts_with(b"\x7fELF") {
        check_elf(&*bytes)?;
        // [snapshot::find] reads only little-endian ones.
        if bytes[5] == elf::ELFDATA2MSB.0 && snapshot::has_version(bytes) {
            return Err(unsupported("V8 startup snapshot in a big-endian ELF"));
        }
        report.elf_files_changed += 1;
    } else if is_macho(bytes) {
        check_macho(bytes)?;
        // Only macOS runs or signs an image. A project can have one in its
        // sources, built on another machine. Its paths then lead to no object
        // here, and they still must not reach the system's store. The image's
        // signature no longer fits. An image that names an object of the
        // closure can be a package for macOS, which must not lose its
        // signature unnoticed, so signing fails for it, as for one that is
        // cut off.
        if !foreign {
            certificates::rewrite(bytes);
        }
        return Ok(Rewritten {
            changed: true,
            sign: !foreign || !is_whole(bytes),
            words: false,
            ..Rewritten::UNCHANGED
        });
    } else if text {
        if is_script(bytes) {
            crate::fhs::adapt(bytes, &|path| paths.has_local(path));
        }
        report.text_files_changed += 1;
    } else {
        return Err(unsupported(
            "store reference in an unsupported binary format",
        ));
    }
    Ok(Rewritten::changed(true))
}

/// Rewrites an ELF program, and returns whether it changed. The caller checks
/// its tables afterwards.
fn rewrite_program(bytes: &mut [u8], paths: &Paths) -> io::Result<bool> {
    shared::check(&*bytes, paths)?;
    let split = !split::rewrite(bytes, paths).is_empty();
    Ok(paths.rewrite(bytes)? || split)
}

/// Whether no store reference in `bytes` has the hash part of an object of the
/// closure, by which Nix counts references.
fn only_foreign(bytes: &[u8], paths: &Paths) -> bool {
    let mut offset = 0;
    while let Some(range) = paths::next_reference(bytes, offset) {
        offset = range.end;
        if std::str::from_utf8(&bytes[range])
            .map_or(true, |key| paths.with_hash_of(key).next().is_some())
        {
            return false;
        }
    }
    true
}

/// Whether `bytes` is a list of strings with a NUL after each, as
/// `printf '%s\0'` and `find -print0` write, for example for bubblewrap's
/// `--args`. Every string is non-empty UTF-8 without control characters, and a
/// store reference is a whole string. No format with a signature, a small
/// integer or padding fits: those have control characters or two NULs in a row.
fn is_nul_list(bytes: &[u8]) -> bool {
    let list = bytes
        .strip_suffix(b"\0")
        .and_then(|list| std::str::from_utf8(list).ok());
    list.is_some_and(|list| {
        list.split('\0').all(|string| {
            !string.is_empty()
                && !string.contains(char::is_control)
                && paths::next_reference(string.as_bytes(), 0)
                    .is_none_or(|found| found == (0..string.len()))
        })
    })
}

/// Whether `bytes` is NUL-free UTF-8 text, or NUL-free non-UTF-8 data (such as
/// non-UTF-8 `.drv` test fixtures or single-byte-encoded text) where every
/// store reference sits between ASCII boundaries and no unhandled Mach-O or
/// Java class magic leads the file. Equal-width in-place rewrites keep every
/// byte offset unchanged.
fn is_relocatable_text(bytes: &[u8]) -> bool {
    if bytes.contains(&0)
        || matches!(
            magic(bytes),
            Some(macho::MH_MAGIC | macho::MH_CIGAM | macho::MH_MAGIC_64 | macho::FAT_MAGIC)
        )
    {
        return false;
    }
    if std::str::from_utf8(bytes).is_ok() {
        return true;
    }
    let mut offset = 0;
    while let Some(range) = paths::next_reference(bytes, offset) {
        if (range.start > 0 && !bytes[range.start - 1].is_ascii())
            || (range.end < bytes.len() && !bytes[range.end].is_ascii())
        {
            return false;
        }
        offset = range.end;
    }
    true
}

/// The kind of archive whose checksums cover bytes a rename could change,
/// read with `read_at` from the `len` bytes of the original file: a rename
/// could itself write a tar magic number. A ZIP carries each entry's CRC-32.
/// It starts with a local header or, after a prefix such as a
/// self-extracting stub, ends with an end record whose central directory
/// is in place, or, in ZIP64, whose ZIP64 locator precedes it. A digital
/// signature record may end the central directory, counted in its size or
/// not. A tar's first header checks its own sum, `ustar` or not.
pub(crate) fn checksummed_archive(
    len: u64,
    mut read_at: impl FnMut(u64, &mut [u8]) -> io::Result<()>,
) -> io::Result<Option<&'static str>> {
    let mut head = [0; 512];
    let read = len.min(512) as usize;
    read_at(0, &mut head[..read])?;
    if head.starts_with(b"PK\x03\x04") {
        return Ok(Some("ZIP"));
    }
    if read == 512 && tar_header(&head) {
        return Ok(Some("tar"));
    }
    // The end record is 22 bytes, then a comment of at most 65535. A ZIP64
    // locator or a signature record, 6 bytes and at most 65535 of data, may
    // precede it, so one read covers both.
    const END: u64 = 22 + 0xffff;
    let window = len.min(END + 6 + 0xffff);
    let base = len - window;
    let mut tail = vec![0; window as usize];
    read_at(base, &mut tail)?;
    let first = window.saturating_sub(END) as usize;
    let end = end_records(&tail, first, base, read_at).next();
    Ok(end.transpose()?.map(|_| "ZIP"))
}

/// Where each ZIP end record is, from the offset `first` on, that has its
/// central directory or, in ZIP64, its locator in place. `tail` is the file
/// from offset `base` on; `read_at` reads what is before it.
fn end_records<'a>(
    tail: &'a [u8],
    first: usize,
    base: u64,
    mut read_at: impl FnMut(u64, &mut [u8]) -> io::Result<()> + 'a,
) -> impl Iterator<Item = io::Result<usize>> + 'a {
    let mut signatures = SignatureRecords::default();
    memmem::find_iter(tail, b"PK\x05").filter_map(move |at| {
        match tail.get(at + 3)? {
            5 => signatures.add(tail, at),
            6 if at >= first => {
                let ends = std::iter::once(at).chain(signatures.ending_at(at));
                return match ends_archive(tail, at, ends, base, &mut read_at) {
                    Ok(true) => Some(Ok(at)),
                    Ok(false) => None,
                    Err(err) => Some(Err(err)),
                };
            }
            _ => {}
        }
        None
    })
}

/// The digital signature records of ZIP files that end at or after the
/// current offset, by the offset where each ends. A record is short, so there
/// are never many, whatever the file has.
#[derive(Default)]
struct SignatureRecords(std::collections::BTreeMap<usize, Vec<usize>>);

impl SignatureRecords {
    fn add(&mut self, bytes: &[u8], at: usize) {
        self.forget_before(at);
        if let Some(&[low, high]) = bytes.get(at + 4..at + 6) {
            let end = at + 6 + usize::from(u16::from_le_bytes([low, high]));
            self.0.entry(end).or_default().push(at);
        }
    }

    /// Where those start that end at `at`.
    fn ending_at(&mut self, at: usize) -> Vec<usize> {
        self.forget_before(at);
        self.0.remove(&at).unwrap_or_default()
    }

    fn forget_before(&mut self, at: usize) {
        while let Some(entry) = self.0.first_entry()
            && *entry.key() < at
        {
            entry.remove();
        }
    }
}

/// Whether the ZIP end record at `at` has its ZIP64 locator in place, or a
/// central directory that ends at one of `ends`.
fn ends_archive(
    tail: &[u8],
    at: usize,
    ends: impl Iterator<Item = usize>,
    base: u64,
    mut read_at: impl FnMut(u64, &mut [u8]) -> io::Result<()>,
) -> io::Result<bool> {
    let Some(record) = tail.get(at..at + 22) else {
        return Ok(false);
    };
    // The ZIP64 end record and its locator sit between the central
    // directory and this record, which may hold no real size.
    if at >= 20 && tail[at - 20..].starts_with(b"PK\x06\x07") {
        return Ok(true);
    }
    let size = u64::from(u32::from_le_bytes(record[12..16].try_into().unwrap()));
    if size < 4 {
        return Ok(false);
    }
    for end in ends {
        let Some(start) = (base + end as u64).checked_sub(size) else {
            continue;
        };
        let mut entry = [0; 4];
        match start.checked_sub(base) {
            Some(offset) => entry.copy_from_slice(&tail[offset as usize..][..4]),
            None => read_at(start, &mut entry)?,
        }
        if entry == *b"PK\x01\x02" {
            return Ok(true);
        }
    }
    Ok(false)
}

// The checksum field holds the octal sum of the header's bytes, counting
// the field itself as eight spaces. Some writers sum them as signed bytes.
fn tar_header(header: &[u8; 512]) -> bool {
    let field = &header[148..156];
    let start = field.iter().take_while(|&&b| b == b' ').count();
    let digits = field[start..]
        .iter()
        .take_while(|b| (b'0'..=b'7').contains(b))
        .count();
    if digits == 0 || !matches!(field.get(start + digits), None | Some(0 | b' ')) {
        return false;
    }
    let recorded = field[start..start + digits]
        .iter()
        .fold(0u64, |sum, &b| sum * 8 + u64::from(b - b'0'));
    // The field's own bytes are ASCII, so it sums the same either way.
    let field_sum: i64 = field.iter().map(|&b| i64::from(b)).sum();
    let unsigned: i64 = header.iter().map(|&b| i64::from(b)).sum();
    let signed: i64 = header.iter().map(|&b| i64::from(b as i8)).sum();
    [unsigned, signed]
        .iter()
        .any(|sum| u64::try_from(sum - field_sum + 8 * i64::from(b' ')) == Ok(recorded))
}

/// A store directory as long as `/nix/store` changes only those bytes, so
/// every offset, length and string width stays valid in any format, as
/// with Nix's own hash rewriting. Mach-O signatures and the checksums of
/// ZIP, tar and PHP archives cover the bytes.
///
/// A shell script may also match store paths by the directory alone, so words
/// that name just the directory are renamed too. In any other file they stay:
/// nothing tells a path from data there.
fn rename_store(bytes: &mut [u8], paths: &Paths, report: &mut Report) -> io::Result<Rewritten> {
    // Strings the marshal walk renamed before the stream failed to parse.
    let mut walked = false;
    if python_bytecode(bytes) {
        // A marshal tag such as `N` can follow a string's last byte, and a
        // scan of the whole file would read it as part of the name. Check
        // whole strings when the stream parses, else rename the file whole.
        // The store directory is ASCII, so no ASCII string is refused.
        let mut refused = false;
        let rename = |string: &mut [u8]| {
            let renamed = paths.rewrite(string);
            refused |= renamed.is_err();
            walked |= matches!(renamed, Ok(true));
            renamed
        };
        match python::rewrite(bytes, rename) {
            Ok(changed) => {
                report.python_bytecode_changed += usize::from(changed);
                return Ok(Rewritten::changed(changed));
            }
            Err(error) if refused => return Err(error),
            Err(_) => {}
        }
    }
    if zsh::is_wordcode(bytes)
        && let Some(rewritten) = wordcode(bytes, paths, report)?
    {
        return Ok(rewritten);
    }
    // A PHP archive's checksums cover the bytes a rename changes.
    if paths::next_reference(bytes, 0).is_some()
        && let Some(changed) = phar::rewrite(bytes, paths)?
    {
        report.phar_files_changed += usize::from(changed);
        return Ok(Rewritten::changed(changed));
    }
    let (renamed, words) = rename_text(bytes, paths)?;
    if !renamed && !walked {
        return Ok(Rewritten::UNCHANGED);
    }
    if is_macho(bytes) {
        check_macho(bytes)?;
        return Ok(Rewritten {
            changed: true,
            sign: true,
            words: false,
            ..Rewritten::UNCHANGED
        });
    }
    count_renamed(
        bytes,
        || !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok(),
        report,
    )?;
    Ok(Rewritten {
        changed: true,
        sign: false,
        words,
        ..Rewritten::UNCHANGED
    })
}

/// Rename the references in a file and, in a store rename, the words of a
/// shell script that name the store directory. Returns whether anything
/// changed, and whether words did.
fn rename_text(bytes: &mut [u8], paths: &Paths) -> io::Result<(bool, bool)> {
    let changed = paths.rewrite(bytes)?;
    let words = rename_script(bytes, paths);
    Ok((changed || words, words))
}

/// Rename the words of a shell script that name the store directory. Returns
/// whether anything changed.
pub(crate) fn rename_script(bytes: &mut [u8], paths: &Paths) -> bool {
    is_script(bytes) && paths.rename_words(bytes)
}

/// Whether `bytes` is text that starts with an interpreter line.
fn is_script(bytes: &[u8]) -> bool {
    bytes.starts_with(b"#!") && !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok()
}

/// Rewrite a zsh wordcode dump, or `None` if the file is not one, to be
/// read as any other file.
fn wordcode(bytes: &mut [u8], paths: &Paths, report: &mut Report) -> io::Result<Option<Rewritten>> {
    let Some(changed) = zsh::rewrite(bytes, |text| paths.rewrite(text))? else {
        return Ok(None);
    };
    report.zsh_wordcode_changed += usize::from(changed);
    Ok(Some(Rewritten::changed(changed)))
}

/// [checksummed_archive] of a file read whole.
pub(crate) fn archive_in(bytes: &[u8]) -> io::Result<Option<&'static str>> {
    checksummed_archive(bytes.len() as u64, |at, buffer| {
        let at = at as usize;
        buffer.copy_from_slice(&bytes[at..at + buffer.len()]);
        Ok(())
    })
}

pub(crate) fn stale_archive(kind: &str) -> io::Error {
    unsupported(format!(
        "store reference in a {kind} archive, whose checksums the change would leave stale"
    ))
}

/// Count a file other than a Mach-O image that renaming the store directory
/// changed, by its first bytes, or as text when `text` finds it all NUL-free
/// UTF-8. Any other format is accepted uncounted, except a Mach-O image
/// [is_macho] doesn't check: 32-bit or big-endian, whose signature the
/// rename could leave stale.
pub(crate) fn count_renamed(
    head: &[u8],
    text: impl FnOnce() -> bool,
    report: &mut Report,
) -> io::Result<()> {
    if matches!(
        magic(head),
        Some(macho::MH_MAGIC | macho::MH_CIGAM | macho::MH_MAGIC_64)
    ) {
        return Err(unsupported(
            "store reference in a 32-bit or big-endian Mach-O image",
        ));
    }
    if is_archive(head) {
        report.archives_changed += 1;
    } else if python_bytecode(head) {
        report.python_bytecode_changed += 1;
    } else if head.starts_with(b"\x7fELF") {
        report.elf_files_changed += 1;
    } else if head.starts_with(TYPELIB_MAGIC) {
        report.typelib_files_changed += 1;
    } else if is_ghc_iface(head) {
        report.ghc_iface_files_changed += 1;
    } else if is_ghc_hie(head) {
        if text() {
            report.text_files_changed += 1;
        } else {
            report.ghc_iface_files_changed += 1;
        }
    } else if head.starts_with(GHC_PKG_DB_MAGIC) {
        report.ghc_pkg_db_files_changed += 1;
    } else if jimage::is_jimage(head) {
        report.jimage_files_changed += 1;
    } else if ocaml::is_object(head) {
        if text() {
            report.text_files_changed += 1;
        } else {
            report.ocaml_files_changed += 1;
        }
    } else if beam::is_module(head) {
        report.beam_files_changed += 1;
    } else if text() {
        report.text_files_changed += 1;
    }
    Ok(())
}

// CPython 3.10 to 3.15 bytecode (PEP 552): the 16-bit magic number of a
// final release and "\r\n", a flags word using its two low bits, the
// source's mtime and size or its hash, then a marshalled code object. Nothing
// covers the marshalled bytes, and their strings carry their own lengths, so
// an equal-width rewrite of complete strings keeps the file valid. nixpkgs
// installs checked hash-based files.
pub(crate) fn python_bytecode(bytes: &[u8]) -> bool {
    is_python(bytes, &[python::PY310, 3495, 3531, 3571, 3627, 3666])
}

/// Whether `bytes` is CPython 3.8 or 3.9 bytecode, with the same header.
///
/// Every version of the transformation before these were supported refused one
/// with a store reference in a prefix, and copied any other. To keep the
/// results of this [crate::TRANSFORM_VERSION], only the former is read as
/// bytecode. The source hash of the latter goes stale if relocation changes
/// the source, and renaming the store directory treats them as any other file.
/// Drop this distinction when the version changes for another reason.
fn old_python_bytecode(bytes: &[u8]) -> bool {
    is_python(bytes, &[3413, 3425])
}

fn is_python(bytes: &[u8], magics: &[u16]) -> bool {
    bytes.len() > 16
        && magics.contains(&u16::from_le_bytes([bytes[0], bytes[1]]))
        && bytes[2..4] == *b"\r\n"
        && word(bytes, 4) <= 3
        && bytes[16] & 0x7f == b'c'
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// The modification time of a shell script with renamed words, in seconds.
/// The rename keeps the length, so CPython would take the timestamp cache of
/// such a source as valid if the times were equal too, and load the old
/// constants. Every file in a Nix store has the time 1, and so have the
/// sources that its caches record. A cache that records this time instead is
/// refused, see [trusted_python_bytecode].
pub(crate) const RENAMED_MTIME: u32 = 2;

/// Whether CPython would load `bytes`, a cache, next to a source written with
/// [RENAMED_MTIME]: it is hash-based and unchecked, or records that time.
/// Unlike [python_bytecode], this knows the header of every version that
/// reads `__pycache__`. Before 3.7 (PEP 552) it had no flags.
pub(crate) fn trusted_python_bytecode(bytes: &[u8]) -> bool {
    if bytes.len() <= 16 || bytes[2..4] != *b"\r\n" {
        return false;
    }
    match u16::from_le_bytes([bytes[0], bytes[1]]) {
        3000..3392 => word(bytes, 4) == RENAMED_MTIME,
        _ => match word(bytes, 4) {
            0 => word(bytes, 8) == RENAMED_MTIME,
            // No flags, but the time in an old version of PyPy.
            flags => flags == 1 || flags == RENAMED_MTIME,
        },
    }
}

/// Whether the cache `bytes` can belong to a source of `size` bytes, if that
/// is known. CPython also takes a cache that records another size as stale.
/// Since 3.3 the size follows the time.
pub(crate) fn matches_source_size(bytes: &[u8], size: Option<u64>) -> bool {
    let recorded = match u16::from_le_bytes([bytes[0], bytes[1]]) {
        3200..3392 => word(bytes, 8),
        3392.. if word(bytes, 4) == 0 => word(bytes, 12),
        _ => return true,
    };
    // It records the low 32 bits.
    size.is_none_or(|size| size as u32 == recorded)
}

/// Whether the relocated cache `bytes` still names the store directory and
/// CPython would load it next to a source with renamed words.
pub(crate) fn keeps_directory(bytes: &[u8]) -> bool {
    trusted_python_bytecode(bytes) && memmem::find(bytes, crate::shell::DIRECTORY).is_some()
}

/// [keeps_directory] for the unrelocated cache `bytes`. The copy reports why
/// it cannot relocate one.
pub(crate) fn will_keep_directory(bytes: &mut [u8], paths: &Paths) -> bool {
    trusted_python_bytecode(bytes)
        && (rename_store(bytes, paths, &mut Report::default()).is_err() || keeps_directory(bytes))
}

/// A checked hash-based file records its source's hash, and CPython
/// recompiles and writes a new file into the tree when they differ. Record
/// the hash of the relocated `source`. Returns whether the hash changed.
///
/// A cache that is already stale stays stale in both prefix-relocated and
/// renamed stores: nixpkgs patches some sources after compiling them, such
/// as their shebangs, so cached objects hold such caches. CPython ignores
/// them, and as in Nix's store it cannot write over them in the sealed
/// objects.
///
/// A cache also becomes stale if its source is a shell script as well, with
/// words that name the store directory: they are renamed in the source, but
/// the cache's constants do not tell such words from other strings.
fn python_source_hash(bytes: &mut [u8], source: &[u8], paths: &Paths) -> io::Result<bool> {
    let magic = word(bytes, 0);
    if python::source_hash(magic, source) != bytes[8..16] {
        return Ok(false);
    }
    let mut relocated = source.to_vec();
    if !paths.rewrite(&mut relocated)? || rename_script(&mut relocated, paths) {
        return Ok(false);
    }
    bytes[8..16].copy_from_slice(&python::source_hash(magic, &relocated));
    Ok(true)
}

// GObject Introspection binary typelib format (published GITypelib Internals
// Header layout). Equal-width store path replacement preserves every offset
// and length in the file.
const TYPELIB_MAGIC: &[u8; 16] = b"GOBJ\nMETADATA\r\n\x1a";
const TYPELIB_HEADER_LEN: usize = 112;

fn check_typelib(bytes: &[u8]) -> io::Result<()> {
    if bytes.len() < TYPELIB_HEADER_LEN {
        return Err(invalid("truncated GObject typelib header"));
    }
    let major = bytes[0x10];
    if major != 4 {
        return Err(unsupported(format!(
            "GObject typelib major version {major}"
        )));
    }
    let size = word(bytes, 0x28) as usize;
    if size != bytes.len() {
        return Err(unsupported(
            "GObject typelib size does not match little-endian header",
        ));
    }
    for offset in [0x18, 0x20, 0x60] {
        let value = word(bytes, offset) as usize;
        if value != 0 && !(TYPELIB_HEADER_LEN..=bytes.len()).contains(&value) {
            return Err(invalid("GObject typelib section offset out of bounds"));
        }
    }
    for offset in [0x24, 0x2c, 0x30, 0x34, 0x38] {
        let value = word(bytes, offset) as usize;
        if value != 0 {
            if !(TYPELIB_HEADER_LEN..bytes.len()).contains(&value) {
                return Err(invalid("GObject typelib string offset out of bounds"));
            }
            if !bytes[value..].contains(&0) {
                return Err(invalid("unterminated GObject typelib header string"));
            }
        }
    }
    Ok(())
}

// GHC binary interface files (.hi, .dyn_hi, .p_hi, etc.) start with a 32-bit
// big-endian magic number (0x0001face on 32-bit targets, 0x01face64 on 64-bit
// targets), followed by ULEB128-length-prefixed ASCII `hiVersion` (digits) and
// `way_descr` (empty for vanilla `.hi` or ASCII way tags). Relative byte-offset
// tables and string pools carry no whole-file checksum or compression, so
// equal-width in-place store-path rewriting after the header keeps every offset
// and length prefix valid.
const GHC_IFACE_MAGIC_32: u32 = 0x0001_face;
const GHC_IFACE_MAGIC_64: u32 = 0x01fa_ce64;

fn is_ghc_iface(bytes: &[u8]) -> bool {
    matches!(magic(bytes), Some(GHC_IFACE_MAGIC_32 | GHC_IFACE_MAGIC_64))
}

/// Decode a canonical unsigned LEB128 integer at `*offset`, advancing `*offset`.
fn read_uleb128(bytes: &[u8], offset: &mut usize) -> Option<usize> {
    let mut value: usize = 0;
    let mut shift: u32 = 0;
    loop {
        let &byte = bytes.get(*offset)?;
        *offset += 1;
        if shift > 0 && byte == 0 {
            return None;
        }
        let low = usize::from(byte & 0x7f);
        if shift >= usize::BITS || (low << shift) >> shift != low {
            return None;
        }
        value |= low << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
    }
}

/// Validate a GHC binary interface header and return the byte offset where the
/// payload begins (immediately after `way_descr`).
fn check_ghc_iface(bytes: &[u8]) -> io::Result<usize> {
    if !is_ghc_iface(bytes) {
        return Err(invalid("invalid GHC interface magic"));
    }
    let mut offset = 4;

    let version_len = read_uleb128(bytes, &mut offset)
        .ok_or_else(|| invalid("truncated GHC interface version header"))?;
    if version_len == 0 {
        return Err(invalid("empty GHC interface version"));
    }
    let version_end = offset
        .checked_add(version_len)
        .ok_or_else(|| invalid("GHC interface version length overflow"))?;
    let version = bytes
        .get(offset..version_end)
        .ok_or_else(|| invalid("truncated GHC interface version"))?;
    if !version.iter().all(u8::is_ascii_digit) {
        return Err(invalid("invalid GHC interface version"));
    }
    offset = version_end;

    let way_len = read_uleb128(bytes, &mut offset)
        .ok_or_else(|| invalid("truncated GHC interface way descriptor header"))?;
    let way_end = offset
        .checked_add(way_len)
        .ok_or_else(|| invalid("GHC interface way descriptor length overflow"))?;
    let way = bytes
        .get(offset..way_end)
        .ok_or_else(|| invalid("truncated GHC interface way descriptor"))?;
    if !way
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(invalid("invalid GHC interface way descriptor"));
    }
    Ok(way_end)
}

// GHC extended interface files (`.hie`, written by `GHC.Iface.Ext.Binary`)
// start with the 3-byte ASCII magic `HIE`, an ASCII decimal `hieVersion` line
// ending in `\n`, an ASCII `ghcVersion` line ending in `\n`, and an
// uncompressed `BinMem` payload (starting with table pointers) with no
// whole-file checksum. Equal-width in-place store-path rewriting after the
// header keeps every offset and length prefix valid.
const GHC_HIE_MAGIC: &[u8] = b"HIE";

fn is_ghc_hie(bytes: &[u8]) -> bool {
    bytes.starts_with(GHC_HIE_MAGIC) && bytes.get(3).is_some_and(u8::is_ascii_digit)
}

/// Validate a GHC `.hie` header and return the byte offset where the binary
/// payload begins (immediately after `<ghcVersion>\n`).
fn check_ghc_hie(bytes: &[u8]) -> io::Result<usize> {
    if !bytes.starts_with(GHC_HIE_MAGIC) {
        return Err(invalid("invalid GHC HIE magic"));
    }
    let rel_nl1 = memchr::memchr(b'\n', &bytes[3..])
        .ok_or_else(|| invalid("truncated GHC HIE version header"))?;
    let nl1 = 3 + rel_nl1;
    let hie_version = &bytes[3..nl1];
    if hie_version.is_empty()
        || hie_version.len() > 16
        || !hie_version.iter().all(u8::is_ascii_digit)
    {
        return Err(invalid("invalid GHC HIE version"));
    }

    let line2_start = nl1 + 1;
    let rel_nl2 = memchr::memchr(b'\n', &bytes[line2_start..])
        .ok_or_else(|| invalid("truncated GHC HIE compiler version header"))?;
    let nl2 = line2_start + rel_nl2;
    let ghc_version = &bytes[line2_start..nl2];
    if ghc_version.is_empty()
        || ghc_version.len() > 64
        || !ghc_version[0].is_ascii_digit()
        || !ghc_version.contains(&b'.')
        || !ghc_version
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(invalid("invalid GHC HIE compiler version"));
    }

    let header_len = nl2 + 1;
    if bytes.len() - header_len < 8 {
        return Err(invalid("truncated GHC HIE payload"));
    }
    Ok(header_len)
}

// GHC binary package databases (`package.conf.d/package.cache`, produced by
// `ghc-pkg` via `Data.Binary`) start with an 8-byte magic (`\0ghcpkg\0`),
// big-endian 32-bit `major` (1 or 2), `minor`, and `header_extra_len`,
// followed by `header_extra_len` extra header bytes, a big-endian 32-bit
// `ghc_part_len`, the GHC part (`ghc_part_len` bytes), and the `ghc-pkg`
// part to EOF. Neither part carries a whole-file checksum or compression, so
// equal-width in-place store-path rewriting after the header keeps every
// offset and length prefix valid.
const GHC_PKG_DB_MAGIC: &[u8; 8] = b"\0ghcpkg\0";

fn be_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// Validate a GHC binary package database header and return the byte offset
/// where the payload begins (immediately after `ghc_part_len`).
fn check_ghc_pkg_db(bytes: &[u8]) -> io::Result<usize> {
    if bytes.len() < 24 || !bytes.starts_with(GHC_PKG_DB_MAGIC) {
        return Err(invalid("truncated GHC package database header"));
    }
    let major = be_u32(bytes, 8);
    if !(1..=2).contains(&major) {
        return Err(unsupported(format!(
            "GHC package database major version {major}"
        )));
    }
    let _minor = be_u32(bytes, 12);
    let header_extra_len = be_u32(bytes, 16) as usize;
    let header_end = 20usize
        .checked_add(header_extra_len)
        .ok_or_else(|| invalid("GHC package database header length overflow"))?;
    let payload_start = header_end
        .checked_add(4)
        .ok_or_else(|| invalid("GHC package database header length overflow"))?;
    if payload_start > bytes.len() {
        return Err(invalid("truncated GHC package database header"));
    }
    let ghc_part_len = be_u32(bytes, header_end) as usize;
    let ghc_part_end = payload_start
        .checked_add(ghc_part_len)
        .ok_or_else(|| invalid("GHC package database ghc part length overflow"))?;
    if ghc_part_end > bytes.len() {
        return Err(invalid("truncated GHC package database ghc part"));
    }
    Ok(payload_start)
}

// Validate the program headers used by the loader even in stripped ELFs
// without a section table. The equal-width rewrite also covers paths outside
// these tables, including the loader's own compiled-in library directories.
// Read only the tables, never a whole segment.
fn check_elf(file: &(impl Source + ?Sized)) -> io::Result<()> {
    match file.get(0..file.size().min(6)).as_deref() {
        Some(b"\x7fELF\x02\x01") => {
            check_segments::<elf::FileHeader64<LittleEndian>>(file, LittleEndian)
        }
        Some(b"\x7fELF\x01\x01") => {
            check_segments::<elf::FileHeader32<LittleEndian>>(file, LittleEndian)
        }
        Some(b"\x7fELF\x02\x02") => check_segments::<elf::FileHeader64<BigEndian>>(file, BigEndian),
        _ => Err(unsupported("expected a 64-bit or little-endian ELF")),
    }
}

fn check_segments<Elf: FileHeader>(
    file: &(impl Source + ?Sized),
    endian: Elf::Endian,
) -> io::Result<()> {
    let malformed = |e: object::Error| invalid(e.to_string());
    let range = |offset: u64, size: u64| {
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(usize::try_from(size).ok()?)?;
        (end <= file.size()).then_some(start..end)
    };
    let read = |offset, size| match size {
        0 => Some(Cow::Borrowed(&[][..])),
        _ => file.get(range(offset, size)?),
    };
    let header =
        read(0, size_of::<Elf>() as u64).ok_or_else(|| invalid("invalid ELF header size"))?;
    let header = Elf::parse(&*header).map_err(malformed)?;
    // 32-bit programs and libraries for x86, as in nixpkgs' pkgsi686Linux, and
    // for ARM, as in the C library of its cross compilers.
    if !header.is_class_64() && !matches!(header.e_machine(endian), elf::EM_386 | elf::EM_ARM) {
        return Err(unsupported(
            "32-bit ELF for a machine other than x86 and ARM",
        ));
    }
    // Only [archive::rewrite_object] checks these, and it needs all the bytes.
    if header.e_type(endian) == elf::ET_REL {
        return Err(unsupported("unsupported ELF relocatable object"));
    }
    let count = match header.e_phnum(endian) {
        // Section header zero holds a count this field cannot.
        elf::PN_XNUM => {
            let size = size_of::<Elf::SectionHeader>();
            let section = (header.e_shoff(endian).into() != 0
                && usize::from(header.e_shentsize(endian)) == size)
                .then(|| read(header.e_shoff(endian).into(), size as u64))
                .flatten()
                .ok_or_else(|| invalid("invalid ELF section header"))?;
            let (section, _) = pod::from_bytes::<Elf::SectionHeader>(&section)
                .map_err(|()| invalid("invalid ELF section header"))?;
            section.sh_info(endian)
        }
        count => count.into(),
    };
    let count = if header.e_phoff(endian).into() == 0 {
        0
    } else {
        count
    };
    let size = size_of::<Elf::ProgramHeader>();
    if count != 0 && usize::from(header.e_phentsize(endian)) != size {
        return Err(invalid("invalid ELF program header entry size"));
    }
    let table = read(
        header.e_phoff(endian).into(),
        u64::from(count) * size as u64,
    )
    .ok_or_else(|| invalid("invalid ELF program header range"))?;
    let segments = pod::slice_from_all_bytes::<Elf::ProgramHeader>(&table)
        .map_err(|()| invalid("invalid ELF program header range"))?;
    if !segments.iter().any(|p| p.p_type(endian) == elf::PT_LOAD) {
        return Err(unsupported("ELF has no loadable segments"));
    }
    // Program headers can share a table or its strings, which each of them
    // reads, and each dynamic table goes through all headers. One of each
    // always fits.
    let mut unread = file.size().saturating_mul(4);
    let mut charge = |size: usize| {
        unread = unread
            .checked_sub(size)
            .ok_or_else(|| unsupported("ELF program headers share too much data"))?;
        Ok::<_, io::Error>(())
    };
    for segment in segments {
        let (offset, size) = segment.file_range(endian);
        if size != 0 && range(offset, size).is_none() {
            return Err(invalid("invalid ELF segment range"));
        }
        let data = match segment.p_type(endian) {
            elf::PT_INTERP | elf::PT_DYNAMIC => {
                read(offset, size).ok_or_else(|| invalid("invalid ELF segment range"))?
            }
            _ => continue,
        };
        charge(data.len())?;
        if segment.p_type(endian) == elf::PT_INTERP {
            if !data.contains(&0) {
                return Err(invalid("invalid ELF interpreter"));
            }
            continue;
        }
        let dynamic = pod::slice_from_all_bytes::<Elf::Dyn>(&data)
            .map_err(|()| invalid("invalid ELF dynamic table"))?;
        let end = dynamic
            .iter()
            .position(|d| d.tag(endian) == elf::DT_NULL)
            .ok_or_else(|| invalid("unterminated ELF dynamic table"))?;
        let dynamic = &dynamic[..end];
        if !dynamic.iter().any(|d| d.is_string(endian)) {
            continue;
        }
        let get = |tag| {
            dynamic
                .iter()
                .find(|d| d.tag(endian) == tag)
                .map(|d| d.val(endian))
                .ok_or_else(|| invalid("missing ELF string table"))
        };
        charge(table.len())?;
        let addr = get(elf::DT_STRTAB)?;
        let size = get(elf::DT_STRSZ)?;
        // `patchelf` can grow the table across the end of a segment into the
        // next one. That is still one range if the next segment goes on right
        // there, in the file and in memory. `joined` is such a range so far:
        // its file offset, address and length, and whether it can go on.
        let mut joined = (0_u64, 0_u64, 0_u64, false);
        let strings = segments
            .iter()
            .filter(|p| p.p_type(endian) == elf::PT_LOAD)
            .find_map(|p| {
                let (next, file) = p.file_range(endian);
                let next_addr: u64 = p.p_vaddr(endian).into();
                let memory: u64 = p.p_memsz(endian).into();
                let (mut offset, mut vaddr, mut len, whole) = joined;
                let follows = whole
                    && offset.checked_add(len) == Some(next)
                    && vaddr.checked_add(len) == Some(next_addr);
                if !follows {
                    (offset, vaddr, len) = (next, next_addr, 0);
                }
                len = len.saturating_add(file.min(memory));
                joined = (offset, vaddr, len, file == memory);
                let skip = addr.checked_sub(vaddr)?;
                (skip.checked_add(size)? <= len).then_some(())?;
                Some((offset.checked_add(skip)?, size))
            })
            .and_then(|(offset, size)| read(offset, size))
            .ok_or_else(|| invalid("invalid ELF string table range"))?;
        charge(strings.len())?;
        let last_nul =
            memchr::memrchr(0, &strings).ok_or_else(|| invalid("unterminated ELF string table"))?;
        for entry in dynamic.iter().filter(|d| d.is_string(endian)) {
            if entry.val(endian) > last_nul as u64 {
                return Err(invalid("invalid ELF dynamic string"));
            }
        }
    }
    Ok(())
}

/// Before relocating a static archive too large to read whole: refuse one
/// that [archive::rewrite] would, reading its members one at a time. `first`
/// finds its first store reference.
pub(crate) fn check_large_archive(
    file: &File,
    size: u64,
    first: impl FnOnce() -> io::Result<Option<u64>>,
) -> io::Result<()> {
    let Some(first) = first()? else {
        return Ok(());
    };
    let limit = crate::tree::input_limit();
    // Members are read and freed in turn, so there is no limit on them together.
    let ranges = Ranges::new(file, size, limit, u64::MAX)?;
    let checked = archive::validate(&ranges, first as usize);
    ranges.result(checked)
}

/// Before relocating an ELF program too large to read whole: refuse one with a
/// string that shares a part of a store path which `paths` do not keep.
pub(crate) fn check_large_strings(file: &File, size: u64, paths: &Paths) -> io::Result<()> {
    let ranges = Ranges::new(file, size, crate::tree::input_limit(), u64::MAX)?;
    let checked = shared::check(&ranges, paths);
    ranges.result(checked)
}

/// Whether `head` starts a static archive.
pub(crate) fn is_archive(head: &[u8]) -> bool {
    head.starts_with(b"!<arch>\n") || head.starts_with(b"!<thin>\n")
}

/// After relocating a file too large to read whole into `file`, which
/// changed it: accept an ELF whose tables are valid, text, and an archive
/// that [check_large_archive] accepted. Every other format needs a walk of
/// the whole file.
pub(crate) fn check_large(file: &File, size: u64, head: &[u8], text: bool) -> io::Result<()> {
    if is_archive(head) {
        return Ok(());
    }
    let limit = crate::tree::input_limit();
    if head.starts_with(b"\x7fELF") {
        // [check_elf] holds the program headers, a dynamic table and its
        // strings at once, so the limit is on all of them together.
        let ranges = Ranges::new(file, size, limit, limit)?;
        let checked = check_elf(&ranges);
        return ranges.result(checked);
    }
    let structured = is_macho(head)
        || head.starts_with(TYPELIB_MAGIC)
        || is_ghc_iface(head)
        || head.starts_with(GHC_PKG_DB_MAGIC)
        || jimage::is_jimage(head);
    if structured || !text {
        return Err(unsupported(format!(
            "store reference in a file over the {} MiB limit that is not ELF, a static archive or UTF-8 text",
            limit >> 20
        )));
    }
    Ok(())
}

// Keep both entitlement representations for comparison after ad hoc signing.
#[derive(Default, Eq, PartialEq)]
struct Entitlements<'a> {
    xml: Option<&'a [u8]>,
    der: Option<&'a [u8]>,
}

#[derive(Eq, PartialEq)]
struct Slice<'a> {
    cpu: macho::CpuType,
    subtype: macho::CpuSubtype,
    filetype: macho::FileType,
    entitlements: Entitlements<'a>,
}

fn magic(bytes: &[u8]) -> Option<u32> {
    bytes.first_chunk().copied().map(u32::from_be_bytes)
}

/// Whether a file starts like a Mach-O image, which is checked and signed
/// again when relocation changes it. A Java class starts with FAT_MAGIC too,
/// then its version, which is at least 45 (JDK 1.0); a universal file has
/// its slice count there. As with file(1), a smaller number is a universal
/// file, so unsupported slice counts still fail its checks.
pub(crate) fn is_macho(bytes: &[u8]) -> bool {
    match magic(bytes) {
        Some(macho::MH_CIGAM_64 | macho::FAT_MAGIC_64) => true,
        Some(macho::FAT_MAGIC) => magic(&bytes[4..]).is_none_or(|count| count < 45),
        _ => false,
    }
}

fn check_macho(bytes: &[u8]) -> io::Result<Vec<Slice<'_>>> {
    match magic(bytes) {
        Some(macho::FAT_MAGIC) => check_universal::<macho::FatArch32>(bytes),
        Some(macho::FAT_MAGIC_64) => check_universal::<macho::FatArch64>(bytes),
        _ => Ok(vec![check_slice(bytes)?]),
    }
}

// A universal file has a big-endian directory of independent Mach-O images.
// Load commands and signature offsets are relative to their own slice. Bound
// each parser to that slice and compare signing metadata in CPU order because
// codesign can move or resize the images.
//
// lipo can also make a universal file with one slice, such as the libgcc_s of
// nixpkgs' gcc.
fn check_universal<A: FatArch>(bytes: &[u8]) -> io::Result<Vec<Slice<'_>>> {
    // Java classes share FAT_MAGIC. Avoid treating unrelated files or
    // unsupported slice counts as malformed universal binaries.
    if !matches!(bytes.get(4..8).and_then(magic), Some(1 | 2)) {
        return Err(unsupported("expected a one- or two-slice universal Mach-O"));
    }
    let fat = MachOFatFile::<A>::parse(bytes).map_err(|e| invalid(e.to_string()))?;
    let mut arches: Vec<&A> = fat.arches().iter().collect();
    arches.sort_by_key(|arch| arch.file_range().0);
    let directory = size_of::<macho::FatHeader>() + size_of_val(fat.arches());
    let mut end = directory as u64;
    let mut slices = Vec::with_capacity(arches.len());
    for arch in &arches {
        let (offset, size) = arch.file_range();
        if offset < end || offset.trailing_zeros() < arch.align() {
            return Err(invalid("overlapping or misaligned Mach-O slice"));
        }
        end = offset
            .checked_add(size)
            .ok_or_else(|| invalid("Mach-O slice range overflow"))?;
        let data = arch.data(bytes).map_err(|e| invalid(e.to_string()))?;
        let slice = check_slice(data)?;
        if (slice.cpu, slice.subtype) != (arch.cputype(), arch.cpusubtype()) {
            return Err(invalid(
                "Mach-O slice CPU does not match its directory entry",
            ));
        }
        slices.push(slice);
    }
    match slices.as_mut_slice() {
        [slice] => {
            if !matches!(slice.cpu, macho::CPU_TYPE_X86_64 | macho::CPU_TYPE_ARM64) {
                return Err(unsupported("expected an arm64 or x86_64 Mach-O slice"));
            }
            // Anything else could be a slice that isn't counted, which nothing
            // here would check or sign.
            // The slice is in the file, so its start and end are too.
            let start = arches[0].file_range().0 as usize;
            if end != bytes.len() as u64 || bytes[directory..start].iter().any(|&b| b != 0) {
                return Err(unsupported("data outside the only slice of a Mach-O file"));
            }
        }
        [first, second] => {
            if first.cpu == macho::CPU_TYPE_ARM64 {
                std::mem::swap(first, second);
            }
            if first.cpu != macho::CPU_TYPE_X86_64 || second.cpu != macho::CPU_TYPE_ARM64 {
                return Err(unsupported("expected arm64 and x86_64 Mach-O slices"));
            }
            if first.filetype != second.filetype {
                return Err(invalid("inconsistent universal Mach-O file types"));
            }
            // We sign the entire container in one codesign invocation. Do not
            // risk applying one architecture's privileges to the other.
            if first.entitlements != second.entitlements {
                return Err(unsupported("different entitlements across Mach-O slices"));
            }
        }
        _ => return Err(invalid("inconsistent universal Mach-O slice count")),
    }
    if !matches!(
        slices[0].filetype,
        macho::MH_EXECUTE | macho::MH_DYLIB | macho::MH_BUNDLE
    ) {
        return Err(unsupported("expected a loadable universal Mach-O image"));
    }
    Ok(slices)
}

fn check_slice(bytes: &[u8]) -> io::Result<Slice<'_>> {
    let malformed = |e: object::Error| invalid(e.to_string());
    let mut entitlements = Entitlements::default();
    // The parser takes the magic of either byte order. With the other one,
    // codesign takes a file with one slice for plain data and refuses a pair.
    if magic(bytes) != Some(macho::MH_CIGAM_64) {
        return Err(unsupported("expected a little-endian 64-bit Mach-O"));
    }
    let header = macho::MachHeader64::<LittleEndian>::parse(bytes, 0).map_err(malformed)?;
    // Commands can share a signature, which each of them reads.
    let mut unread = bytes.len();
    for command in header
        .load_commands(LittleEndian, bytes, 0)
        .map_err(malformed)?
    {
        let command = command.map_err(malformed)?;
        let field = match command.variant().map_err(malformed)? {
            LoadCommandVariant::Dylib(d) | LoadCommandVariant::IdDylib(d) => d.dylib.name,
            LoadCommandVariant::Rpath(r) => r.path,
            LoadCommandVariant::LoadDylinker(d) | LoadCommandVariant::IdDylinker(d) => d.name,
            LoadCommandVariant::LinkeditData(d) if command.cmd() == macho::LC_CODE_SIGNATURE => {
                unread = unread
                    .checked_sub(d.datasize.get(LittleEndian) as usize)
                    .ok_or_else(|| invalid("invalid Mach-O code signature size"))?;
                let signature = d.code_signature(LittleEndian, bytes).map_err(malformed)?;
                for blob in signature.blobs() {
                    let blob = blob.map_err(malformed)?;
                    match blob.slot() {
                        macho::CSSLOT_ENTITLEMENTS => entitlements.xml = Some(blob.data()),
                        macho::CSSLOT_DER_ENTITLEMENTS => entitlements.der = Some(blob.data()),
                        _ => {}
                    }
                }
                continue;
            }
            _ => continue,
        };
        command.string(LittleEndian, field).map_err(malformed)?;
    }
    Ok(Slice {
        cpu: header.cputype(LittleEndian),
        subtype: header.cpusubtype(LittleEndian),
        filetype: header.filetype(LittleEndian),
        entitlements,
    })
}

/// Whether everything that the load commands of each image that [check_macho]
/// accepts place in the file is there. On macOS, codesign checks the image.
fn is_whole(bytes: &[u8]) -> bool {
    fn slices<A: FatArch>(bytes: &[u8]) -> bool {
        MachOFatFile::<A>::parse(bytes).is_ok_and(|fat| {
            (fat.arches().iter()).all(|arch| arch.data(bytes).is_ok_and(is_whole_slice))
        })
    }
    match magic(bytes) {
        Some(macho::FAT_MAGIC) => slices::<macho::FatArch32>(bytes),
        Some(macho::FAT_MAGIC_64) => slices::<macho::FatArch64>(bytes),
        _ => is_whole_slice(bytes),
    }
}

fn is_whole_slice(bytes: &[u8]) -> bool {
    use object::read::macho::{Section as _, Segment as _};
    type Field = object::U32<LittleEndian>;
    // A table of `count` entries of `size` bytes.
    let table = |offset: Field, count: Field, size: u64| {
        let start = u64::from(offset.get(LittleEndian));
        (start, size * u64::from(count.get(LittleEndian)))
    };
    let inside = |(start, len): (u64, u64)| {
        (start.checked_add(len)).is_some_and(|end| end <= bytes.len() as u64)
    };
    let whole = || -> object::Result<bool> {
        let header = macho::MachHeader64::<LittleEndian>::parse(bytes, 0)?;
        for command in header.load_commands(LittleEndian, bytes, 0)? {
            let whole = match command?.variant()? {
                LoadCommandVariant::Segment64(segment, sections) => {
                    let segment_range = (
                        segment.fileoff.get(LittleEndian),
                        segment.filesize.get(LittleEndian),
                    );
                    // This refuses more sections than the command has.
                    let sections = segment.sections(LittleEndian, sections)?;
                    inside(segment_range)
                        && sections.iter().all(|section| {
                            // A dSYM file keeps the size of a section whose
                            // bytes it leaves out, with offset 0.
                            let offset = u64::from(section.offset(LittleEndian));
                            let size = section.file_size(LittleEndian);
                            (offset == 0 || size.is_none_or(|size| inside((offset, size))))
                                && inside(table(section.reloff, section.nreloc, 8))
                        })
                }
                LoadCommandVariant::Symtab(symbols) => {
                    inside(table(symbols.symoff, symbols.nsyms, 16))
                        && inside(table(symbols.stroff, symbols.strsize, 1))
                }
                LoadCommandVariant::Dysymtab(symbols) => {
                    inside(table(symbols.indirectsymoff, symbols.nindirectsyms, 4))
                        && inside(table(symbols.extreloff, symbols.nextrel, 8))
                        && inside(table(symbols.locreloff, symbols.nlocrel, 8))
                }
                LoadCommandVariant::LinkeditData(data) => {
                    inside(table(data.dataoff, data.datasize, 1))
                }
                LoadCommandVariant::DyldInfo(info) => [
                    (info.rebase_off, info.rebase_size),
                    (info.bind_off, info.bind_size),
                    (info.weak_bind_off, info.weak_bind_size),
                    (info.lazy_bind_off, info.lazy_bind_size),
                    (info.export_off, info.export_size),
                ]
                .into_iter()
                .all(|(offset, size)| inside(table(offset, size, 1))),
                _ => true,
            };
            if !whole {
                return Ok(false);
            }
        }
        Ok(true)
    };
    whole().unwrap_or(false)
}

/// Run codesign on `paths`. Bundle executables are signed or verified
/// alone on a copy in a new private directory inside `stage`, a private
/// (0700) directory the caller owns, such as the relocation output.
#[cfg(target_os = "macos")]
fn codesign(args: &[&str], paths: &[impl AsRef<Path>], stage: &Path) -> io::Result<()> {
    let (alone, here): (Vec<&Path>, Vec<&Path>) = paths
        .iter()
        .map(AsRef::as_ref)
        .partition(|path| bundle_executable(path));
    if !here.is_empty() {
        run_codesign(args, &here)?;
    }
    for path in alone {
        codesign_alone(args, path, stage)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
    }
    Ok(())
}

/// Whether codesign could take `path` for the main executable of a bundle
/// and sign or verify the whole bundle instead: in `*/Contents/MacOS/`, a
/// framework (`*.framework/Versions/*/*` or `*.framework/*`), or beside an
/// `Info.plist`, as in a shallow bundle (`App.app/App`). Any directory with
/// an `Info.plist` counts, whatever its name. Check at each signing and
/// verification, since relocation may copy the plist after the image.
#[cfg(target_os = "macos")]
pub(crate) fn bundle_executable(path: &Path) -> bool {
    use std::ffi::OsStr;

    fn named(path: Option<&Path>, name: &str) -> bool {
        path.and_then(Path::file_name) == Some(OsStr::new(name))
    }
    fn framework(path: Option<&Path>) -> bool {
        path.and_then(Path::extension) == Some(OsStr::new("framework"))
    }
    let parent = path.parent();
    let grandparent = parent.and_then(Path::parent);
    (named(parent, "MacOS") && named(grandparent, "Contents"))
        || framework(parent)
        || (named(grandparent, "Versions") && framework(grandparent.and_then(Path::parent)))
        || path.with_file_name("Info.plist").symlink_metadata().is_ok()
}

/// Signing the main executable of a bundle adds `Contents/_CodeSignature`
/// and seals every resource, and strict verification then demands that
/// seal. Nix bundles carry neither, and a relocated tree must contain
/// exactly the files of its source. Run codesign on a copy in a private
/// directory outside any bundle, and copy a signed result back. The bytes
/// read back through the held directory are exactly the bytes installed.
#[cfg(target_os = "macos")]
fn codesign_alone(args: &[&str], path: &Path, stage: &Path) -> io::Result<()> {
    use crate::tree::{FINAL_LIMIT, read_file};
    use rustix::fs::{Mode, OFlags};
    use std::io::Write;

    let name = path
        .file_name()
        .ok_or_else(|| invalid("expected a named Mach-O image"))?;
    let before = read_file(path, FINAL_LIMIT)?;
    let scratch = SignScratch::new(stage)?;
    scratch.write(name, &before)?;
    run_codesign(args, &[scratch.path().join(name)])?;
    let after = scratch.read(name)?;
    if after != before {
        let flags = OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut file = std::fs::File::from(rustix::fs::open(path, flags, Mode::empty())?);
        file.set_len(0)?;
        file.write_all(&after)?;
    }
    scratch.close()
}

/// A new directory for signing copies inside a private staging directory.
/// It is created with mode 0700 and held open, and its files are created
/// exclusively with mode 0700 and read back through that descriptor
/// without following links. Dropping it removes the directory.
#[cfg(target_os = "macos")]
pub(crate) struct SignScratch {
    dir: tempfile::TempDir,
    fd: std::os::fd::OwnedFd,
    #[cfg(test)]
    _live: Live,
}

// Tests check how many signing directories are open at once, per thread.
#[cfg(all(test, target_os = "macos"))]
struct Live;

#[cfg(all(test, target_os = "macos"))]
impl Live {
    fn new() -> Self {
        LIVE_SCRATCH.with(|(live, peak)| {
            live.set(live.get() + 1);
            peak.set(peak.get().max(live.get()));
        });
        Self
    }
}

#[cfg(all(test, target_os = "macos"))]
impl Drop for Live {
    fn drop(&mut self) {
        LIVE_SCRATCH.with(|(live, _)| live.set(live.get() - 1));
    }
}

// Signing directories open now, and the most open at once.
#[cfg(all(test, target_os = "macos"))]
thread_local! {
    pub(crate) static LIVE_SCRATCH: (std::cell::Cell<usize>, std::cell::Cell<usize>) =
        const { (std::cell::Cell::new(0), std::cell::Cell::new(0)) };
}

#[cfg(target_os = "macos")]
impl SignScratch {
    pub fn new(stage: &Path) -> io::Result<Self> {
        use rustix::fs::{Mode, OFlags};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::Builder::new()
            .prefix(".mise-pkg-sign")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(stage)?;
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = rustix::fs::open(dir.path(), flags, Mode::empty())?;
        let stat = rustix::fs::fstat(&fd)?;
        if stat.st_uid != rustix::process::geteuid().as_raw() || stat.st_mode & 0o7777 != 0o700 {
            return Err(invalid("insecure signing directory"));
        }
        #[cfg(test)]
        SIGN_DIRS.with(|dirs| dirs.borrow_mut().push(dir.path().to_owned()));
        Ok(Self {
            dir,
            fd,
            #[cfg(test)]
            _live: Live::new(),
        })
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Remove the directory, reporting what dropping it would ignore.
    pub fn close(self) -> io::Result<()> {
        drop(self.fd);
        self.dir.close()
    }

    pub fn write(&self, name: &std::ffi::OsStr, bytes: &[u8]) -> io::Result<()> {
        use rustix::fs::{Mode, OFlags};
        use std::io::Write;

        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = rustix::fs::openat(&self.fd, name, flags, Mode::from_raw_mode(0o700))?;
        std::fs::File::from(fd).write_all(bytes)
    }

    /// The file codesign left at `name`: a regular file of ours, with one link.
    pub fn read(&self, name: &std::ffi::OsStr) -> io::Result<Vec<u8>> {
        use crate::tree::FINAL_LIMIT;
        use rustix::fs::{FileType, Mode, OFlags};
        use std::io::Read;

        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = rustix::fs::openat(&self.fd, name, flags, Mode::empty())?;
        let stat = rustix::fs::fstat(&fd)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || stat.st_uid != rustix::process::geteuid().as_raw()
            || stat.st_nlink != 1
        {
            return Err(invalid("unexpected signing copy"));
        }
        let mut bytes = Vec::new();
        std::fs::File::from(fd)
            .take(FINAL_LIMIT + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > FINAL_LIMIT {
            return Err(unsupported("signed image is too large"));
        }
        Ok(bytes)
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn syncs_signed_images_through_linked_directories() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("real")).unwrap();
    symlink("real", dir.path().join("link")).unwrap();
    std::fs::write(dir.path().join("real/image"), b"signed").unwrap();
    sync_signed(&dir.path().join("link/image")).unwrap();
    // The image itself is never a link.
    symlink("real/image", dir.path().join("image")).unwrap();
    assert!(sync_signed(&dir.path().join("image")).is_err());
}

// Tests check where signing copies were made, and which signed images were
// synced again, per thread.
#[cfg(all(test, target_os = "macos"))]
thread_local! {
    pub(crate) static SIGN_DIRS: std::cell::RefCell<Vec<std::path::PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
    pub(crate) static SIGNED_SYNCS: std::cell::RefCell<Vec<std::path::PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(target_os = "macos")]
fn run_codesign(args: &[&str], paths: &[impl AsRef<Path>]) -> io::Result<()> {
    codesign_result(codesign_command(args, paths).output()?)
}

#[cfg(target_os = "macos")]
fn codesign_command(args: &[&str], paths: &[impl AsRef<Path>]) -> std::process::Command {
    #[cfg(test)]
    CODESIGN_RUNS.with(|runs| runs.set(runs.get() + 1));
    let mut command = std::process::Command::new("/usr/bin/codesign");
    command
        .env_clear()
        .args(args)
        .args(paths.iter().map(AsRef::as_ref));
    command
}

#[cfg(target_os = "macos")]
fn codesign_result(result: std::process::Output) -> io::Result<()> {
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "codesign failed ({}): {}",
            result.status,
            String::from_utf8_lossy(&result.stderr)
        )));
    }
    Ok(())
}

// Tests count codesign processes, per thread.
#[cfg(all(test, target_os = "macos"))]
thread_local! {
    pub(crate) static CODESIGN_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(target_os = "macos")]
const VERIFY: &[&str] = &["--verify", "--strict", "--all-architectures"];

#[cfg(target_os = "macos")]
pub fn verify(paths: &[std::path::PathBuf], stage: &Path) -> io::Result<()> {
    codesign(VERIFY, paths, stage)
}

/// A strict verification of [verify] running while relocation continues.
/// [Self::wait] reports its result. Dropping it unwaited stops it.
#[cfg(target_os = "macos")]
pub(crate) struct Verifying {
    child: Option<std::process::Child>,
    /// The images the child verifies together.
    together: Vec<std::path::PathBuf>,
    stage: std::path::PathBuf,
}

#[cfg(target_os = "macos")]
impl Verifying {
    /// Start verifying `paths`, which nothing changes until [Self::wait]
    /// returns. Bundle executables are verified alone and at once, as by
    /// [verify].
    pub fn start(paths: &[std::path::PathBuf], stage: &Path) -> io::Result<Self> {
        let (alone, together): (Vec<_>, Vec<_>) = paths
            .iter()
            .cloned()
            .partition(|path| bundle_executable(path));
        let child = if together.is_empty() {
            None
        } else {
            let child = codesign_command(VERIFY, &together)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()?;
            Some(child)
        };
        let verifying = Self {
            child,
            together,
            stage: stage.to_owned(),
        };
        for path in alone {
            codesign_alone(VERIFY, &path, stage)
                .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
        }
        Ok(verifying)
    }

    /// The result. The copy goes on while codesign runs, and an `Info.plist`
    /// it writes beside an image can make codesign take the image for a
    /// bundle executable and verify the whole bundle. A failed batch is
    /// verified again as [verify] does, which checks each image for a bundle
    /// now and verifies those alone, so only a real failure fails.
    pub fn wait(mut self) -> io::Result<()> {
        let Some(child) = self.child.take() else {
            return Ok(());
        };
        match codesign_result(child.wait_with_output()?) {
            Ok(()) => Ok(()),
            Err(_) => verify(&self.together, &self.stage),
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for Verifying {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(target_os = "macos")]
const SIGN: &[&str] = &["--force", "--sign", "-", "--timestamp=none"];

/// Only images without entitlements can share a plain ad hoc signing
/// command. Keep the original slice identities, never the payloads.
#[cfg(target_os = "macos")]
pub(crate) struct Unsigned {
    pub path: std::path::PathBuf,
    slices: Vec<Slice<'static>>,
}

#[cfg(target_os = "macos")]
impl Unsigned {
    pub fn prepare(input: &Path, path: &Path) -> io::Result<Option<Self>> {
        let original = crate::tree::read_file(input, crate::tree::INPUT_LIMIT)?;
        let mut slices = Vec::new();
        for slice in check_macho(&original)? {
            if slice.entitlements != Entitlements::default() {
                return Ok(None);
            }
            slices.push(Slice {
                entitlements: Entitlements::default(),
                ..slice
            });
        }
        Ok(Some(Self {
            path: path.to_owned(),
            slices,
        }))
    }

    pub fn sign(paths: &[&Path], stage: &Path) -> io::Result<()> {
        codesign(SIGN, paths, stage)
    }

    pub fn read_signed(&self) -> io::Result<Vec<u8>> {
        checked_image(&self.path, &self.slices)
    }
}

#[cfg(target_os = "macos")]
fn checked_image(path: &Path, before: &[Slice<'_>]) -> io::Result<Vec<u8>> {
    let signed = crate::tree::read_file(path, crate::tree::FINAL_LIMIT)?;
    checked_bytes(signed, path, before)
}

#[cfg(target_os = "macos")]
fn checked_bytes(signed: Vec<u8>, path: &Path, before: &[Slice<'_>]) -> io::Result<Vec<u8>> {
    if before != check_macho(&signed)? {
        return Err(invalid(format!(
            "codesign changed Mach-O slices or entitlements for {}",
            path.display()
        )));
    }
    Ok(signed)
}

/// Sign `data`, the image at `input` as relocation changed it, in place
/// without codesign when every slice carries a plain ad hoc signature, by
/// hashing its code again ([adhoc]). Returns false, with `data` unchanged,
/// for [sign] or [signed_copy] to sign it with codesign. The result depends
/// only on `data` and the original's entitlements, so relocation and reuse
/// make the same bytes. Strict codesign verification of the result still
/// decides whether relocation accepts it.
#[cfg(target_os = "macos")]
pub(crate) fn sign_in_place(input: &Path, data: &mut [u8]) -> io::Result<bool> {
    #[cfg(test)]
    if NO_ADHOC.with(std::cell::Cell::get) {
        return Ok(false);
    }
    // The entitlements must be the original's, as [sign_from] requires of
    // codesign's output. Relocation may have rewritten a path in them, and
    // their special slot cannot tell: nothing authenticates the hashes an
    // original carries, so one may already match the rewritten blob.
    // Relocation rewrites paths at the same length and never adds a blob,
    // so an image without entitlements now had none before.
    let Ok(after) = check_macho(data) else {
        return Ok(false);
    };
    if after
        .iter()
        .any(|slice| slice.entitlements != Entitlements::default())
    {
        let original = crate::tree::read_file(input, crate::tree::INPUT_LIMIT)?;
        if check_macho(&original).ok().as_ref() != Some(&after) {
            return Ok(false);
        }
    }
    Ok(adhoc::resign(data))
}

// Tests sign every image with codesign when set, per thread.
#[cfg(all(test, target_os = "macos"))]
thread_local! {
    static NO_ADHOC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Sign every image with codesign on this thread until dropped.
#[cfg(all(test, target_os = "macos"))]
pub(crate) struct ForceCodesign(());

#[cfg(all(test, target_os = "macos"))]
pub(crate) fn force_codesign() -> ForceCodesign {
    NO_ADHOC.set(true);
    ForceCodesign(())
}

#[cfg(all(test, target_os = "macos"))]
impl Drop for ForceCodesign {
    fn drop(&mut self) {
        NO_ADHOC.set(false);
    }
}

#[cfg(target_os = "macos")]
pub fn sign(input: &Path, path: &Path, stage: &Path) -> io::Result<Vec<u8>> {
    use crate::tree::{INPUT_LIMIT, read_file};

    sign_from(&read_file(input, INPUT_LIMIT)?, path, stage)
}

/// Like [sign], comparing against the original image's bytes.
#[cfg(target_os = "macos")]
pub fn sign_from(original: &[u8], path: &Path, stage: &Path) -> io::Result<Vec<u8>> {
    // Compare against the original file: the rewrite invalidates its signature
    // and could itself have changed a path embedded in the entitlements.
    let before = check_macho(original)?;
    let mut sign = SIGN.to_vec();
    if before
        .iter()
        .any(|s| s.entitlements != Entitlements::default())
    {
        sign.push("--preserve-metadata=entitlements");
    }
    codesign(&sign, &[path], stage)?;
    let signed = checked_image(path, &before)?;
    sync_signed(path)?;
    Ok(signed)
}

/// Hand a signed image to the device again: the caller synced it before
/// signing, and codesign then rewrote it in place or replaced it. Sync the
/// file and the directory entry that names it. The caller's single device
/// cache flush, before publication, then covers the signed bytes. The
/// parent is resolved as the caller's path was when the image was created,
/// links included. Only the image itself must not be a link.
#[cfg(target_os = "macos")]
fn sync_signed(path: &Path) -> io::Result<()> {
    use rustix::fs::{Mode, OFlags};

    let sync = |path: &Path, flags: OFlags| -> io::Result<()> {
        let fd = rustix::fs::open(
            path,
            flags | OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(rustix::io::retry_on_intr(|| rustix::fs::fsync(&fd))?)
    };
    sync(path, OFlags::NOFOLLOW | OFlags::NONBLOCK)?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    sync(parent, OFlags::DIRECTORY)?;
    #[cfg(test)]
    SIGNED_SYNCS.with(|synced| synced.borrow_mut().push(path.to_owned()));
    Ok(())
}

/// The bytes relocation wrote for a signed image named `name`, reproduced
/// without touching the tree: sign a private copy of the rewritten `data`.
/// An ad hoc signature depends only on the image and its file name, and
/// [codesign] signs bundle executables alone in the same way.
///
/// Reuse writes nothing near the prefix, whose entries other runs may be
/// reading. The copy is made in the temporary directory instead, in a
/// directory that is private (0700) from creation and held open, and only
/// ever compared against: nothing from it is installed.
#[cfg(target_os = "macos")]
pub fn signed_copy(input: &Path, name: &std::ffi::OsStr, data: &[u8]) -> io::Result<Vec<u8>> {
    use crate::tree::{INPUT_LIMIT, read_file};

    let original = read_file(input, INPUT_LIMIT)?;
    let before = check_macho(&original)?;
    let mut sign = SIGN.to_vec();
    if before
        .iter()
        .any(|s| s.entitlements != Entitlements::default())
    {
        sign.push("--preserve-metadata=entitlements");
    }
    let scratch = SignScratch::new(&std::env::temp_dir())?;
    scratch.write(name, data)?;
    let copy = scratch.path().join(name);
    run_codesign(&sign, &[&copy])?;
    checked_bytes(scratch.read(name)?, &copy, &before)
}

/// Like [signed_copy], for an image without entitlements, signed later
/// in a batch with [Staged::sign]. Returns None for other images.
#[cfg(target_os = "macos")]
pub(crate) struct Staged {
    scratch: SignScratch,
    name: std::ffi::OsString,
    slices: Vec<Slice<'static>>,
}

#[cfg(target_os = "macos")]
impl Staged {
    pub fn prepare(input: &Path, name: &std::ffi::OsStr, data: &[u8]) -> io::Result<Option<Self>> {
        let Some(image) = Unsigned::prepare(input, Path::new(name))? else {
            return Ok(None);
        };
        let scratch = SignScratch::new(&std::env::temp_dir())?;
        scratch.write(name, data)?;
        Ok(Some(Self {
            scratch,
            name: name.to_owned(),
            slices: image.slices,
        }))
    }

    pub fn path(&self) -> std::path::PathBuf {
        self.scratch.path().join(&self.name)
    }

    /// Sign the copies together. None is a bundle executable: each is
    /// alone in its own directory.
    pub fn sign(paths: &[&Path]) -> io::Result<()> {
        run_codesign(SIGN, paths)
    }

    pub fn read_signed(&self) -> io::Result<Vec<u8>> {
        checked_bytes(self.scratch.read(&self.name)?, &self.path(), &self.slices)
    }
}

#[cfg(not(target_os = "macos"))]
pub fn signed_copy(_: &Path, _: &std::ffi::OsStr, _: &[u8]) -> io::Result<Vec<u8>> {
    Err(unsupported("cannot reproduce a signed Mach-O image"))
}

#[cfg(not(target_os = "macos"))]
pub fn sign(_: &Path, _: &Path, _: &Path) -> io::Result<Vec<u8>> {
    Err(unsupported(
        "changed Mach-O files require macOS ad hoc signing",
    ))
}

#[cfg(not(target_os = "macos"))]
pub fn sign_from(_: &[u8], _: &Path, _: &Path) -> io::Result<Vec<u8>> {
    sign(Path::new(""), Path::new(""), Path::new(""))
}

// A batch whose overlapped verification failed is verified again, so a
// spurious failure, such as a sibling Info.plist written while codesign
// ran, passes, and a real one still fails.
#[cfg(all(test, target_os = "macos"))]
#[test]
fn verifies_a_failed_batch_again() {
    use std::process::Command;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("main.c");
    std::fs::write(&source, "int main(void) { return 0; }").unwrap();
    let image = dir.path().join("image");
    let built = Command::new("/usr/bin/cc")
        .arg(&source)
        .arg("-o")
        .arg(&image)
        .status()
        .unwrap();
    assert!(built.success());
    // The linker signs arm64 images only.
    run_codesign(SIGN, &[&image]).unwrap();
    let failed = |together: Vec<std::path::PathBuf>| Verifying {
        child: Some(Command::new("/usr/bin/false").spawn().unwrap()),
        together,
        stage: dir.path().to_owned(),
    };
    failed(vec![image.clone()]).wait().unwrap();
    let damaged = dir.path().join("damaged");
    std::fs::write(&damaged, b"truncated").unwrap();
    assert!(failed(vec![image, damaged]).wait().is_err());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn few_signature_records_are_kept() {
        let mut bytes = b"PK\x05\x05\xff\xff".repeat(30_000);
        bytes.extend(b"PK\x05\x05\0\0");
        let mut signatures = SignatureRecords::default();
        for at in memmem::find_iter(&bytes, b"PK\x05\x05") {
            signatures.add(&bytes, at);
        }
        let kept: usize = signatures.0.values().map(Vec::len).sum();
        assert!(kept <= (6 + 0xffff) / 6 + 1, "{kept}");
        assert_eq!(signatures.ending_at(bytes.len()), [bytes.len() - 6]);
    }

    /// Compare with a search that looks at every signature record for each
    /// end record.
    #[test]
    fn end_records_are_found_behind_signature_records() {
        let mut seed = 1_u32;
        let mut random = |below: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) % below
        };
        let mut found = [0; 2];
        for _ in 0..20_000 {
            let mut bytes = Vec::new();
            for _ in 0..random(12) + 2 {
                match random(4) {
                    0 => bytes.extend(b"PK\x01\x02"),
                    1 => {
                        bytes.extend(b"PK\x05\x05");
                        bytes.extend((random(5) as u16 * 4).to_le_bytes());
                    }
                    2 => {
                        bytes.extend(b"PK\x05\x06\0\0\0\0\0\0\0\0");
                        bytes.extend((random(10) * 4).to_le_bytes());
                        bytes.extend([0; 6]);
                    }
                    _ => bytes.extend([0; 2]),
                }
            }
            let all = |sign: &[u8]| memmem::find_iter(&bytes, sign).collect::<Vec<_>>();
            let has_directory = |at: usize| {
                let size = u32::from_le_bytes(bytes[at + 12..at + 16].try_into().unwrap());
                let signed = all(b"PK\x05\x05").into_iter().filter(|&start| {
                    let len = u16::from_le_bytes([bytes[start + 4], bytes[start + 5]]);
                    start + 6 + usize::from(len) == at
                });
                size >= 4
                    && std::iter::once(at).chain(signed).any(|end| {
                        end.checked_sub(size as usize)
                            .is_some_and(|start| bytes[start..].starts_with(b"PK\x01\x02"))
                    })
            };
            let expected = all(b"PK\x05\x06")
                .into_iter()
                .filter(|&at| has_directory(at));
            let expected: Vec<_> = expected.collect();
            let nothing = |_, _: &mut [u8]| -> io::Result<()> { unreachable!() };
            let records = end_records(&bytes, 0, 0, nothing).map(Result::unwrap);
            assert_eq!(records.collect::<Vec<_>>(), expected, "{bytes:?}");
            found[usize::from(expected.is_empty())] += 1;
        }
        assert!(found.iter().all(|&count| count > 1000), "{found:?}");
    }
}
