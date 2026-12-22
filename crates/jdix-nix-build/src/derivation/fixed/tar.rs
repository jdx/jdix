//! Reading the tar archives of packages.

use flate2::bufread::GzDecoder;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

/// Entries of one archive.
const MAX_FILES: usize = 100_000;
/// The names of one archive's entries, which are held in memory.
pub(super) const MAX_NAMES: usize = 32 << 20;
/// A text file or a tar header's extension, which are held in memory.
pub(super) const MAX_TEXT: u64 = 16 << 20;

pub(super) fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

/// Write the tar archive in `tarball`, which may be compressed, to `path`.
pub(super) fn decompress(tarball: &Path, path: &Path, limit: u64) -> io::Result<u64> {
    let mut input = BufReader::new(fs::File::open(tarball)?);
    let mut output = fs::File::create(path)?;
    let mut size = 0;
    let mut copy = |input: &mut dyn Read| {
        size += io::copy(&mut input.take(limit - size + 1), &mut output)?;
        if size > limit {
            return Err(invalid("exceeds the unpacked size limit"));
        }
        Ok(())
    };
    let is_gzip = |input: &mut BufReader<fs::File>| {
        input
            .fill_buf()
            .map(|bytes| bytes.starts_with(&[0x1f, 0x8b]))
    };
    if !is_gzip(&mut input)? {
        copy(&mut input)?;
    }
    // There may be several members. Other bytes after one are ignored.
    while is_gzip(&mut input)? {
        copy(&mut GzDecoder::new(&mut input))?;
    }
    Ok(size)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TarKind {
    File,
    HardLink,
    Symlink,
    Directory,
}

/// A file, a link or a directory of a tar archive.
pub(super) struct TarMember {
    pub(super) kind: TarKind,
    /// The name from an extension, which counts instead of the header's.
    pub(super) extended_name: Option<String>,
    /// The name in the header, and what goes before it.
    pub(super) name: String,
    pub(super) prefix: String,
    /// The target of a link.
    pub(super) link: String,
    /// The mode field as written, which may include the file type.
    pub(super) mode: u32,
    /// Where the contents are.
    pub(super) offset: u64,
    pub(super) size: u64,
}

/// Visit the members of a tar archive of `len` bytes in order. `extended` maps a
/// name from an extension, and without a result the extension does not count.
pub(super) fn walk_tar(
    tar: &mut fs::File,
    len: u64,
    extended: impl Fn(&str) -> Option<String>,
    mut visit: impl FnMut(TarMember) -> io::Result<()>,
) -> io::Result<()> {
    let mut long_name: Option<String> = None;
    let mut pax_name: Option<String> = None;
    let mut long_link: Option<String> = None;
    let mut pax_size = None;
    let mut at = 0;
    let mut count = 0;
    while at < len {
        let mut header = [0u8; 512];
        tar.seek(SeekFrom::Start(at))?;
        // An archive ends with an empty block.
        tar.read_exact(&mut header[..1])?;
        if header[0] == 0 {
            break;
        }
        tar.read_exact(&mut header[1..])?;
        let sum: u64 = header[..148]
            .iter()
            .chain(&header[156..])
            .map(|&byte| u64::from(byte))
            .sum::<u64>()
            + 8 * u64::from(b' ');
        if octal(&header[148..156])? != sum {
            return Err(invalid("invalid tar header checksum"));
        }
        let size = match pax_size.take() {
            Some(size) => size,
            None => octal(&header[124..136])?,
        };
        let offset = at + 512;
        if size > len - offset.min(len) {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        at = offset + size.next_multiple_of(512);
        count += 1;
        if count > MAX_FILES {
            return Err(invalid(format!("more than {MAX_FILES} tar entries")));
        }
        // Every header uses up a name, even another extension's.
        let extended_name = long_name.take().or_else(|| pax_name.take());
        let mut extension = || {
            if size > MAX_TEXT {
                return Err(invalid("tar extension exceeds 16 MiB"));
            }
            let mut text = String::new();
            tar.take(size).read_to_string(&mut text)?;
            Ok(text)
        };
        let first = |text: &str| text.split('\0').next().unwrap_or_default().to_owned();
        let kind = match header[156] {
            0 | b'0' => TarKind::File,
            b'1' => TarKind::HardLink,
            b'2' => TarKind::Symlink,
            b'5' => TarKind::Directory,
            b'x' => {
                for (key, value) in pax_records(&extension()?)? {
                    match key.as_str() {
                        "path" => pax_name = extended(&value),
                        "linkpath" => long_link = Some(value),
                        "size" => {
                            let size = value.parse();
                            pax_size = Some(size.map_err(|_| invalid("invalid pax size"))?);
                        }
                        _ => {}
                    }
                }
                continue;
            }
            b'g' => {
                if pax_records(&extension()?)?
                    .iter()
                    .any(|(key, _)| matches!(key.as_str(), "path" | "linkpath" | "size"))
                {
                    return Err(invalid("unexpected global pax record"));
                }
                continue;
            }
            b'L' => {
                long_name = extended(&first(&extension()?));
                continue;
            }
            b'K' => {
                long_link = Some(first(&extension()?));
                continue;
            }
            kind => return Err(invalid(format!("unsupported tar entry type {kind}"))),
        };
        visit(TarMember {
            kind,
            extended_name,
            name: field(&header[..100])?,
            prefix: field(&header[345..500])?,
            link: match long_link.take() {
                Some(link) => link,
                None => field(&header[157..257])?,
            },
            mode: u32::try_from(octal(&header[100..108])?)
                .map_err(|_| invalid("invalid tar mode"))?,
            offset,
            size,
        })?;
    }
    Ok(())
}

/// The text of a header field, which a NUL may end.
fn field(bytes: &[u8]) -> io::Result<String> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end])
        .map(str::to_owned)
        .map_err(|_| invalid("tar entry name is not UTF-8"))
}

/// An octal number, which spaces or NULs may precede and end.
fn octal(field: &[u8]) -> io::Result<u64> {
    let text = field.trim_ascii();
    let start = text.iter().position(|&b| b != 0).unwrap_or(text.len());
    let text = &text[start..];
    let end = text
        .iter()
        .position(|b| matches!(b, 0 | b' '))
        .unwrap_or(text.len());
    text[..end].iter().try_fold(0u64, |value, &digit| {
        if !(b'0'..=b'7').contains(&digit) || value >> 60 != 0 {
            return Err(invalid("invalid number in a tar header"));
        }
        Ok(value * 8 + u64::from(digit - b'0'))
    })
}

/// The `<length> <key>=<value>` records of a pax header.
fn pax_records(mut text: &str) -> io::Result<Vec<(String, String)>> {
    let mut records = Vec::new();
    while !text.is_empty() {
        let record = text
            .split_once(' ')
            .and_then(|(digits, _)| {
                let len = digits.parse().ok()?;
                let record = text.get(digits.len() + 1..len)?;
                text = text.get(len..)?;
                record.strip_suffix('\n')?.split_once('=')
            })
            .ok_or_else(|| invalid("invalid pax record"))?;
        records.push((record.0.to_owned(), record.1.to_owned()));
    }
    Ok(records)
}
