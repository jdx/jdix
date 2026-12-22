// Compiled Erlang modules (`.beam`), which Erlang, Elixir and other languages
// of the platform install. The terms in them use the published External Term
// Format. The container and the two other tables were established from files
// that released compilers wrote, Erlang 24 to 28 and Elixir 1.14 to 1.19:
//
// - `FOR1`, the big-endian length of the rest, `BEAM`, then chunks: a
//   four-byte name, a big-endian length, the data and zeros up to a multiple
//   of four bytes.
// - `Line`: five words, the last two counting line items and file names, then
//   the items, then the names after their 16-bit lengths.
// - `LitT`: the size that a compressed table has, or zero when it is plain,
//   as in Erlang 28, then a count and each literal after its 32-bit length.
//
// Every string carries its length and nothing records a checksum of a chunk
// that is not compressed, so an equal-width rewrite keeps a module valid. The
// loader computes a module's MD5 from the code it loads. Binaries and file
// names hold UTF-8, but each byte of a STRING term is a character of a list,
// so one beyond ASCII cannot come from a UTF-8 path. A store path can end
// a string right before a byte that a scan of the whole file would read as
// part of its name, so find the complete strings first. Other references are
// refused: atoms name things that other modules look up, the pool of binaries
// in `StrT` has no boundaries, and compressed data has a checksum.

use crate::{invalid, paths, unsupported};
use std::io;
use std::ops::Range;

const HEADER_LEN: usize = 12;
const TERM: u8 = 131;

/// Where a string is, and what its bytes stand for.
struct Text {
    range: Range<usize>,
    /// Each byte is one character of a list, not part of UTF-8 text.
    characters: bool,
}

fn malformed() -> io::Error {
    unsupported("unsupported compiled Erlang module")
}

pub(super) fn is_module(head: &[u8]) -> bool {
    head.starts_with(b"FOR1") && head.get(8..HEADER_LEN) == Some(b"BEAM")
}

/// Rewrites with `rewrite` each string that holds a store reference, and
/// returns whether any changed. Refuses, with nothing changed, a module whose
/// chunks do not add up or that has a reference anywhere else.
pub(super) fn rewrite(
    bytes: &mut [u8],
    mut rewrite: impl FnMut(&mut [u8]) -> io::Result<bool>,
) -> io::Result<bool> {
    let strings = strings(bytes)?;
    let mut offset = 0;
    while let Some(reference) = paths::next_reference(bytes, offset) {
        let next = strings.partition_point(|string| string.range.end <= reference.start);
        if !strings
            .get(next)
            .is_some_and(|string| string.range.start <= reference.start)
        {
            return Err(invalid("store reference outside a compiled Erlang string"));
        }
        // A string's last name can run on into the bytes after it.
        offset = reference.end;
    }
    let mut originals = Vec::new();
    let change = || {
        let mut changed = false;
        for Text { range, characters } in strings {
            if paths::next_reference(&bytes[range.clone()], 0).is_none() {
                continue;
            }
            // A binary can embed another format, with checksums of its own.
            if !super::is_relocatable_text(&bytes[range.clone()]) {
                return Err(unsupported(
                    "store reference in binary data of a compiled Erlang module",
                ));
            }
            let original = bytes[range.clone()].to_vec();
            let result = rewrite(&mut bytes[range.clone()]);
            // The alias is UTF-8. Erlang would read each byte beyond ASCII as
            // a character of its own, which names another file.
            let beyond_ascii = original
                .iter()
                .zip(&bytes[range.clone()])
                .any(|(old, new)| old != new && !new.is_ascii());
            originals.push((range.start, original));
            changed |= result?;
            if characters && beyond_ascii {
                return Err(unsupported(
                    "store reference in a character list of a compiled Erlang module needs an ASCII prefix",
                ));
            }
        }
        Ok(changed)
    };
    let result = change();
    if result.is_err() {
        for (at, original) in originals {
            bytes[at..at + original.len()].copy_from_slice(&original);
        }
    }
    result
}

/// The strings, in order, of each chunk that has a store reference.
fn strings(bytes: &[u8]) -> io::Result<Vec<Text>> {
    let mut file = Reader {
        bytes,
        at: 4,
        end: bytes.len(),
    };
    if file.word()? != bytes.len() - 8 {
        return Err(malformed());
    }
    file.at = HEADER_LEN;
    let mut strings = Vec::new();
    while file.at < file.end {
        let name = file.take(4)?;
        let len = file.word()?;
        let data = file.take(len)?;
        let padding = file.take(len.next_multiple_of(4) - len)?;
        if bytes[padding].iter().any(|&byte| byte != 0) {
            return Err(malformed());
        }
        if paths::next_reference(&bytes[data.clone()], 0).is_none() {
            continue;
        }
        let mut chunk = Reader {
            bytes,
            at: data.start,
            end: data.end,
        };
        match &bytes[name] {
            b"Line" => chunk.lines(&mut strings)?,
            b"LitT" => chunk.literals(&mut strings)?,
            b"Attr" | b"CInf" | b"Dbgi" | b"Docs" | b"ExCk" | b"Meta" => {
                chunk.term(&mut strings)?
            }
            // No strings, so its references are refused.
            _ => continue,
        }
        if chunk.at != chunk.end {
            return Err(malformed());
        }
    }
    Ok(strings)
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
    end: usize,
}

impl Reader<'_> {
    fn left(&self) -> usize {
        self.end - self.at
    }

    fn take(&mut self, len: usize) -> io::Result<Range<usize>> {
        if len > self.left() {
            return Err(malformed());
        }
        let start = self.at;
        self.at += len;
        Ok(start..self.at)
    }

    fn text(&mut self, len: usize, characters: bool) -> io::Result<Text> {
        let range = self.take(len)?;
        Ok(Text { range, characters })
    }

    /// A big-endian number of `len` bytes, at most four.
    fn number(&mut self, len: usize) -> io::Result<usize> {
        let range = self.take(len)?;
        Ok(self.bytes[range]
            .iter()
            .fold(0, |n, &byte| n << 8 | usize::from(byte)))
    }

    fn word(&mut self) -> io::Result<usize> {
        self.number(4)
    }

    fn lines(&mut self, strings: &mut Vec<Text>) -> io::Result<()> {
        let (version, flags) = (self.word()?, self.word()?);
        let _instructions = self.word()?;
        let (mut items, names) = (self.word()?, self.word()?);
        if version != 0 || flags != 0 {
            return Err(malformed());
        }
        while items > 0 {
            let byte = self.number(1)?;
            match byte & 7 {
                1 => items -= 1,
                // Selects the file of the items after it.
                2 => {}
                _ => return Err(malformed()),
            }
            let more = match byte >> 3 {
                more if more & 1 == 0 => 0,
                more if more & 2 == 0 => 1,
                // A count of seven has the length elsewhere.
                more if more >> 2 == 7 => return Err(malformed()),
                more => (more >> 2) + 2,
            };
            self.take(more)?;
        }
        for _ in 0..names {
            let len = self.number(2)?;
            // Compilers write these names in UTF-8.
            strings.push(self.text(len, false)?);
        }
        Ok(())
    }

    fn literals(&mut self, strings: &mut Vec<Text>) -> io::Result<()> {
        if self.word()? != 0 {
            return Err(malformed());
        }
        for _ in 0..self.word()? {
            let len = self.word()?;
            let literal = self.take(len)?;
            let mut literal = Reader {
                bytes: self.bytes,
                at: literal.start,
                end: literal.end,
            };
            literal.term(strings)?;
            if literal.at != literal.end {
                return Err(malformed());
            }
        }
        Ok(())
    }

    /// One term in the External Term Format, after its version.
    fn term(&mut self, strings: &mut Vec<Text>) -> io::Result<()> {
        if self.number(1)? != usize::from(TERM) {
            return Err(malformed());
        }
        let mut terms = 1;
        while terms > 0 {
            // Each term has at least its tag, which also bounds the count.
            if terms > self.left() {
                return Err(malformed());
            }
            terms -= 1;
            let tag = self.number(1)?;
            match tag {
                // SMALL_INTEGER, INTEGER, NEW_FLOAT and NIL.
                97 => _ = self.take(1)?,
                98 => _ = self.take(4)?,
                70 => _ = self.take(8)?,
                106 => {}
                // Atoms, with a 16-bit or an 8-bit length.
                100 | 118 => {
                    let len = self.number(2)?;
                    self.take(len)?;
                }
                115 | 119 => {
                    let len = self.number(1)?;
                    self.take(len)?;
                }
                // SMALL_TUPLE, LARGE_TUPLE, LIST with its tail, MAP, EXPORT.
                104 => terms += self.number(1)?,
                105 => terms += self.word()?,
                108 => terms += self.word()? + 1,
                116 => terms += 2 * self.word()?,
                113 => terms += 3,
                // STRING and BINARY.
                107 => {
                    let len = self.number(2)?;
                    strings.push(self.text(len, true)?);
                }
                109 => {
                    let len = self.word()?;
                    strings.push(self.text(len, false)?);
                }
                // BIT_BINARY, SMALL_BIG and LARGE_BIG, each after one byte
                // for the bits of the last byte or for the sign.
                77 | 111 => {
                    let len = self.word()?;
                    self.take(1)?;
                    self.take(len)?;
                }
                110 => {
                    let len = self.number(1)?;
                    self.take(1 + len)?;
                }
                // Among them a compressed term, which has a checksum.
                _ => return Err(malformed()),
            }
        }
        Ok(())
    }
}
