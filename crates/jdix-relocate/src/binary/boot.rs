//! Programs that start without an operating system or on DOS, as SYSLINUX has
//! them beside its Linux programs: UEFI images in the PE format, read as
//! Microsoft's published PE specification describes it, and DOS programs with
//! an MZ header that carry an ELF file to install.
//!
//! SYSLINUX's are linked by the same linker as Linux programs, so nixpkgs
//! gives them a loader and a `DT_RUNPATH` in the store, which nothing reads.
//! A rewrite keeps the length, and neither format has a checksum of the
//! contents if the fields for one are zero.

use super::zipapp::has_wide_reference;
use crate::paths::{Paths, name_byte, next_reference};
use memchr::memmem;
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
    if !bytes.starts_with(b"MZ") || has_wide_reference(bytes) {
        return Ok(None);
    }
    if is_uefi_with_strings(bytes) {
        return paths.rewrite(bytes).map(Some);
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

/// Whether this is an image for UEFI without a checksum or signature, in which
/// every store reference starts a string of a section that ends with a zero.
fn is_uefi_with_strings(bytes: &[u8]) -> bool {
    let Some(sections) = uefi_sections(bytes) else {
        return false;
    };
    let mut offset = 0;
    while let Some(found) = next_reference(bytes, offset) {
        offset = found.end;
        let Some(section) = (sections.iter()).find(|section| section.contains(&found.start)) else {
            return false;
        };
        let rest = &bytes[found.end.min(section.end)..section.end];
        let end = rest.iter().find(|&&byte| !name_byte(byte) && byte != b'/');
        if found.start == section.start || bytes[found.start - 1] != 0 || end != Some(&0) {
            return false;
        }
    }
    true
}

/// Where the sections of an image for UEFI are, if it has no checksum and no
/// signature.
fn uefi_sections(bytes: &[u8]) -> Option<Vec<Range<usize>>> {
    /// The signature and the COFF header.
    const COFF: usize = 24;
    const SECTION: usize = 40;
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
    let headers = start + table + SECTION * short(image, 6)?;
    (0..short(image, 6)?)
        .map(|n| {
            let section = image.get(table + n * SECTION..table + (n + 1) * SECTION)?;
            let (size, start) = (word(section, 16)?, word(section, 20)?);
            let end = start.checked_add(size)?;
            (size == 0 || start >= headers && end <= bytes.len()).then_some(start..end)
        })
        .collect()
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
    let mut programs: Vec<Range<usize>> = Vec::new();
    let mut offset = 0;
    while let Some(found) = next_reference(bytes, offset) {
        offset = found.end;
        if programs.last().is_some_and(|last| found.end <= last.end) {
            continue;
        }
        let start = memmem::rfind(&bytes[..found.start], b"\x7fELF")?;
        let end = start.checked_add(elf_len(&bytes[start..])?)?;
        if found.end > end
            || end > bytes.len()
            || programs.last().is_some_and(|last| start < last.end)
        {
            return None;
        }
        programs.push(start..end);
    }
    Some(programs)
}

/// The length of the little-endian 32-bit ELF file that `bytes` start with, if
/// its section headers are the last thing in it, where linkers put them.
fn elf_len(bytes: &[u8]) -> Option<usize> {
    const HEADER: usize = 40;
    if !bytes.starts_with(b"\x7fELF\x01\x01") || short(bytes, 46)? != HEADER {
        return None;
    }
    let (table, count) = (word(bytes, 32)?, short(bytes, 48)?);
    let end = table.checked_add(count * HEADER)?;
    let headers = bytes.get(table..end)?;
    let inside = headers.as_chunks::<HEADER>().0.iter().all(|section| {
        // One without contents only has a size in memory.
        let empty = word(section, 4) == Some(8);
        let stop = word(section, 16).zip(word(section, 20));
        empty || stop.is_some_and(|(start, size)| start.saturating_add(size) <= table)
    });
    (count != 0 && inside).then_some(end)
}

fn short(bytes: &[u8], at: usize) -> Option<usize> {
    let bytes = bytes.get(at..at.checked_add(2)?)?;
    Some(usize::from(u16::from_le_bytes([bytes[0], bytes[1]])))
}

fn word(bytes: &[u8], at: usize) -> Option<usize> {
    let bytes = bytes.get(at..at.checked_add(4)?)?;
    usize::try_from(u32::from_le_bytes(bytes.try_into().ok()?)).ok()
}
