// The caches that Fontconfig's `fc-cache` writes, one for each directory of
// fonts. Read from its MIT-style licensed sources (`src/fcint.h` and
// `src/fccache.c` of 2.13.1 to 2.18.4) and compared with caches that nixpkgs'
// builds of them write. A 64-bit little-endian one starts with
//
//      0  the number 0xFC02FC04
//      4  the version of the format, also in the file's name
//      8  the size of the file
//     16  where the directory's name is
//     24  where the list of its subdirectories is, and at 32 their number
//     40  where the fonts are
//     48  the directory's modification time, and at 56 its nanoseconds
//
// and since version 11 the release of Fontconfig at 64. The rest is a dump of
// its memory, with offsets for pointers. Every string starts at a multiple of
// eight bytes and ends with a NUL. Those with a path are the directory's name
// and, below it, the names of its subdirectories and font files.
//
// Nothing has a checksum, so an equal-width rewrite keeps a cache valid.
// Fontconfig checks every offset before it uses a cache, so they aren't
// checked again here.

use crate::{paths, unsupported};
use memchr::{memchr, memmem};
use std::io;
use std::ops::Range;

/// The versions in releases. None had version 10.
const VERSIONS: [u32; 5] = [7, 8, 9, 11, 12];

const HEADER_LEN: usize = 64;

pub(super) fn is_cache(head: &[u8]) -> bool {
    head.starts_with(&0xfc02_fc04_u32.to_le_bytes())
}

/// The directory in the store that a cache is for.
pub(crate) fn directory(bytes: &[u8]) -> Option<&[u8]> {
    if !is_cache(bytes) || bytes.len() < HEADER_LEN {
        return None;
    }
    let word = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if !VERSIONS.contains(&version) || word(8) != bytes.len() as u64 {
        return None;
    }
    let start = usize::try_from(word(16)).ok()?;
    if start < HEADER_LEN {
        return None;
    }
    let directory = &bytes[string(bytes, start)?];
    let reference = paths::next_reference(directory, 0)?;
    (reference.start == 0 && !directory.ends_with(b"/")).then_some(directory)
}

/// Rewrites with `rewrite` the names of the directory and what is in it.
/// Refuses, with nothing changed, a cache that has a store path elsewhere.
/// Only for a cache with a store reference.
pub(super) fn rewrite(
    bytes: &mut [u8],
    mut rewrite: impl FnMut(&mut [u8]) -> io::Result<bool>,
) -> io::Result<bool> {
    let directory = directory(bytes).ok_or_else(|| unsupported("unsupported Fontconfig cache"))?;
    let names = memmem::find_iter(bytes, paths::STORE)
        .map(|start| string(bytes, start).filter(|name| is_in(&bytes[name.clone()], directory)))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| {
            unsupported("store path in a Fontconfig cache that is not in its directory")
        })?;
    let mut changed = false;
    for name in names {
        changed |= rewrite(&mut bytes[name])?;
    }
    Ok(changed)
}

/// Whether `name` is `directory` or directly in it.
fn is_in(name: &[u8], directory: &[u8]) -> bool {
    match name.strip_prefix(directory) {
        Some([]) => true,
        Some([b'/', name @ ..]) => !matches!(name, b"" | b"." | b"..") && !name.contains(&b'/'),
        _ => false,
    }
}

/// The string at `start`, without its NUL.
fn string(bytes: &[u8], start: usize) -> Option<Range<usize>> {
    if !start.is_multiple_of(8) {
        return None;
    }
    let len = memchr(0, bytes.get(start..)?)?;
    Some(start..start + len)
}
