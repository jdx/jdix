//! V8 startup snapshots inside a program.
//!
//! Node.js starts from a V8 heap that its build saved in the `node` program.
//! Since 18.13 and 19.3 that heap is not compressed, and `process.config` puts
//! store paths into it. A snapshot records a checksum of itself, which the V8
//! versions in Node.js 18, 19 and 20 compare at every start. They abort if it
//! differs.
//!
//! The layout is in V8's `src/snapshot/snapshot.cc` and `snapshot-data.h`:
//! little-endian words, except for the version.
//!
//! ```text
//! contexts, rehashable, checksum, version (64 bytes, padded with NULs),
//! the offset of the read-only part, of the shared heap, of each context,
//! padding to 8 bytes,
//! the startup part, the read-only part, the shared heap, each context
//! ```
//!
//! Each part is a magic number, the length of its data, and that data. The
//! checksum covers everything from the version on.
//!
//! From Node.js 21 on, V8 does not compare the checksum in a release build. Its
//! snapshots work with the old one and keep it.
use super::word;
use memchr::memmem;
use std::ops::Range;

/// How the versions of V8 start that Node.js 18, 19 and 20 have where they do
/// not compress the snapshot.
const V8: [&[u8]; 3] = [b"10.2.", b"10.8.", b"11.3."];
/// Where the version is, after the first three words.
const VERSION: usize = 12;
const VERSION_LEN: usize = 64;
const CHECKSUM: usize = 8;
/// The most contexts to read. Node.js has four.
const CONTEXTS: usize = 64;

/// The snapshots in a program whose checksum is right. Call this before
/// changing any bytes, and [record] on each afterwards.
pub(crate) fn find(bytes: &[u8]) -> Vec<Range<usize>> {
    let mut found: Vec<_> = V8
        .iter()
        .flat_map(|version| memmem::find_iter(bytes, version))
        .filter_map(|version| {
            let start = version.checked_sub(VERSION)?;
            Some(start..start + length(&bytes[start..])?)
        })
        .collect();
    found.sort_unstable_by_key(|snapshot| snapshot.start);
    // Where the last one ends, so that no byte is summed twice.
    let mut end = 0;
    found.retain(|snapshot| {
        let apart = snapshot.start >= end;
        if apart {
            end = snapshot.end;
        }
        apart && checksum(&bytes[snapshot.clone()]) == word(bytes, snapshot.start + CHECKSUM)
    });
    found
}

/// Whether a file has a version of V8 as a snapshot does, in any byte order.
pub(crate) fn has_version(bytes: &[u8]) -> bool {
    V8.iter()
        .flat_map(|version| memmem::find_iter(bytes, version))
        .any(|at| bytes.get(at..at + VERSION_LEN).is_some_and(is_version))
}

/// Record the checksum of the snapshot at `range`, one that [find] returned,
/// again. Returns the field and what it held if that changed it.
pub(crate) fn record(bytes: &mut [u8], range: Range<usize>) -> Option<Replaced> {
    let snapshot = &mut bytes[range.clone()];
    let sum = checksum(snapshot).to_le_bytes();
    let field = snapshot[CHECKSUM..].first_chunk_mut()?;
    let old = std::mem::replace(field, sum);
    (old != sum).then_some(Replaced {
        at: range.start + CHECKSUM,
        old,
    })
}

/// A checksum field that [record] changed. jdix 1.2 and 1.3 kept the old
/// value, so a prefix they relocated still holds it.
#[derive(Clone, Copy)]
pub(crate) struct Replaced {
    at: usize,
    old: [u8; 4],
}

impl Replaced {
    /// Put the old value back.
    pub(crate) fn undo(self, bytes: &mut [u8]) {
        bytes[self.at..self.at + self.old.len()].copy_from_slice(&self.old);
    }
}

/// The length of the snapshot `bytes` starts with, if every field of its
/// layout holds.
fn length(bytes: &[u8]) -> Option<usize> {
    let word = |at: usize| Some(u32::from_le_bytes(*bytes.get(at..)?.first_chunk()?));
    let contexts = word(0)? as usize;
    // V8 computes the hashes of a rehashable snapshot's strings again. In any
    // other they are stored, and a changed string would not match its own.
    if !(1..=CONTEXTS).contains(&contexts) || word(4)? != 1 {
        return None;
    }
    let offsets = VERSION + VERSION_LEN;
    if !is_version(bytes.get(VERSION..offsets)?) {
        return None;
    }
    let parts = 2 + contexts;
    let mut at = (offsets + 4 * parts).next_multiple_of(8);
    let magic = word(at)?;
    // A constant and the number of V8's external references.
    if magic >> 16 != 0xc0de {
        return None;
    }
    // The startup part has no offset. It ends where the first one points.
    for part in 0..=parts {
        if part > 0 && word(offsets + 4 * (part - 1))? as usize != at || word(at)? != magic {
            return None;
        }
        at = at.checked_add(8)?.checked_add(word(at + 4)? as usize)?;
    }
    (at <= bytes.len()).then_some(at)
}

/// Whether `field` is four numbers with dots, such as `10.2.154.26`, then
/// perhaps an embedder's suffix, such as `-node.39`, then only NULs.
fn is_version(field: &[u8]) -> bool {
    let len = field.iter().take_while(|&&byte| byte != 0).count();
    let (version, padding) = field.split_at(len);
    let numbers = version.split(|&byte| byte == b'-').next().unwrap_or(&[]);
    !padding.is_empty()
        && padding.iter().all(|&byte| byte == 0)
        && version.iter().all(u8::is_ascii_graphic)
        && numbers.split(|&byte| byte == b'.').count() == 4
        && numbers
            .split(|&byte| byte == b'.')
            .all(|number| !number.is_empty() && number.iter().all(u8::is_ascii_digit))
}

/// The Adler-32 of a snapshot from its version on. V8 starts it from 0, not
/// from 1 as zlib's format does.
fn checksum(snapshot: &[u8]) -> u32 {
    let (mut a, mut b) = (0_u32, 0_u32);
    // The most bytes before the sums could overflow, as in zlib.
    for chunk in snapshot[VERSION..].chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    b << 16 | a
}
