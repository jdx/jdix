// zsh wordcode (`.zwc`), as `zcompile` writes it. A file holds the dump
// twice, in the writer's byte order and then swapped, so either kind of host
// can map it. Each copy starts with a 12-word prelude: the magic word, a
// flags byte and the 24-bit byte offset of the other copy, and the zsh
// version. A header per function follows, six words and its NUL-terminated
// name, padded to a word. The first header word, the start of the first
// function's code, also gives the length of all headers. Each function's
// wordcode is followed by its string table, which `strs` locates.
//
// zsh stores unquoted words tokenized: `-` in a store path becomes the Dash
// token, `=` Equals and `?` Quest. A literal scan would miss such paths and
// leave them pointing at the store. Scan the strings with those tokens read
// back as text, and write the replacement as plain text, which zsh reads
// literally. Only references in names and string tables are rewritten. Any
// other mention of the store directory is refused.

use crate::paths::STORE;
use crate::{invalid, unsupported};
use std::io;
use std::ops::Range;

const MAGIC: u32 = 0x0405_0607;
const PRELUDE: usize = 12;
const HEADER: usize = 6;
// Prelude flag: the copy in the other byte order.
const OTHER: u8 = 2;

const DASH: u8 = 0x9b;
const EQUALS: u8 = 0x8d;
const QUEST: u8 = 0x97;

/// Whether the file starts like a zsh wordcode dump, in either byte order.
pub(crate) fn is_wordcode(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && endian(&bytes[..4]).is_some()
}

#[derive(Clone, Copy)]
enum Endian {
    Little,
    Big,
}

fn endian(magic: &[u8]) -> Option<Endian> {
    let magic: [u8; 4] = magic.try_into().ok()?;
    if u32::from_le_bytes(magic) == MAGIC {
        Some(Endian::Little)
    } else if u32::from_be_bytes(magic) == MAGIC {
        Some(Endian::Big)
    } else {
        None
    }
}

fn malformed() -> io::Error {
    invalid("malformed zsh wordcode")
}

/// One copy of the dump, at `base` in the file.
struct Copy<'a> {
    bytes: &'a [u8],
    base: usize,
    endian: Endian,
}

impl Copy<'_> {
    fn word(&self, index: usize) -> io::Result<usize> {
        let at = index.checked_mul(4).ok_or_else(malformed)?;
        let word: [u8; 4] = self
            .bytes
            .get(at..at + 4)
            .ok_or_else(malformed)?
            .try_into()
            .unwrap();
        let word = match self.endian {
            Endian::Little => u32::from_le_bytes(word),
            Endian::Big => u32::from_be_bytes(word),
        };
        Ok(word as usize)
    }

    /// The names and string tables, as file ranges, with each name's
    /// function-name offset (zsh's tail, after its last slash).
    fn strings(
        &self,
        names: &mut Vec<(Range<usize>, usize)>,
        tables: &mut Vec<Range<usize>>,
    ) -> io::Result<()> {
        let version = self.bytes.get(8..PRELUDE * 4).ok_or_else(malformed)?;
        let end = version.iter().position(|&b| b == 0).ok_or_else(malformed)?;
        if end == 0 || !version[..end].iter().all(u8::is_ascii_graphic) {
            return Err(malformed());
        }
        let headers = self.word(PRELUDE)?;
        if headers < PRELUDE + HEADER + 1
            || headers
                .checked_mul(4)
                .is_none_or(|end| end > self.bytes.len())
        {
            return Err(malformed());
        }
        let mut at = PRELUDE;
        while at < headers {
            let start = self.word(at)?;
            let len = self.word(at + 1)?;
            let strs = self.word(at + 3)?;
            let size = self.word(at + 4)?;
            let tail = self.word(at + 5)? >> 2;
            if size <= HEADER || at + size > headers {
                return Err(malformed());
            }
            let name = (at + HEADER) * 4..(at + size) * 4;
            let name_len = self.bytes[name.clone()]
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(malformed)?;
            if tail > name_len {
                return Err(malformed());
            }
            names.push((
                self.base + name.start..self.base + name.start + name_len,
                tail,
            ));
            let code = start.checked_mul(4).ok_or_else(malformed)?;
            let code_end = code.checked_add(len).ok_or_else(malformed)?;
            if start < headers || strs > len || code_end > self.bytes.len() {
                return Err(malformed());
            }
            tables.push(self.base + code + strs..self.base + code_end);
            at += size;
        }
        if at != headers {
            return Err(malformed());
        }
        Ok(())
    }
}

/// The copies of the dump: the writer's, then any in the other byte order.
fn copies(bytes: &[u8]) -> io::Result<Vec<Copy<'_>>> {
    let prelude = |at: usize| {
        let copy = bytes.get(at..).filter(|b| b.len() >= (PRELUDE + 1) * 4);
        copy.and_then(|b| Some((b, endian(&b[..4])?, b[4], b[5..8].to_vec())))
    };
    if !bytes.len().is_multiple_of(4) {
        return Err(malformed());
    }
    let (_, first, flags, other) = prelude(0).ok_or_else(malformed)?;
    if flags & OTHER != 0 {
        return Err(malformed());
    }
    let other = usize::from(other[0]) | usize::from(other[1]) << 8 | usize::from(other[2]) << 16;
    if other == 0 {
        return Ok(vec![Copy {
            bytes,
            base: 0,
            endian: first,
        }]);
    }
    // The first copy ends where the other starts, so it must hold its own
    // prelude and every header its first header word counts.
    let headers = Copy {
        bytes,
        base: 0,
        endian: first,
    }
    .word(PRELUDE)?;
    if headers < PRELUDE + HEADER + 1 || headers.checked_mul(4).is_none_or(|end| end > other) {
        return Err(malformed());
    }
    let (_, second, flags, _) = prelude(other).ok_or_else(malformed)?;
    if !other.is_multiple_of(4)
        || flags & OTHER == 0
        || matches!(
            (first, second),
            (Endian::Little, Endian::Little) | (Endian::Big, Endian::Big)
        )
    {
        return Err(malformed());
    }
    Ok(vec![
        Copy {
            bytes: &bytes[..other],
            base: 0,
            endian: first,
        },
        Copy {
            bytes: &bytes[other..],
            base: other,
            endian: second,
        },
    ])
}

/// The end of a store reference whose store directory ends at `at`: past
/// the slash and the object name that follow, read detokenized.
fn reference_end(bytes: &[u8], mut at: usize) -> usize {
    if bytes.get(at) != Some(&b'/') {
        return at;
    }
    at += 1;
    while bytes.get(at).is_some_and(|&b| {
        let b = detokenize(b);
        b.is_ascii_alphanumeric() || b"+-._?=".contains(&b)
    }) {
        at += 1;
    }
    at
}

fn detokenize(b: u8) -> u8 {
    match b {
        DASH => b'-',
        EQUALS => b'=',
        QUEST => b'?',
        b => b,
    }
}

/// Rewrites store references in each name and string table with `rewrite`,
/// and returns whether any changed. A replacement must be printable ASCII,
/// which needs no metafication and reads literally. A function name must
/// stay as it was.
pub(crate) fn rewrite(
    bytes: &mut [u8],
    mut rewrite: impl FnMut(&mut [u8]) -> io::Result<bool>,
) -> io::Result<bool> {
    let store = STORE.trim_end_matches('/');
    if memchr::memmem::find(bytes, store.as_bytes()).is_none() {
        return Ok(false);
    }
    let mut names = Vec::new();
    let mut tables = Vec::new();
    for copy in copies(bytes)? {
        copy.strings(&mut names, &mut tables)?;
    }
    let inside = |range: &Range<usize>| {
        names
            .iter()
            .map(|(name, _)| name)
            .chain(&tables)
            .any(|r| r.start <= range.start && range.end <= r.end)
    };
    // The whole reference, through its object name, must lie in one name or
    // string table. Otherwise the rewrite would see only part of it and
    // leave the rest pointing at the store.
    for at in memchr::memmem::find_iter(bytes, store.as_bytes()) {
        if !inside(&(at..reference_end(bytes, at + store.len()))) {
            return Err(unsupported("store reference outside zsh wordcode strings"));
        }
    }
    let mut changed = false;
    for (range, tail) in names
        .iter()
        .map(|(r, t)| (r, Some(*t)))
        .chain(tables.iter().map(|r| (r, None)))
    {
        let original: Vec<u8> = bytes[range.clone()]
            .iter()
            .map(|&b| detokenize(b))
            .collect();
        let mut text = original.clone();
        if !rewrite(&mut text)? {
            continue;
        }
        let target = &mut bytes[range.clone()];
        for (at, (&new, &old)) in text.iter().zip(&original).enumerate() {
            if new != old {
                if !(new == b' ' || new.is_ascii_graphic()) {
                    return Err(unsupported("non-ASCII store path in zsh wordcode"));
                }
                target[at] = new;
                changed = true;
            }
        }
        // zsh finds a function by the name after the last slash.
        if let Some(tail) = tail {
            let last = |name: &[u8]| name.iter().rposition(|&b| b == b'/').map_or(0, |at| at + 1);
            if last(&text) != tail || text[tail..] != original[tail..] {
                return Err(unsupported(
                    "zsh wordcode names a function by its store path",
                ));
            }
        }
    }
    Ok(changed)
}
