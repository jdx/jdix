//! BSD static libraries produced by Apple's toolchain. Offsets in the
//! archive index and member relocation records must remain valid. Validate
//! every change against the original bytes before mapping a single path.
use crate::paths::{Paths, next_reference};
use crate::unsupported;
use object::read::macho::MachHeader;
use object::{LittleEndian as LE, macho, pod};
use std::io;
use std::ops::Range;

pub(super) fn rewrite(bytes: &mut [u8], paths: &Paths) -> io::Result<bool> {
    let Some(first) = next_reference(bytes, 0) else {
        return Ok(false);
    };
    check(bytes, first).ok_or_else(|| {
        unsupported("unsupported static archive or store reference outside object C strings")
    })?;
    paths.rewrite(bytes)
}

fn decimal(field: &[u8]) -> Option<usize> {
    let digits = std::str::from_utf8(field).ok()?.trim_end_matches(' ');
    digits.bytes().all(|b| b.is_ascii_digit()).then_some(())?;
    digits.parse().ok()
}

// Accept only regular, eight-byte-aligned BSD members with inline names.
// Never follow thin members or interpret GNU name-table offsets.
fn check(bytes: &[u8], mut reference: Range<usize>) -> Option<()> {
    let mut rest = bytes.strip_prefix(b"!<arch>\n")?;
    let mut first = true;
    while !rest.is_empty() {
        let (header, body) = rest.split_at_checked(60)?;
        (header[58..] == *b"`\n").then_some(())?;
        let name_len = decimal(header[..16].strip_prefix(b"#1/")?)?;
        let (member, tail) = body.split_at_checked(decimal(&header[48..58])?)?;
        let (name, object) = member.split_at_checked(name_len)?;
        let (name, padding) =
            name.split_at(name.iter().position(|&b| b == 0).unwrap_or(name.len()));
        if padding.iter().any(|&b| b != 0) || name.contains(&b'/') {
            return None;
        }
        let end = bytes.len() - tail.len();
        let base = end - object.len();
        if !base.is_multiple_of(8) || !end.is_multiple_of(8) || name.is_empty() {
            return None;
        }
        if first && matches!(name, b"__.SYMDEF" | b"__.SYMDEF SORTED") {
            (reference.start >= end).then_some(())?;
        } else {
            let header = macho::MachHeader64::<LE>::parse(object, 0).ok()?;
            if !name.ends_with(b".o")
                || !header.is_little_endian()
                || header.cputype(LE) != macho::CPU_TYPE_ARM64
                || header.filetype(LE) != macho::MH_OBJECT
            {
                return None;
            }
            if reference.start < end {
                let strings = cstrings(header, object)?;
                while reference.start < end {
                    if reference.start < base + strings.start || reference.end > base + strings.end
                    {
                        return None;
                    }
                    reference =
                        next_reference(bytes, reference.end).unwrap_or(bytes.len()..bytes.len());
                }
            }
        }
        first = false;
        rest = tail;
    }
    Some(())
}

// Require a single, unnamed object segment followed only by metadata whose
// file ranges are outside the segment. In particular, never edit a signed
// member, an executable, or a section overlapping another section's data.
fn cstrings(header: &macho::MachHeader64<LE>, object: &[u8]) -> Option<Range<usize>> {
    let mut commands = header.load_commands(LE, object, 0).ok()?;
    let first = commands.next().ok()??;
    let (segment, data) = first.segment_64().ok()??;
    let sections = pod::slice_from_all_bytes::<macho::Section64<LE>>(data).ok()?;
    let start = size_of_val(header) + header.sizeofcmds(LE) as usize;
    let end = start.checked_add(usize::try_from(segment.filesize.get(LE)).ok()?)?;
    if segment.segname != [0; 16]
        || segment.filesize.get(LE) > segment.vmsize.get(LE)
        || segment.flags.get(LE).0 != 0
        || segment.vmaddr.get(LE) != 0
        || segment.fileoff.get(LE) != start as u64
        || end > object.len()
        || sections.len() != segment.nsects.get(LE) as usize
        || sections.len() > 255
    {
        return None;
    }
    let outside = |offset: u32, len: u64| {
        (len == 0 || (offset as usize >= end && u64::from(offset) + len <= object.len() as u64))
            .then_some(())
    };
    let mut previous = start;
    // Zero-fill entries may be interleaved with ordinary sections in the
    // table. Their virtual ranges follow the entire file-backed segment.
    let mut zero_fill_end = segment.filesize.get(LE);
    let mut strings = None;
    for section in sections {
        let offset = section.offset.get(LE) as usize;
        let relocations = section.nreloc.get(LE);
        let cstring = &section.sectname == b"__cstring\0\0\0\0\0\0\0";
        if matches!(
            section.flags.get(LE).typ(),
            macho::S_ZEROFILL | macho::S_THREAD_LOCAL_ZEROFILL
        ) {
            let addr = section.addr.get(LE);
            if cstring || offset != 0 || relocations != 0 || addr < zero_fill_end {
                return None;
            }
            zero_fill_end = addr.checked_add(section.size.get(LE))?;
            (zero_fill_end <= segment.vmsize.get(LE)).then_some(())?;
            continue;
        }
        let limit = offset.checked_add(usize::try_from(section.size.get(LE)).ok()?)?;
        if offset < previous || limit > end || section.addr.get(LE) != (offset - start) as u64 {
            return None;
        }
        previous = limit;
        outside(section.reloff.get(LE), u64::from(relocations) * 8)?;
        if cstring {
            if strings.is_some()
                || &section.segname != b"__TEXT\0\0\0\0\0\0\0\0\0\0"
                || section.flags.get(LE) != macho::S_CSTRING_LITERALS.to_flags()
                || relocations != 0
                || object[offset..limit].last() != Some(&0)
            {
                return None;
            }
            strings = Some(offset..limit);
        }
    }
    let mut used = first.cmdsize();
    while let Some(command) = commands.next().ok()? {
        used = used.checked_add(command.cmdsize())?;
        match (command.cmd(), command.cmdsize()) {
            (macho::LC_BUILD_VERSION, 24) if command.raw_data()[20..] == [0; 4] => {}
            (macho::LC_LINKER_OPTIMIZATION_HINT, 16) => {
                let hint = command.data::<macho::LinkeditDataCommand<LE>>().ok()?;
                outside(hint.dataoff.get(LE), hint.datasize.get(LE).into())?;
            }
            (macho::LC_SYMTAB, 24) => {
                let sym = command.symtab().ok()??;
                outside(sym.symoff.get(LE), u64::from(sym.nsyms.get(LE)) * 16)?;
                outside(sym.stroff.get(LE), sym.strsize.get(LE).into())?;
            }
            // Only symbol indices and counts. No auxiliary tables.
            (macho::LC_DYSYMTAB, 80) if command.raw_data()[32..] == [0; 48] => {}
            _ => return None,
        }
    }
    (used == header.sizeofcmds(LE)).then_some(())?;
    strings
}
