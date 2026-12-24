//! The path of Clang's resource directory in its static libraries.
//!
//! To give a string a value whose length it knows, GCC copies the text from
//! constants of 16 bytes that it loads and stores one after the other. The
//! last constant overlaps the one before it when the length is no multiple of
//! 16, so it can start inside a store name:
//!
//! ```text
//! /nix/store/<hash>-clang-21.1.8-lib/lib  lib/lib/clang/21
//! ```
//!
//! The constants cannot be rewritten one by one. Instead the text is put
//! together from the instructions, rewritten, and cut up again.
//!
//! # Only known functions
//!
//! An object does not show whether other code depends on such a text. A
//! comparison with one of its characters looks like one with any number, and a
//! number computed from the text looks like any number. So this reads only
//! [FUNCTIONS], whose sources were checked. Before adding one, check in the
//! source of each version that
//!
//! - no other code of the library gets the text, from a macro or an argument,
//! - the function passes the text on, and whatever it asks about the text has
//!   the same answer for a relocated path, which has the same length,
//! - released binaries have the exact form of [copy] and [is_resource_dir].
//!
//! `clang::driver::Driver::GetResourcesPath` was checked in LLVM 20.1.8, 21.1.7
//! and 21.1.8, and `clang::GetResourcesPath`, the same function in another
//! place, in 22.1.8. It is the only code that uses `CLANG_RESOURCE_DIR`, which
//! nixpkgs sets to the path. If that is not empty and
//! `llvm::sys::path::is_absolute`, the function copies it to the string it
//! returns. The binaries were those of nixpkgs for 21.1.7, 21.1.8 and 22.1.8.
//! In LLVM 19 the text is an argument from two callers, so it is not read.
use super::archive::written;
use crate::paths::{SHORTEST_REFERENCE, next_reference};
use object::read::elf::{FileHeader, Rela, SectionHeader, SectionTable, Sym, SymbolTable};
use object::{LittleEndian as LE, SectionIndex, SymbolIndex, elf};
use std::ops::Range;

/// The size of a constant.
pub(super) const SIZE: usize = 16;
/// The member of the archive with a function, and how its symbols start.
/// Arguments, ABI tags and the parts GCC splits off, such as `.cold`, follow.
const FUNCTIONS: [(&[u8], &[u8]); 2] = [
    (
        b"Driver.cpp.o",
        b"_ZN5clang6driver6Driver16GetResourcesPath",
    ),
    (b"OptionUtils.cpp.o", b"_ZN5clang16GetResourcesPath"),
];
/// How the symbols of the known function in an archive member start, if any.
pub(super) fn function(member: &[u8]) -> Option<&'static [u8]> {
    FUNCTIONS
        .into_iter()
        .find_map(|(name, function)| (name == member).then_some(function))
}

const STORE: &[u8] = b"/nix/store/";

/// A text: its bytes, and where each of its constants is and starts in it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Text {
    pub(super) parts: Vec<(usize, usize)>,
    pub(super) bytes: Vec<u8>,
}

impl Text {
    /// Whether nothing but constants of this text has bytes in `range`.
    pub(super) fn holds(&self, range: Range<usize>) -> bool {
        let mut at = range.start;
        while at < range.end {
            let part = self
                .parts
                .iter()
                .find(|part| (part.0..part.0 + SIZE).contains(&at));
            let Some(part) = part else {
                return false;
            };
            at = part.0 + SIZE;
        }
        true
    }
}

/// A relocation in the section `code`, at `field`, with the address of the
/// constant at `at` in the object.
struct Use {
    code: usize,
    field: usize,
    at: usize,
}

pub(super) fn is_split<S: SectionHeader<Endian = LE>>(section: &S) -> bool {
    section.sh_type(LE) == elf::SHT_PROGBITS
        && section.sh_flags(LE).0 == elf::SHF_ALLOC.0 | elf::SHF_MERGE.0
        && section.sh_entsize(LE).into() == SIZE as u64
}

/// The text that `code` copies to the heap, starting with the load whose
/// address is at `field`:
///
/// ```text
/// movdqa  <first>(%rip), %xmm0
/// add     <distance>(%rbp), %rax
/// movups  %xmm0, (%rax)
/// movdqa  <second>(%rip), %xmm0
/// movups  %xmm0, 0x10(%rax)
/// ...
/// ```
///
/// `constant` gives the place of what a field loads. Also returns the range of
/// these instructions.
fn copy(
    code: &[u8],
    data: &[u8],
    field: usize,
    constant: impl Fn(usize) -> Option<usize>,
) -> Option<(Text, Range<usize>)> {
    const LOAD: &[u8] = &[0x66, 0x0f, 0x6f, 0x05];
    let holds = |at: usize, bytes: &[u8]| code.get(at..)?.strip_prefix(bytes);
    let start = field.checked_sub(LOAD.len())?;
    let mut at = start;
    let mut text = Text {
        parts: Vec::new(),
        bytes: Vec::new(),
    };
    while holds(at, LOAD).is_some() {
        let field = at + LOAD.len();
        let place = constant(field)?;
        at = field + 4;
        let position = if text.parts.is_empty() {
            holds(at, &[0x48, 0x03, 0x85])?;
            at += 7;
            holds(at, &[0x0f, 0x11, 0x00])?;
            at += 3;
            0
        } else {
            let &distance = holds(at, &[0x0f, 0x11, 0x40])?.first()?;
            at += 4;
            // A larger byte is a negative distance.
            (distance < 0x80).then_some(usize::from(distance))?
        };
        // Only the last constant overlaps the one before it.
        let overlap = text.bytes.len().checked_sub(position)?;
        let whole = text.bytes.len().is_multiple_of(SIZE);
        let bytes = data.get(place..place + SIZE)?;
        (whole && overlap < SIZE && text.bytes[position..] == bytes[..overlap]).then_some(())?;
        text.parts.push((place, position));
        text.bytes.extend_from_slice(&bytes[overlap..]);
    }
    Some((text, start..at))
}

/// Whether a text is `lib/clang/<major version>` in a store object. So all
/// of the store name was read, and nothing but the version could follow.
fn is_resource_dir(text: &[u8]) -> bool {
    next_reference(text, 0).is_some_and(|reference| {
        reference.start == 0
            && text[reference.end..]
                .strip_prefix(b"/lib/clang/")
                .is_some_and(|version| {
                    !version.is_empty() && version.iter().all(u8::is_ascii_digit)
                })
    })
}

/// Whether all of `code` in a section is in `function` and in no other.
fn is_in<H: FileHeader<Endian = LE>>(
    symbols: &SymbolTable<'_, H>,
    data: &[u8],
    section: usize,
    code: &Range<usize>,
    function: &[u8],
) -> Option<bool> {
    let mut found = false;
    // Symbols can share a long name, which each of them reads to its end.
    let mut unread = data.len();
    for (index, symbol) in symbols.enumerate() {
        if symbol.st_type() != elf::STT_FUNC
            || symbols.symbol_section(LE, symbol, index).ok()? != Some(SectionIndex(section))
        {
            continue;
        }
        let start = usize::try_from(symbol.st_value(LE).into()).ok()?;
        let size = usize::try_from(symbol.st_size(LE).into()).ok()?;
        let end = start.checked_add(size)?;
        // One without a size still starts there.
        if start >= code.end || end.max(start.checked_add(1)?) <= code.start {
            continue;
        }
        let name = symbol.name(LE, symbols.strings()).ok()?;
        unread = unread.checked_sub(name.len())?;
        if start > code.start || end < code.end || !name.starts_with(function) {
            return Some(false);
        }
        found = true;
    }
    Some(found)
}

/// How many relocations write to `code` in a section. [uses] has limited the
/// size of the tables.
fn relocations<H: FileHeader<Endian = LE>>(
    header: &H,
    sections: &SectionTable<'_, H>,
    data: &[u8],
    section: usize,
    code: &Range<usize>,
) -> Option<usize> {
    let mut count = 0;
    for table in sections.iter() {
        if table.sh_type(LE) != elf::SHT_RELA || table.sh_info(LE) as usize != section {
            continue;
        }
        for entry in table.rela(LE, data).ok()??.0 {
            let start = usize::try_from(entry.r_offset(LE).into()).ok()?;
            let size = written(header.e_machine(LE), entry.r_type(LE, false));
            if start < code.end && start.checked_add(size)? > code.start {
                count += 1;
            }
        }
    }
    Some(count)
}

/// The uses of the constants in section `index`, which lies at `range`. Only
/// code may use them, and only by their distance from an instruction.
fn uses<H: FileHeader<Endian = LE>>(
    sections: &SectionTable<'_, H>,
    symbols: &SymbolTable<'_, H>,
    data: &[u8],
    index: usize,
    range: &Range<usize>,
) -> Option<Vec<Use>> {
    let mut uses = Vec::new();
    // Section headers can share a table, which each of them reads.
    let mut unread = data.len();
    for section in sections.iter() {
        match section.sh_type(LE) {
            elf::SHT_RELA => {}
            elf::SHT_REL | elf::SHT_CREL => return None,
            _ => continue,
        }
        let code = section.sh_info(LE) as usize;
        (code != index).then_some(())?;
        let (entries, _) = section.rela(LE, data).ok()??;
        unread = unread.checked_sub(size_of_val(entries))?;
        for entry in entries {
            let symbol = SymbolIndex(entry.r_sym(LE, false) as usize);
            if symbol.0 == 0 {
                continue;
            }
            let value = symbols.symbol(symbol).ok()?;
            if symbols.symbol_section(LE, value, symbol).ok()? != Some(SectionIndex(index)) {
                continue;
            }
            let target = sections.section(SectionIndex(code)).ok()?;
            (entry.r_type(LE, false) == elf::R_X86_64_PC32
                && target.sh_type(LE) == elf::SHT_PROGBITS
                && target.sh_flags(LE).0 & !elf::SHF_GROUP.0
                    == elf::SHF_ALLOC.0 | elf::SHF_EXECINSTR.0)
                .then_some(())?;
            // The distance counts from the end of the field.
            let value = i64::try_from(value.st_value(LE).into()).ok()?;
            let at = value.checked_add(entry.r_addend(LE).into())?;
            let at = usize::try_from(at.checked_add(4)?).ok()?;
            (at < range.len()).then_some(())?;
            uses.push(Use {
                code,
                field: usize::try_from(entry.r_offset(LE).into()).ok()?,
                at: range.start + at,
            });
        }
    }
    Some(uses)
}

/// The text with a store path in section `index`, which lies at `range`. Only
/// `function` may use its constants, once, and the section and the code may
/// hold no other part of a store path.
pub(super) fn text<H: FileHeader<Endian = LE>>(
    header: &H,
    sections: &SectionTable<'_, H>,
    data: &[u8],
    function: &[u8],
    index: usize,
    range: &Range<usize>,
) -> Option<Text> {
    (header.e_machine(LE) == elf::EM_X86_64 && range.len().is_multiple_of(SIZE)).then_some(())?;
    let symbols = sections.symbols(LE, data, elf::SHT_SYMTAB).ok()?;
    let uses = uses(sections, &symbols, data, index, range)?;
    let constants = &data[range.clone()];
    let first = range.start + memchr::memmem::find(constants, STORE)?;
    let start = uses.iter().find(|other| other.at == first)?;
    let code = sections.section(SectionIndex(start.code)).ok()?;
    let (text, copied) = copy(code.data(LE, data).ok()?, data, start.field, |field| {
        let found = uses
            .iter()
            .find(|other| (other.code, other.field) == (start.code, field));
        // A whole entry of the section, whose length is a multiple of theirs.
        found
            .map(|found| found.at)
            .filter(|at| (at - range.start).is_multiple_of(SIZE))
    })?;
    is_resource_dir(&text.bytes).then_some(())?;
    for &(at, _) in &text.parts {
        // Other instructions can use a part of a constant.
        let mut uses = uses.iter().filter(|other| other.at.abs_diff(at) < SIZE);
        let only = uses.next()?;
        (uses.next().is_none() && only.code == start.code).then_some(())?;
    }
    // Nothing but the address of each constant is filled in later.
    (relocations(header, sections, data, start.code, &copied)? == text.parts.len()
        && is_in(&symbols, data, start.code, &copied, function)?)
    .then_some(())?;
    // Section headers can share a name and their data as well.
    let mut unread = data.len();
    let names = sections.section(SectionIndex(header.shstrndx(LE, data).ok()? as usize));
    let names = names.ok()?.data(LE, data).ok()?;
    let hash = &text.bytes[STORE.len()..SHORTEST_REFERENCE - 1];
    for (other, section) in sections.iter().enumerate().skip(1) {
        let name = names.get(section.sh_name(LE) as usize..)?;
        // Bytecode has the text as well, and a link can compile it in.
        if [&b".gnu.lto_"[..], b".llvm.lto\0", b".llvmbc\0"]
            .iter()
            .any(|bytecode| name.starts_with(bytecode))
        {
            return None;
        }
        let flags = section.sh_flags(LE).0;
        let strings = elf::SHF_MERGE.0 | elf::SHF_STRINGS.0;
        if section.sh_type(LE) != elf::SHT_PROGBITS
            || flags & elf::SHF_ALLOC.0 == 0
            || flags & strings == strings
        {
            continue;
        }
        let bytes = section.data(LE, data).ok()?;
        unread = unread.checked_sub(bytes.len())?;
        let refused = if other == index {
            let unused = |at: usize| text.parts.iter().all(|part| part.0 != range.start + at);
            let (chunks, _) = bytes.as_chunks::<SIZE>();
            chunks.iter().enumerate().any(|(i, chunk)| {
                unused(i * SIZE) && (holds_piece(chunk, hash) || is_last(chunk, &text.bytes))
            })
        } else {
            holds_piece(bytes, hash)
        };
        if refused {
            return None;
        }
    }
    Some(text)
}

/// Whether a constant could be the last one of `text`, if the copy went on in
/// another form, and start inside the store name. That ends at least 12 bytes
/// before the text does, see [is_resource_dir].
fn is_last(constant: &[u8], text: &[u8]) -> bool {
    (12..SIZE).any(|overlap| constant.starts_with(&text[text.len() - overlap..]))
}

/// Whether other code or constants hold four bytes in a row of the store
/// directory or the hash. Three can be there by chance.
fn holds_piece(bytes: &[u8], hash: &[u8]) -> bool {
    let mut pieces: Vec<_> = STORE.windows(4).chain(hash.windows(4)).collect();
    pieces.sort_unstable();
    bytes
        .windows(4)
        .any(|piece| pieces.binary_search(&piece).is_ok())
}
