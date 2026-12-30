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
//! rules find those that directly follow the store path they repeat. The same
//! bytes anywhere else are often other text, such as a build directory named
//! after the package, and stay. Neither rule covers 8-byte constants, which
//! are inside instructions and too short to identify.
use crate::paths::{Paths, name_byte, next_reference};
use std::collections::{BTreeMap, BTreeSet};

/// The size and alignment of a constant.
const CONSTANT: usize = 16;

/// New bytes by offset.
pub(super) type Patches = BTreeMap<usize, Vec<u8>>;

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
/// Returns what it wrote.
pub(super) fn rewrite(bytes: &mut [u8], paths: &Paths) -> Patches {
    let visible = visible(bytes);
    // The first rule is about names of objects, the second about other names.
    let mut patches = repeated_names(bytes, paths, &visible);
    patches.extend(cut_names(bytes, paths, &visible));
    for (at, new) in &patches {
        bytes[*at..at + new.len()].copy_from_slice(new);
    }
    patches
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

/// The last constant of a path whose store name ends before it. The file also
/// names a path whole that starts with the same constants, and the last one
/// repeats the end of those and continues that path.
fn repeated_names(bytes: &[u8], paths: &Paths, visible: &[Visible]) -> Patches {
    // The references to objects, with their relocated path and all the text
    // that can share a constant with the store name.
    let named: Vec<_> = visible
        .iter()
        .filter_map(|reference| {
            let (source, target) = paths.object(key(bytes, reference))?;
            let end = reference
                .end
                .min(reference.start + source.len() + CONSTANT - 1);
            Some((reference, target, &bytes[reference.start..end]))
        })
        .collect();
    let texts: BTreeSet<&[u8]> = named.iter().map(|&(.., text)| text).collect();
    let mut patches = Patches::new();
    for &(reference, target, own) in &named {
        let (start, name) = (reference.start, target.len());
        // The only step that leaves less than a constant after the name.
        let cut = name.next_multiple_of(CONSTANT);
        let at = start + cut;
        if !start.is_multiple_of(CONSTANT) || reference.end < at {
            continue;
        }
        let Some(constant) = bytes.get(at..at + CONSTANT) else {
            continue;
        };
        let head = &bytes[start..at];
        for from in cut - (CONSTANT - 1)..name {
            let (repeated, rest) = constant.split_at(cut - from);
            if !head.ends_with(repeated) {
                continue;
            }
            let whole = [head, rest].concat();
            // Not this path itself, whose name may repeat the same bytes.
            let named = texts
                .range(whole.as_slice()..)
                .take_while(|text| text.starts_with(&whole))
                .any(|&text| text != own);
            if named {
                patches.insert(at, target[from..].to_vec());
                break;
            }
        }
    }
    patches
}
