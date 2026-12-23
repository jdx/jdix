// The memory dumps of TeX (`tex.fmt`) and Metafont (`mf.base`) in TeX Live,
// which have the names of the files that were read to make them. Knuth's
// `tex.web` (parts 1299 to 1329) and `mf.web` describe the parts of a dump:
//
// - constants of the program, all as numbers of four big-endian bytes,
// - the string pool: its size `pool_ptr`, the number `str_ptr` of strings,
//   the start of each string and the end of the last one, then the bytes,
// - memory, tables and fonts, which refer to strings by number,
// - the number 69069.
//
// TeX Live's programs start with more. That was established from the dumps in
// nixpkgs 22.11 to 26.05: `W2TX` or `W2MF`, the length of the program's name
// with its NULs, the name, three tables of 256 characters, and 12 numbers in
// TeX, among them the marks of MLTeX and encTeX, or 6 in Metafont.
//
// Nothing has a checksum of the pool: the one that the programs compare is
// that of their own messages. So an equal-width rewrite keeps a dump valid.
//
// Only the strings that the programs make for a file they read are rewritten:
// one after the other its name, its directory with the slash, and in TeX the
// name again. Any other string is refused, also one with the same text. It
// could be the name of a control sequence, which TeX finds by a hash of the
// name, or a font's directory. So is a path in the text of a macro, which is
// a list of characters in TeX's memory.
//
// The other engines compress their formats, which are not read here.

use crate::{paths, unsupported};
use memchr::memmem;
use std::io;
use std::ops::Range;

const END: u32 = 69069;

/// The largest number in TeX's memory, which marks an empty node.
const MAX_HALFWORD: usize = 268_435_455;

pub(super) fn is_dump(head: &[u8]) -> bool {
    // The length after the mark is small. Text has no NUL.
    head.starts_with(b"W2TX\0") || head.starts_with(b"W2MF\0")
}

/// Rewrites with `rewrite` the names of files in the string pool, and returns
/// whether any changed. Refuses, with nothing changed, a dump that has a store
/// path anywhere else, also in part, or has one and doesn't add up.
pub(super) fn rewrite(
    bytes: &mut [u8],
    mut rewrite: impl FnMut(&mut [u8]) -> io::Result<bool>,
) -> io::Result<bool> {
    let store = memmem::Finder::new(paths::STORE);
    let found = store.find_iter(bytes).count();
    let Some(dump) = Dump::read(bytes) else {
        return match found {
            0 => Ok(false),
            _ => Err(unsupported("unsupported TeX or Metafont dump")),
        };
    };
    let other = || unsupported("store path in a TeX or Metafont dump that is not a file name");
    if dump.spells(bytes, paths::STORE.as_bytes()) || dump.cut(bytes) {
        return Err(other());
    }
    let names = dump.names(bytes).filter(|names| names.len() == found);
    let names = names.ok_or_else(other)?;
    let mut copies = Vec::with_capacity(names.len());
    for name in &names {
        let mut copy = bytes[name.clone()].to_vec();
        rewrite(&mut copy)?;
        // It has one store path, at the start. The prefix can have `/nix/store/` too.
        if copy.starts_with(paths::STORE.as_bytes()) {
            return Err(other());
        }
        copies.push(copy);
    }
    let changed = !names.is_empty();
    for (name, copy) in names.into_iter().zip(copies) {
        bytes[name].copy_from_slice(&copy);
    }
    Ok(changed)
}

struct Dump {
    /// The strings of the pool, in order and without gaps.
    strings: Vec<Range<usize>>,
    /// The end of the pool. Metafont writes its last four bytes again after
    /// the last whole four, which end at `whole`, unless that is all.
    end: usize,
    whole: usize,
    /// TeX's nodes of one word, among them the characters of macros, and the
    /// address of the first.
    tokens: Option<(usize, Range<usize>)>,
}

impl Dump {
    fn read(bytes: &[u8]) -> Option<Self> {
        let mut input = Reader { bytes, at: 4 };
        let tex = bytes.starts_with(b"W2TX");
        let name = input.word()?;
        let name = input.take(name)?;
        let constants = match (tex, &bytes[name]) {
            (true, b"tex\0") => 12,
            (false, b"metafont\0\0\0\0") => 6,
            _ => return None,
        };
        input.take(3 * 256)?;
        let mut numbers = [0; 12];
        for number in &mut numbers[..constants] {
            *number = input.word()?;
        }
        let marks = [numbers[8] as u32, numbers[10] as u32].map(u32::to_be_bytes);
        if tex && (marks != [*b"MLTX", *b"ECTX"] || numbers[1] != MAX_HALFWORD || numbers[3] != 0) {
            return None;
        }
        let (size, count) = (input.word()?, input.word()?);
        let mut starts = Reader {
            bytes,
            at: input.take(count.checked_add(1)?.checked_mul(4)?)?.start,
        };
        let padded = if tex {
            size
        } else {
            size.checked_next_multiple_of(4)?
        };
        let pool = input.take(padded)?.start;
        let mut start = starts.word()?;
        if start != 0 {
            return None;
        }
        let mut strings = Vec::with_capacity(count);
        for _ in 0..count {
            let end = starts.word()?;
            if end < start || end > size {
                return None;
            }
            strings.push(pool + start..pool + end);
            start = end;
        }
        let tokens = match tex {
            true => Some(tokens(&mut input, numbers[4])?),
            false => None,
        };
        let ends = bytes[input.at..].ends_with(&END.to_be_bytes());
        (start == size && ends).then_some(Self {
            strings,
            end: pool + size,
            whole: pool + if tex { size } else { size / 4 * 4 },
            tokens,
        })
    }

    /// The strings with a store path, if they are those of files.
    fn names(&self, bytes: &[u8]) -> Option<Vec<Range<usize>>> {
        let store = memmem::Finder::new(paths::STORE);
        let mut names = Vec::new();
        let mut rest = &self.strings[..];
        while let Some((name, after)) = rest.split_first() {
            if store.find(&bytes[name.clone()]).is_none() {
                rest = after;
                continue;
            }
            let own = if self.tokens.is_some() { 3 } else { 2 };
            let (file, after) = rest.split_at_checked(own)?;
            let [name, directory] = [0, 1].map(|n| &bytes[file[n].clone()]);
            let single = name.starts_with(paths::STORE.as_bytes())
                && store.find_iter(name).count() == 1
                && !name.iter().any(u8::is_ascii_control);
            let end = memchr::memrchr(b'/', name)? + 1;
            let again = file
                .get(2)
                .is_none_or(|again| bytes[again.clone()] == *name);
            if !single || end == name.len() || *directory != name[..end] || !again {
                return None;
            }
            names.extend_from_slice(file);
            rest = after;
        }
        // Metafont reads the repeated bytes last, so no name may be in them.
        let once = match self.whole == self.end {
            true => self.end,
            false => self.end - 4,
        };
        let alone = names.last().is_none_or(|last| last.end <= once);
        alone.then_some(names)
    }

    /// Whether a store path starts before that break and goes on after it.
    fn cut(&self, bytes: &[u8]) -> bool {
        let more = self.end - self.whole;
        let start = self.whole.saturating_sub(paths::STORE.len());
        let last = match more {
            0 => &[][..],
            _ => &bytes[self.whole + 4 - more..self.whole + 4],
        };
        memmem::find(
            &[&bytes[start + 1..self.whole], last].concat(),
            paths::STORE.as_bytes(),
        )
        .is_some()
    }

    /// Whether a list of characters, as in the text of a macro, has `text`.
    /// Each has its code in the low byte, and the address of the next one.
    fn spells(&self, bytes: &[u8], text: &[u8]) -> bool {
        let Some((first, words)) = &self.tokens else {
            return false;
        };
        let words = &bytes[words.clone()];
        let node = |address: usize| {
            let at = address.checked_sub(*first)?.checked_mul(8)?;
            words.get(at..at.checked_add(8)?)
        };
        (0..words.len() / 8).any(|start| {
            let mut address = Some(first + start);
            text.iter().all(|byte| {
                let Some(node) = address.and_then(node) else {
                    return false;
                };
                address = Reader { bytes: node, at: 0 }.word();
                node[7] == *byte
            })
        })
    }
}

/// Reads past TeX's memory as `tex.web` (part 1311) writes it: the nodes of
/// variable size without the free ones between them, then those of one word up
/// to the address `last`. A word has the address of another node before its
/// own number. Returns the address of the first one-word node, and all.
fn tokens(input: &mut Reader, last: usize) -> Option<(usize, Range<usize>)> {
    let (low, first_free) = (input.word()?, input.word()?);
    let (mut start, mut free) = (0, first_free);
    loop {
        // Up to the first two words of a free node.
        input.take(free.checked_sub(start)?.checked_mul(8)?)?;
        let (empty, size) = (input.word()?, input.word()?);
        let (next, _) = (input.word()?, input.word()?);
        if empty != MAX_HALFWORD || size < 2 {
            return None;
        }
        start = free.checked_add(size)?;
        if next == first_free {
            break;
        }
        free = next;
    }
    input.take((low + 1).checked_sub(start)?.checked_mul(8)?)?;
    let (first, mut free) = (input.word()?, input.word()?);
    let count = (last + 1).checked_sub(first)?;
    let words = input.take(count.checked_mul(8)?)?;
    let (_, used) = (input.word()?, input.word()?);
    // The free nodes are a list too, and the rest is in use.
    let mut unused = 0;
    while let Some(at) = free.checked_sub(first).filter(|at| *at < count) {
        unused += 1;
        if unused > count {
            return None;
        }
        free = Reader {
            bytes: input.bytes,
            at: words.start + 8 * at,
        }
        .word()?;
    }
    (first > low && used + unused == count).then_some((first, words))
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take(&mut self, len: usize) -> Option<Range<usize>> {
        let end = self.at.checked_add(len)?;
        self.bytes.get(self.at..end)?;
        Some(std::mem::replace(&mut self.at, end)..end)
    }

    fn word(&mut self) -> Option<usize> {
        let range = self.take(4)?;
        let word = u32::from_be_bytes(self.bytes[range].try_into().unwrap());
        usize::try_from(word).ok()
    }
}
