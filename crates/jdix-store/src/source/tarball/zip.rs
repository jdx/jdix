//! ZIP archives, as nixpkgs' `fetchzip` unpacks them with Info-ZIP's `unzip`.
//! The layout follows PKWARE's published APPNOTE. The mapping to files was
//! measured by running nixpkgs' `unzip -qq` on synthetic archives. Anything
//! it warns about fails there too, because its exit status is then nonzero.

use super::{MAX_PATH, Node, TarballLimits, TarballNar, Tree, components, invalid};
use flate2::{CrcReader, Decompress, FlushDecompress, Status};
use std::collections::BTreeMap;
use std::io::{self, Read};

/// Unpack a ZIP archive the way nixpkgs' `fetchzip` does and serialize it as
/// a NAR. Return it only if its SHA-256 matches the pinned SRI `nar_hash`.
/// The root, limits, duplicates and paths are handled as in
/// [super::nar_from_tarball]. ZIP times have no zone, so
/// [TarballNar::last_modified] is 0.
///
/// Unix entries keep their owner-executable bit and symlinks. Entries written
/// by a DOS or Windows tool are plain files and directories. Stored and
/// deflated contents are read, and their sizes and CRC-32 are checked.
/// Encryption, other methods, split archives and names that `unzip` would
/// change fail with [io::ErrorKind::Unsupported]. Such names have an empty or
/// "." component, a control character, a `;` at the end with or without a version
/// number, a backslash but no slash, or non-ASCII bytes that `unzip` would not
/// read as UTF-8. Absolute paths, ".." components, NUL bytes and overlong
/// names are invalid in every source archive and fail with
/// [io::ErrorKind::InvalidData] instead. Local and central headers that
/// disagree, overlapping entries and data after the end record are rejected
/// too, overlaps before anything is unpacked. Bound the compressed transfer
/// separately.
pub fn nar_from_zip(
    archive: &[u8],
    nar_hash: &str,
    limits: TarballLimits,
) -> io::Result<TarballNar> {
    let (nar, top_level, last_modified) = unpack(archive, limits)?;
    Ok(TarballNar {
        archive: limits.verify_nar(nar, nar_hash)?,
        top_level,
        last_modified,
    })
}

fn unpack(archive: &[u8], limits: TarballLimits) -> io::Result<(Vec<u8>, usize, u64)> {
    read(archive, limits)?.finish()
}

pub(super) fn read(archive: &[u8], limits: TarballLimits) -> io::Result<Tree> {
    let mut tree = Tree::new(limits);
    let Directory {
        contents,
        mut records,
        entries,
    } = Directory::find(archive)?;
    if entries == 0 {
        return Err(invalid("empty ZIP archive"));
    }
    if entries > tree.limits.entries {
        return Err(invalid("source archive exceeds entry limit"));
    }
    let mut listed = Vec::new();
    for _ in 0..entries {
        listed.push(Entry::read(&mut records)?);
    }
    if !records.0.is_empty() {
        return Err(malformed());
    }
    locate(&mut listed, contents)?;
    let mut work = Work {
        compressed: contents.len(),
        unpacked: tree.limits.nar_bytes,
    };
    for entry in listed {
        entry.unpack(&mut tree, &mut work)?;
    }
    Ok(tree)
}

// Find the data of all entries before any is unpacked. Entries that share
// bytes would let a small archive cause any amount of work. In the order of
// their places, an overlap shows before the shared bytes are read again, so
// this also reads each local header once.
fn locate<'a>(entries: &mut [Entry<'a>], contents: &'a [u8]) -> io::Result<()> {
    let mut placed: Vec<_> = entries.iter_mut().collect();
    placed.sort_unstable_by_key(|entry| entry.offset);
    let mut end = 0;
    for entry in placed {
        if entry.offset < end {
            return Err(invalid("overlapping ZIP entries"));
        }
        end = entry.locate(contents)?;
    }
    Ok(())
}

/// The bytes that unpacking the remaining entries may still take in and put
/// out. Counted from what is really read, whatever the headers declare.
struct Work {
    compressed: usize,
    unpacked: usize,
}

impl Work {
    fn charge(&mut self, compressed: usize, unpacked: usize) -> io::Result<()> {
        let left = |budget: usize, used| {
            budget
                .checked_sub(used)
                .ok_or_else(|| invalid("ZIP contents exceed size limit"))
        };
        self.compressed = left(self.compressed, compressed)?;
        self.unpacked = left(self.unpacked, unpacked)?;
        Ok(())
    }
}

fn malformed() -> io::Error {
    invalid("malformed ZIP archive")
}

fn unsupported(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, reason)
}

/// Little-endian fields read from the front of a slice.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn at(bytes: &'a [u8], start: usize) -> io::Result<Self> {
        bytes.get(start..).map(Self).ok_or_else(malformed)
    }

    fn take(&mut self, len: usize) -> io::Result<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(len).ok_or_else(malformed)?;
        self.0 = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| malformed())
    }

    fn u16(&mut self) -> io::Result<u16> {
        self.array().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> io::Result<u32> {
        self.array().map(u32::from_le_bytes)
    }

    // Lengths and offsets of two, four and eight bytes.
    fn short(&mut self) -> io::Result<usize> {
        self.u16().map(usize::from)
    }

    fn long(&mut self) -> io::Result<usize> {
        self.u32()?.try_into().map_err(|_| malformed())
    }

    fn wide(&mut self) -> io::Result<usize> {
        u64::from_le_bytes(self.array()?)
            .try_into()
            .map_err(|_| malformed())
    }

    fn signature(&mut self, expected: &[u8; 4]) -> io::Result<()> {
        if self.take(4)? != expected {
            return Err(malformed());
        }
        Ok(())
    }
}

struct Directory<'a> {
    /// Everything before the central directory.
    contents: &'a [u8],
    records: Fields<'a>,
    entries: usize,
}

impl<'a> Directory<'a> {
    // Find the end record. Its comment must reach the end of the download.
    // Like unzip, take the last signature with room for a whole record after
    // it, so a comment may end in one.
    fn find(archive: &'a [u8]) -> io::Result<Self> {
        const END: usize = 22;
        const LOCATOR: usize = 20;
        // The rest of a version 1 ZIP64 record after its size field.
        const WIDE_END: usize = 44;
        let split = || unsupported("split ZIP archives are unsupported");
        let tail = archive.len().saturating_sub(END + usize::from(u16::MAX));
        let end = archive[tail..]
            .windows(END)
            .rposition(|record| record.starts_with(b"PK\x05\x06"))
            .ok_or_else(malformed)?
            + tail;
        let mut fields = Fields::at(archive, end + 4)?;
        let disks = fields.u32()?;
        let here = fields.short()?;
        let mut entries = fields.short()?;
        let mut len = fields.long()?;
        let mut start = fields.long()?;
        let comment = fields.short()?;
        if disks != 0 || here != entries {
            return Err(split());
        }
        if fields.0.len() != comment {
            return Err(malformed());
        }
        let mut stop = end;
        // More than 65,534 entries need a ZIP64 record, as from `git archive`.
        if let Some(at) = end.checked_sub(LOCATOR)
            && archive[at..].starts_with(b"PK\x06\x07")
        {
            let mut locator = Fields::at(archive, at + 4)?;
            let disk = locator.u32()?;
            stop = locator.wide()?;
            if disk != 0 || locator.u32()? != 1 {
                return Err(split());
            }
            let mut record = Fields::at(&archive[..at], stop)?;
            record.signature(b"PK\x06\x06")?;
            if record.wide()? != WIDE_END || record.0.len() != WIDE_END {
                return Err(malformed());
            }
            record.take(4)?;
            let disks = (record.u32()?, record.u32()?);
            let here = record.wide()?;
            let wide = [record.wide()?, record.wide()?, record.wide()?];
            if disks != (0, 0) || here != wide[0] {
                return Err(split());
            }
            // The short record repeats each value or has all its bits set.
            let agrees = |short, max, wide| short == wide || short == max;
            if !agrees(entries, 0xffff, wide[0])
                || !agrees(len, 0xffff_ffff, wide[1])
                || !agrees(start, 0xffff_ffff, wide[2])
            {
                return Err(malformed());
            }
            [entries, len, start] = wide;
        }
        if start.checked_add(len) != Some(stop) {
            return Err(malformed());
        }
        Ok(Self {
            contents: &archive[..start],
            records: Fields(&archive[start..stop]),
            entries,
        })
    }
}

/// The systems that can write external attributes.
const FAT: u8 = 0;
const UNIX: u8 = 3;

const STORED: u16 = 0;
const DEFLATED: u16 = 8;
const ENCRYPTED: u16 = 1;
/// Sizes and the CRC follow the data instead of preceding it.
const DESCRIPTOR: u16 = 1 << 3;
/// The name is UTF-8.
const UTF8: u16 = 1 << 11;
/// Compression level hints.
const LEVEL: u16 = 0b110;
/// ZIP 4.5, the newest that `unzip` reads.
const NEWEST: u16 = 45;

/// The fields that a local header repeats from the central directory.
#[derive(PartialEq)]
struct Shared<'a> {
    flags: u16,
    method: u16,
    name: &'a [u8],
}

struct Entry<'a> {
    shared: Shared<'a>,
    /// The system that wrote the external attributes.
    host: u8,
    external: u32,
    crc: u32,
    compressed: usize,
    size: usize,
    offset: usize,
    /// Whether both headers have extra fields.
    extra: bool,
    /// The compressed contents, empty until [Entry::locate] finds them.
    data: &'a [u8],
}

impl<'a> Entry<'a> {
    fn read(fields: &mut Fields<'a>) -> io::Result<Self> {
        fields.signature(b"PK\x01\x02")?;
        let [_, host] = fields.array()?;
        let needed = fields.u16()?;
        let flags = fields.u16()?;
        let method = fields.u16()?;
        fields.take(4)?;
        let crc = fields.u32()?;
        let compressed = fields.long()?;
        let size = fields.long()?;
        let name = fields.short()?;
        let extra_len = fields.short()?;
        let comment = fields.short()?;
        let disk = fields.u16()?;
        fields.take(2)?;
        let external = fields.u32()?;
        let offset = fields.long()?;
        let name = fields.take(name)?;
        let extra = fields.take(extra_len)?;
        check_extra(Fields(extra))?;
        fields.take(comment)?;
        if disk != 0 {
            return Err(unsupported("split ZIP archives are unsupported"));
        }
        if flags & ENCRYPTED != 0 {
            return Err(unsupported("encrypted ZIP entries are unsupported"));
        }
        if needed > NEWEST
            || flags & !(LEVEL | DESCRIPTOR | UTF8) != 0
            || !matches!(method, STORED | DEFLATED)
        {
            return Err(unsupported("unsupported ZIP version, flag or method"));
        }
        Ok(Self {
            shared: Shared {
                flags,
                method,
                name,
            },
            host,
            external,
            crc,
            compressed,
            size,
            offset,
            extra: !extra.is_empty(),
            data: &[],
        })
    }

    // Check the local header and find the data after it. Return where the
    // entry ends, including a data descriptor.
    fn locate(&mut self, contents: &'a [u8]) -> io::Result<usize> {
        let inconsistent = || invalid("inconsistent ZIP headers");
        let mut fields = Fields::at(contents, self.offset)?;
        fields.signature(b"PK\x03\x04")?;
        fields.take(2)?;
        let flags = fields.u16()?;
        let method = fields.u16()?;
        fields.take(4)?;
        let sizes = (fields.u32()?, fields.long()?, fields.long()?);
        let name = fields.short()?;
        let extra_len = fields.short()?;
        let name = fields.take(name)?;
        let extra = fields.take(extra_len)?;
        check_extra(Fields(extra))?;
        self.extra &= !extra.is_empty();
        let shared = Shared {
            flags,
            method,
            name,
        };
        let expected = (self.crc, self.compressed, self.size);
        let deferred = flags & DESCRIPTOR != 0;
        if shared != self.shared || sizes != expected && !(deferred && sizes == (0, 0, 0)) {
            return Err(inconsistent());
        }
        self.data = fields.take(self.compressed)?;
        if deferred {
            // Its signature is optional.
            if fields.0.starts_with(b"PK\x07\x08") {
                fields.take(4)?;
            }
            if (fields.u32()?, fields.long()?, fields.long()?) != expected {
                return Err(inconsistent());
            }
        }
        Ok(contents.len() - fields.0.len())
    }

    fn unpack(&self, tree: &mut Tree, work: &mut Work) -> io::Result<()> {
        let kind = self.kind()?;
        let parts = self.name()?;
        if let Kind::Directory = kind
            && self.size != 0
        {
            return Err(invalid("source archive directory has contents"));
        }
        // `unzip` skips a longer link target without failing.
        if let Kind::Symlink = kind
            && !(1..MAX_PATH).contains(&self.size)
        {
            return Err(invalid("invalid source archive link target"));
        }
        tree.charge(self.size)?;
        let mut data = CrcReader::new(match self.shared.method {
            STORED => Contents::Stored(self.data, work),
            _ => Contents::Deflated(Inflate {
                stream: Decompress::new(false),
                input: self.data,
                ended: false,
                work,
            }),
        });
        // Read one byte more than declared, to notice longer contents.
        let mut limited = data.by_ref().take(self.size as u64 + 1);
        let node = match kind {
            // Some tools deflate the empty contents too.
            Kind::Directory => Node::Directory(BTreeMap::new()),
            Kind::File { executable } => Node::Regular {
                executable,
                contents: tree.data.read_entry(
                    &mut limited,
                    self.size,
                    tree.limits.nar_bytes,
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    tree.spool.as_ref(),
                )?,
            },
            Kind::Symlink => {
                let mut target = Vec::new();
                limited.read_to_end(&mut target)?;
                if target.len() != self.size || target.contains(&0) {
                    return Err(invalid("invalid source archive link target"));
                }
                Node::Symlink(target)
            }
        };
        // Reaching the end also checks that no compressed data is left over.
        if data.read(&mut [0])? != 0 {
            return Err(invalid("ZIP entry exceeds its declared size"));
        }
        if data.crc().sum() != self.crc {
            return Err(invalid("ZIP entry checksum mismatch"));
        }
        tree.insert(&parts, node)
    }

    fn kind(&self) -> io::Result<Kind> {
        // Windows NTFS is 10 in APPNOTE and 11 in Info-ZIP.
        const NTFS: [u8; 2] = [10, 11];
        let unknown = || unsupported("unsupported ZIP entry attributes");
        let slash = self.shared.name.ends_with(b"/");
        if self.host == FAT || NTFS.contains(&self.host) {
            const VOLUME: u32 = 0x08;
            const DIRECTORY: u32 = 0x10;
            // These have no executable bit or symlinks.
            return match (self.external & (VOLUME | DIRECTORY), slash) {
                (0 | DIRECTORY, true) => Ok(Kind::Directory),
                (0, false) => Ok(Kind::File { executable: false }),
                _ => Err(unknown()),
            };
        }
        if self.host != UNIX {
            return Err(unknown());
        }
        let mode = self.external >> 16;
        // fetchzip fails on directories and files that it cannot read.
        match (mode & 0o170_000, slash) {
            (0 | 0o040_000, true) if mode & 0o500 == 0o500 => Ok(Kind::Directory),
            (0 | 0o100_000, false) if mode & 0o400 != 0 => Ok(Kind::File {
                executable: mode & 0o100 != 0,
            }),
            (0o120_000, false) => Ok(Kind::Symlink),
            _ => Err(unknown()),
        }
    }

    // Accept only names that `unzip` keeps byte for byte.
    fn name(&self) -> io::Result<Vec<&'a [u8]>> {
        let name = self.shared.name;
        let path = name.strip_suffix(b"/").unwrap_or(name);
        let parts = components(path)?;
        // Other names are converted from a DOS code page. Entries of DOS tools
        // are too, unless both headers have extra fields, as `git archive`
        // writes them.
        let utf8 = self.shared.flags & UTF8 != 0
            && std::str::from_utf8(name).is_ok()
            && (self.host == UNIX || self.host == FAT && self.extra);
        let changed = !name.is_ascii() && !utf8 ||
            // Empty and "." components are dropped or replaced.
            path.split(|b| *b == b'/').count() != parts.len()
            // Control characters are dropped.
            || name.iter().any(u8::is_ascii_control)
            // A VMS version number is cut off.
            || name
                .rsplit(|b| *b == b';')
                .next()
                .is_some_and(|version| {
                    version.len() < name.len() && version.iter().all(u8::is_ascii_digit)
                })
            // Without any slash, DOS separators are converted.
            || name.contains(&b'\\') && !name.contains(&b'/');
        if changed {
            return Err(unsupported("unsupported ZIP entry name"));
        }
        Ok(parts)
    }
}

enum Kind {
    Directory,
    File { executable: bool },
    Symlink,
}

// Extra fields hold times, owners and padding, which do not reach the output.
// Refuse the few that replace a header field.
fn check_extra(mut fields: Fields<'_>) -> io::Result<()> {
    const ZIP64: u16 = 0x0001;
    const UNICODE_PATH: u16 = 0x7075;
    const ASI_UNIX: u16 = 0x756e;
    while !fields.0.is_empty() {
        let id = fields.u16()?;
        let len = fields.short()?;
        fields.take(len)?;
        if matches!(id, ZIP64 | UNICODE_PATH | ASI_UNIX) {
            return Err(unsupported("unsupported ZIP extra field"));
        }
    }
    Ok(())
}

enum Contents<'a> {
    Stored(&'a [u8], &'a mut Work),
    Deflated(Inflate<'a>),
}

impl Read for Contents<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Stored(bytes, work) => {
                let read = bytes.read(buf)?;
                work.charge(read, read)?;
                Ok(read)
            }
            Self::Deflated(stream) => stream.read(buf),
        }
    }
}

/// flate2's readers treat the end of their input as the end of the stream.
/// This one needs the final block, and no input after it.
struct Inflate<'a> {
    stream: Decompress,
    input: &'a [u8],
    ended: bool,
    work: &'a mut Work,
}

impl Read for Inflate<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while !self.ended && !buf.is_empty() {
            let (read, written) = (self.stream.total_in(), self.stream.total_out());
            let status = self
                .stream
                .decompress(self.input, buf, FlushDecompress::None)
                .map_err(|_| malformed())?;
            // Both are at most the length of a slice.
            let read = (self.stream.total_in() - read) as usize;
            let written = (self.stream.total_out() - written) as usize;
            self.work.charge(read, written)?;
            self.input = &self.input[read..];
            self.ended = status == Status::StreamEnd;
            if self.ended && !self.input.is_empty() || !self.ended && read == 0 && written == 0 {
                return Err(malformed());
            }
            if written != 0 {
                return Ok(written);
            }
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests;
