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

/// A file, a link or a directory of a tar archive. Fields of its header are only
/// read on request, because a member that does not use one may have anything in it.
pub(super) struct TarMember {
    pub(super) kind: TarKind,
    /// The name from an extension, which counts instead of the header's.
    pub(super) extended_name: Option<String>,
    extended_link: Option<String>,
    header: [u8; 512],
    /// Where the contents are.
    pub(super) offset: u64,
    pub(super) size: u64,
}

impl TarMember {
    /// What goes before the name in the header, and that name.
    pub(super) fn header_name(&self) -> io::Result<(&str, &str)> {
        Ok((field(&self.header[345..500])?, field(&self.header[..100])?))
    }

    /// The target of a link.
    pub(super) fn link(&self) -> io::Result<&str> {
        match &self.extended_link {
            Some(link) => Ok(link),
            None => field(&self.header[157..257]),
        }
    }

    /// The mode field as written, which may include the file type.
    pub(super) fn mode(&self) -> io::Result<u32> {
        u32::try_from(octal(&self.header[100..108])?).map_err(|_| invalid("invalid tar mode"))
    }
}

/// What package managers read differently.
#[derive(Clone, Copy)]
pub(super) struct TarRules<'a> {
    /// A global extension with one of these keys is an error, and others do not
    /// count.
    pub(super) refused: &'a [&'a str],
    /// A file whose name ends with a slash is a directory, and directories have no
    /// contents.
    pub(super) directories: bool,
    /// An extension counts for the next member, also with other extensions
    /// between them. Otherwise it only counts for the next header, and GNU's long
    /// link targets are an error.
    pub(super) keep_extensions: bool,
}

/// Visit the members of a tar archive of `len` bytes in order. A name from an
/// extension only counts if it is `used`.
pub(super) fn walk_tar(
    tar: &mut fs::File,
    len: u64,
    rules: TarRules<'_>,
    used: impl Fn(&str) -> bool,
    mut visit: impl FnMut(TarMember) -> io::Result<()>,
) -> io::Result<()> {
    // The last extension counts, whether it is GNU's or pax.
    let mut long_name: Option<String> = None;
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
        let has_pax_size = pax_size.is_some();
        let mut size = match pax_size.take() {
            Some(size) => size,
            None => octal(&header[124..136])?,
        };
        let mut kind = header[156];
        let is_extension = matches!(kind, b'x' | b'g' | b'L' | b'K');
        if is_extension && rules.keep_extensions && has_pax_size {
            // It would count for this header and for the member.
            return Err(invalid("a tar extension follows a pax size"));
        }
        let extended_name = if is_extension && rules.keep_extensions {
            None
        } else {
            long_name.take()
        };
        if rules.directories {
            let slash = match &extended_name {
                Some(name) => name.ends_with('/'),
                None => header[..100]
                    .split(|&byte| byte == 0)
                    .next()
                    .unwrap_or_default()
                    .ends_with(b"/"),
            };
            if matches!(kind, 0 | b'0') && slash {
                kind = b'5';
            }
            if kind == b'5' {
                size = 0;
            }
        }
        let offset = at + 512;
        if size > len - offset.min(len) {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        at = offset + size.next_multiple_of(512);
        count += 1;
        if count > MAX_FILES {
            return Err(invalid(format!("more than {MAX_FILES} tar entries")));
        }
        let mut extension = || {
            if size > MAX_TEXT {
                return Err(invalid("tar extension exceeds 16 MiB"));
            }
            let mut bytes = Vec::new();
            tar.take(size).read_to_end(&mut bytes)?;
            Ok(bytes)
        };
        let kind = match kind {
            0 | b'0' => TarKind::File,
            b'1' => TarKind::HardLink,
            b'2' => TarKind::Symlink,
            b'5' => TarKind::Directory,
            b'x' => {
                for (key, value) in pax_records(&extension()?)? {
                    match key.as_str() {
                        "path" => long_name = Some(value).filter(|name| used(name)),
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
                    .any(|(key, _)| rules.refused.contains(&key.as_str()))
                {
                    return Err(invalid("unexpected global pax record"));
                }
                continue;
            }
            b'L' => {
                long_name = Some(field(&extension()?)?.to_owned()).filter(|name| used(name));
                continue;
            }
            b'K' if rules.keep_extensions => {
                long_link = Some(field(&extension()?)?.to_owned());
                continue;
            }
            kind => return Err(invalid(format!("unsupported tar entry type {kind}"))),
        };
        visit(TarMember {
            kind,
            extended_name,
            // Every member uses up a link target, even a file.
            extended_link: long_link.take(),
            header,
            offset,
            size,
        })?;
    }
    Ok(())
}

/// The text of a header field, which a NUL may end.
fn field(bytes: &[u8]) -> io::Result<&str> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end]).map_err(|_| invalid("tar entry name is not UTF-8"))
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

/// The `<length> <key>=<value>` records of a pax header. Those that are not text
/// are left out if they are for something else than a name, such as attributes.
fn pax_records(mut bytes: &[u8]) -> io::Result<Vec<(String, String)>> {
    let mut records = Vec::new();
    while !bytes.is_empty() {
        let (key, value) = (|| {
            let digits = bytes.iter().position(|&byte| byte == b' ')?;
            let len = std::str::from_utf8(&bytes[..digits]).ok()?.parse().ok()?;
            let record = bytes.get(digits + 1..len)?.strip_suffix(b"\n")?;
            bytes = bytes.get(len..)?;
            let equals = record.iter().position(|&byte| byte == b'=')?;
            Some((&record[..equals], &record[equals + 1..]))
        })()
        .ok_or_else(|| invalid("invalid pax record"))?;
        match (std::str::from_utf8(key), std::str::from_utf8(value)) {
            (Ok(key), Ok(value)) => records.push((key.to_owned(), value.to_owned())),
            (Ok("path" | "linkpath" | "size"), _) | (Err(_), _) => {
                return Err(invalid("pax record is not UTF-8"));
            }
            _ => {}
        }
    }
    Ok(records)
}

#[cfg(test)]
pub(super) mod tests {
    /// A member with the bytes of its name, mode and link target, its type and
    /// its contents.
    pub(in super::super) type Raw<'a> = (&'a [u8], &'a [u8], &'a [u8], u8, &'a [u8]);

    pub(in super::super) fn archive(members: &[Raw<'_>]) -> Vec<u8> {
        let mut tar = Vec::new();
        for (name, mode, link, kind, contents) in members {
            let mut header = [0; 512];
            let mut put = |at: usize, bytes: &[u8]| {
                header[at..at + bytes.len()].copy_from_slice(bytes);
            };
            put(0, name);
            put(100, mode);
            put(124, format!("{:011o}", contents.len()).as_bytes());
            put(148, b"        ");
            put(156, &[*kind]);
            put(157, link);
            let sum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
            header[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
            tar.extend(header);
            tar.extend(*contents);
            tar.resize(tar.len().next_multiple_of(512), 0);
        }
        tar.resize(tar.len() + 1024, 0);
        tar
    }

    /// One record of a pax header.
    pub(in super::super) fn pax(key: &str, value: &str) -> Vec<u8> {
        let rest = format!(" {key}={value}\n");
        let digits = (1..).find(|digits| (rest.len() + digits).to_string().len() == *digits);
        format!("{}{rest}", rest.len() + digits.unwrap()).into_bytes()
    }
}
