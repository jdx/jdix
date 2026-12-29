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
//! after the package, and stay.
//!
//! On x86-64 the end of the string can also be in an instruction:
//!
//! ```text
//! movdqa xmm0, [/nix/store/<hash>-bind]; ...; mov dword ptr [rax + 0x2f], "d-9."
//! ```
//!
//! An alias keeps the name of its object, so the instruction stays as it is. A
//! third rule rewrites the constants before it. Store paths that are only in
//! instructions are not looked for.
use crate::paths::{NAME_AT, Paths, name_byte, next_reference};
use object::read::elf::{FileHeader, ProgramHeader};
use object::{Endianness, elf};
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
    // The first rule is about names of objects, the others about other names.
    let mut patches = repeated_names(bytes, paths, &visible);
    patches.extend(cut_names(bytes, paths, &visible));
    let stored = stored_ends(bytes, paths, &visible, &patches);
    patches.extend(stored);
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
/// the name is that object's up to the end of a constant, and the next
/// constant repeats the end of that and completes the name. The path can start
/// inside a constant, after other text of the same string.
fn cut_names(bytes: &[u8], paths: &Paths, visible: &[Visible]) -> Patches {
    let mut patches = Patches::new();
    for reference in visible {
        let start = reference.start;
        let key = key(bytes, reference);
        if paths.object(key).is_some() {
            continue;
        }
        let mut found = Vec::new();
        for (source, target) in paths.with_hash_of(key) {
            let source = source.as_bytes();
            for cut in (first_cut(start)..source.len()).step_by(CONSTANT) {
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

/// The length of a path that starts at `start`, up to the first end of a
/// constant after the start of its name.
fn first_cut(start: usize) -> usize {
    (start + NAME_AT + 2).next_multiple_of(CONSTANT) - start
}

/// A name cut between a constant and an instruction.
struct Cut<'a> {
    start: usize,
    /// How much of the path is in constants.
    len: usize,
    source: &'a [u8],
    target: &'a [u8],
    /// Where the paths are the same from.
    kept: usize,
}

/// Names cut between a constant and an instruction. The hash names an object of
/// the closure, the name is that object's up to the end of a constant, and the
/// code writes the rest of it. That has to be the same in the new path.
fn stored_ends<'a>(
    bytes: &'a [u8],
    paths: &'a Paths,
    visible: &[Visible],
    done: &Patches,
) -> Patches {
    let mut cuts = Vec::new();
    for reference in visible {
        let start = reference.start;
        let key = key(bytes, reference);
        if done.contains_key(&start) || paths.object(key).is_some() {
            continue;
        }
        let mut objects = paths.with_hash_of(key);
        let (Some((source, target)), None) = (objects.next(), objects.next()) else {
            continue;
        };
        let source = source.as_bytes();
        let same = source.iter().zip(&bytes[start..]);
        let same = same.take_while(|(a, b)| a == b).count();
        // The next constant can start like the rest of the name by chance.
        let Some(len) = (first_cut(start)..=same).step_by(CONSTANT).last() else {
            continue;
        };
        let ends = source.iter().rev().zip(target.iter().rev());
        cuts.push(Cut {
            start,
            len,
            source,
            target,
            kept: source.len() - ends.take_while(|(a, b)| a == b).count(),
        });
    }
    if cuts.is_empty() {
        return Patches::new();
    }
    let ends = cuts.iter().flat_map(Cut::ends);
    let mut ends = Ends(ends.map(|end| (end, false)).collect());
    for code in x86_64_code(bytes) {
        ends.find(code);
    }
    cuts.iter()
        .filter(|cut| cut.ends().any(|end| ends.0[&end]))
        .map(|cut| (cut.start, cut.target[..cut.len].to_vec()))
        .collect()
}

impl<'a> Cut<'a> {
    /// The instructions that can write the rest of the name. They can repeat
    /// some of the last constant.
    fn ends(&self) -> impl Iterator<Item = End<'a>> {
        (self.kept.max(self.len - 7)..=self.len).flat_map(|from| {
            let rest = &self.source[from..];
            let offset = (self.start + from) % CONSTANT;
            let short = End::Short(offset, &rest[..rest.len().min(4)]);
            // Less in a register is too little to tell.
            let wide = (rest.len() >= 3).then(|| End::Wide(&rest[..rest.len().min(8)]));
            wide.into_iter()
                .chain((from + 4 > self.len).then_some(short))
        })
    }
}

/// The rest of a name, or as much of it as fits in an instruction.
#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum End<'a> {
    /// `movabs` puts it in a register.
    Wide(&'a [u8]),
    /// `mov` writes it to memory. A string starts where its first constant is
    /// written, so the offset is known modulo the size of a constant.
    Short(usize, &'a [u8]),
}

/// The ends to look for, and whether the code has them.
struct Ends<'a>(BTreeMap<End<'a>, bool>);

impl<'a> Ends<'a> {
    fn find(&mut self, code: &'a [u8]) {
        for at in 0..code.len() {
            match code[at..] {
                // movabs r64, imm64
                [0x48..=0x49, 0xb8..=0xbf, ref rest @ ..] => {
                    if let Some(text) = rest.first_chunk::<8>() {
                        self.found(text, End::Wide);
                    }
                }
                // mov [r + disp8], imm. For rsp and r12 there is one more byte.
                [op @ 0xc6..=0xc7, modrm @ 0x40..=0x47, ref rest @ ..] => {
                    let rest = &rest[usize::from(modrm == 0x44).min(rest.len())..];
                    // A prefix for 2 bytes, which a REX prefix can follow.
                    let before = &code[at.saturating_sub(2)..at];
                    let two = matches!(before, [.., 0x66] | [0x66, 0x40..=0x4f]);
                    let size = match op {
                        0xc6 => 1,
                        _ if two => 2,
                        _ => 4,
                    };
                    if let Some((&offset, rest)) = rest.split_first()
                        && let Some(text) = rest.get(..size)
                    {
                        let offset = usize::from(offset) % CONSTANT;
                        self.found(text, |text| End::Short(offset, text));
                    }
                }
                _ => {}
            }
        }
    }

    /// Note an instruction with `text`, in which the name can end.
    fn found(&mut self, text: &'a [u8], end: impl Fn(&'a [u8]) -> End<'a>) {
        for len in 1..=text.len() {
            if text.get(len).is_none_or(|&byte| !name_byte(byte))
                && let Some(found) = self.0.get_mut(&end(&text[..len]))
            {
                *found = true;
            }
        }
    }
}

/// The executable segments of an x86-64 program.
fn x86_64_code(bytes: &[u8]) -> Vec<&[u8]> {
    let Ok(header) = elf::FileHeader64::<Endianness>::parse(bytes) else {
        return Vec::new();
    };
    let Ok(endian) = header.endian() else {
        return Vec::new();
    };
    if header.e_machine(endian) != elf::EM_X86_64 {
        return Vec::new();
    }
    // The caller refuses a changed file whose tables can't be read.
    let segments = header.program_headers(endian, bytes).unwrap_or_default();
    let mut ranges: Vec<_> = segments
        .iter()
        .filter(|segment| segment.p_type(endian) == elf::PT_LOAD)
        .filter(|segment| segment.p_flags(endian).0 & elf::PF_X.0 != 0)
        .map(|segment| segment.file_range(endian))
        .collect();
    // Read each byte once, also in a hostile file.
    ranges.sort_unstable();
    let mut read = 0;
    ranges
        .into_iter()
        .filter_map(|(offset, size)| {
            let from = read.max(offset.min(bytes.len() as u64));
            read = from.max(offset.saturating_add(size).min(bytes.len() as u64));
            bytes.get(from as usize..read as usize)
        })
        .collect()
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
