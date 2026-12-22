//! PHP archives (`.phar`) in PHP's own format, such as PHP's `phar.phar`.
//!
//! Layout from the PHP manual, "Phar file format", checked against archives
//! that PHP wrote and against what PHP 8.2 and 8.4 open:
//! - a stub, PHP code through the first `__HALT_COMPILER();`, then
//!   optionally ` ?>` and a line ending. PHP 8.4 ignores the marker's case;
//! - a manifest of little-endian words: its length, the number of files, a
//!   16-bit API version, flags, the alias and metadata, and for each file its
//!   name, size, timestamp, stored size, CRC-32, flags and metadata;
//! - the files' stored contents, in order and without gaps;
//! - with [SIGNED] set, a digest of everything before it, its type, `GBMB`.
//!
//! PHP refuses an archive whose digest does not match, and can refuse a file
//! whose CRC-32 does not. An equal-width rewrite in the stub or in an
//! uncompressed text file keeps every length, so recording the new CRC-32 and
//! digest keeps the archive valid.
//!
//! One rule covers everything else: a file that PHP could open as an archive
//! ([is_archive]) and that has a store reference is either understood to its
//! last byte or refused. So each reference must lie whole in the stub or in
//! one uncompressed text file, every GZIP file must inflate to what the
//! manifest records and hide no reference, and nothing may be left over. PHP
//! itself is more lenient about gaps and lengths.
//!
//! A digest that did not match before the rewrite stays as recorded. nixpkgs'
//! `patchShebangs` changes the stub's `#!` line without signing the archive
//! again, so PHP refuses the store's own copy. A matching digest would make
//! PHP accept contents that nothing vouched for.

use crate::{
    paths::{self, Paths, SHORTEST_REFERENCE},
    unsupported,
};
use memchr::memmem;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::io::{self, Read};
use std::ops::Range;

const HALT: &[u8] = b"__HALT_COMPILER();";
const END: &[u8; 4] = b"GBMB";
/// In the archive's flags: a signature follows the contents.
const SIGNED: u32 = 0x1_0000;
/// In a file's flags: how its contents are compressed.
const COMPRESSED: u32 = 0xf000;
const GZIP: u32 = 0x1000;
/// The longest manifest PHP reads.
const MANIFEST_LIMIT: u32 = 100 << 20;
/// A manifest's bytes besides its length, alias, metadata and files.
const FIXED: u64 = 18;
/// A file's bytes in the manifest besides its name and metadata.
const FILE: u64 = 28;
/// The longest end of a stub, then the manifest's length, count and version.
const HEAD: usize = 5 + 4 + 4 + 2;

struct Phar {
    /// The end of the stub's code, which ends in [HALT].
    stub: usize,
    files: Vec<StoredFile>,
    signature: Option<Signature>,
}

struct StoredFile {
    contents: Range<usize>,
    /// The size of the uncompressed contents.
    size: u32,
    /// Where the manifest records the CRC-32 of the uncompressed contents.
    crc: usize,
    /// How the contents are compressed: 0, [GZIP] or a method not read here.
    compressed: u32,
}

impl StoredFile {
    fn records(&self, bytes: &[u8], crc: u32) -> bool {
        bytes[self.crc..self.crc + 4] == crc.to_le_bytes()
    }
}

/// A digest at the end of the archive of everything before it.
struct Signature {
    kind: u32,
    at: usize,
}

impl Signature {
    fn recorded(&self, bytes: &[u8]) -> Range<usize> {
        self.at..bytes.len() - 8
    }

    fn digest(&self, bytes: &[u8]) -> io::Result<Vec<u8>> {
        let signed = &bytes[..self.at];
        Ok(match self.kind {
            2 => Sha1::digest(signed).to_vec(),
            3 => Sha256::digest(signed).to_vec(),
            4 => Sha512::digest(signed).to_vec(),
            kind => {
                return Err(unsupported(format!(
                    "store reference in a PHP archive with signature type {kind:#x}"
                )));
            }
        })
    }
}

/// What a rewrite replaces.
pub(crate) struct Pattern<'a> {
    /// The first bytes of a match that decide it.
    pub width: usize,
    pub found: &'a dyn Fn(&[u8]) -> bool,
}

/// Whether PHP could open a file of `len` bytes as an archive, or refuse it
/// only for a detail [read] checks: a stub's end and the head of a manifest
/// that fits, or a signature's end. PHP code that only mentions the marker,
/// and PHP's own binaries, have neither. A manifest without NUL bytes would
/// be longer than PHP reads, so no text file is one. Reads the file with
/// `read_at`, never whole.
pub(crate) fn is_archive(
    len: u64,
    mut read_at: impl FnMut(u64, &mut [u8]) -> io::Result<()>,
) -> io::Result<bool> {
    if len < HALT.len() as u64 {
        return Ok(false);
    }
    let mut tail = [0; 8];
    read_at(len - 8, &mut tail)?;
    let signed = ends_signed(&tail);
    // Chunks overlap, so one of them holds each marker and what follows it.
    let keep = (HALT.len() + HEAD - 1) as u64;
    let mut buffer = vec![0; len.min(crate::tree::CHUNK as u64) as usize];
    let mut at = 0;
    loop {
        let read = (len - at).min(buffer.len() as u64) as usize;
        let chunk = &mut buffer[..read];
        read_at(at, chunk)?;
        if markers(chunk).any(|end| signed || opens_manifest(&chunk[end..], len - at - end as u64))
        {
            return Ok(true);
        }
        at += read as u64;
        if at == len {
            return Ok(false);
        }
        at -= keep;
    }
}

/// Where each [HALT] ends, in any case.
fn markers(bytes: &[u8]) -> impl Iterator<Item = usize> {
    const CALL: &[u8] = b"();";
    memmem::find_iter(bytes, CALL)
        .map(|at| at + CALL.len())
        .filter(|&end| {
            end.checked_sub(HALT.len())
                .is_some_and(|start| bytes[start..end].eq_ignore_ascii_case(HALT))
        })
}

/// Whether a manifest PHP would read could start in `head`, the first bytes
/// of the `rest` after a marker.
fn opens_manifest(head: &[u8], rest: u64) -> bool {
    let mut input = Input { bytes: head, at: 0 };
    let mut fits = || {
        input.skip_stub_end()?;
        let len = input.word()?;
        let end = input.at as u64 + u64::from(len);
        let count = input.word()?;
        let [major, _] = input.version()?;
        let least = FIXED + FILE * u64::from(count);
        Some(
            len <= MANIFEST_LIMIT
                && end <= rest
                && count > 0
                && least <= u64::from(len)
                && major >= 0x10,
        )
    };
    fits().unwrap_or(false)
}

/// Whether a file that ends in `tail` ends as a signed PHP archive does, with
/// a signature type the format defines.
fn ends_signed(tail: &[u8; 8]) -> bool {
    tail[4..] == *END && matches!(tail[..4], [1..=4 | 0x10..=0x12, 0, 0, 0])
}

/// Read a whole file that has a store reference, or return `None` if it is
/// not a PHP archive, to be read as any other file.
fn read(bytes: &[u8]) -> io::Result<Option<Phar>> {
    if !is_archive(bytes.len() as u64, |at, buffer| {
        let at = at as usize;
        buffer.copy_from_slice(&bytes[at..at + buffer.len()]);
        Ok(())
    })? {
        return Ok(None);
    }
    // The archive's checksums cover the image's own signature or the other
    // way around.
    if super::is_macho(bytes) {
        return Err(unsupported(
            "store reference in a PHP archive within a Mach-O image",
        ));
    }
    let malformed = || unsupported("store reference in a malformed PHP archive");
    let stub = markers(bytes).next().ok_or_else(malformed)?;
    // Before 8.4, PHP passes over a marker in lower case to the next.
    if &bytes[stub - HALT.len()..stub] != HALT
        && let Some(at) = memmem::find(bytes, HALT)
        && opens_manifest(
            &bytes[at + HALT.len()..],
            (bytes.len() - at - HALT.len()) as u64,
        )
    {
        return Err(unsupported(
            "store reference in a PHP archive that PHP versions read differently",
        ));
    }
    parse(bytes, stub).ok_or_else(malformed).map(Some)
}

/// Rewrite the references in a PHP archive that has some, or return `None`
/// if the file is not one, to be read as any other file.
pub(super) fn rewrite(bytes: &mut [u8], paths: &Paths) -> io::Result<Option<bool>> {
    let Some(phar) = read(bytes)? else {
        return Ok(None);
    };
    let pattern = Pattern {
        width: SHORTEST_REFERENCE,
        found: &|bytes| paths::next_reference(bytes, 0).is_some(),
    };
    phar.check_compressed(bytes, &pattern)?;
    let mut offset = 0;
    while let Some(found) = paths::next_reference(bytes, offset) {
        if !phar.holds(&found, bytes.len()) {
            return Err(outside());
        }
        offset = found.end;
    }
    let valid = phar.valid(bytes)?;
    let changed = phar.rewrite(bytes, &pattern, |text| paths.rewrite(text))?;
    if changed && valid {
        phar.sign(bytes)?;
    }
    Ok(Some(changed))
}

/// Undo [rewrite] in a build output that `replace` changes wherever `pattern`
/// matches. Returns whether the file is a PHP archive. `replace` keeps every
/// length and leaves nothing that matches.
pub(crate) fn restore(
    bytes: &mut [u8],
    pattern: &Pattern<'_>,
    mut replace: impl FnMut(&mut [u8]) -> io::Result<bool>,
) -> io::Result<bool> {
    let Some(phar) = read(bytes)? else {
        return Ok(false);
    };
    phar.check_compressed(bytes, pattern)?;
    let valid = phar.valid(bytes)?;
    let changed = phar.rewrite(bytes, pattern, &mut replace)?;
    // Whatever is left is not whole within the stub or one file.
    if replace(bytes)? {
        return Err(outside());
    }
    if changed && valid {
        phar.sign(bytes)?;
    }
    Ok(true)
}

fn outside() -> io::Error {
    unsupported("store reference in a PHP archive outside its stub and files")
}

impl Phar {
    /// Whether a reference lies whole in the stub or one uncompressed file.
    /// One that ends with the last file could go on in the signature, which
    /// changes, to anything that reads the archive as a plain file.
    fn holds(&self, found: &Range<usize>, len: usize) -> bool {
        if found.end <= self.stub {
            return true;
        }
        let end = self.files.last().map_or(0, |file| file.contents.end);
        let file = self
            .files
            .partition_point(|file| file.contents.end <= found.start);
        self.files.get(file).is_some_and(|file| {
            let contents = &file.contents;
            file.compressed == 0
                && contents.start <= found.start
                && found.end <= contents.end
                && (found.end < end || found.end == len)
        })
    }

    fn valid(&self, bytes: &[u8]) -> io::Result<bool> {
        Ok(match &self.signature {
            Some(signature) => signature.digest(bytes)? == bytes[signature.recorded(bytes)],
            None => false,
        })
    }

    fn sign(&self, bytes: &mut [u8]) -> io::Result<()> {
        if let Some(signature) = &self.signature {
            let digest = signature.digest(bytes)?;
            let recorded = signature.recorded(bytes);
            bytes[recorded].copy_from_slice(&digest);
        }
        Ok(())
    }

    /// Rewrite the stub and the files where `pattern` matches, and record
    /// each changed file's CRC-32, but not the signature.
    fn rewrite(
        &self,
        bytes: &mut [u8],
        pattern: &Pattern<'_>,
        mut replace: impl FnMut(&mut [u8]) -> io::Result<bool>,
    ) -> io::Result<bool> {
        let mut rewrite = |text: &mut [u8]| {
            check_text(text)?;
            replace(text)
        };
        let mut changed = false;
        if (pattern.found)(&bytes[..self.stub]) {
            changed |= rewrite(&mut bytes[..self.stub])?;
        }
        for file in self.files.iter().filter(|file| file.compressed == 0) {
            let contents = file.contents.clone();
            if !(pattern.found)(&bytes[contents.clone()]) {
                continue;
            }
            if !file.records(bytes, crc32fast::hash(&bytes[contents.clone()])) {
                return Err(unsupported(
                    "store reference in a PHP archive's file that does not match its checksum",
                ));
            }
            changed |= rewrite(&mut bytes[contents.clone()])?;
            let sum = crc32fast::hash(&bytes[contents]);
            bytes[file.crc..file.crc + 4].copy_from_slice(&sum.to_le_bytes());
        }
        Ok(changed)
    }

    /// Refuse the archive unless every compressed file is as the manifest
    /// records it and hides no match, in bounded memory and time.
    fn check_compressed(&self, bytes: &[u8], pattern: &Pattern<'_>) -> io::Result<()> {
        let files = || self.files.iter().filter(|file| file.compressed != 0);
        if files().map(|file| u64::from(file.size)).sum::<u64>() > crate::tree::input_limit() {
            return Err(unsupported(format!(
                "compressed files of a PHP archive with store references exceed {} MiB",
                crate::tree::input_limit() >> 20
            )));
        }
        for file in files() {
            if file.compressed != GZIP {
                return Err(unsupported(format!(
                    "store reference in a PHP archive with compression type {:#x}",
                    file.compressed
                )));
            }
            match inflated_match(file, bytes, pattern) {
                Ok(Some(false)) => {}
                Ok(Some(true)) => {
                    return Err(unsupported(
                        "store reference in a compressed file of a PHP archive",
                    ));
                }
                Ok(None) | Err(_) => {
                    return Err(unsupported(
                        "store reference in a PHP archive with a damaged compressed file",
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Whether `pattern` matches in a [GZIP] file, or `None` if its contents are
/// not exactly what the manifest records.
fn inflated_match(
    file: &StoredFile,
    bytes: &[u8],
    pattern: &Pattern<'_>,
) -> io::Result<Option<bool>> {
    let stored = &bytes[file.contents.clone()];
    let mut inflate = flate2::bufread::DeflateDecoder::new(stored);
    let mut sum = crc32fast::Hasher::new();
    let mut window = vec![0; crate::tree::CHUNK];
    let (mut kept, mut found) = (0, false);
    loop {
        let read = inflate.read(&mut window[kept..])?;
        if read == 0 {
            break;
        }
        if inflate.total_out() > u64::from(file.size) {
            return Ok(None);
        }
        let end = kept + read;
        sum.update(&window[kept..end]);
        // Search again only from where a match could still be undecided.
        found = found || (pattern.found)(&window[..end]);
        kept = end.min(pattern.width - 1);
        window.copy_within(end - kept..end, 0);
    }
    let whole = inflate.total_in() == stored.len() as u64
        && inflate.total_out() == u64::from(file.size)
        && file.records(bytes, sum.finalize());
    Ok(whole.then_some(found))
}

/// Refuse the stub or a file with a match unless it is text, whose format
/// nothing here needs to check.
fn check_text(bytes: &[u8]) -> io::Result<()> {
    if !super::is_relocatable_text(bytes) {
        return Err(unsupported(
            "store reference in a PHP archive outside its text",
        ));
    }
    match super::archive_in(bytes)? {
        Some(kind) => Err(super::stale_archive(kind)),
        None => Ok(()),
    }
}

/// Read the archive whose stub's code ends at `stub`. Every byte after it
/// must belong to the manifest, a file or the signature.
fn parse(bytes: &[u8], stub: usize) -> Option<Phar> {
    let len = bytes.len();
    let mut input = Input { bytes, at: stub };
    input.skip_stub_end()?;
    let manifest = input.word().filter(|&len| len <= MANIFEST_LIMIT)?;
    let end = input.at.checked_add(manifest as usize)?;
    let count = input.word().filter(|&count| count > 0)?;
    // 1.0.0 to 1.1.15, as nibbles. PHP writes 1.1.0 and 1.1.1.
    let ([0x10 | 0x11, patch], flags) = (input.version()?, input.word()?) else {
        return None;
    };
    if patch & 0xf != 0 {
        return None;
    }
    // The alias, then the metadata.
    input.chunk()?;
    input.chunk()?;
    let mut files = Vec::new();
    let mut contents = end;
    for _ in 0..count {
        let name = input.chunk()?;
        let size = input.word()?;
        input.skip(4)?;
        let stored = input.word()?;
        let start = contents;
        contents = start.checked_add(stored as usize)?;
        let crc = input.at;
        input.skip(4)?;
        let compressed = input.word()? & COMPRESSED;
        input.chunk()?;
        // PHP refuses either.
        if name == 0 || compressed == 0 && size != stored {
            return None;
        }
        files.push(StoredFile {
            contents: start..contents,
            size,
            crc,
            compressed,
        });
    }
    if input.at != end || contents > len {
        return None;
    }
    let signature = if flags & SIGNED != 0 {
        let tail = bytes[contents..].last_chunk()?;
        if !ends_signed(tail) {
            return None;
        }
        let kind = u32::from_le_bytes(*tail.first_chunk()?);
        let digest = match kind {
            1 => Some(16),
            2 => Some(20),
            3 => Some(32),
            4 => Some(64),
            _ => None,
        };
        if digest.is_some_and(|digest| contents + digest + 8 != len) {
            return None;
        }
        Some(Signature { kind, at: contents })
    } else if contents == len {
        None
    } else {
        return None;
    };
    Some(Phar {
        stub,
        files,
        signature,
    })
}

struct Input<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Input<'_> {
    /// The ` ?>` and line ending that may follow the stub's code. PHP refuses
    /// a carriage return alone, and reads a line ending without ` ?>` as the
    /// manifest.
    fn skip_stub_end(&mut self) -> Option<()> {
        let rest = &self.bytes[self.at..];
        if let Some(rest) = rest
            .strip_prefix(b" ?>")
            .or_else(|| rest.strip_prefix(b"\n?>"))
        {
            self.at += 3;
            match rest {
                [b'\r', b'\n', ..] => self.at += 2,
                [b'\r', ..] => return None,
                [b'\n', ..] => self.at += 1,
                _ => {}
            }
        }
        Some(())
    }

    fn skip(&mut self, len: usize) -> Option<()> {
        self.at = self
            .at
            .checked_add(len)
            .filter(|&end| end <= self.bytes.len())?;
        Some(())
    }

    fn word(&mut self) -> Option<u32> {
        let word = self.bytes.get(self.at..)?.first_chunk()?;
        self.at += 4;
        Some(u32::from_le_bytes(*word))
    }

    fn version(&mut self) -> Option<[u8; 2]> {
        let version = self.bytes.get(self.at..)?.first_chunk()?;
        self.at += 2;
        Some(*version)
    }

    /// A length, which it returns, and that many bytes.
    fn chunk(&mut self) -> Option<usize> {
        let len = self.word()? as usize;
        self.skip(len)?;
        Some(len)
    }
}
