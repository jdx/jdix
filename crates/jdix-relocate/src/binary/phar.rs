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

/// Whether a file that ends in `tail` ends as a signed PHP archive does, with
/// a signature type the format defines.
pub(crate) fn ends_signed(tail: &[u8; 8]) -> bool {
    tail[4..] == *END && matches!(tail[..4], [1..=4 | 0x10..=0x12, 0, 0, 0])
}

/// Rewrite the references in a PHP archive that has some, or return `None`
/// if the file is not one, to be read as any other file.
pub(super) fn rewrite(bytes: &mut [u8], paths: &Paths) -> io::Result<Option<bool>> {
    let Some(halt) = memmem::find(bytes, HALT) else {
        return Ok(None);
    };
    let Some(phar) = parse(bytes, halt + HALT.len()) else {
        if bytes.last_chunk().is_some_and(ends_signed) {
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

/// Read the archive whose stub's code ends at `stub`. Every byte after it
/// must belong to the manifest, a file or the signature.
fn parse(bytes: &[u8], stub: usize) -> Option<Phar> {
    let mut input = Input { bytes, at: stub };
    if matches!(bytes.get(stub..stub + 3), Some(b" ?>" | b"\n?>")) {
        input.at += 3;
    }
    if bytes[input.at..].starts_with(b"\r\n") {
        input.at += 2;
    } else if bytes[input.at..].starts_with(b"\n") {
        input.at += 1;
    }
    let len = input.word()? as usize;
    let end = input.at.checked_add(len)?;
    let count = input.word()?;
    input.skip(2)?;
    let flags = input.word()?;
    // The alias, then the metadata.
    input.chunk()?;
    input.chunk()?;
    let mut files = Vec::new();
    let mut contents = end;
    for _ in 0..count {
        input.chunk()?;
        input.skip(8)?;
        let start = contents;
        contents = start.checked_add(input.word()? as usize)?;
        let crc = input.at;
        input.skip(4)?;
        let compressed = input.word()? & COMPRESSED != 0;
        input.chunk()?;
        files.push(StoredFile {
            contents: start..contents,
            crc,
            compressed,
        });
    }
    if input.at != end || contents > bytes.len() {
        return None;
    }
    let signature = if flags & SIGNED != 0 {
        let tail = bytes[contents..].last_chunk::<8>()?;
        if !ends_signed(tail) {
            return None;
        }
        let kind = u32::from_le_bytes(*tail.first_chunk()?);
        let len = match kind {
            1 => Some(16),
            2 => Some(20),
            3 => Some(32),
            4 => Some(64),
            _ => None,
        };
        if len.is_some_and(|len| contents + len + 8 != bytes.len()) {
            return None;
        }
        Some(Signature { kind, at: contents })
    } else if contents == bytes.len() {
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
