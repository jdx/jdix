//! Files that hold a ZIP archive beside something else, read as PKWARE's
//! published APPNOTE describes ZIP files: scripts followed by one that the
//! interpreter reads, such as Erlang's escripts and Python's zipapps, and
//! programs and libraries with one in their data.
//!
//! No checksum in the archive covers what is outside it, and a rewrite
//! keeps the file's length, so every offset stays right whether it counts
//! from the start of the file or of the archive.
//!
//! The one archive that changes itself is an unsigned [nuget] package with
//! store paths in stored texts.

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
    // Nothing is before the first byte.
    let nothing = |_, _: &mut [u8]| Err(std::io::ErrorKind::UnexpectedEof.into());
    // Another archive, before this one or in its comment, has checksums too.
    // Its headers alone show it, or its end record if they look like none.
    let only = headers(bytes).all(|at| archive.headers.binary_search(&at).is_ok())
        && super::end_records(bytes, 0, 0, nothing).all(|at| at.is_ok_and(|at| at == archive.end));
    (only && archive.is_sound(bytes, Inside::Everything)).then_some(archive.range)
}

/// A stored text in a [nuget] package, and where its CRC-32 is recorded.
pub(super) struct Text {
    data: Range<usize>,
    sums: [usize; 2],
}

/// The texts with store references in a NuGet package, such as the one with
/// the native compiler in .NET's SDK. `None` for any other file, and for a
/// package with a reference anywhere else, also in a deflated member or in UTF-16.
///
/// The package must be a whole file in which every byte is accounted for, and
/// must not be signed, as a signature covers all of it. NuGet records no
/// other hash of a package before it unpacks one.
pub(super) fn nuget(bytes: &[u8]) -> Option<Vec<Text>> {
    if !bytes.starts_with(b"PK\x03\x04") {
        return None;
    }
    let mut reference = paths::next_reference(bytes, 0)?;
    let archive = Archive::find(bytes)?;
    // The package's description is in its top folder.
    let is_package = |member: &Member| {
        let name = member.name.strip_suffix(b".nuspec");
        name.is_some_and(|name| !name.contains(&b'/'))
    };
    let is_signature = |member: &Member| {
        let name = member.name.rsplit(|b| b"/\\".contains(b)).next();
        name.is_some_and(|name| name.eq_ignore_ascii_case(b".signature.p7s"))
    };
    let members = &archive.members;
    if archive.range != (0..bytes.len())
        || !members.iter().any(is_package)
        || members.iter().any(is_signature)
        || !archive.members_are_sound(Inside::WideReferences)
        || has_wide_reference(bytes)
    {
        return None;
    }
    let mut texts: Vec<Text> = Vec::new();
    loop {
        let after = members.partition_point(|member| member.start <= reference.start);
        let member = &members[after.checked_sub(1)?];
        // Nothing follows the data of a stored member.
        let data = member.end - member.data.len()..member.end;
        if member.deflated || reference.start < data.start || reference.end > data.end {
            return None;
        }
        if texts.last().is_none_or(|text| text.data != data) {
            if member.data.contains(&0) || std::str::from_utf8(member.data).is_err() {
                return None;
            }
            texts.push(Text {
                data,
                sums: [member.start + 14, member.header + 16],
            });
        }
        let Some(next) = paths::next_reference(bytes, reference.end) else {
            return Some(texts);
        };
        reference = next;
    }
}

/// Rewrite the `texts` of a [nuget] package at the same length, and record
/// their CRC-32 again.
pub(super) fn rewrite(
    bytes: &mut [u8],
    texts: Vec<Text>,
    paths: &paths::Paths,
) -> std::io::Result<bool> {
    let mut changed = false;
    for text in texts {
        changed |= paths.rewrite(&mut bytes[text.data.clone()])?;
        let mut crc = Crc::new();
        crc.update(&bytes[text.data]);
        for at in text.sums {
            bytes[at..at + 4].copy_from_slice(&crc.sum().to_le_bytes());
        }
    }
    Ok(changed)
}

/// What a sound archive must not have inside.
#[derive(Clone, Copy, PartialEq)]
enum Inside {
    /// Store references in plain text, also in inflated members.
    References,
    /// Also none in UTF-16.
    WideReferences,
    /// Also no member that is an archive or compressed itself, where a
    /// reference would go unseen.
    Everything,
}

impl Inside {
    fn is_in(self, bytes: &[u8]) -> bool {
        paths::next_reference(bytes, 0).is_some()
            || self != Self::References && has_wide_reference(bytes)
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

/// Whether `contents` have a header of a member or the end of an archive.
pub(super) fn has_archive(contents: &[u8]) -> bool {
    headers(contents).next().is_some() || has_end_record(contents, 0)
}

/// Whether there is a store reference in UTF-16, of either byte order: from
/// the first slash to the last character, every other byte is zero in both.
pub(super) fn has_wide_reference(bytes: &[u8]) -> bool {
    memmem::find_iter(bytes, b"/\0n\0i\0x\0/\0s\0t\0o\0r\0e\0/").any(|at| {
        let wide = &bytes[at..bytes.len().min(at + 2 * REFERENCE)];
        let text: Vec<u8> = wide.iter().copied().step_by(2).collect();
        // In big-endian order, the byte after the last character is not its own.
        let between = &wide[..wide.len().min(2 * REFERENCE - 1)];
        between.iter().skip(1).step_by(2).all(|&byte| byte == 0)
            && paths::next_reference(&text, 0).is_some()
    })
}

/// Whether contents that start with `head` are an archive or compressed.
pub(super) fn is_packed(head: &[u8]) -> bool {
    let magic: [&[u8]; 19] = [
        b"\x1f\x8b",           // gzip
        b"\x1f\x9d",           // compress
        b"\xfd7zXZ\0",         // xz
        b"\x28\xb5\x2f\xfd",   // zstd
        b"BZh",                // bzip2
        b"\x04\x22\x4d\x18",   // LZ4
        b"\x02\x21\x4c\x18",   // LZ4, legacy
        b"7z\xbc\xaf\x27\x1c", // 7-Zip
        b"LZIP",               // lzip
        b"\x89LZO\0",          // lzop
        b"PK\x05\x06",         // a ZIP without members
        b"Rar!\x1a\x07",       // RAR
        b"!<arch>\n",          // ar
        b"!<thin>\n",          // ar, with its members elsewhere
        b"070701",             // cpio
        b"070702",             // cpio
        b"070707",             // cpio
        b"\xc7\x71",           // cpio
        b"hsqs",               // SquashFS
    ];
    // A frame to skip, before one of zstd or LZ4.
    let skipped = matches!(head, [0x50..=0x5f, 0x2a, 0x4d, 0x18, ..]);
    skipped
        || is_zlib(head)
        || is_lzma(head)
        || magic.iter().any(|magic| head.starts_with(magic))
        || head.get(257..262) == Some(b"ustar")
}

/// Whether contents that start with `head` are an LZMA file. Its header has no
/// magic number: a byte with the properties, the size of the dictionary and
/// that of the contents, or all ones if it isn't known. The compressed data
/// starts with a zero. Text has no zeros, and other data seldom fits.
fn is_lzma(head: &[u8]) -> bool {
    if head.starts_with(b"\x5d\0\0") {
        return true;
    }
    let Some((header, [0, ..])) = head.split_at_checked(13) else {
        return false;
    };
    // They are (pb * 5 + lp) * 9 + lc. liblzma has no lc + lp above 4, which
    // tells ELF files apart.
    let (literal, position) = (header[0] % 45 % 9, header[0] % 45 / 9);
    let contents = u64::from_le_bytes(header[5..].try_into().unwrap());
    header[0] < 9 * 5 * 5
        && literal + position <= 4
        // No sizes beyond 256 GiB.
        && (contents == u64::MAX || (1..1 << 38).contains(&contents))
}

/// Whether contents that start with `head` are a zlib stream, as RFC 1950
/// describes it. Its two header bytes can also start a text, such as `80` or
/// `x `. So unless they are the usual ones, for a window of 32 KiB without a
/// preset dictionary, the deflated data must not turn out to be damaged.
fn is_zlib(head: &[u8]) -> bool {
    /// How much is read and inflated at most.
    const LIMIT: usize = 64 << 10;
    const WINDOW: u16 = 32 << 10;
    let &[method, flags, ref rest @ ..] = head else {
        return false;
    };
    // Deflate, a window of at most 32 KiB and the header's check.
    if method & 0x8f != 8 || u16::from_be_bytes([method, flags]) % 31 != 0 {
        return false;
    }
    let preset = flags & 0x20 != 0;
    if method == 0x78 && !preset {
        return true;
    }
    // The checksum of a preset dictionary comes first.
    let rest = rest.get(if preset { 4 } else { 0 }..).unwrap_or_default();
    // At least two bytes and the checksum of the contents follow.
    if rest.len() < 6 {
        return false;
    }
    let rest = &rest[..rest.len().min(LIMIT)];
    let mut stream = Decompress::new(false);
    let mut output = vec![0; usize::from(WINDOW) + LIMIT];
    let mut start = 0;
    if preset {
        // The data may refer to the dictionary, which is unknown. A stored
        // block of the largest window's size stands for it.
        let mut block = vec![0];
        block.extend(WINDOW.to_le_bytes());
        block.extend((!WINDOW).to_le_bytes());
        block.resize(block.len() + usize::from(WINDOW), 0);
        let read = stream.decompress(&block, &mut output, FlushDecompress::None);
        start = stream.total_out() as usize;
        if read.is_err() || start != usize::from(WINDOW) {
            return true;
        }
    }
    let before = stream.total_in();
    match stream.decompress(rest, &mut output[start..], FlushDecompress::None) {
        Err(_) => false,
        // What came from the dictionary is wrong, so no checksum can tell.
        Ok(Status::StreamEnd) if preset => true,
        Ok(Status::StreamEnd) => {
            let contents = &output[start..stream.total_out() as usize];
            let checksum = rest[(stream.total_in() - before) as usize..].first_chunk();
            checksum.is_none_or(|&sum| u32::from_be_bytes(sum) == adler32(contents))
        }
        // No damage as far as it was read.
        Ok(_) => true,
    }
}

fn adler32(bytes: &[u8]) -> u32 {
    let (a, b) = bytes.iter().fold((1, 0), |(a, b), &byte| {
        let a = (a + u32::from(byte)) % 65521;
        (a, (b + a) % 65521)
    });
    b << 16 | a
}

pub(super) struct Archive<'a> {
    /// From the first member to the end of the comment.
    pub(super) range: Range<usize>,
    /// Every member in the order of its place in the file.
    pub(super) members: Vec<Member<'a>>,
    /// Where the central directory starts.
    pub(super) central: usize,
    /// Where the end record starts.
    pub(super) end: usize,
    /// Where each header of a member starts, sorted.
    headers: Vec<usize>,
}

pub(super) struct Member<'a> {
    /// The member's place in the file, from its local header to the end of its
    /// data or of the data descriptor after it.
    pub(super) start: usize,
    pub(super) end: usize,
    /// Where its header in the central directory starts.
    pub(super) header: usize,
    pub(super) name: &'a [u8],
    pub(super) data: &'a [u8],
    pub(super) deflated: bool,
    /// A data descriptor follows the data.
    pub(super) streamed: bool,
    pub(super) crc: u32,
    pub(super) size: u32,
}

const END: usize = 22;
const CENTRAL: usize = 46;
const LOCAL: usize = 30;
/// A data descriptor with its signature.
const DESCRIPTOR: usize = 16;
/// The flag of a member that a data descriptor follows.
const STREAMED: usize = 8;

/// How much of a name [headers] looks at.
const NAME: usize = 256;

/// The directory, a hash, its dash and one more byte are enough to tell a
/// reference.
const REFERENCE: usize = "/nix/store/".len() + 34;

impl<'a> Archive<'a> {
    /// Whether the archive is accounted for to its last byte and has no store
    /// reference, also not in inflated contents: members back to back from its
    /// start to the central directory, the same fields in both headers of each,
    /// and contents that match their size and CRC-32. ZIP64, encryption and
    /// methods other than stored and deflated are not read.
    ///
    /// A member written as a stream has zeros in its local header, and a data
    /// descriptor after it that repeats the CRC-32 and sizes of the directory.
    /// It must be deflated, which shows where the contents end, and the
    /// descriptor must have its optional signature and no sizes of ZIP64.
    fn is_sound(&self, bytes: &[u8], inside: Inside) -> bool {
        // Names, comments, extra fields and stored contents.
        !inside.is_in(&bytes[self.range.clone()]) && self.members_are_sound(inside)
    }

    /// The same without a look for references in what isn't inflated.
    fn members_are_sound(&self, inside: Inside) -> bool {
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

    /// Whether a name, comment or extra field of this archive, which is in
    /// `bytes`, has a header or the end of another one.
    pub(super) fn has_another(&self, bytes: &[u8]) -> bool {
        let mut local = self.members.iter().map(|member| {
            let descriptor = if member.streamed { DESCRIPTOR } else { 0 };
            member.start + LOCAL..member.end - descriptor - member.data.len()
        });
        let directory = &bytes[self.central..self.end];
        local.any(|place| has_archive(&bytes[place]))
            || headers(directory)
                .any(|at| self.headers.binary_search(&(self.central + at)).is_err())
            || has_end_record(directory, 0)
            || has_archive(&bytes[self.end + END..self.range.end])
    }

    /// The archive of the last end record.
    pub(super) fn find(bytes: &'a [u8]) -> Option<Self> {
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
            let streamed = short(fixed, 8) & STREAMED != 0;
            // Any other flag but the compression level and UTF-8 names changes
            // how the member is read.
            if !fixed.starts_with(b"PK\x01\x02")
                || name.is_empty()
                || short(fixed, 8) & !(0x0806 | STREAMED) != 0
                || !matches!((short(fixed, 10), streamed), (0, false) | (8, _))
                || short(fixed, 34) != 0
            {
                return None;
            }
            let start = base.checked_add(long(fixed, 42)?)?;
            let local = bytes.get(start..central)?;
            let header = local.get(..LOCAL)?;
            // Version, flags, method, time, CRC-32, sizes and the name's length.
            let mut expected = *fixed[6..30].first_chunk::<24>()?;
            if streamed {
                expected[10..22].fill(0);
            }
            if !header.starts_with(b"PK\x03\x04")
                || header[4..28] != expected
                || local.get(LOCAL..LOCAL + name.len())? != name
            {
                return None;
            }
            let from = LOCAL + name.len() + short(header, 28);
            let to = from.checked_add(long(fixed, 20)?)?;
            let mut stop = to;
            if streamed {
                stop = to.checked_add(DESCRIPTOR)?;
                let descriptor = local.get(to..stop)?;
                if !descriptor.starts_with(b"PK\x07\x08")
                    || descriptor[4..] != fixed[16..28]
                    || may_be_zip64(local.get(LOCAL + name.len()..from)?)
                {
                    return None;
                }
            }
            let at = end - records.len();
            headers.extend([start, at]);
            members.push(Member {
                start,
                end: start + stop,
                header: at,
                name,
                data: local.get(from..to)?,
                deflated: short(fixed, 10) == 8,
                streamed,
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

/// Whether the extra fields of a local header have one of ZIP64, after which
/// some readers expect longer sizes in the data descriptor, or can't be read.
fn may_be_zip64(mut extra: &[u8]) -> bool {
    while !extra.is_empty() {
        let Some((field, rest)) = extra.split_at_checked(4) else {
            return true;
        };
        let Some(rest) = rest.get(short(field, 2)..) else {
            return true;
        };
        if short(field, 0) == 1 {
            return true;
        }
        extra = rest;
    }
    false
}

fn short(bytes: &[u8], at: usize) -> usize {
    usize::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]))
}

pub(super) fn word(bytes: &[u8], at: usize) -> u32 {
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
