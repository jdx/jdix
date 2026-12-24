//! Files that hold a ZIP archive beside something else, read as PKWARE's
//! published APPNOTE describes ZIP files: scripts followed by one that the
//! interpreter reads, such as Erlang's escripts and Python's zipapps, and
//! programs and libraries with one in their data.
//!
//! No checksum in the archive covers what is outside it, and a rewrite
//! keeps the file's length, so every offset stays right whether it counts
//! from the start of the file or of the archive.

use crate::{paths, tree::input_limit};
use flate2::{Crc, Decompress, FlushDecompress, Status};
use memchr::memmem;
use std::ops::Range;

/// The length of the script that a ZIP archive follows, if a store reference
/// occurs only there. `None` for any other file.
///
/// The archive must be [Archive::is_sound] and end the file.
pub(super) fn script(bytes: &[u8]) -> Option<usize> {
    if !bytes.starts_with(b"#!") {
        return None;
    }
    let archive = Archive::find(bytes)?;
    let start = archive.range.start;
    let script = &bytes[..start];
    // A reference can't run on past the line's end.
    if script.last() != Some(&b'\n') || script.contains(&0) || std::str::from_utf8(script).is_err()
    {
        return None;
    }
    (archive.range.end == bytes.len() && archive.is_sound(bytes, Inside::References))
        .then_some(start)
}

/// The only ZIP archive in an ELF image, if it is [Archive::is_sound] and
/// holds nothing that could hide a store reference ([Inside::Everything]). It
/// may be a resource in the image's data, or follow the image.
pub(super) fn in_elf(bytes: &[u8]) -> Option<Range<usize>> {
    if !bytes.starts_with(b"\x7fELF") {
        return None;
    }
    let archive = Archive::find(bytes)?;
    // Another archive, before this one or in its comment, has checksums too.
    // Its headers alone show it, or its end record if they look like none.
    let only = headers(bytes).all(|at| archive.headers.binary_search(&at).is_ok())
        && super::end_records(bytes).all(|at| at == archive.end);
    (only && archive.is_sound(bytes, Inside::Everything)).then_some(archive.range)
}

/// What a sound archive must not have inside.
#[derive(Clone, Copy, PartialEq)]
enum Inside {
    /// Store references in plain text, also in inflated members.
    References,
    /// Also none in UTF-16, and no member that is an archive or compressed
    /// itself, where a reference would go unseen.
    Everything,
}

impl Inside {
    fn is_in(self, bytes: &[u8]) -> bool {
        paths::next_reference(bytes, 0).is_some()
            || self == Self::Everything && has_wide_reference(bytes)
    }
}

/// Where a header of a ZIP member starts, in front of the member or in a
/// central directory. A program that reads ZIP files has the signatures too,
/// so the version and the name must also look like those of a member.
fn headers(bytes: &[u8]) -> impl Iterator<Item = usize> + '_ {
    memmem::find_iter(bytes, b"PK").filter(|&at| {
        let rest = &bytes[at..];
        let (fixed, version, len) = match rest.get(2..4) {
            Some([3, 4]) => (LOCAL, 4, 26),
            Some([1, 2]) => (CENTRAL, 6, 28),
            _ => return false,
        };
        let Some((header, name)) = rest.split_at_checked(fixed) else {
            return false;
        };
        let name = &name[..name.len().min(short(header, len)).min(NAME)];
        // APPNOTE has versions up to 6.3.
        header[version] <= 63 && !name.is_empty() && !name.contains(&0)
    })
}

/// Whether a ZIP archive with members ends in `bytes`, which start `before`
/// bytes into some contents. The central directory may be out of reach, so the
/// numbers in the end record must make sense instead.
fn has_end_record(bytes: &[u8], before: u64) -> bool {
    memmem::find_iter(bytes, b"PK\x05\x06").any(|at| {
        let Some(record) = bytes.get(at..at + END) else {
            return false;
        };
        let (count, size) = (short(record, 8), u64::from(word(record, 12)));
        // A ZIP64 locator, or this disk, the only one, with every member.
        at >= 20 && bytes[at - 20..].starts_with(b"PK\x06\x07")
            || record[4..8] == [0; 4]
                && count != 0
                && short(record, 10) == count
                && size >= (CENTRAL * count) as u64
                && size <= before + at as u64
    })
}

/// Whether there is a store reference in UTF-16, of either byte order: from
/// the first slash to the last character, every other byte is zero in both.
fn has_wide_reference(bytes: &[u8]) -> bool {
    memmem::find_iter(bytes, b"/\0n\0i\0x\0/\0s\0t\0o\0r\0e\0/").any(|at| {
        let wide = &bytes[at..bytes.len().min(at + 2 * REFERENCE)];
        let text: Vec<u8> = wide.iter().copied().step_by(2).collect();
        wide.iter().skip(1).step_by(2).all(|&byte| byte == 0)
            && paths::next_reference(&text, 0).is_some()
    })
}

/// Whether contents that start with `head` are an archive or compressed.
fn is_packed(head: &[u8]) -> bool {
    let magic: [&[u8]; 8] = [
        b"\x1f\x8b",           // gzip
        b"\xfd7zXZ\0",         // xz
        b"\x28\xb5\x2f\xfd",   // zstd
        b"BZh",                // bzip2
        b"\x04\x22\x4d\x18",   // LZ4
        b"7z\xbc\xaf\x27\x1c", // 7-Zip
        b"\x5d\0\0",           // LZMA
        b"PK\x05\x06",         // a ZIP without members
    ];
    // RFC 1950. `x^` is also text, but few files start with it.
    let zlib = matches!(head, [0x78, 0x01 | 0x5e | 0x9c | 0xda, ..]);
    zlib || magic.iter().any(|magic| head.starts_with(magic))
        || head.get(257..262) == Some(b"ustar")
}

struct Archive<'a> {
    /// From the first member to the end of the comment.
    range: Range<usize>,
    /// Every member in the order of its place in the file.
    members: Vec<Member<'a>>,
    /// Where the central directory starts.
    central: usize,
    /// Where the end record starts.
    end: usize,
    /// Where each header of a member starts, sorted.
    headers: Vec<usize>,
}

struct Member<'a> {
    /// The member's place in the file, including its local header.
    start: usize,
    end: usize,
    data: &'a [u8],
    deflated: bool,
    crc: u32,
    size: u32,
}

const END: usize = 22;
const CENTRAL: usize = 46;
const LOCAL: usize = 30;

/// How much of a name [headers] looks at.
const NAME: usize = 256;

/// The directory, a hash, its dash and one more byte are enough to tell a
/// reference.
const REFERENCE: usize = "/nix/store/".len() + 34;

impl<'a> Archive<'a> {
    /// Whether the archive is accounted for to its last byte and has no store
    /// reference, also not in inflated contents: members back to back from its
    /// start to the central directory, the same fields in both headers of each,
    /// and contents that match their size and CRC-32. ZIP64, encryption, data
    /// descriptors and methods other than stored and deflated are not read.
    fn is_sound(&self, bytes: &[u8], inside: Inside) -> bool {
        // Names, comments, extra fields and stored contents.
        if inside.is_in(&bytes[self.range.clone()]) {
            return false;
        }
        // Members that add up to more would take unbounded time to read.
        let mut left = input_limit();
        let mut at = self.range.start;
        for member in &self.members {
            let Some(rest) = left.checked_sub(u64::from(member.size)) else {
                return false;
            };
            left = rest;
            if member.start != at || !member.is_sound(inside) {
                return false;
            }
            at = member.end;
        }
        at == self.central
    }

    /// The archive of the last end record.
    fn find(bytes: &'a [u8]) -> Option<Self> {
        let tail = bytes.len().saturating_sub(END + usize::from(u16::MAX));
        let end = tail + memmem::rfind(&bytes[tail..], b"PK\x05\x06")?;
        let record = bytes.get(end..end + END)?;
        // Numbers of this disk and of the directory's first.
        if short(record, 4) != 0 || short(record, 6) != 0 {
            return None;
        }
        let count = short(record, 8);
        let stop = end + END + short(record, 20);
        if count == 0 || short(record, 10) != count || stop > bytes.len() {
            return None;
        }
        let central = end.checked_sub(long(record, 12)?)?;
        // Offsets count from here.
        let base = central.checked_sub(long(record, 16)?)?;
        let mut records = &bytes[central..end];
        let mut members = Vec::with_capacity(count);
        let mut headers = Vec::with_capacity(2 * count);
        for _ in 0..count {
            let fixed = records.get(..CENTRAL)?;
            let len = CENTRAL + short(fixed, 28) + short(fixed, 30) + short(fixed, 32);
            let name = records.get(CENTRAL..CENTRAL + short(fixed, 28))?;
            // Any flag but the compression level and UTF-8 names changes how the
            // member is read.
            if !fixed.starts_with(b"PK\x01\x02")
                || name.is_empty()
                || short(fixed, 8) & !0x0806 != 0
                || !matches!(short(fixed, 10), 0 | 8)
                || short(fixed, 34) != 0
            {
                return None;
            }
            let start = base.checked_add(long(fixed, 42)?)?;
            let local = bytes.get(start..central)?;
            let header = local.get(..LOCAL)?;
            // Version, flags, method, time, CRC-32, sizes and the name's length.
            if !header.starts_with(b"PK\x03\x04")
                || header[4..28] != fixed[6..30]
                || local.get(LOCAL..LOCAL + name.len())? != name
            {
                return None;
            }
            let from = LOCAL + name.len() + short(header, 28);
            let to = from.checked_add(long(fixed, 20)?)?;
            headers.extend([start, end - records.len()]);
            members.push(Member {
                start,
                end: start + to,
                data: local.get(from..to)?,
                deflated: short(fixed, 10) == 8,
                crc: word(fixed, 16),
                size: word(fixed, 24),
            });
            records = records.get(len..)?;
        }
        members.sort_unstable_by_key(|member| member.start);
        headers.sort_unstable();
        // Offsets count from the start of the file or of the archive.
        let first = members.first()?.start;
        (records.is_empty() && (base == 0 || base == first)).then_some(Self {
            range: first..stop,
            members,
            central,
            end,
            headers,
        })
    }
}

fn short(bytes: &[u8], at: usize) -> usize {
    usize::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]))
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// A size or an offset. All ones means that a ZIP64 record holds it.
fn long(bytes: &[u8], at: usize) -> Option<usize> {
    let value = word(bytes, at);
    (value != u32::MAX).then(|| usize::try_from(value).ok())?
}

impl Member<'_> {
    /// Whether the contents have the recorded size and CRC-32 and, once
    /// inflated, nothing of `inside`.
    fn is_sound(&self, inside: Inside) -> bool {
        let mut crc = Crc::new();
        if self.deflated {
            if self.inflate(&mut crc, inside).is_none() {
                return false;
            }
        } else {
            // The caller looked for references and headers.
            if inside == Inside::Everything && is_packed(self.data) {
                return false;
            }
            crc.update(self.data);
        }
        crc.sum() == self.crc && crc.amount() == self.size
    }

    /// Read the deflated contents in pieces. `None` if they are damaged, have
    /// something of `inside` or are longer than recorded, or if data follows
    /// them.
    fn inflate(&self, crc: &mut Crc, inside: Inside) -> Option<()> {
        // Enough from the piece before for a header or a reference in UTF-16
        // that ends in the next one.
        const KEPT: usize = CENTRAL + NAME;
        const _: () = assert!(KEPT >= 2 * REFERENCE);
        let mut stream = Decompress::new(false);
        let mut buffer = vec![0; KEPT + (64 << 10)];
        let mut kept = 0;
        loop {
            let (read, written) = (stream.total_in() as usize, stream.total_out());
            let status = stream
                .decompress(
                    &self.data[read..],
                    &mut buffer[kept..],
                    FlushDecompress::None,
                )
                .ok()?;
            let new = (stream.total_out() - written) as usize;
            let filled = kept + new;
            crc.update(&buffer[kept..filled]);
            let read_so_far = &buffer[..filled];
            let hides = inside == Inside::Everything
                && (written == 0 && is_packed(read_so_far)
                    || headers(read_so_far).next().is_some()
                    || has_end_record(read_so_far, stream.total_out() - filled as u64));
            if hides || inside.is_in(read_so_far) || stream.total_out() > u64::from(self.size) {
                return None;
            }
            if status == Status::StreamEnd {
                return (stream.total_in() == self.data.len() as u64).then_some(());
            }
            if new == 0 && stream.total_in() as usize == read {
                return None;
            }
            let keep = filled.min(KEPT);
            buffer.copy_within(filled - keep..filled, 0);
            kept = keep;
        }
    }
}
