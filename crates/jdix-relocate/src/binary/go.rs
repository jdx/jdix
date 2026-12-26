//! The packages that Go 1.16 to 1.19 come with, compiled into archives. Later
//! versions leave them out, so this format no longer changes. nixpkgs compiles
//! a few store paths into `internal/buildcfg`, `mime`, `net`, `runtime/cgo`
//! and `time`. A path is accepted by its form, whichever package holds it.
//!
//! The layout is the one that `cmd/internal/goobj` describes in Go's own
//! source: tables at the offsets in a header, whose entries name strings by
//! length and offset. A string constant is a symbol of its own. Its bytes are
//! the symbol's data, its name quotes them again, and the linker merges it
//! with an equal one of another package by a hash of its contents.
//!
//! The compiler can also copy parts of a constant into instructions. In these
//! packages it does not: a path is accepted only if one relocation, to its
//! first byte, is all that uses it and nothing else in the archive holds a
//! piece of its hash.
//!
//! A package that jdix built itself keeps the hashes of its private store's
//! paths, so it is refused.
use super::archive;
use crate::paths::{NAME_AT, Paths, STORE, next_reference};
use crate::unsupported;
use memchr::memmem;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io;
use std::ops::Range;

/// The first member, with the package's exports.
const EXPORTS: &[u8; 16] = b"__.PKGDEF       ";
/// The second member, with the compiled Go code.
const CODE: &[u8; 16] = b"_go_.o          ";
/// Go writes the same date, owner and mode for every member.
const FIXED: &[u8; 32] = b"0           0     0     644     ";

/// What follows the store object's name in the paths of `mime`, `net` and
/// `time`.
const FILES: [&[u8]; 4] = [
    b"/etc/mime.types",
    b"/etc/protocols",
    b"/etc/services",
    b"/share/zoneinfo/",
];

/// Whether `bytes` start an archive that Go's own tools wrote.
pub(super) fn is_archive(bytes: &[u8]) -> bool {
    bytes
        .strip_prefix(b"!<arch>\n")
        .is_some_and(|members| members.starts_with(EXPORTS))
}

pub(super) fn rewrite(bytes: &mut [u8], paths: &Paths) -> io::Result<bool> {
    if next_reference(bytes, 0).is_none() {
        return Ok(false);
    }
    let texts = check(bytes).ok_or_else(|| {
        unsupported("unsupported Go archive or store reference outside its known strings")
    })?;
    let changed = paths.rewrite(bytes)?;
    for Text { data, hash, kind } in texts {
        let new = kind.hash(&bytes[data]);
        bytes[hash].copy_from_slice(&new);
    }
    Ok(changed)
}

/// How a Go version hashes the contents of a symbol.
#[derive(Clone, Copy)]
enum Kind {
    /// Go 1.16 to 1.18.
    Sha1,
    /// Go 1.19: SHA-256 with every bit of the result inverted, cut off.
    NotSha256,
}

impl Kind {
    /// The hash of a symbol without relocations and without a kind of its own.
    fn hash(self, data: &[u8]) -> Vec<u8> {
        let size = (data.len() as u64).to_le_bytes();
        match self {
            Self::Sha1 => Sha1::new()
                .chain_update(size)
                .chain_update([0])
                .chain_update(data)
                .finalize()
                .to_vec(),
            Self::NotSha256 => Sha256::new()
                .chain_update(size)
                .chain_update([0])
                .chain_update(data)
                .finalize()[..16]
                .iter()
                .map(|byte| !byte)
                .collect(),
        }
    }
}

/// A string constant with a store path.
struct Text {
    data: Range<usize>,
    hash: Range<usize>,
    kind: Kind,
}

/// Check every member, and return the string constants to hash again.
fn check(bytes: &[u8]) -> Option<Vec<Text>> {
    let mut texts = Vec::new();
    let mut allowed = Vec::new();
    let mut at = 8;
    let mut index = 0;
    while at < bytes.len() {
        let header = bytes.get(at..at + 60)?;
        let name = header[..16].trim_ascii_end();
        // A name is cut off after 16 characters.
        let plain = !name.is_empty() && name.iter().all(|b| b.is_ascii_graphic() && *b != b'/');
        (plain && header[16..48] == *FIXED && header[58..] == *b"`\n").then_some(())?;
        let start = at + 60;
        let end = start.checked_add(archive::decimal(&header[48..58])?)?;
        let member = bytes.get(start..end)?;
        match index {
            0 => (header[..16] == *EXPORTS).then_some(())?,
            1 => (header[..16] == *CODE).then_some(())?,
            _ => {}
        }
        if let Some(first) = next_reference(member, 0) {
            if index == 1 {
                texts = code(member, start, &mut allowed)?;
            } else {
                // From the C compiler.
                (index > 1).then_some(())?;
                archive::check_object(member, first.clone())?;
                let mut next = Some(first);
                while let Some(path) = next {
                    next = next_reference(member, path.end);
                    allowed.push(start + path.start..start + path.end);
                }
            }
        }
        at = end;
        if !at.is_multiple_of(2) {
            (*bytes.get(at)? == 0).then_some(())?;
            at += 1;
        }
        index += 1;
    }
    // No reference may cross into the next member, whose header has no slash.
    (at == bytes.len() && index > 1 && only_in(bytes, &allowed)).then_some(texts)
}

/// Check the member with the Go code: lines of text, then the object. It
/// starts at `base` in the archive. Add where it holds a path to `allowed`.
fn code(member: &[u8], base: usize, allowed: &mut Vec<Range<usize>>) -> Option<Vec<Text>> {
    member.starts_with(b"go object ").then_some(())?;
    let start = memmem::find(member, b"\n!\n")? + 3;
    let (text, object) = member.split_at(start);
    let mut from = 0;
    while let Some(path) = next_reference(text, from) {
        // One of the directives for the linker, which are JSON.
        (allowed.len() < MOST && text[..path.start].ends_with(b"[\"cgo_dynamic_linker\",\""))
            .then_some(())?;
        let rest = &text[path.end..];
        let end = path.end + memchr::memchr(b'"', rest)?;
        (is_loader(&text[path.end..end]) && text[end..].starts_with(b"\"]")).then_some(())?;
        allowed.push(base + path.start..base + end);
        from = end;
    }
    let texts = Object::parse(object)?.texts()?;
    let start = base + start;
    let texts = texts
        .into_iter()
        .map(|(name, text)| {
            let data = start + text.data.start..start + text.data.end;
            allowed.push(start + name.start..start + name.end);
            allowed.push(data.clone());
            Text {
                data,
                hash: start + text.hash.start..start + text.hash.end,
                ..text
            }
        })
        .collect();
    allowed.sort_unstable_by_key(|range| range.start);
    Some(texts)
}

/// Whether `rest`, after a store object's name, leads to the loader of a C
/// library.
fn is_loader(rest: &[u8]) -> bool {
    rest.strip_prefix(b"/lib/ld-").is_some_and(|name| {
        memmem::find(name, b".so.").is_some()
            && name
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(b))
    })
}

/// Whether `text` is one of the store paths that nixpkgs compiles in.
fn is_known(text: &[u8]) -> bool {
    next_reference(text, 0).is_some_and(|path| {
        let rest = &text[path.end..];
        path.start == 0 && (FILES.contains(&rest) || is_loader(rest))
    })
}

/// Whether the `allowed` ranges, sorted by start, hold every store reference
/// of the archive and nothing outside them holds a piece of one's hash.
fn only_in(bytes: &[u8], allowed: &[Range<usize>]) -> bool {
    /// Four bytes occur by chance in these packages, five don't.
    const PIECE: usize = 5;
    let mut hashes = BTreeSet::new();
    for range in allowed {
        if let Some(path) = next_reference(&bytes[range.clone()], 0) {
            let start = range.start + path.start;
            hashes.insert(&bytes[start + STORE.len()..start + NAME_AT]);
            if hashes.len() > MOST_HASHES {
                return false;
            }
        }
    }
    let mut pieces: Vec<&[u8]> = hashes.iter().flat_map(|hash| hash.windows(PIECE)).collect();
    pieces.sort_unstable();
    pieces.dedup();
    let mut at = 0;
    let end = bytes.len()..bytes.len();
    allowed.iter().chain([&end]).all(|range| {
        let Some(between) = bytes.get(at..range.start) else {
            return false; // They overlap.
        };
        at = range.end;
        next_reference(between, 0).is_none()
            && !between
                .windows(PIECE)
                .any(|piece| pieces.binary_search(&piece).is_ok())
    })
}

/// The numbers of an object's tables, which lie in this order.
mod table {
    pub(super) const AUTOLIB: usize = 0;
    pub(super) const PACKAGES: usize = 1;
    pub(super) const FILES: usize = 2;
    pub(super) const SYMBOLS: usize = 3;
    pub(super) const SHORT_HASHED: usize = 4;
    pub(super) const HASHED: usize = 5;
    pub(super) const OTHERS: usize = 6;
    pub(super) const REFERENCED: usize = 7;
    pub(super) const HASHES: usize = 10;
    pub(super) const RELOCATION_INDEX: usize = 11;
    pub(super) const DATA_INDEX: usize = 13;
    pub(super) const RELOCATIONS: usize = 14;
    pub(super) const DATA: usize = 16;
}

/// Another table follows the data up to Go 1.17. The names of referenced
/// symbols are the last one.
const TABLES: usize = table::DATA + 1;
/// The size of a symbol's entry.
const SYMBOL: usize = 21;
/// The number of a package that stands for [table::HASHED].
const HASHED: u32 = i32::MAX as u32 - 2;
/// The most string constants with a path, and the most directives with one. A
/// constant is compared with every relocation and name, and each path takes
/// much more memory than its text. The real packages have at most two
/// constants and one directive.
const MOST: usize = 8;
/// The most different hashes of store paths in an archive. The pieces of each
/// take much more memory than its text.
const MOST_HASHES: usize = 64;
/// The type of a symbol with read-only data.
const READ_ONLY: u8 = 2;

struct Object<'a> {
    bytes: &'a [u8],
    /// Where each table starts, and the end of the last one.
    offsets: Vec<usize>,
    /// The size of a relocation.
    relocation: usize,
}

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    let bytes = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(bytes.try_into().unwrap()))
}

impl<'a> Object<'a> {
    fn parse(bytes: &'a [u8]) -> Option<Self> {
        let (tables, relocation) = match bytes.get(..8)? {
            b"\0go116ld" => (TABLES + 2, 22),
            b"\0go117ld" => (TABLES + 2, 23),
            b"\0go118ld" => (TABLES + 1, 23),
            _ => return None,
        };
        // After the magic, the fingerprint of the exports and the flags.
        let offsets: Vec<_> = (0..=tables)
            .map(|table| word(bytes, 20 + 4 * table).map(|at| at as usize))
            .collect::<Option<_>>()?;
        let strings = 20 + 4 * offsets.len();
        (strings <= offsets[0] && offsets.is_sorted() && offsets[tables] == bytes.len()).then_some(
            Self {
                bytes,
                offsets,
                relocation,
            },
        )
    }

    fn table(&self, table: usize) -> &'a [u8] {
        &self.bytes[self.offsets[table]..self.offsets[table + 1]]
    }

    /// A table of entries of `size` bytes each.
    fn entries(&self, table: usize, size: usize) -> Option<std::slice::ChunksExact<'a, u8>> {
        let entries = self.table(table).chunks_exact(size);
        entries.remainder().is_empty().then_some(entries)
    }

    /// The ranges of all `symbols` in the table that `index` is for.
    fn index(&self, index: usize, symbols: usize, len: usize) -> Option<Vec<usize>> {
        let index: Vec<_> = self
            .entries(index, 4)?
            .map(|entry| word(entry, 0).map(|at| at as usize))
            .collect::<Option<_>>()?;
        (index.len() == symbols + 1 && index[0] == 0 && index.is_sorted() && *index.last()? <= len)
            .then_some(index)
    }

    /// The range that the string at the start of `entry` names.
    fn string(&self, entry: &[u8]) -> Option<Range<usize>> {
        let (len, start) = (word(entry, 0)? as usize, word(entry, 4)? as usize);
        if len == 0 {
            // It may say that it starts anywhere, even after the file.
            return Some(0..0);
        }
        let end = start.checked_add(len)?;
        // Strings come before the tables, after the header.
        let first = 20 + 4 * self.offsets.len();
        (first <= start && end <= self.offsets[0]).then_some(start..end)
    }

    /// The names and contents of all string constants with a store path.
    fn texts(&self) -> Option<Vec<(Range<usize>, Text)>> {
        let count = |table| Some(self.entries(table, SYMBOL)?.len());
        let hashed = count(table::HASHED)?;
        let first = count(table::SYMBOLS)? + count(table::SHORT_HASHED)?;
        let defined = first + hashed + count(table::OTHERS)?;
        let contents = self.table(table::DATA);
        let data = self.index(table::DATA_INDEX, defined, contents.len())?;
        let relocations = self.entries(table::RELOCATIONS, self.relocation)?;
        let owners = self.index(table::RELOCATION_INDEX, defined, relocations.len())?;
        (owners[defined] == relocations.len()).then_some(())?;
        let hashes = self.table(table::HASHES);
        let kind = match hashes.len().checked_div(hashed) {
            Some(20) => Kind::Sha1,
            Some(16) => Kind::NotSha256,
            // Without hashed symbols there are no string constants.
            None => return Some(Vec::new()),
            _ => return None,
        };
        let size = hashes.len() / hashed;
        hashes.len().is_multiple_of(hashed).then_some(())?;

        let mut texts = Vec::new();
        for (i, symbol) in self.entries(table::HASHED, SYMBOL)?.enumerate() {
            let text = data[first + i]..data[first + i + 1];
            let start = self.offsets[table::DATA];
            let text = start + text.start..start + text.end;
            let bytes = &self.bytes[text.clone()];
            if next_reference(bytes, 0).is_none() {
                continue;
            }
            let name = self.string(symbol)?;
            let quoted = self
                .bytes
                .get(name.clone())?
                .strip_prefix(b"go.string.\"")?
                .strip_suffix(b"\"")?;
            let hash = self.offsets[table::HASHES] + i * size;
            let hash = hash..hash + size;
            (is_known(bytes)
                && quoted == bytes
                && texts.len() < MOST
                && symbol[10] == READ_ONLY
                && word(symbol, 13)? as usize == bytes.len()
                && owners[first + i] == owners[first + i + 1]
                && self.bytes[hash.clone()] == kind.hash(bytes))
            .then_some(())?;
            // The only use, from the start. The hash of a hashed symbol covers
            // those of the symbols it uses, so the user may not have one.
            let mut uses = relocations.clone().enumerate().filter(|(_, entry)| {
                let symbol = &entry[self.relocation - 8..];
                word(symbol, 0) == Some(HASHED) && word(symbol, 4) == Some(i as u32)
            });
            let (at, entry) = uses.next()?;
            let addend = &entry[self.relocation - 16..self.relocation - 8];
            let user = owners.partition_point(|&start| start <= at) - 1;
            (uses.next().is_none() && addend == [0; 8] && user < count(table::SYMBOLS)?)
                .then_some(())?;
            texts.push((
                name,
                Text {
                    data: text,
                    hash,
                    kind,
                },
            ));
        }
        self.apart(&texts).then_some(texts)
    }

    /// Whether every string of the object is either the name of one of `texts`
    /// or shares no byte with any.
    fn apart(&self, texts: &[(Range<usize>, Text)]) -> bool {
        // The size of an entry and where it names its string.
        let named = [
            (table::AUTOLIB, 16, 0),
            (table::PACKAGES, 8, 0),
            (table::FILES, 8, 0),
            (table::SYMBOLS, SYMBOL, 0),
            (table::SHORT_HASHED, SYMBOL, 0),
            (table::HASHED, SYMBOL, 0),
            (table::OTHERS, SYMBOL, 0),
            (table::REFERENCED, SYMBOL, 0),
            // The names of referenced symbols, in the last table.
            (self.offsets.len() - 2, 16, 8),
        ];
        named.iter().all(|&(table, size, at)| {
            let entries = &self.bytes[self.offsets[table]..self.offsets[table + 1]];
            let entries = entries.chunks_exact(size);
            entries.remainder().is_empty()
                && entries.into_iter().all(|entry| {
                    self.string(&entry[at..]).is_some_and(|string| {
                        texts.iter().all(|(name, _)| {
                            string == *name || string.end <= name.start || name.end <= string.start
                        })
                    })
                })
        })
    }
}
