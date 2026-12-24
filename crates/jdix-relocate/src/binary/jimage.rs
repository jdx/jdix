//! OpenJDK `jimage` (`lib/modules`) archive relocation.
//!
//! Format layout from the public JEP 220 description and black-box verification
//! against `jlink`/`jimage`:
//! - 28-byte fixed header of seven `u32` words in native endianness:
//!   `magic` (`0xCAFEDADA`), `version` (`major << 16 | minor`), `flags`,
//!   `resource_count`, `table_length`, `locations_size`, `strings_size`.
//! - Index section immediately following the header:
//!   `redirect` (`table_length * 4` bytes), `offsets` (`table_length * 4` bytes),
//!   `locations` (`locations_size` bytes), `strings` (`strings_size` bytes).
//! - Resource payload section from `index_end` through EOF.
//!
//! Each non-zero entry in `offsets` points into `locations`, where an entry is a
//! sequence of `(kind << 3) | (len - 1)` attribute headers followed by `len`
//! (1..=8) big-endian value bytes, terminated by a `0x00` (`END`) byte.
//!
//! Equal-width in-place store-path rewriting is safe only inside verified
//! uncompressed (`COMPRESSED == 0`) resource payloads. Any store reference in
//! the index section, outside a verified uncompressed resource, inside a nested
//! checksummed archive, or in an image containing compressed resources fails
//! closed.

use crate::{
    invalid,
    paths::{self, Paths},
    unsupported,
};
use std::io;

const MAGIC: u32 = 0xCAFE_DADA;
const MAGIC_LE: [u8; 4] = MAGIC.to_le_bytes();
const MAGIC_BE: [u8; 4] = MAGIC.to_be_bytes();
const HEADER_LEN: usize = 28;

// Location attribute kinds (high 5 bits of the attribute header byte).
const ATTR_END: u8 = 0;
const ATTR_MODULE: u8 = 1;
const ATTR_PARENT: u8 = 2;
const ATTR_BASE: u8 = 3;
const ATTR_EXTENSION: u8 = 4;
const ATTR_OFFSET: u8 = 5;
const ATTR_COMPRESSED: u8 = 6;
const ATTR_UNCOMPRESSED: u8 = 7;
const ATTR_PREVIEW_FLAGS: u8 = 8;

#[derive(Clone, Copy)]
enum Endian {
    Little,
    Big,
}

impl Endian {
    fn read_u32(self, bytes: &[u8]) -> u32 {
        let raw: [u8; 4] = bytes.try_into().expect("4-byte u32 slice");
        match self {
            Self::Little => u32::from_le_bytes(raw),
            Self::Big => u32::from_be_bytes(raw),
        }
    }
}

struct Header {
    endian: Endian,
    table_length: usize,
    offsets_start: usize,
    locations_start: usize,
    strings_start: usize,
    strings_size: u32,
    index_end: usize,
}

/// Whether `bytes` begins with the OpenJDK `jimage` magic (`0xCAFEDADA` in
/// little- or big-endian byte order).
pub(crate) fn is_jimage(bytes: &[u8]) -> bool {
    bytes.starts_with(&MAGIC_LE) || bytes.starts_with(&MAGIC_BE)
}

/// Validate an OpenJDK `jimage` archive and rewrite store references inside
/// verified uncompressed resource payloads. Returns `true` if any byte changed.
pub(crate) fn rewrite(bytes: &mut [u8], paths: &Paths) -> io::Result<bool> {
    let Some(first) = paths::next_reference(bytes, 0) else {
        return Ok(false);
    };
    let header = parse_header(bytes)?;
    if first.start < header.index_end {
        return Err(unsupported(
            "store reference in OpenJDK jimage index section",
        ));
    }
    let ranges = parse_resource_ranges(bytes, &header)?;

    let mut matched = Vec::new();
    let mut cursor = first.start;
    while let Some(reference) = paths::next_reference(bytes, cursor) {
        let pos = ranges.partition_point(|&(start, _)| start <= reference.start);
        if pos == 0 {
            return Err(invalid(
                "store reference outside OpenJDK jimage resource payload",
            ));
        }
        let idx = pos - 1;
        let (_, end) = ranges[idx];
        if reference.end > end {
            return Err(invalid(
                "store reference outside OpenJDK jimage resource payload",
            ));
        }
        if matched.last() != Some(&idx) {
            matched.push(idx);
        }
        cursor = reference.end;
    }

    for &idx in &matched {
        let (start, end) = ranges[idx];
        if let Some(kind) = super::archive_in(&bytes[start..end])? {
            return Err(super::stale_archive(kind));
        }
    }

    let mut changed = false;
    for &idx in &matched {
        let (start, end) = ranges[idx];
        changed |= paths.rewrite(&mut bytes[start..end])?;
    }
    Ok(changed)
}

fn parse_header(bytes: &[u8]) -> io::Result<Header> {
    if bytes.len() < HEADER_LEN {
        return Err(invalid("truncated OpenJDK jimage header"));
    }
    let endian = if bytes.starts_with(&MAGIC_LE) {
        Endian::Little
    } else if bytes.starts_with(&MAGIC_BE) {
        Endian::Big
    } else {
        return Err(invalid("invalid OpenJDK jimage magic"));
    };

    let version = endian.read_u32(&bytes[4..8]);
    let major = version >> 16;
    let minor = version & 0xffff;
    if !matches!((major, minor), (1, 0 | 1)) {
        return Err(unsupported(format!(
            "OpenJDK jimage version {major}.{minor}"
        )));
    }
    let flags = endian.read_u32(&bytes[8..12]);
    if flags != 0 {
        return Err(unsupported(format!("OpenJDK jimage flags {flags:#x}")));
    }
    let resource_count = endian.read_u32(&bytes[12..16]);
    let table_length = endian.read_u32(&bytes[16..20]);
    if resource_count > table_length {
        return Err(invalid(
            "OpenJDK jimage resource count exceeds table length",
        ));
    }
    let locations_size = endian.read_u32(&bytes[20..24]);
    let strings_size = endian.read_u32(&bytes[24..28]);

    let table_length_usize = usize::try_from(table_length)
        .map_err(|_| invalid("OpenJDK jimage table length overflow"))?;
    let locations_size_usize = usize::try_from(locations_size)
        .map_err(|_| invalid("OpenJDK jimage locations size overflow"))?;
    let strings_size_usize = usize::try_from(strings_size)
        .map_err(|_| invalid("OpenJDK jimage strings size overflow"))?;

    let table_bytes = table_length_usize
        .checked_mul(4)
        .ok_or_else(|| invalid("OpenJDK jimage index section overflow"))?;
    let offsets_start = HEADER_LEN
        .checked_add(table_bytes)
        .ok_or_else(|| invalid("OpenJDK jimage index section overflow"))?;
    let locations_start = offsets_start
        .checked_add(table_bytes)
        .ok_or_else(|| invalid("OpenJDK jimage index section overflow"))?;
    let strings_start = locations_start
        .checked_add(locations_size_usize)
        .ok_or_else(|| invalid("OpenJDK jimage index section overflow"))?;
    let index_end = strings_start
        .checked_add(strings_size_usize)
        .ok_or_else(|| invalid("OpenJDK jimage index section overflow"))?;

    if index_end > bytes.len() {
        return Err(invalid("OpenJDK jimage index section out of bounds"));
    }

    Ok(Header {
        endian,
        table_length: table_length_usize,
        offsets_start,
        locations_start,
        strings_start,
        strings_size,
        index_end,
    })
}

fn parse_resource_ranges(bytes: &[u8], header: &Header) -> io::Result<Vec<(usize, usize)>> {
    let offsets = &bytes[header.offsets_start..header.locations_start];
    let locations = &bytes[header.locations_start..header.strings_start];
    let payload_len = (bytes.len() - header.index_end) as u64;
    let mut ranges = Vec::with_capacity(header.table_length);
    // Entries can share a location, or the end of one, which each of them
    // reads. Those that `jlink` writes each have their own.
    let mut unread = bytes.len();

    for chunk in offsets.as_chunks::<4>().0 {
        let loc_off = header.endian.read_u32(chunk);
        if loc_off == 0 {
            continue;
        }
        let mut pos = usize::try_from(loc_off)
            .map_err(|_| invalid("OpenJDK jimage location offset overflow"))?;
        if pos >= locations.len() {
            return Err(invalid("OpenJDK jimage location offset out of bounds"));
        }
        let location = pos;

        let mut offset = 0u64;
        let mut compressed = 0u64;
        let mut uncompressed = 0u64;

        loop {
            let tag = *locations
                .get(pos)
                .ok_or_else(|| invalid("unterminated OpenJDK jimage location entry"))?;
            pos += 1;
            let kind = tag >> 3;
            if kind == ATTR_END {
                if tag != 0 {
                    return Err(invalid("malformed OpenJDK jimage END attribute"));
                }
                break;
            }
            let value_len = usize::from(tag & 0x07) + 1;
            let raw = locations
                .get(pos..pos + value_len)
                .ok_or_else(|| invalid("truncated OpenJDK jimage location attribute"))?;
            pos += value_len;

            let mut value = 0u64;
            for &b in raw {
                value = (value << 8) | u64::from(b);
            }

            match kind {
                ATTR_MODULE | ATTR_PARENT | ATTR_BASE | ATTR_EXTENSION => {
                    if value >= u64::from(header.strings_size) {
                        return Err(invalid("OpenJDK jimage string offset out of bounds"));
                    }
                }
                ATTR_OFFSET => offset = value,
                ATTR_COMPRESSED => compressed = value,
                ATTR_UNCOMPRESSED => uncompressed = value,
                ATTR_PREVIEW_FLAGS => {}
                _ => {
                    return Err(unsupported(format!(
                        "OpenJDK jimage location attribute kind {kind}"
                    )));
                }
            }
        }
        unread = unread
            .checked_sub(pos - location)
            .ok_or_else(|| unsupported("OpenJDK jimage entries share too much data"))?;

        if compressed != 0 {
            return Err(unsupported("compressed resource in OpenJDK jimage"));
        }
        if uncompressed == 0 {
            if offset > payload_len {
                return Err(invalid("OpenJDK jimage resource payload out of bounds"));
            }
            continue;
        }

        let rel_start = usize::try_from(offset)
            .map_err(|_| invalid("OpenJDK jimage resource offset overflow"))?;
        let size = usize::try_from(uncompressed)
            .map_err(|_| invalid("OpenJDK jimage resource size overflow"))?;
        let start = header
            .index_end
            .checked_add(rel_start)
            .ok_or_else(|| invalid("OpenJDK jimage resource payload out of bounds"))?;
        let end = start
            .checked_add(size)
            .ok_or_else(|| invalid("OpenJDK jimage resource payload out of bounds"))?;
        if end > bytes.len() {
            return Err(invalid("OpenJDK jimage resource payload out of bounds"));
        }
        ranges.push((start, end));
    }

    ranges.sort_unstable();
    ranges.dedup();
    for pair in ranges.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(invalid("overlapping OpenJDK jimage resources"));
        }
    }
    Ok(ranges)
}
