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
    (archive.range.end == bytes.len() && archive.is_sound(bytes)).then_some(start)
}

/// The last ZIP archive in an ELF image, if it is [Archive::is_sound]. It may
/// be a resource in the image's data, or follow the image.
pub(super) fn in_elf(bytes: &[u8]) -> Option<Range<usize>> {
    if !bytes.starts_with(b"\x7fELF") {
        return None;
    }
    let archive = Archive::find(bytes)?;
    archive.is_sound(bytes).then_some(archive.range)
}

struct Archive<'a> {
    /// From the first member to the end of the comment.
    range: Range<usize>,
    /// Every member in the order of its place in the file.
    members: Vec<Member<'a>>,
    /// Where the central directory starts.
    central: usize,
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

impl<'a> Archive<'a> {
    /// Whether the archive is accounted for to its last byte and has no store
    /// reference, also not in inflated contents: members back to back from its
    /// start to the central directory, the same fields in both headers of each,
    /// and contents that match their size and CRC-32. ZIP64, encryption, data
    /// descriptors and methods other than stored and deflated are not read.
    fn is_sound(&self, bytes: &[u8]) -> bool {
        // Names, comments, extra fields and stored contents.
        if paths::next_reference(&bytes[self.range.clone()], 0).is_some() {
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
            if member.start != at || !member.is_sound() {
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
        // Offsets count from the start of the file or of the archive.
        let first = members.first()?.start;
        (records.is_empty() && (base == 0 || base == first)).then_some(Self {
            range: first..stop,
            members,
            central,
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
    /// inflated, no store reference.
    fn is_sound(&self) -> bool {
        let mut crc = Crc::new();
        if self.deflated {
            if self.inflate(&mut crc).is_none() {
                return false;
            }
        } else {
            crc.update(self.data);
        }
        crc.sum() == self.crc && crc.amount() == self.size
    }

    /// Read the deflated contents in pieces. `None` if they are damaged, have
    /// a reference or are longer than recorded, or if data follows them.
    fn inflate(&self, crc: &mut Crc) -> Option<()> {
        // The directory, a hash, its dash and one more byte are enough to
        // tell a reference, so one less is kept from the piece before.
        const KEPT: usize = "/nix/store/".len() + 33;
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
            if paths::next_reference(&buffer[..filled], 0).is_some()
                || stream.total_out() > u64::from(self.size)
            {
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
