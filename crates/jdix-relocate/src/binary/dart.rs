// The snapshots of Dart's VM, such as `flutter_tools.snapshot`: a program that was
// compiled while it ran once. One has the address of every source file it was made
// from, and with nixpkgs those are in the packages of the store that had the sources.
// They stay as they are, the only store paths that relocation keeps on purpose (only
// `relocate_store`, which gives the whole store another place, renames them too):
//
// - They are only names. The VM shows them in its debugger and finds a library by one.
//   The sources aren't needed to run the program, and Flutter's own are named by a
//   folder that existed only while it was built.
// - They can't be rewritten in place. Each string in the heap has a hash of its text,
//   and the table of all symbols is in the order of those hashes, which also numbers the
//   references to them in the rest of the file.
//
// Dart describes the kernel's format in `pkg/kernel/binary.md`. The rest was established
// from the snapshots of Flutter 3.29 to 3.50 in nixpkgs. An address is in two places:
//
// - as a string of the heap, at a multiple of 16: the class and other marks in four
//   bytes, the hash of the text in four, twice its length in eight, the text, and zeros
//   up to the next multiple of 16,
// - in the kernel, which is a tree of the program, with numbers in big endian. It ends with
//   the offsets of its parts, those of the libraries and one more, the number of libraries,
//   and its size. One part has the source files: their number, for each the length of the
//   address, the address and more, and at the end the offset of each file.
//
// A store path anywhere else, or in any other text, is refused.

use super::zipapp::has_wide_reference;
use crate::{paths, unsupported};
use std::collections::HashMap;
use std::io;
use std::ops::Range;

const SNAPSHOT: &[u8] = &[0xdc, 0xdc, 0xf6, 0xf6];
const KERNEL: &[u8] = &[0x90, 0xab, 0xcd, 0xef];
const SCHEME: &[u8] = b"file://";

/// How many kernels are read. A snapshot of Flutter has two.
const MAX_KERNELS: usize = 16;

/// How many source files a kernel can have. Flutter's have up to 2,442.
const MAX_SOURCES: usize = 65_536;

/// How many parts a kernel names, or more. Versions 122 to 141 have up to ten.
const PARTS: usize = 12;

pub(super) fn is_snapshot(head: &[u8]) -> bool {
    head.starts_with(SNAPSHOT)
}

/// Refuses a snapshot with a store path that is not in the address of a Dart source file
/// of a package.
pub(super) fn check(bytes: &[u8]) -> io::Result<()> {
    let refused = || {
        unsupported(
            "store path in a Dart snapshot that is not the address of a package's source file",
        )
    };
    // Dart also has strings with two bytes for each character.
    if has_wide_reference(bytes) {
        return Err(refused());
    }
    let mut sources = None;
    let mut offset = 0;
    while let Some(found) = paths::next_reference(bytes, offset) {
        offset = found.end;
        let text = found.start.checked_sub(SCHEME.len()).and_then(|start| {
            heap_string(bytes, start).or_else(|| {
                let sources = sources.get_or_insert_with(|| sources_of(bytes));
                Some(start..*sources.get(&start)?)
            })
        });
        if !text.is_some_and(|text| is_source(&bytes[text])) {
            return Err(refused());
        }
    }
    Ok(())
}

/// Whether `text` is `file:///nix/store/<hash>-pub-<name>/<path>.dart`, and nothing else.
fn is_source(text: &[u8]) -> bool {
    let plain = |part: &[u8]| {
        let known = |b: &u8| b.is_ascii_alphanumeric() || b"+-._".contains(b);
        !part.is_empty() && part.iter().all(known) && part != b"." && part != b".."
    };
    let path = text
        .strip_prefix(SCHEME)
        .and_then(|path| path.strip_prefix(paths::STORE.as_bytes()));
    let Some((hash, name)) = path.and_then(|path| path.split_at_checked(32)) else {
        return false;
    };
    let mut parts = name.split(|b| *b == b'/');
    let package = parts.next().and_then(|name| name.strip_prefix(b"-pub-"));
    let parts: Vec<_> = parts.collect();
    hash.iter().all(|b| paths::NIX32.contains(b))
        && package.is_some_and(plain)
        && parts.iter().all(|part| plain(part))
        && (parts.last()).is_some_and(|file| file.len() > 5 && file.ends_with(b".dart"))
}

/// The string of the heap that starts at `start`, if there is one.
fn heap_string(bytes: &[u8], start: usize) -> Option<Range<usize>> {
    if !start.is_multiple_of(16) {
        return None;
    }
    let head = bytes.get(start.checked_sub(12)?..start)?;
    let hash = u32::from_le_bytes(head[..4].try_into().ok()?);
    let twice = u64::from_le_bytes(head[4..].try_into().ok()?);
    let len = usize::try_from(twice / 2).ok()?;
    let end = start.checked_add(len)?;
    let text = bytes.get(start..end)?;
    let rest = bytes.get(end..end.checked_next_multiple_of(16)?)?;
    let sound = twice.is_multiple_of(2) && rest.iter().all(|b| *b == 0) && hash_of(text) == hash;
    sound.then_some(start..end)
}

/// Bob Jenkins' one-at-a-time hash in 30 bits, as Dart computes it. Zero stands for a
/// string without one.
fn hash_of(text: &[u8]) -> u32 {
    let mut hash = 0_u32;
    for byte in text {
        hash = hash.wrapping_add(u32::from(*byte));
        hash = hash.wrapping_add(hash << 10);
        hash ^= hash >> 6;
    }
    hash = hash.wrapping_add(hash << 3);
    hash ^= hash >> 11;
    hash = hash.wrapping_add(hash << 15);
    (hash & ((1 << 30) - 1)).max(1)
}

/// Where the address of each source file in the kernels starts and ends.
fn sources_of(bytes: &[u8]) -> HashMap<usize, usize> {
    // Other bytes can look like the size, but then no part has the source files.
    (KERNEL.len()..=bytes.len())
        .filter_map(|end| {
            let start = end.checked_sub(number(bytes, end - 4)?)?;
            let kernel = &bytes[start..end];
            kernel.starts_with(KERNEL).then_some((start, kernel))
        })
        .take(MAX_KERNELS)
        .filter_map(|(start, kernel)| Some((start, sources(kernel)?)))
        .flat_map(|(start, sources)| {
            (sources.into_iter()).map(move |it| (start + it.start, start + it.end))
        })
        .collect()
}

/// The addresses of the source files of `kernel`, or None if it doesn't add up.
fn sources(kernel: &[u8]) -> Option<Vec<Range<usize>>> {
    let libraries = number(kernel, kernel.len().checked_sub(8)?)?;
    let parts = kernel
        .len()
        .checked_sub(8 + 4 * libraries.checked_add(1)?)?;
    let mut parts: Vec<_> = (1..=PARTS)
        .filter_map(|n| number(kernel, parts.checked_sub(4 * n)?))
        .collect();
    parts.sort_unstable();
    parts.windows(2).find_map(|part| {
        let (start, end) = (part[0], part[1]);
        let count = number(kernel, start)?;
        let index = end.checked_sub(count.checked_mul(4)?)?;
        // The first one directly follows the number of files.
        if count == 0 || count > MAX_SOURCES || number(kernel, index)? != start + 4 {
            return None;
        }
        let mut last = start;
        (0..count)
            .map(|n| {
                let at = number(kernel, index + 4 * n)?;
                let text = counted(kernel, at)?;
                (last < at && text.end <= index).then_some(())?;
                last = at;
                Some(text)
            })
            .collect()
    })
}

fn number(kernel: &[u8], at: usize) -> Option<usize> {
    let number = kernel.get(at..at.checked_add(4)?)?;
    usize::try_from(u32::from_be_bytes(number.try_into().ok()?)).ok()
}

/// The bytes at `at` with their number in front, which has one, two or four bytes.
fn counted(kernel: &[u8], at: usize) -> Option<Range<usize>> {
    let first = *kernel.get(at)?;
    let (start, len) = match first >> 6 {
        0 | 1 => (at + 1, usize::from(first)),
        2 => {
            let second = *kernel.get(at + 1)?;
            (at + 2, usize::from(first & 0x3f) << 8 | usize::from(second))
        }
        _ => (at + 4, number(kernel, at)? & 0x3fff_ffff),
    };
    let end = start.checked_add(len)?;
    (end <= kernel.len()).then_some(start..end)
}
