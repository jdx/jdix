// Compiled OCaml files, which the compiler and its libraries install next to
// their object code. The layouts were established by comparing files that
// released 4.08 to 5.4 compilers wrote, and cover:
//
// - `Caml1999<kind><version>` files (`.cmt`, `.cmti`, `.cmi`, `.cmx`,
//   `.cmxa`, `.cmo` and `.cma`): marshalled values after a 12-byte magic.
// - `#!` bytecode programs: code and marshalled sections, then a table of
//   their names and lengths, a count and a magic.
// - `runtime-launch-info`: the directory of the runtime, then a program. An
//   ELF one has store references of its own. A Mach-O one, whose signature
//   covers its bytes, has none.
//
// Marshalled strings carry their lengths, so an equal-width rewrite keeps a
// value valid, and a store path can end a string right before a byte that a
// scan of the whole file would read as part of its name. Find every complete
// string first, so a file that does not parse is refused unchanged.
//
// `.cmi`, `.cmti`, `.cmx` and `.cmxa` files record digests of what was
// compiled. The compiler compares them between files and does not compute
// them again from the file it reads, so they stay as they are: other files
// record the same ones.

use super::{check_elf, is_relocatable_text};
use crate::{invalid, paths, unsupported};
use std::io;
use std::ops::Range;

const MAGIC: &[u8] = b"Caml1999";
const MAGIC_LEN: usize = 12;
const VALUE_MAGIC: &[u8] = &[0x84, 0x95, 0xa6, 0xbe];
const VALUE_HEADER_LEN: usize = 20;
const LAUNCH_INFO: &[u8] = b"sh\n/";
const LAUNCH_PROGRAMS: [&[u8]; 2] = [ELF, b"\xcf\xfa\xed\xfe"];
const ELF: &[u8] = b"\x7fELF";

fn malformed() -> io::Error {
    unsupported("unsupported compiled OCaml file")
}

#[derive(Clone, Copy)]
pub(super) enum Format {
    Object,
    Bytecode,
    /// The offset of the program.
    LaunchInfo(usize),
}

/// The kind of a compiled file, from its leading magic.
pub(super) fn is_object(head: &[u8]) -> bool {
    head.starts_with(MAGIC) && kind(head, 0).is_some()
}

pub(super) fn format(bytes: &[u8]) -> Option<Format> {
    if is_object(bytes) {
        return (!is_relocatable_text(bytes)).then_some(Format::Object);
    }
    if bytes.starts_with(b"#!") {
        let magic = bytes.len().checked_sub(MAGIC_LEN)?;
        return (kind(bytes, magic) == Some(b'X') && bytes.contains(&0))
            .then_some(Format::Bytecode);
    }
    if bytes.starts_with(LAUNCH_INFO) {
        let end = memchr::memchr(0, bytes)?;
        let program = bytes[end..].strip_prefix(b"\0\n")?;
        return LAUNCH_PROGRAMS
            .iter()
            .any(|magic| program.starts_with(magic))
            .then_some(Format::LaunchInfo(end + 2));
    }
    None
}

/// Rewrites with `rewrite` each string that holds a store reference, and
/// returns whether any changed. Refuses, with nothing changed, a file that
/// does not parse as a whole or has a reference anywhere else.
pub(super) fn rewrite(
    bytes: &mut [u8],
    format: Format,
    mut rewrite: impl FnMut(&mut [u8]) -> io::Result<bool>,
) -> io::Result<bool> {
    let strings = match format {
        Format::Object => object(bytes)?,
        Format::Bytecode => bytecode(bytes)?,
        Format::LaunchInfo(program) => {
            let directory = LAUNCH_INFO.len() - 1..program - 2;
            if bytes[program..].starts_with(ELF) {
                vec![directory, program..bytes.len()]
            } else {
                vec![directory]
            }
        }
    };
    let mut offset = 0;
    while let Some(reference) = paths::next_reference(bytes, offset) {
        // A string's last name can run on into the bytes after it.
        let next = strings.partition_point(|string| string.end <= reference.start);
        if !strings
            .get(next)
            .is_some_and(|string| string.start <= reference.start)
        {
            return Err(invalid("store reference outside a compiled OCaml string"));
        }
        offset = reference.end;
    }
    let mut changed = false;
    for string in strings {
        changed |= rewrite(&mut bytes[string])?;
    }
    if let (true, Format::LaunchInfo(program)) = (changed, format)
        && bytes[program..].starts_with(ELF)
    {
        check_elf(&bytes[program..])?;
    }
    Ok(changed)
}

/// The kind letter of the magic at `at`, which three digits follow.
fn kind(bytes: &[u8], at: usize) -> Option<u8> {
    let magic = bytes.get(at..)?.get(..MAGIC_LEN)?;
    (magic.starts_with(MAGIC) && magic[9..].iter().all(u8::is_ascii_digit)).then_some(magic[8])
}

fn object(bytes: &[u8]) -> io::Result<Vec<Range<usize>>> {
    let mut walk = Walk::new(bytes);
    let mut magic = kind(bytes, 0);
    walk.at = MAGIC_LEN;
    // The interface, with a typed tree after it in a `.cmti`.
    if magic == Some(b'I') {
        for _ in 0..3 {
            walk.value()?;
        }
        if walk.at == bytes.len() {
            return Ok(walk.strings);
        }
        magic = kind(bytes, walk.at).filter(|&kind| kind == b'T');
        walk.at += MAGIC_LEN;
    }
    match magic {
        Some(b'T' | b'Z') => walk.value()?,
        Some(b'Y') => {
            walk.value()?;
            walk.skip(16)?;
        }
        // The offset of a table of contents. Bytecode and the debugging
        // values of units compiled with `-g` lie in between.
        Some(b'A' | b'O') => {
            let table = walk.word()?;
            while walk.at < table {
                let gap = bytes.get(walk.at..table).ok_or_else(malformed)?;
                let Some(next) = memchr::memmem::find(gap, VALUE_MAGIC) else {
                    break;
                };
                walk.at += next;
                let (at, strings) = (walk.at, walk.strings.len());
                // Bytecode can hold the same bytes.
                if walk.value().is_err() || walk.at > table {
                    walk.at = at + VALUE_MAGIC.len();
                    walk.strings.truncate(strings);
                }
            }
            if table < MAGIC_LEN + 4 {
                return Err(malformed());
            }
            walk.at = table;
            walk.value()?;
        }
        _ => return Err(malformed()),
    }
    walk.end(bytes.len())
}

fn bytecode(bytes: &[u8]) -> io::Result<Vec<Range<usize>>> {
    let mut walk = Walk::new(bytes);
    let count_at = bytes
        .len()
        .checked_sub(MAGIC_LEN + 4)
        .ok_or_else(malformed)?;
    walk.at = count_at;
    let table = walk
        .word()?
        .checked_mul(8)
        .and_then(|len| count_at.checked_sub(len))
        .ok_or_else(malformed)?;
    let mut sections = Vec::new();
    let mut total = 0usize;
    walk.at = table;
    while walk.at < count_at {
        let name = &bytes[walk.take(4)?];
        let len = walk.word()?;
        total = total.checked_add(len).ok_or_else(malformed)?;
        sections.push((name, len));
    }
    let start = table.checked_sub(total).ok_or_else(malformed)?;
    if !bytes[..start].ends_with(b"\n") || !is_relocatable_text(&bytes[..start]) {
        return Err(malformed());
    }
    walk.strings.push(0..start);
    walk.at = start;
    for (name, len) in sections {
        let end = walk.at + len;
        match name {
            // The directories of shared libraries, each ended by a NUL.
            b"DLPT" => {
                let list = walk.take(len)?;
                walk.strings.push(list);
            }
            b"DATA" | b"SYMB" | b"CRCS" => walk.value()?,
            // For each unit, its offset, events and source directories.
            b"DBUG" if len > 0 => {
                for _ in 0..walk.word()? {
                    walk.word()?;
                    walk.value()?;
                    walk.value()?;
                }
            }
            _ => walk.at = end,
        }
        if walk.at != end {
            return Err(malformed());
        }
    }
    walk.end(table)
}

struct Walk<'a> {
    bytes: &'a [u8],
    at: usize,
    /// The strings long enough to hold a reference, in file order.
    strings: Vec<Range<usize>>,
}

impl<'a> Walk<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            at: 0,
            strings: Vec::new(),
        }
    }

    fn end(self, end: usize) -> io::Result<Vec<Range<usize>>> {
        if self.at != end {
            return Err(malformed());
        }
        Ok(self.strings)
    }

    fn take(&mut self, len: usize) -> io::Result<Range<usize>> {
        let end = self
            .at
            .checked_add(len)
            .filter(|&end| end <= self.bytes.len())
            .ok_or_else(malformed)?;
        let range = self.at..end;
        self.at = end;
        Ok(range)
    }

    fn skip(&mut self, len: usize) -> io::Result<()> {
        self.take(len).map(|_| ())
    }

    fn byte(&mut self) -> io::Result<usize> {
        let at = self.take(1)?.start;
        Ok(self.bytes[at].into())
    }

    fn word(&mut self) -> io::Result<usize> {
        let range = self.take(4)?;
        let word = u32::from_be_bytes(self.bytes[range].try_into().unwrap());
        usize::try_from(word).map_err(|_| malformed())
    }

    fn string(&mut self, len: usize) -> io::Result<()> {
        let range = self.take(len)?;
        if len >= paths::SHORTEST_REFERENCE {
            self.strings.push(range);
        }
        Ok(())
    }

    fn doubles(&mut self, count: usize) -> io::Result<()> {
        self.skip(count.checked_mul(8).ok_or_else(malformed)?)
    }

    /// One marshalled value: a header with the length of its data, then the
    /// data, a tree in prefix order. Larger values and compressed ones start
    /// with another magic and are refused.
    fn value(&mut self) -> io::Result<()> {
        let header = self.take(VALUE_HEADER_LEN)?;
        if !self.bytes[header.clone()].starts_with(VALUE_MAGIC) {
            return Err(malformed());
        }
        self.at = header.start + VALUE_MAGIC.len();
        let len = self.word()?;
        self.at = header.end;
        let end = header.end.checked_add(len).ok_or_else(malformed)?;
        // How many values the data still has to hold. Each takes at least a
        // byte, so a block that claims too many fields runs out of data.
        let mut pending = 1u64;
        while pending > 0 {
            pending -= 1;
            match self.byte()? {
                tag @ 0x80.. => pending += (tag as u64 >> 4) & 7,
                0x40..0x80 => {}
                tag @ 0x20..0x40 => self.string(tag & 0x1f)?,
                // Integers, then references to an earlier value.
                0x00 | 0x04 => self.skip(1)?,
                0x01 | 0x05 => self.skip(2)?,
                0x02 | 0x06 => self.skip(4)?,
                0x03 => self.skip(8)?,
                0x08 => pending += self.word()? as u64 >> 10,
                0x09 => {
                    let len = self.byte()?;
                    self.string(len)?;
                }
                0x0a => {
                    let len = self.word()?;
                    self.string(len)?;
                }
                0x0c => self.doubles(1)?,
                0x0e => {
                    let count = self.byte()?;
                    self.doubles(count)?;
                }
                0x07 => {
                    let count = self.word()?;
                    self.doubles(count)?;
                }
                0x19 => self.boxed_integer()?,
                _ => return Err(malformed()),
            }
        }
        if self.at != end {
            return Err(malformed());
        }
        Ok(())
    }

    /// An `int32`, `int64` or `nativeint`, by its name.
    fn boxed_integer(&mut self) -> io::Result<()> {
        let name = self.take(3)?;
        let len = match &self.bytes[name] {
            b"_i\0" => 4,
            b"_j\0" => 8,
            b"_n\0" => match self.byte()? {
                1 => 4,
                2 => 8,
                _ => return Err(malformed()),
            },
            _ => return Err(malformed()),
        };
        self.skip(len)
    }
}
