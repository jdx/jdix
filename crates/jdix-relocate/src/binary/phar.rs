//! PHP archives (`.phar`) in PHP's own format, such as PHP's `phar.phar`.
//!
//! Layout from the PHP manual, "Phar file format", checked against archives
//! that PHP wrote:
//! - a stub, PHP code through the first `__HALT_COMPILER();`, then
//!   optionally ` ?>` and a line ending;
//! - a manifest of little-endian words: its length, the number of files, a
//!   16-bit API version, flags, the alias and metadata, and for each file its
//!   name, size, timestamp, stored size, CRC-32, flags and metadata;
//! - the files' stored contents, in order and without gaps;
//! - with [SIGNED] set, a digest of everything before it, its type, `GBMB`.
//!
//! PHP refuses an archive whose digest does not match and a file whose CRC-32
//! does not. An equal-width rewrite in the stub or in an uncompressed text
//! file keeps every length, so recording the new CRC-32 and digest keeps the
//! archive valid. Any other reference and a digest this cannot compute, such
//! as one signed with a private key, fail closed.
//!
//! A digest that did not match before the rewrite stays as recorded. nixpkgs'
//! `patchShebangs` changes the stub's `#!` line without signing the archive
//! again, so PHP refuses the store's own copy. A matching digest would make
//! PHP accept contents that nothing vouched for.

use crate::{
    paths::{self, Paths},
    unsupported,
};
use memchr::memmem;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::io;
use std::ops::Range;

const HALT: &[u8] = b"__HALT_COMPILER();";
const END: &[u8; 4] = b"GBMB";
/// In the archive's flags: a signature follows the contents.
const SIGNED: u32 = 0x1_0000;
/// In a file's flags: how its contents are compressed.
const COMPRESSED: u32 = 0xf000;

struct Phar {
    /// The end of the stub's code, which ends in [HALT].
    stub: usize,
    files: Vec<StoredFile>,
    signature: Option<Signature>,
}

struct StoredFile {
    contents: Range<usize>,
    /// Where the manifest records the CRC-32 of the uncompressed contents.
    crc: usize,
    compressed: bool,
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

/// Whether [rewrite] would read a file of `len` bytes as a PHP archive,
/// well-formed or not. Reads it with `read_at`, never whole.
pub(crate) fn is_archive(
    len: u64,
    mut read_at: impl FnMut(u64, &mut [u8]) -> io::Result<()>,
) -> io::Result<bool> {
    let Some(halt) = find_halt(len, &mut read_at)? else {
        return Ok(false);
    };
    let mut tail = [0; 8];
    read_at(len - 8, &mut tail)?;
    if ends_signed(&tail) {
        return Ok(true);
    }
    let stub = halt + HALT.len() as u64;
    // The end of the stub and the manifest's length.
    let mut head = [0; 9];
    let head = &mut head[..(len - stub).min(9) as usize];
    read_at(stub, head)?;
    let mut input = Input { bytes: head, at: 0 };
    input.skip_stub_end();
    let Some(manifest) = input.word() else {
        return Ok(false);
    };
    let end = input.at as u64 + u64::from(manifest);
    if end > len - stub {
        return Ok(false);
    }
    if end > crate::tree::input_limit() {
        // Too large to read, so it could be one.
        return Ok(true);
    }
    let mut manifest = vec![0; end as usize];
    read_at(stub, &mut manifest)?;
    let (Ok(stub), Ok(len)) = (stub.try_into(), len.try_into()) else {
        return Ok(true);
    };
    Ok(parse(&manifest, stub, len, tail).is_some())
}

/// Where the first [HALT] starts.
fn find_halt(
    len: u64,
    mut read_at: impl FnMut(u64, &mut [u8]) -> io::Result<()>,
) -> io::Result<Option<u64>> {
    // Chunks overlap by one byte less than the marker.
    let keep = HALT.len() as u64 - 1;
    let mut buffer = vec![0; crate::tree::CHUNK];
    let mut at = 0;
    while len - at > keep {
        let read = (len - at).min(buffer.len() as u64) as usize;
        read_at(at, &mut buffer[..read])?;
        if let Some(found) = memmem::find(&buffer[..read], HALT) {
            return Ok(Some(at + found as u64));
        }
        at += read as u64 - keep;
    }
    Ok(None)
}

/// Whether a file that ends in `tail` ends as a signed PHP archive does, with
/// a signature type the format defines.
fn ends_signed(tail: &[u8; 8]) -> bool {
    tail[4..] == *END && matches!(tail[..4], [1..=4 | 0x10..=0x12, 0, 0, 0])
}

/// Rewrite the references in a PHP archive that has some, or return `None`
/// if the file is not one, to be read as any other file.
pub(super) fn rewrite(bytes: &mut [u8], paths: &Paths) -> io::Result<Option<bool>> {
    let Some(halt) = memmem::find(bytes, HALT) else {
        return Ok(None);
    };
    let stub = halt + HALT.len();
    let tail = bytes.last_chunk().copied().unwrap_or_default();
    let Some(phar) = parse(&bytes[stub..], stub, bytes.len(), tail) else {
        if ends_signed(&tail) {
            return Err(unsupported("store reference in a malformed PHP archive"));
        }
        return Ok(None);
    };
    let valid = match &phar.signature {
        Some(signature) => signature.digest(bytes)? == bytes[signature.recorded(bytes)],
        None => false,
    };
    // Every reference must lie whole in the stub or in one file, not in the
    // manifest or across two of them.
    let regions =
        || std::iter::once(0..phar.stub).chain(phar.files.iter().map(|file| file.contents.clone()));
    let inside: usize = regions().map(|region| references(&bytes[region])).sum();
    if inside != references(bytes) {
        return Err(unsupported(
            "store reference in a PHP archive outside its stub and files",
        ));
    }
    let mut changed = rewrite_text(&mut bytes[..phar.stub], paths)?;
    for file in &phar.files {
        if references(&bytes[file.contents.clone()]) == 0 {
            continue;
        }
        if file.compressed {
            return Err(unsupported(
                "store reference in a compressed file of a PHP archive",
            ));
        }
        let crc = file.crc..file.crc + 4;
        if bytes[crc.clone()] != crc32fast::hash(&bytes[file.contents.clone()]).to_le_bytes() {
            return Err(unsupported(
                "store reference in a PHP archive's file that does not match its checksum",
            ));
        }
        changed |= rewrite_text(&mut bytes[file.contents.clone()], paths)?;
        let sum = crc32fast::hash(&bytes[file.contents.clone()]);
        bytes[crc].copy_from_slice(&sum.to_le_bytes());
    }
    if changed
        && valid
        && let Some(signature) = &phar.signature
    {
        let digest = signature.digest(bytes)?;
        let recorded = signature.recorded(bytes);
        bytes[recorded].copy_from_slice(&digest);
    }
    Ok(Some(changed))
}

fn references(bytes: &[u8]) -> usize {
    std::iter::successors(paths::next_reference(bytes, 0), |found| {
        paths::next_reference(bytes, found.end)
    })
    .count()
}

/// Rewrite the stub or one file, whose format nothing here checks unless it
/// is text.
fn rewrite_text(bytes: &mut [u8], paths: &Paths) -> io::Result<bool> {
    if references(bytes) == 0 {
        return Ok(false);
    }
    if !super::is_relocatable_text(bytes) {
        return Err(unsupported(
            "store reference in a PHP archive outside its text",
        ));
    }
    if let Some(kind) = super::archive_in(bytes)? {
        return Err(super::stale_archive(kind));
    }
    paths.rewrite(bytes)
}

/// Read the archive of `len` bytes, the last of them `tail`, whose stub's code
/// ends at `stub`. `bytes` follow it, at least through the manifest. Every
/// byte after the stub must belong to the manifest, a file or the signature.
fn parse(bytes: &[u8], stub: usize, len: usize, tail: [u8; 8]) -> Option<Phar> {
    let mut input = Input { bytes, at: 0 };
    input.skip_stub_end();
    let manifest = input.word()? as usize;
    let end = input.at.checked_add(manifest)?;
    let count = input.word()?;
    input.skip(2)?;
    let flags = input.word()?;
    // The alias, then the metadata.
    input.chunk()?;
    input.chunk()?;
    let mut files = Vec::new();
    let mut contents = stub.checked_add(end)?;
    for _ in 0..count {
        input.chunk()?;
        let size = input.word()?;
        input.skip(4)?;
        let stored = input.word()?;
        let start = contents;
        contents = start.checked_add(stored as usize)?;
        let crc = stub + input.at;
        input.skip(4)?;
        let compressed = input.word()? & COMPRESSED != 0;
        input.chunk()?;
        // PHP refuses such an archive.
        if !compressed && size != stored {
            return None;
        }
        files.push(StoredFile {
            contents: start..contents,
            crc,
            compressed,
        });
    }
    if input.at != end || contents > len {
        return None;
    }
    let signature = if flags & SIGNED != 0 {
        if len - contents < 8 || !ends_signed(&tail) {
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
    /// The ` ?>` and line ending that may follow the stub's code.
    fn skip_stub_end(&mut self) {
        if matches!(self.bytes.get(..3), Some(b" ?>" | b"\n?>")) {
            self.at = 3;
        }
        let rest = &self.bytes[self.at..];
        if rest.starts_with(b"\r\n") {
            self.at += 2;
        } else if rest.starts_with(b"\n") {
            self.at += 1;
        }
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

    /// A length and that many bytes.
    fn chunk(&mut self) -> Option<()> {
        let len = self.word()? as usize;
        self.skip(len)
    }
}
