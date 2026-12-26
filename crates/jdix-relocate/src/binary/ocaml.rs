// Compiled OCaml files, which the compiler and its libraries install next to
// their object code. The layouts were established by comparing files that
// released 4.08 to 5.5 compilers wrote, and cover:
//
// - `Caml1999<kind><version>` files (`.cmt`, `.cmti`, `.cmi`, `.cmx`,
//   `.cmxa`, `.cmo` and `.cma`): marshalled values after a 12-byte magic.
//   `.cmo` and `.cma` files hold bytecode too. Their table records where the
//   code and the debugging values of each unit are, and only the values can
//   have store references. A compiler with the flambda optimizer marks its
//   `.cmx` and `.cmxa` files with another letter and lays them out alike.
//   OxCaml, whose files have version 561, puts a section of values before the
//   three of an interface, with its length in eight little-endian bytes, can
//   put more values after the first of a `.cmx`, and describes each unit of
//   a `.cmo` or `.cma` with two more fields.
// - `#!` bytecode programs: code and marshalled sections, then a table of
//   their names and lengths, a count and a magic.
// - `runtime-launch-info`: the directory of the runtime, then a program. An
//   ELF one has store references of its own, and is rewritten and checked
//   like the same program in a file of its own. A Mach-O one, whose signature
//   covers its bytes, has none and is copied. OxCaml can leave the program
//   out, and the directory with its end is then the whole file. Since OCaml
//   5.5, the four characters of the runtime's identifier, such as `a104`, take
//   the place of the directory.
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
const OXCAML_VERSION: &[u8] = b"561";
/// The length of the digest that ends a `.cmx`.
const DIGEST_LEN: usize = 16;
const VALUE_MAGIC: &[u8] = &[0x84, 0x95, 0xa6, 0xbe];
const VALUE_HEADER_LEN: usize = 20;
const LAUNCH_INFO: &[u8] = b"sh\n/";
/// The length of the runtime's identifier.
const RUNTIME_ID_LEN: usize = 4;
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
        return (program.is_empty()
            || LAUNCH_PROGRAMS
                .iter()
                .any(|magic| program.starts_with(magic)))
        .then_some(Format::LaunchInfo(end + 2));
    }
    if let Some((id, program)) = bytes.split_at_checked(RUNTIME_ID_LEN)
        && id.iter().all(u8::is_ascii_alphanumeric)
        && program.starts_with(ELF)
        && !is_relocatable_text(bytes)
    {
        return Some(Format::LaunchInfo(RUNTIME_ID_LEN));
    }
    None
}

/// Rewrites each string that holds a store reference with `rewrite`, and the
/// ELF program of a launcher with `rewrite_program`. Returns whether any
/// changed. Refuses, with nothing changed, a file that
/// does not parse as a whole or has a reference anywhere else.
pub(super) fn rewrite(
    bytes: &mut [u8],
    format: Format,
    mut rewrite: impl FnMut(&mut [u8]) -> io::Result<bool>,
    mut rewrite_program: impl FnMut(&mut [u8]) -> io::Result<bool>,
) -> io::Result<bool> {
    let strings = match format {
        Format::Object => object(bytes)?,
        Format::Bytecode => bytecode(bytes)?,
        Format::LaunchInfo(program) => {
            let mut strings = Vec::new();
            if program > RUNTIME_ID_LEN {
                strings.push(LAUNCH_INFO.len() - 1..program - 2);
            }
            if bytes[program..].starts_with(ELF) {
                strings.push(program..bytes.len());
            }
            strings
        }
    };
    let mut offset = 0;
    while let Some(reference) = paths::next_reference(bytes, offset) {
        // A string's last name can run on into the bytes after it, but only
        // once the string has completed a reference.
        let next = strings.partition_point(|string| string.end <= reference.start);
        if !strings.get(next).is_some_and(|string| {
            string.start <= reference.start
                && reference.start + paths::SHORTEST_REFERENCE <= string.end
        }) {
            return Err(invalid("store reference outside a compiled OCaml string"));
        }
        offset = reference.end;
    }
    let mut originals = Vec::new();
    let change = || {
        let mut changed = false;
        for string in strings {
            if paths::next_reference(&bytes[string.clone()], 0).is_none() {
                continue;
            }
            originals.push((string.start, bytes[string.clone()].to_vec()));
            changed |= match format {
                Format::LaunchInfo(program) if string.start == program => {
                    rewrite_program(&mut bytes[string])?
                }
                _ => rewrite(&mut bytes[string])?,
            };
        }
        if let (true, Format::LaunchInfo(program)) = (changed, format)
            && bytes[program..].starts_with(ELF)
        {
            check_elf(&bytes[program..])?;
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

/// The kind letter of the magic at `at`, which three digits follow.
fn kind(bytes: &[u8], at: usize) -> Option<u8> {
    let magic = bytes.get(at..)?.get(..MAGIC_LEN)?;
    (magic.starts_with(MAGIC) && magic[9..].iter().all(u8::is_ascii_digit)).then_some(magic[8])
}

fn object(bytes: &[u8]) -> io::Result<Vec<Range<usize>>> {
    // OCaml's layout first, so that it does not depend on the version.
    match object_from(bytes, false) {
        Err(_) if bytes[..MAGIC_LEN].ends_with(OXCAML_VERSION) => object_from(bytes, true),
        strings => strings,
    }
}

fn object_from(bytes: &[u8], oxcaml: bool) -> io::Result<Vec<Range<usize>>> {
    let mut walk = Walk::new(bytes);
    let mut magic = kind(bytes, 0);
    walk.oxcaml = oxcaml;
    walk.at = MAGIC_LEN;
    // The interface, with a typed tree after it in a `.cmti`.
    if magic == Some(b'I') {
        if walk.oxcaml {
            walk.section()?;
        }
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
        Some(b'T' | b'Z' | b'z') => walk.value()?,
        Some(b'Y' | b'y') => {
            walk.value()?;
            while walk.oxcaml && bytes.len() - walk.at > DIGEST_LEN {
                walk.value()?;
            }
            // A value cut short would pass for the digest.
            let digest = walk.take(DIGEST_LEN)?;
            if walk.oxcaml && bytes[digest].starts_with(VALUE_MAGIC) {
                return Err(malformed());
            }
        }
        // The offset of a table of contents, which says where the code and
        // the debugging values of each unit in between are.
        Some(b'A' | b'O') => {
            let table = walk.word()?;
            // Check each unit as the table names it, since a file can name
            // more units than there is memory for.
            let mut units = Walk::new(bytes);
            units.at = std::mem::replace(&mut walk.at, table);
            walk.marshalled(|walk| {
                if magic == Some(b'O') {
                    return units.unit_data(&walk.unit()?);
                }
                walk.library(|unit| units.unit_data(&unit))
            })?;
            if units.at != table {
                return Err(malformed());
            }
            units.strings.append(&mut walk.strings);
            walk.strings = units.strings;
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
    // Read the table twice rather than keep it: it can be most of the file.
    let sections = || {
        let (entries, _) = bytes[table..count_at].as_chunks::<8>();
        entries
            .iter()
            .map(|[a, b, c, d, len @ ..]| ([*a, *b, *c, *d], u32::from_be_bytes(*len) as usize))
    };
    let total = sections()
        .try_fold(0usize, |total, (_, len)| total.checked_add(len))
        .ok_or_else(malformed)?;
    let start = table.checked_sub(total).ok_or_else(malformed)?;
    // Before OCaml 5.3, `-use-runtime` puts all of the first line but its `#!`
    // in a section. A section of that name anywhere else is no text.
    let (runtime, header) = match sections().next() {
        Some(([b'R', b'N', b'T', b'M'], len)) => (1, start + len),
        _ => (0, start),
    };
    if !bytes[..header].ends_with(b"\n") || !is_relocatable_text(&bytes[..header]) {
        return Err(malformed());
    }
    walk.strings.push(0..header);
    walk.at = header;
    for (name, len) in sections().skip(runtime) {
        let end = walk.at + len;
        match &name {
            // The directories of shared libraries, each ended by a NUL.
            b"DLPT" => {
                let list = walk.take(len)?;
                walk.strings.push(list);
            }
            // Since OCaml 5.5, the directory of the standard library, which
            // nothing ends but its length.
            b"OSLD" => {
                let directory = walk.take(len)?;
                if bytes[directory.clone()].contains(&0) {
                    return Err(malformed());
                }
                walk.strings.push(directory);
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

/// Where a `.cmo` or `.cma` holds a unit: its code, then its debugging values,
/// which are empty without `-g`.
struct Unit {
    code_at: usize,
    code_len: usize,
    debug_at: usize,
    debug_len: usize,
}

struct Walk<'a> {
    bytes: &'a [u8],
    at: usize,
    /// Where the data being read ends.
    limit: usize,
    /// Whether to read the layout of OxCaml's files.
    oxcaml: bool,
    /// The strings long enough to hold a reference, in file order.
    strings: Vec<Range<usize>>,
}

impl<'a> Walk<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            at: 0,
            limit: bytes.len(),
            oxcaml: false,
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
            .filter(|&end| end <= self.limit)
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

    /// A length, then as many bytes of whole values.
    fn section(&mut self) -> io::Result<()> {
        let range = self.take(8)?;
        let len = u64::from_le_bytes(self.bytes[range].try_into().unwrap());
        let len = usize::try_from(len).map_err(|_| malformed())?;
        let end = self.take(len)?.end;
        self.at = end - len;
        let limit = std::mem::replace(&mut self.limit, end);
        while self.at < end {
            self.value()?;
        }
        self.limit = limit;
        Ok(())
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

    /// One marshalled value.
    fn value(&mut self) -> io::Result<()> {
        self.marshalled(|walk| walk.data(1))
    }

    /// A marshalled value whose data `read` consumes: a header with the length
    /// of the data, then the data, a tree in prefix order. Larger values and
    /// compressed ones start with another magic and are refused.
    fn marshalled<T>(&mut self, read: impl FnOnce(&mut Self) -> io::Result<T>) -> io::Result<T> {
        let header = self.take(VALUE_HEADER_LEN)?;
        if !self.bytes[header.clone()].starts_with(VALUE_MAGIC) {
            return Err(malformed());
        }
        self.at = header.start + VALUE_MAGIC.len();
        let len = self.word()?;
        self.at = header.end;
        let end = self.take(len)?.end;
        self.at = header.end;
        let limit = std::mem::replace(&mut self.limit, end);
        let read = read(self)?;
        if self.at != end {
            return Err(malformed());
        }
        self.limit = limit;
        Ok(read)
    }

    /// The table of a `.cma`: a list of units, each given to `read`, then
    /// four other fields.
    fn library(&mut self, mut read: impl FnMut(Unit) -> io::Result<()>) -> io::Result<()> {
        self.block(5)?;
        // An empty list is the integer zero.
        while self.bytes.get(self.at) != Some(&0x40) {
            self.block(2)?;
            read(self.unit()?)?;
        }
        self.data(5)
    }

    /// The table's entry for a unit. Every OCaml release has written ten fields:
    /// the name, the position and length of the code, five others, then the
    /// position and length of the debugging values. OxCaml has seven others.
    fn unit(&mut self) -> io::Result<Unit> {
        let others = if self.oxcaml { 7 } else { 5 };
        self.block(5 + others as usize)?;
        self.data(1)?;
        let code_at = self.integer()?;
        let code_len = self.integer()?;
        self.data(others)?;
        Ok(Unit {
            code_at,
            code_len,
            debug_at: self.integer()?,
            debug_len: self.integer()?,
        })
    }

    /// What a unit's entry describes. Units follow each other in the order of
    /// the table with nothing in between, so no byte has two meanings.
    fn unit_data(&mut self, unit: &Unit) -> io::Result<()> {
        if self.at != unit.code_at {
            return Err(malformed());
        }
        self.skip(unit.code_len)?;
        if unit.debug_len == 0 && unit.debug_at == 0 {
            return Ok(());
        }
        let at = self.at;
        // The events, then the source directories.
        self.value()?;
        self.value()?;
        if unit.debug_at != at || self.at - at != unit.debug_len {
            return Err(malformed());
        }
        Ok(())
    }

    /// The start of a block without a tag that has `fields` fields.
    fn block(&mut self, fields: usize) -> io::Result<()> {
        let found = match self.byte()? {
            tag @ 0x80.. if tag & 0xf == 0 => (tag >> 4) & 7,
            0x08 => match self.word()? {
                header if header & 0xff == 0 => header >> 10,
                _ => return Err(malformed()),
            },
            _ => return Err(malformed()),
        };
        if found != fields {
            return Err(malformed());
        }
        Ok(())
    }

    /// An integer that is not negative.
    fn integer(&mut self) -> io::Result<usize> {
        let len = match self.byte()? {
            tag @ 0x40..0x80 => return Ok(tag & 0x3f),
            0x00 => 1,
            0x01 => 2,
            0x02 => 4,
            _ => return Err(malformed()),
        };
        let bytes = &self.bytes[self.take(len)?];
        if bytes[0] >= 0x80 {
            return Err(malformed());
        }
        Ok(bytes.iter().fold(0, |n, &byte| n << 8 | usize::from(byte)))
    }

    /// `pending` values of the data, with everything in them.
    fn data(&mut self, mut pending: u64) -> io::Result<()> {
        // Each value takes at least a byte, so a block that claims too many
        // fields runs out of data.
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
