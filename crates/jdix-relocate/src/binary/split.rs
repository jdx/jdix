//! Store paths a compiler split into 16-byte constants.
//!
//! GCC and Clang can store a string of known length with 16-byte vector
//! moves. The last move overlaps the one before it, so its constant repeats
//! some of the string, and may start inside a store name:
//!
//! ```text
//! /nix/store/<hash>-patc  -patch-2.7.6/lib
//! ```
//!
//! Such a constant has no store path of its own for a scan to find. Two
//! rules find those a file gives enough evidence of. Neither covers 8-byte
//! constants, which are inside instructions and too short to identify.
use crate::paths::{Paths, STORE, name_byte, next_reference};
use crate::unsupported;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;

/// The size and alignment of a constant.
const CONSTANT: usize = 16;
/// Pieces of store paths one file may name: 128 bytes each of 8,192 paths.
const MAX_PIECES: usize = 1 << 20;

/// New bytes by offset.
type Patches = BTreeMap<usize, Vec<u8>>;

/// A complete store reference in a file.
struct Visible {
    start: usize,
    /// Where its store name ends.
    name_end: usize,
    /// Where the path that starts with it ends.
    end: usize,
}

/// Rewrite the constants of an ELF file that hold part of a store name.
/// Call this before the references, which identify them, are rewritten.
pub(super) fn rewrite(bytes: &mut [u8], paths: &Paths) -> io::Result<bool> {
    let visible = visible(bytes);
    let mut patches = cut_names(bytes, paths, &visible);
    for (at, new) in repeated_pieces(bytes, paths, &visible)? {
        // The constant that completes a cut name is settled.
        let settled = patches
            .range(..at + CONSTANT)
            .next_back()
            .is_some_and(|(start, new)| start + new.len() > at);
        if !settled {
            patches.insert(at, new);
        }
    }
    for (at, new) in &patches {
        bytes[*at..at + new.len()].copy_from_slice(new);
    }
    Ok(!patches.is_empty())
}

fn path_byte(byte: u8) -> bool {
    name_byte(byte) || byte == b'/'
}

fn visible(bytes: &[u8]) -> Vec<Visible> {
    let mut found: Vec<Visible> = Vec::new();
    let mut offset = 0;
    loop {
        let next = next_reference(bytes, offset);
        let limit = next.as_ref().map_or(bytes.len(), |next| next.start);
        if let Some(last) = found.last_mut() {
            last.end += bytes[last.end..limit]
                .iter()
                .take_while(|&&byte| path_byte(byte))
                .count();
        }
        let Some(next) = next else { return found };
        offset = next.end;
        found.push(Visible {
            start: next.start,
            name_end: next.end,
            end: next.end,
        });
    }
}

/// Names cut between two constants. The hash names an object of the closure,
/// the name is that object's up to a multiple of 16 bytes, and the next
/// constant repeats the end of that and completes the name.
fn cut_names(bytes: &[u8], paths: &Paths, visible: &[Visible]) -> Patches {
    let mut patches = Patches::new();
    for reference in visible {
        let start = reference.start;
        let key = key(bytes, reference);
        if !start.is_multiple_of(CONSTANT) || paths.object(key).is_some() {
            continue;
        }
        let mut found = Vec::new();
        for (source, target) in paths.with_hash_of(key) {
            let source = source.as_bytes();
            for cut in (CONSTANT..source.len()).step_by(CONSTANT) {
                let Some(constant) = bytes.get(start + cut..start + cut + CONSTANT) else {
                    break;
                };
                if bytes[start..start + cut] != source[..cut] {
                    break;
                }
                for repeated in 1..CONSTANT {
                    let from = cut - repeated;
                    let rest = &source[from..];
                    if constant.starts_with(rest)
                        && constant.get(rest.len()).is_none_or(|&b| !name_byte(b))
                    {
                        found.push((target, cut, from));
                    }
                }
            }
        }
        if let [(target, cut, from)] = found[..] {
            patches.insert(start, target[..cut].to_vec());
            patches.insert(start + cut, target[from..].to_vec());
        }
    }
    patches
}

/// The text of a scanned reference, whose bytes are all ASCII.
fn key<'a>(bytes: &'a [u8], reference: &Visible) -> &'a str {
    std::str::from_utf8(&bytes[reference.start..reference.name_end]).expect("ASCII store path")
}

/// Constants equal to 16 bytes of a path the file also names whole. Those
/// bytes include some of its store name, and nothing else is as good a match.
fn repeated_pieces(bytes: &[u8], paths: &Paths, visible: &[Visible]) -> io::Result<Patches> {
    let mut seen = BTreeSet::new();
    // Each path with its relocated spelling, and its pieces: the path's
    // index, and the piece's offset in it.
    let mut texts: Vec<(&[u8], Vec<u8>)> = Vec::new();
    let mut pieces: HashMap<&[u8], Vec<(usize, usize)>> = HashMap::new();
    let mut count = 0;
    for reference in visible {
        let Some((source, target)) = paths.object(key(bytes, reference)) else {
            continue;
        };
        // Later bytes share no constant with the store name.
        let end = reference
            .end
            .min(reference.start + source.len() + CONSTANT - 1);
        let text = &bytes[reference.start..end];
        if !seen.insert(text) {
            continue;
        }
        for (from, piece) in text.windows(CONSTANT).enumerate().take(source.len()) {
            if from + CONSTANT > STORE.len() {
                pieces.entry(piece).or_default().push((texts.len(), from));
                count += 1;
            }
        }
        if count > MAX_PIECES {
            return Err(unsupported("too many store paths in one ELF file"));
        }
        let mut new = target.to_vec();
        new.extend_from_slice(&text[source.len()..]);
        texts.push((text, new));
    }
    let mut patches = Patches::new();
    if pieces.is_empty() {
        return Ok(patches);
    }
    let (constants, _) = bytes.as_chunks::<CONSTANT>();
    for (index, constant) in constants.iter().enumerate() {
        if !constant.iter().all(|&byte| path_byte(byte)) {
            continue;
        }
        let Some(candidates) = pieces.get(constant.as_slice()) else {
            continue;
        };
        let at = index * CONSTANT;
        let before = visible.partition_point(|reference| reference.start < at + CONSTANT);
        let last = before.checked_sub(1).map(|last| &visible[last]);
        // A visible store path is rewritten as a whole.
        if last.is_some_and(|reference| reference.name_end > at) {
            continue;
        }
        // Inside a longer path, only a constant that continues it counts:
        // what comes before is the start of the path, and it repeats some.
        let head = last
            .filter(|reference| reference.end > at)
            .map(|reference| &bytes[reference.start..at]);
        let mut found = candidates
            .iter()
            .filter(|&&(text, from)| {
                head.is_none_or(|head| texts[text].0.starts_with(head) && from < head.len())
            })
            .map(|&(text, from)| &texts[text].1[from..from + CONSTANT]);
        let Some(new) = found.next() else { continue };
        if found.any(|other| other != new) {
            return Err(unsupported(format!(
                "a 16-byte constant could be part of several store paths: {}",
                String::from_utf8_lossy(constant)
            )));
        }
        patches.insert(at, new.to_vec());
    }
    Ok(patches)
}
