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

    /// Add this copy's names, string tables and instructions to `spans`.
    fn spans(&self, spans: &mut Spans) -> io::Result<()> {
        let Spans {
            names,
            tables,
            code: words,
        } = spans;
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
        words.push(self.base..self.base + PRELUDE * 4);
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
            words.push(self.base + at * 4..self.base + (at + HEADER) * 4);
            names.push((
                self.base + name.start..self.base + name.start + name_len,
                tail,
            ));
            let code = start.checked_mul(4).ok_or_else(malformed)?;
            let code_end = code.checked_add(len).ok_or_else(malformed)?;
            if start < headers || strs > len || code_end > self.bytes.len() {
                return Err(malformed());
            }
            words.push(self.base + code..self.base + code + strs);
            tables.push(self.base + code + strs..self.base + code_end);
            at += size;
        }
        if at != headers {
            return Err(malformed());
        }
        Ok(())
    }
}

/// Where a dump's strings and instructions are, as file ranges.
#[derive(Default)]
struct Spans {
    /// Each function's name, with its function-name offset (zsh's tail,
    /// after its last slash).
    names: Vec<(Range<usize>, usize)>,
    /// Each function's string table.
    tables: Vec<Range<usize>>,
    /// The preludes, header words and each function's wordcode, which a
    /// rewrite must leave as they are.
    code: Vec<Range<usize>>,
}

fn spans(bytes: &[u8]) -> io::Result<Spans> {
    let mut spans = Spans::default();
    for copy in copies(bytes)? {
        copy.spans(&mut spans)?;
    }
    Ok(spans)
}

/// The ranges of a dump that no rewrite may change: its preludes, header
/// words and instructions.
#[cfg(feature = "fuzzing")]
pub(crate) fn instructions(bytes: &[u8]) -> io::Result<Vec<Range<usize>>> {
    Ok(spans(bytes)?.code)
}

/// Ranges sorted by start, each with the furthest end up to it, so one
/// binary search finds whether any range covers or touches another.
struct Sorted {
    starts: Vec<usize>,
    ends: Vec<usize>,
}

impl Sorted {
    fn new(ranges: impl IntoIterator<Item = Range<usize>>) -> Self {
        let mut ranges: Vec<_> = ranges.into_iter().filter(|r| !r.is_empty()).collect();
        ranges.sort_unstable_by_key(|r| r.start);
        let mut end = 0;
        let ends = ranges
            .iter()
            .map(|r| {
                end = end.max(r.end);
                end
            })
            .collect();
        Self {
            starts: ranges.iter().map(|r| r.start).collect(),
            ends,
        }
    }

    /// Whether one range holds all of `range`: of those starting at or
    /// before it, the one reaching furthest.
    fn covers(&self, range: &Range<usize>) -> bool {
        let n = self.starts.partition_point(|&start| start <= range.start);
        n > 0 && self.ends[n - 1] >= range.end
    }

    /// Whether any two of the ranges share a byte.
    fn overlap(&self) -> bool {
        (1..self.starts.len()).any(|i| self.starts[i] < self.ends[i - 1])
    }

    /// Whether any range shares a byte with `range`.
    fn touches(&self, range: &Range<usize>) -> bool {
        let n = self.starts.partition_point(|&start| start < range.end);
        !range.is_empty() && n > 0 && self.ends[n - 1] > range.start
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
    while bytes
        .get(at)
        .is_some_and(|&b| crate::paths::name_byte(detokenize(b)))
    {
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
/// and returns whether any changed, or `None` if the file is not a dump
/// whose headers parse, to be read as any other file. A replacement must be
/// printable ASCII, which needs no metafication and reads literally. A
/// function name must stay as it was.
pub(crate) fn rewrite(
    bytes: &mut [u8],
    mut rewrite: impl FnMut(&mut [u8]) -> io::Result<bool>,
) -> io::Result<Option<bool>> {
    let store = STORE.trim_end_matches('/');
    if memchr::memmem::find(bytes, store.as_bytes()).is_none() {
        return Ok(Some(false));
    }
    let Ok(Spans {
        names,
        tables,
        code,
    }) = spans(bytes)
    else {
        return Ok(None);
    };
    // Only a whole reference, read detokenized, can change. A dump with
    // none, such as one that only names the store directory, stays as it is.
    if crate::paths::next_reference(&detokenized(bytes), 0).is_none() {
        return Ok(Some(false));
    }
    let strings = Sorted::new(names.iter().map(|(r, _)| r.clone()).chain(tables.clone()));
    // Each string is rewritten on its own. Two that share bytes could each
    // see part of a reference the other holds whole, and one's edit would
    // hide the reference from the other's checks.
    if strings.overlap() {
        return Err(unsupported("zsh wordcode strings overlap"));
    }
    // A table that also holds instructions, its own function's or
    // another's, would let a rewrite change them.
    let code = Sorted::new(code);
    if names
        .iter()
        .map(|(r, _)| r)
        .chain(&tables)
        .any(|r| code.touches(r))
    {
        return Err(unsupported(
            "zsh wordcode string table overlaps its instructions",
        ));
    }
    // The whole reference, through its object name, must lie in one name or
    // string table. Otherwise the rewrite would see only part of it and
    // leave the rest pointing at the store.
    for at in memchr::memmem::find_iter(bytes, store.as_bytes()) {
        if !strings.covers(&(at..reference_end(bytes, at + store.len()))) {
            return Err(unsupported("store reference outside zsh wordcode strings"));
        }
    }
    // Check every string's references against the original bytes, then
    // write. A refusal leaves the file as it was.
    let mut edits = Vec::new();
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
        for (&new, &old) in text.iter().zip(&original) {
            if new != old && !(new == b' ' || new.is_ascii_graphic()) {
                return Err(unsupported("non-ASCII store path in zsh wordcode"));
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
        edits.push((range.start, text, original));
    }
    let mut changed = false;
    for (start, text, original) in edits {
        for (at, (&new, &old)) in text.iter().zip(&original).enumerate() {
            if new != old {
                bytes[start + at] = new;
                changed = true;
            }
        }
    }
    Ok(Some(changed))
}

/// Whether the `len` bytes `read_at` reads hold a store reference whose
/// hash is followed by the Dash token, as an unquoted word stores it: one
/// the literal scan of a streamed file cannot see. Reads a chunk at a time.
pub(crate) fn tokenized_reference(
    len: u64,
    mut read_at: impl FnMut(u64, &mut [u8]) -> io::Result<()>,
) -> io::Result<bool> {
    const CHUNK: u64 = 1 << 20;
    // The store directory, the hash, the Dash token and one name byte.
    const SPAN: usize = STORE.len() + 34;
    let dir = STORE.trim_end_matches('/').as_bytes();
    let mut buffer = Vec::new();
    let mut at = 0;
    while at < len {
        let n = CHUNK.min(len - at);
        let start = buffer.len();
        buffer.resize(start + n as usize, 0);
        read_at(at, &mut buffer[start..])?;
        at += n;
        // The directory without its final slash, which can begin another
        // mention, as in `/nix/store/nix/store/<hash>`, cannot overlap
        // itself, so the search misses none.
        for found in memchr::memmem::find_iter(&buffer, dir) {
            if let Some(tail) = buffer.get(found + dir.len()..found + SPAN)
                && tail[0] == b'/'
                && tail[1..33].iter().all(|b| crate::paths::NIX32.contains(b))
                && tail[33] == DASH
                && crate::paths::name_byte(detokenize(tail[34]))
            {
                return Ok(true);
            }
        }
        // Keep what could begin a reference that the next chunk completes.
        buffer.drain(..buffer.len().saturating_sub(SPAN - 1));
    }
    Ok(false)
}

/// Detokenize a dump's bytes, as its references are read.
pub(crate) fn detokenized(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().map(|&b| detokenize(b)).collect()
}
