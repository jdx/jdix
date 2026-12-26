//! The path of OpenSSL in the static libraries of .NET's SDK.
//!
//! `libSystem.Security.Cryptography.Native.OpenSsl.a` has the array
//! `<openssl>/lib/libssl.so.` with 33 NULs in its `opensslshim.c.o`. The function
//! `OpenLibraryOnce` copies it to the stack, appends the version that the user
//! set in `CLR_OPENSSL_VERSION_OVERRIDE`, and loads that library.
//!
//! An array that code copies is refused elsewhere, because an instruction can
//! hold a part of its text. So this knows the whole function, as Clang compiles
//! it for x86-64: [HEAD], one [BLOCK] for each version that it tries by itself,
//! and [TAIL]. In that form seven constants of 16 bytes are loaded from the
//! array, which together are all of it, and nothing else depends on the text.
//! Only its length does, which a rewrite keeps. The form was read from the
//! machine code in nixpkgs' SDKs 10.0.302, 10.0.405 and 11.0.100. Any other
//! code, such as another compiler's, is refused.
use super::archive::rela;
use crate::paths::next_reference;
use object::read::elf::{FileHeader, Rela, SectionHeader, SectionTable, Sym};
use object::{LittleEndian as LE, SectionIndex, SymbolIndex, elf};

/// Until the library with the version of the user was tried. The fields that
/// relocations write are zero, and so are the two that depend on the length.
#[rustfmt::skip]
pub(crate) const HEAD: [u8; 211] = [
    0x55, 0x48, 0x89, 0xe5, 0x41, 0x56, 0x53, 0x48, 0x81, 0xec, 0x80, 0x00, 0x00, 0x00,
    0x64, 0x48, 0x8b, 0x04, 0x25, 0x28, 0x00, 0x00, 0x00, 0x48, 0x89, 0x45, 0xe8, 0x48,
    0x8d, 0x3d, 0x00, 0x00, 0x00, 0x00, 0xe8, 0x00, 0x00, 0x00, 0x00, 0x48, 0x85, 0xc0,
    0x0f, 0x84, 0xa3, 0x00, 0x00, 0x00, 0x48, 0x89, 0xc3, 0xbe, 0x21, 0x00, 0x00, 0x00,
    0x48, 0x89, 0xc7, 0xe8, 0x00, 0x00, 0x00, 0x00, 0x48, 0x83, 0xf8, 0x20, 0x0f, 0x87,
    0x89, 0x00, 0x00, 0x00, 0x0f, 0x10, 0x05, 0x00, 0x00, 0x00, 0x00, 0x0f, 0x11, 0x45,
    0x00, 0x0f, 0x28, 0x05, 0x00, 0x00, 0x00, 0x00, 0x0f, 0x29, 0x45, 0xc0, 0x0f, 0x28,
    0x05, 0x00, 0x00, 0x00, 0x00, 0x0f, 0x29, 0x45, 0xb0, 0x0f, 0x28, 0x05, 0x00, 0x00,
    0x00, 0x00, 0x0f, 0x29, 0x45, 0xa0, 0x0f, 0x28, 0x05, 0x00, 0x00, 0x00, 0x00, 0x0f,
    0x29, 0x45, 0x90, 0x0f, 0x28, 0x05, 0x00, 0x00, 0x00, 0x00, 0x0f, 0x29, 0x45, 0x80,
    0x0f, 0x28, 0x05, 0x00, 0x00, 0x00, 0x00, 0x0f, 0x29, 0x85, 0x70, 0xff, 0xff, 0xff,
    0x4c, 0x8d, 0xb5, 0x70, 0xff, 0xff, 0xff, 0xba, 0x00, 0x00, 0x00, 0x00, 0x4c, 0x89,
    0xf7, 0x48, 0x89, 0xde, 0xe8, 0x00, 0x00, 0x00, 0x00, 0x4c, 0x89, 0xf7, 0xbe, 0x01,
    0x00, 0x00, 0x00, 0xe8, 0x00, 0x00, 0x00, 0x00, 0x48, 0x89, 0xc7, 0x31, 0xc0, 0xf0,
    0x48, 0x0f, 0xb1, 0x3d, 0x00, 0x00, 0x00, 0x00, 0x74, 0x05, 0xe8, 0x00, 0x00, 0x00,
    0x00,
];
/// Where [HEAD] has the distance to the last 16 bytes of the copy, and the size
/// of the copy.
pub(crate) const LAST: usize = 0x54;
pub(crate) const SIZE: usize = 0xa2;
/// Tries a library with a fixed name, if none was loaded.
#[rustfmt::skip]
pub(crate) const BLOCK: [u8; 48] = [
    0x48, 0x83, 0x3d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x75, 0x26, 0x48, 0x8d, 0x3d, 0x00,
    0x00, 0x00, 0x00, 0xbe, 0x01, 0x00, 0x00, 0x00, 0xe8, 0x00, 0x00, 0x00, 0x00, 0x48,
    0x89, 0xc7, 0x31, 0xc0, 0xf0, 0x48, 0x0f, 0xb1, 0x3d, 0x00, 0x00, 0x00, 0x00, 0x74,
    0x05, 0xe8, 0x00, 0x00, 0x00, 0x00,
];
#[rustfmt::skip]
pub(crate) const TAIL: [u8; 40] = [
    0x64, 0x48, 0x8b, 0x04, 0x25, 0x28, 0x00, 0x00, 0x00, 0x48, 0x3b, 0x45, 0xe8, 0x75,
    0x14, 0x48, 0x81, 0xc4, 0x80, 0x00, 0x00, 0x00, 0x5b, 0x41, 0x5e, 0x5d, 0x31, 0xc0,
    0x31, 0xff, 0x31, 0xd2, 0x31, 0xf6, 0xc3, 0xe8, 0x00, 0x00, 0x00, 0x00,
];

/// The fields that load constants from the array: the last 16 bytes, and then
/// the others from the end to the start.
pub(crate) const LOADS: [usize; 7] = [0x4d, 0x58, 0x63, 0x6e, 0x79, 0x84, 0x8f];
/// The other fields that relocations write, all with four bytes.
pub(crate) const HEAD_FIELDS: [usize; 7] = [0x1e, 0x23, 0x3c, 0xad, 0xba, 0xc8, 0xcf];
pub(crate) const BLOCK_FIELDS: [usize; 5] = [0x03, 0x0d, 0x17, 0x25, 0x2c];
pub(crate) const TAIL_FIELD: usize = 0x24;
/// The calls that get the copy.
const CALLS: [(usize, &[u8]); 2] = [(0xad, b"__strcat_chk"), (0xba, b"dlopen")];

/// For the version that the function appends.
const NULS: usize = 33;

/// Whether `bytes` are a path like the one that the function copies.
pub(super) fn names_library(bytes: &[u8]) -> bool {
    // For these lengths the seven constants reach every byte.
    if !(0x61..=0x70).contains(&bytes.len()) {
        return false;
    }
    let (text, nuls) = bytes.split_at(bytes.len() - NULS);
    next_reference(text, 0).is_some_and(|reference| {
        reference.start == 0 && &text[reference.end..] == b"/lib/libssl.so."
    }) && nuls.iter().all(|&b| b == 0)
}

/// Whether `bytes`, all of the section `index`, are the path, and no code but
/// the known function uses them.
pub(super) fn is_path<H: FileHeader<Endian = LE>>(
    header: &H,
    sections: &SectionTable<'_, H>,
    data: &[u8],
    index: usize,
    bytes: &[u8],
) -> Option<()> {
    let len = bytes.len();
    (header.e_machine(LE) == elf::EM_X86_64 && names_library(bytes)).then_some(())?;

    // No other object can use it.
    let symbols = sections.symbols(LE, data, elf::SHT_SYMTAB).ok()?;
    for (at, symbol) in symbols.enumerate() {
        let section = symbols.symbol_section(LE, symbol, at).ok()?;
        (section != Some(SectionIndex(index)) || symbol.st_bind() == elf::STB_LOCAL)
            .then_some(())?;
    }

    // What each relocation that uses the array writes, and in which section.
    let mut uses = Vec::new();
    let mut code = None;
    let mut unread = data.len();
    for section in sections.iter() {
        match section.sh_type(LE) {
            elf::SHT_RELA => {}
            elf::SHT_REL | elf::SHT_CREL => return None,
            _ => continue,
        }
        let target = section.sh_info(LE) as usize;
        // Nothing writes to it, and the symbols read here are the ones meant.
        (target != index && section.sh_link(LE) as usize == symbols.section().0).then_some(())?;
        for entry in rela::<H>(section, data, &mut unread)? {
            let at = SymbolIndex(entry.r_sym(LE, false) as usize);
            if at.0 == 0 {
                continue;
            }
            let symbol = symbols.symbol(at).ok()?;
            if symbols.symbol_section(LE, symbol, at).ok()? != Some(SectionIndex(index)) {
                continue;
            }
            (*code.get_or_insert(target) == target && uses.len() < LOADS.len()).then_some(())?;
            let start: u64 = symbol.st_value(LE).into();
            let addend: i64 = entry.r_addend(LE).into();
            let field = usize::try_from(entry.r_offset(LE).into()).ok()?;
            uses.push((field, i64::try_from(start).ok()?.checked_add(addend)?));
        }
    }
    uses.sort_unstable();
    // The distance counts from the end of the field.
    let last = i64::try_from(len).ok()? - 16;
    let starts = [last, 0x50, 0x40, 0x30, 0x20, 0x10, 0];
    let loads = LOADS.into_iter().zip(starts.map(|start| start - 4));
    uses.into_iter().eq(loads).then_some(())?;
    is_function(sections, data, code?, len)
}

/// Whether all of the section `index` is the function for an array of `len`
/// bytes.
fn is_function<H: FileHeader<Endian = LE>>(
    sections: &SectionTable<'_, H>,
    data: &[u8],
    index: usize,
    len: usize,
) -> Option<()> {
    let section = sections.section(SectionIndex(index)).ok()?;
    (section.sh_type(LE) == elf::SHT_PROGBITS
        && section.sh_flags(LE).0 & !elf::SHF_GROUP.0 == elf::SHF_ALLOC.0 | elf::SHF_EXECINSTR.0)
        .then_some(())?;
    let symbols = sections.symbols(LE, data, elf::SHT_SYMTAB).ok()?;
    let code = section.data(LE, data).ok()?;
    let blocks = code.len().checked_sub(HEAD.len() + TAIL.len())?;
    (blocks > 0 && blocks.is_multiple_of(BLOCK.len())).then_some(())?;
    let tail = HEAD.len() + blocks;

    let mut expected: Vec<usize> = LOADS.into_iter().chain(HEAD_FIELDS).collect();
    for block in (HEAD.len()..tail).step_by(BLOCK.len()) {
        expected.extend(BLOCK_FIELDS.map(|field| block + field));
    }
    expected.push(tail + TAIL_FIELD);
    expected.sort_unstable();
    let mut fields = Vec::new();
    let mut unread = data.len();
    for section in sections.iter() {
        if section.sh_type(LE) != elf::SHT_RELA || section.sh_info(LE) as usize != index {
            continue;
        }
        for entry in rela::<H>(section, data, &mut unread)? {
            matches!(
                entry.r_type(LE, false),
                elf::R_X86_64_PC32 | elf::R_X86_64_PLT32
            )
            .then_some(())?;
            let field = usize::try_from(entry.r_offset(LE).into()).ok()?;
            fields.push(field);
            if let Some((_, called)) = CALLS.iter().find(|(at, _)| *at == field) {
                let symbol = SymbolIndex(entry.r_sym(LE, false) as usize);
                let symbol = symbols.symbol(symbol).ok()?;
                let name = symbol.name(LE, symbols.strings()).ok()?;
                // One that is defined here could do something else.
                (symbol.is_undefined(LE) && name == *called && entry.r_addend(LE).into() == -4)
                    .then_some(())?;
            }
        }
    }
    fields.sort_unstable();
    (fields == expected).then_some(())?;

    let mut code = code.to_vec();
    for field in fields {
        code[field..field + 4].fill(0);
    }
    let mut head = HEAD;
    // As a signed byte, from the end of a frame of 0x90 bytes.
    head[LAST] = u8::try_from(len).ok()?.wrapping_sub(16 + 0x90);
    head[SIZE] = u8::try_from(len).ok()?;
    (code[..HEAD.len()] == head
        && code[HEAD.len()..tail]
            .as_chunks()
            .0
            .iter()
            .all(|block| *block == BLOCK)
        && code[tail..] == TAIL)
        .then_some(())
}
