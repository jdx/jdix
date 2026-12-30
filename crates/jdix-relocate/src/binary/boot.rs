//! Programs that start without an operating system or on DOS, as SYSLINUX has
//! them beside its Linux programs: UEFI images in the PE format, read as
//! Microsoft's published PE specification describes it, and DOS programs with
//! an MZ header that carry an ELF file to install.
//!
//! SYSLINUX's are linked by the same linker as Linux programs, so nixpkgs
//! gives them a loader and a `DT_RUNPATH` in the store, which nothing reads.
//! A rewrite keeps the length, and neither format has a checksum of the
//! contents if the fields for one are zero. A Linux kernel for x86 can also be
//! an UEFI image, and has a CRC-32 at its end, so it is none here.
//!
//! Another UEFI image may use its paths. So paths that are copied in 16-byte
//! pieces are rewritten as in an ELF program ([split]), or refused. In other
//! pieces, a part of the path's hash is outside of a whole path, at least its
//! last character with the name behind it, which is refused too. An image
//! without any whole path isn't read here.
//!
//! A string can share the end of a path, which a long prefix loses. Where the
//! numbers in an image that point to it count from depends on the linker and
//! the program, so such a prefix is refused.

use super::split;
use super::zipapp::has_wide_reference;
use crate::paths::{NAME_AT, NIX32, Paths, STORE, name_byte, next_reference};
use crate::unsupported;
use memchr::memmem;
use std::collections::HashSet;
use std::io;
use std::ops::Range;

/// Rewrite an UEFI image, or the ELF files in a DOS program with `program`,
/// which returns whether it changed one. `None`, with nothing changed, for any
/// other file and for one with a store reference anywhere else, also in UTF-16.
pub(super) fn rewrite(
    bytes: &mut [u8],
    paths: &Paths,
    mut program: impl FnMut(&mut [u8]) -> io::Result<bool>,
) -> io::Result<Option<bool>> {
    // The header of Linux' boot protocol for x86.
    let kernel = bytes.get(0x202..0x206) == Some(b"HdrS");
    if !bytes.starts_with(b"MZ") || kernel || has_wide_reference(bytes) {
        return Ok(None);
    }
    if let Some(sections) = uefi_sections(bytes) {
        if !has_only_strings(bytes, &sections) {
            return Ok(None);
        }
        if !paths.keeps_names() {
            return Err(unsupported(format!(
                "this prefix has no room to keep the names of packages in an UEFI program (at most {} bytes keep them), use a shorter prefix",
                paths.longest_prefix_keeping_names()
            )));
        }
        let parts = hash_parts(bytes, paths);
        if parts.len() >= MOST_PARTS {
            return Err(unsupported(
                "too many parts of store paths in an UEFI image",
            ));
        }
        let split = split::rewrite(bytes, paths);
        let left = parts.iter().any(|&part| {
            let patch = split.range(..=part).next_back();
            patch.is_none_or(|(at, new)| part >= at + new.len())
        });
        if left || has_pieces(bytes, paths)? {
            return Err(unsupported("store path in pieces in an UEFI image"));
        }
        return Ok(Some(paths.rewrite(bytes)? || !split.is_empty()));
    }
    let Some(programs) = in_dos(bytes) else {
        return Ok(None);
    };
    let mut changed = false;
    for range in programs {
        changed |= program(&mut bytes[range])?;
    }
    Ok(Some(changed))
}

/// Whether every store reference starts a string of a section that ends with a
/// zero.
fn has_only_strings(bytes: &[u8], sections: &[Range<usize>]) -> bool {
    let mut offset = 0;
    while let Some(found) = next_reference(bytes, offset) {
        offset = found.end;
        let Some(section) = (sections.iter()).find(|section| section.contains(&found.start)) else {
            return false;
        };
        let rest = &bytes[found.end.min(section.end)..section.end];
        let end = rest.iter().find(|&&byte| !name_byte(byte) && byte != b'/');
        let starts = found.start == section.start || bytes[found.start - 1] == 0;
        if !starts || end != Some(&0) {
            return false;
        }
    }
    true
}

/// No program has as many [hash_parts]. More would take much memory.
const MOST_PARTS: usize = 1 << 16;

/// Where a part of a hash is outside of a store reference, for the first
/// [MOST_PARTS]: several characters,
/// or the last one with the start of the name behind it. The hash can be one of
/// the closure's or of a reference in `bytes`.
///
/// Constants of 16 bytes or more that hold a path have such a part, wherever
/// the path starts in them.
fn hash_parts(bytes: &[u8], paths: &Paths) -> Vec<usize> {
    /// Fewer characters could be there by chance.
    const PART: usize = 8;
    let mut found = Vec::new();
    let mut offset = 0;
    while let Some(mut reference) = next_reference(bytes, offset) {
        offset = reference.end;
        let key = std::str::from_utf8(&bytes[reference.clone()]).expect("ASCII store path");
        // The next constant can look like more of the name.
        if let Some((source, _)) = paths.object(key) {
            reference.end = reference.start + source.len();
        }
        found.push(reference);
    }
    let mut hashes = HashSet::new();
    let mut ends = HashSet::new();
    let sources = paths.by_source.keys().map(|path| path.as_bytes());
    for path in sources.chain(found.iter().map(|range| &bytes[range.clone()])) {
        hashes.extend(path[STORE.len()..NAME_AT].windows(PART));
        ends.insert(&path[NAME_AT - 1..path.len().min(NAME_AT - 1 + PART)]);
    }
    let mut parts = Vec::new();
    let mut start = 0;
    let between = found.iter().map(|range| (range.start, range.end));
    for (end, next) in between.chain([(bytes.len(), 0)]) {
        let text = &bytes[start..end];
        let mut at = start;
        // Most places have a character that no hash has.
        for hash in text.split(|byte| !NIX32.contains(byte)) {
            let windows = hash.windows(PART).enumerate();
            let windows = windows.filter(|(_, part)| hashes.contains(part));
            let left = MOST_PARTS - parts.len();
            parts.extend(windows.map(|(n, _)| at + n).take(left));
            at += hash.len() + 1;
        }
        for at in memchr::memchr_iter(b'-', text).filter_map(|dash| dash.checked_sub(1)) {
            let end = &text[at..text.len().min(at + PART)];
            // All of a short name, which other text can continue.
            let short = (3..end.len())
                .any(|len| !end[len].is_ascii_alphanumeric() && ends.contains(&end[..len]));
            if parts.len() < MOST_PARTS && (short || ends.contains(end)) {
                parts.push(start + at);
            }
        }
        start = next;
    }
    parts
}

/// Whether a store reference looks like the first pieces of a path that is
/// copied with 16-byte constants, after [split::rewrite] did those it is sure
/// about: its name is not that of the object with its hash, or the constant
/// behind the hash repeats something that a rewrite changes. That must keep
/// names, so it changes nothing further back.
fn has_pieces(bytes: &[u8], paths: &Paths) -> io::Result<bool> {
    const CONSTANT: usize = 16;
    const BEHIND_HASH: usize = NAME_AT.next_multiple_of(CONSTANT);
    let mut offset = 0;
    while let Some(found) = next_reference(bytes, offset) {
        offset = found.end;
        let old = &bytes[found.clone()];
        let key = std::str::from_utf8(old).expect("ASCII store path");
        if paths.object(key).is_none() && paths.with_hash_of(key).next().is_some() {
            return Ok(true);
        }
        let new = paths.replacement(key)?;
        let Some(last) = (0..old.len()).rfind(|&at| old[at] != new[at]) else {
            continue;
        };
        let at = found.start + BEHIND_HASH;
        let Some(constant) = bytes.get(at..at + CONSTANT) else {
            continue;
        };
        // It must reach back to what changes.
        let least = BEHIND_HASH.saturating_sub(last).max(1);
        if (least..CONSTANT).any(|n| bytes[at - n..at] == constant[..n]) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The sections of an image for UEFI, if it has no checksum and no signature.
fn uefi_sections(bytes: &[u8]) -> Option<Vec<Range<usize>>> {
    /// The signature and the COFF header.
    const COFF: usize = 24;
    const SECTION: usize = 40;
    /// The PE specification's limit of Windows' loader. Each store reference
    /// is looked for in all of them.
    const MOST_SECTIONS: usize = 96;
    /// The directory of certificates, by its place.
    const SECURITY: usize = 4;
    let start = word(bytes, 0x3c)?;
    let image = bytes.get(start..)?;
    if !image.starts_with(b"PE\0\0") {
        return None;
    }
    let optional = image.get(COFF..COFF + short(image, 20)?)?;
    // Where the number of directories is, before the first one.
    let count = match short(optional, 0)? {
        0x10b => 92,
        0x20b => 108,
        _ => return None,
    };
    let checksum = word(optional, 64)?;
    // An application or a driver for UEFI.
    let subsystem = short(optional, 68)?;
    let signed = word(optional, count)? > SECURITY
        && optional.get(count + 4 + 8 * SECURITY..count + 12 + 8 * SECURITY)? != [0; 8];
    if checksum != 0 || !(10..=12).contains(&subsystem) || signed {
        return None;
    }
    let table = COFF + optional.len();
    let sections = short(image, 6)?;
    if sections > MOST_SECTIONS {
        return None;
    }
    let headers = start + table + SECTION * sections;
    let places = (0..sections).map(|n| {
        let section = image.get(table + n * SECTION..table + (n + 1) * SECTION)?;
        let (size, start) = (word(section, 16)?, word(section, 20)?);
        let end = start.checked_add(size)?;
        (size == 0 || start >= headers && end <= bytes.len()).then_some(start..end)
    });
    places.collect()
}

/// Where the ELF files with store references in a DOS program are, if all
/// references are in such files. DOS must load the whole file, without
/// changing anything in it.
fn in_dos(bytes: &[u8]) -> Option<Vec<Range<usize>>> {
    const PAGE: usize = 512;
    let (last, pages) = (short(bytes, 2)?, short(bytes, 4)?);
    let size = match last {
        0 => pages * PAGE,
        _ => (pages.checked_sub(1)?) * PAGE + last,
    };
    let (relocations, checksum) = (short(bytes, 6)?, short(bytes, 0x12)?);
    // A newer kind of program has its header there.
    let newer = word(bytes, 0x3c)
        .and_then(|at| bytes.get(at..at.checked_add(2)?))
        .is_some_and(|magic| [b"PE", b"NE", b"LE", b"LX"].iter().any(|new| magic == *new));
    if size != bytes.len() || last >= PAGE || relocations != 0 || checksum != 0 || newer {
        return None;
    }
    // Files to look at for each reference. The magic number can also be data.
    const TRIES: usize = 16;
    let mut programs: Vec<Range<usize>> = Vec::new();
    let mut offset = 0;
    while let Some(found) = next_reference(bytes, offset) {
        offset = found.end;
        if programs.last().is_some_and(|last| found.end <= last.end) {
            continue;
        }
        let from = programs.last().map_or(0, |last| last.end);
        let before = bytes.get(from..found.start)?;
        let program = memmem::rfind_iter(before, b"\x7fELF\x01\x01")
            .take(TRIES)
            .find_map(|at| {
                let start = from + at;
                let end = start + elf_len(&bytes[start..])?;
                (found.end <= end).then_some(start..end)
            })?;
        programs.push(program);
    }
    Some(programs)
}

/// The length of the little-endian 32-bit ELF file that `bytes` start with, if
/// its section headers are the last thing in it, directly behind the contents of
/// its sections, where linkers put them.
fn elf_len(bytes: &[u8]) -> Option<usize> {
    const HEADER: usize = 40;
    if !bytes.starts_with(b"\x7fELF\x01\x01") || short(bytes, 46)? != HEADER {
        return None;
    }
    let (table, count) = (word(bytes, 32)?, short(bytes, 48)?);
    let end = table.checked_add(count * HEADER)?;
    let headers = bytes.get(table..end)?;
    let mut stop = 0;
    for section in headers.as_chunks::<HEADER>().0 {
        // One without contents only has a size in memory.
        if word(section, 4)? != 8 {
            stop = stop.max(word(section, 16)?.checked_add(word(section, 20)?)?);
        }
    }
    // Only aligned.
    (count != 0 && stop <= table && table - stop < 16).then_some(end)
}

fn short(bytes: &[u8], at: usize) -> Option<usize> {
    let bytes = bytes.get(at..at.checked_add(2)?)?;
    Some(usize::from(u16::from_le_bytes([bytes[0], bytes[1]])))
}

fn word(bytes: &[u8], at: usize) -> Option<usize> {
    let bytes = bytes.get(at..at.checked_add(4)?)?;
    usize::try_from(u32::from_le_bytes(bytes.try_into().ok()?)).ok()
}
