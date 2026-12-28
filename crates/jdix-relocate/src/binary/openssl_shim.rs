//! The path of OpenSSL in the static libraries of .NET's SDK.
//!
//! `libSystem.Security.Cryptography.Native.OpenSsl.a` has the array
//! `<openssl>/lib/libssl.so.` with 33 NULs in its `opensslshim.c.o`. The function
//! `OpenLibraryOnce` copies it to the stack, appends the version that the user
//! set in `DOTNET_OPENSSL_VERSION_OVERRIDE`, and loads that library.
//!
//! An array that code copies is refused elsewhere, because an instruction can
//! hold a part of its text. So this knows the whole function, as Clang compiles
//! it for x86-64 and for AArch64, see [Form]. In both, seven constants of 16
//! bytes are loaded from the array, which together are all of it, and nothing
//! else depends on the text. Only its length does, which a rewrite keeps. The
//! forms were read from the machine code in nixpkgs' SDKs: 10.0.302, 10.0.405
//! and 11.0.100 for x86-64, and 10.0.100, 10.0.301, 10.0.404 and 11.0.100 for
//! AArch64. Any other code, such as another compiler's, is refused.
use super::archive::rela;
use crate::paths::next_reference;
use object::read::elf::{FileHeader, Rela, SectionHeader, SectionTable, Sym};
use object::{LittleEndian as LE, SectionIndex, SymbolIndex, elf};

/// The function for one machine and one length of the array.
pub(crate) struct Form {
    /// Until the library with the version of the user was tried.
    pub(crate) head: Part,
    /// Tries a library with a fixed name, if none was loaded. There is one for
    /// each version.
    pub(crate) block: Part,
    pub(crate) tail: Part,
    /// The fields of the head that get the address of the array, or of a byte
    /// in it, with that position as their relocations have it.
    pub(crate) uses: Vec<(usize, i64)>,
    /// The fields of the calls that get the copy, `__strcat_chk` and `dlopen`,
    /// and the addend of a relocation to the start of a function.
    pub(crate) calls: [usize; 2],
    pub(crate) start: i64,
    /// How many bytes of a field a relocation writes whole, so that the ones in
    /// the object mean nothing.
    ignored: usize,
}

pub(crate) struct Part {
    pub(crate) code: Vec<u8>,
    /// Each field that a relocation writes, in order, and the types it can have.
    pub(crate) fields: Vec<(usize, &'static [elf::RelocationType])>,
}

/// The form for an array of `len` bytes, in the range of [LENGTHS].
pub(crate) fn form(machine: elf::Machine, len: usize) -> Option<Form> {
    match machine {
        elf::EM_X86_64 => x86_64(len),
        elf::EM_AARCH64 => aarch64(len),
        _ => None,
    }
}

/// For these lengths the constants of both forms reach every byte: the first
/// 96, and the last 16.
const LENGTHS: std::ops::RangeInclusive<usize> = 0x61..=0x70;

fn x86_64(len: usize) -> Option<Form> {
    const TYPES: &[elf::RelocationType] = &[elf::R_X86_64_PC32, elf::R_X86_64_PLT32];
    let part = |code: &[u8], fields: &[usize]| {
        let mut fields: Vec<_> = fields.iter().map(|&field| (field, TYPES)).collect();
        fields.sort_unstable_by_key(|field| field.0);
        Part {
            code: code.to_vec(),
            fields,
        }
    };
    let mut head = part(&HEAD, &[&LOADS[..], &HEAD_FIELDS].concat());
    // As a signed byte, from the end of a frame of 0x90 bytes.
    head.code[LAST] = u8::try_from(len).ok()?.wrapping_sub(16 + 0x90);
    head.code[SIZE] = u8::try_from(len).ok()?;
    // The distance counts from the end of the field.
    let last = i64::try_from(len).ok()? - 16;
    let starts = [last, 0x50, 0x40, 0x30, 0x20, 0x10, 0];
    Some(Form {
        head,
        block: part(&BLOCK, &BLOCK_FIELDS),
        tail: part(&TAIL, &[TAIL_FIELD]),
        uses: LOADS
            .into_iter()
            .zip(starts.map(|start| start - 4))
            .collect(),
        calls: [0xad, 0xba],
        start: -4,
        ignored: 4,
    })
}

/// The fields that relocations write are zero, and so are the two that depend
/// on the length.
#[rustfmt::skip]
const HEAD: [u8; 211] = [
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
const LAST: usize = 0x54;
const SIZE: usize = 0xa2;
#[rustfmt::skip]
const BLOCK: [u8; 48] = [
    0x48, 0x83, 0x3d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x75, 0x26, 0x48, 0x8d, 0x3d, 0x00,
    0x00, 0x00, 0x00, 0xbe, 0x01, 0x00, 0x00, 0x00, 0xe8, 0x00, 0x00, 0x00, 0x00, 0x48,
    0x89, 0xc7, 0x31, 0xc0, 0xf0, 0x48, 0x0f, 0xb1, 0x3d, 0x00, 0x00, 0x00, 0x00, 0x74,
    0x05, 0xe8, 0x00, 0x00, 0x00, 0x00,
];
#[rustfmt::skip]
const TAIL: [u8; 40] = [
    0x64, 0x48, 0x8b, 0x04, 0x25, 0x28, 0x00, 0x00, 0x00, 0x48, 0x3b, 0x45, 0xe8, 0x75,
    0x14, 0x48, 0x81, 0xc4, 0x80, 0x00, 0x00, 0x00, 0x5b, 0x41, 0x5e, 0x5d, 0x31, 0xc0,
    0x31, 0xff, 0x31, 0xd2, 0x31, 0xf6, 0xc3, 0xe8, 0x00, 0x00, 0x00, 0x00,
];

/// The fields that load constants from the array: the last 16 bytes, and then
/// the others from the end to the start.
const LOADS: [usize; 7] = [0x4d, 0x58, 0x63, 0x6e, 0x79, 0x84, 0x8f];
/// The other fields that relocations write, all with four bytes.
const HEAD_FIELDS: [usize; 7] = [0x1e, 0x23, 0x3c, 0xad, 0xba, 0xc8, 0xcf];
const BLOCK_FIELDS: [usize; 5] = [0x03, 0x0d, 0x17, 0x25, 0x2c];
const TAIL_FIELD: usize = 0x24;

/// One instruction, and the type of the relocation that completes it. Such a
/// relocation has all of the address, so the instruction has zeros there.
type Instruction = (u32, Option<elf::RelocationType>);

const fn plain(code: u32) -> Instruction {
    (code, None)
}

/// Where [AARCH64_HEAD] puts the address of the array into `x8`, its page and
/// then the position in that. The constants are loaded relative to it.
const ADDRESS: usize = 17;
/// The instructions with the length, and the calls that get the copy.
const LOAD_LAST: usize = 21;
const COPY_SIZE: usize = 23;
const STORE_LAST: usize = 26;
const STRCAT: usize = 30;
const DLOPEN: usize = 33;
const PAGE: Option<elf::RelocationType> = Some(elf::R_AARCH64_ADR_PREL_PG_HI21);
const IN_PAGE: Option<elf::RelocationType> = Some(elf::R_AARCH64_ADD_ABS_LO12_NC);
const LOAD: Option<elf::RelocationType> = Some(elf::R_AARCH64_LDST64_ABS_LO12_NC);
const CALL: Option<elf::RelocationType> = Some(elf::R_AARCH64_CALL26);
const GOT_PAGE: Option<elf::RelocationType> = Some(elf::R_AARCH64_ADR_GOT_PAGE);
const GOT_LOAD: Option<elf::RelocationType> = Some(elf::R_AARCH64_LD64_GOT_LO12_NC);

#[rustfmt::skip]
const AARCH64_HEAD: [Instruction; 45] = [
    plain(0xd10283ff),      // sub  sp, sp, #0xa0
    plain(0xa9087bfd),      // stp  x29, x30, [sp, #0x80]
    plain(0xa9094ff4),      // stp  x20, x19, [sp, #0x90]
    plain(0x910203fd),      // add  x29, sp, #0x80
    (0x90000008, GOT_PAGE), // adrp x8, __stack_chk_guard
    (0x90000000, PAGE),     // adrp x0, the name of the variable
    (0x91000000, IN_PAGE),  // add  x0, x0, ...
    (0xf9400108, GOT_LOAD), // ldr  x8, [x8, ...]
    plain(0xf9400108),      // ldr  x8, [x8]
    plain(0xf81f83a8),      // stur x8, [x29, #-8]
    (0x94000000, CALL),     // bl   getenv
    plain(0xb4000420),      // cbz  x0, the first block
    plain(0x52800421),      // mov  w1, #33
    plain(0xaa0003f3),      // mov  x19, x0
    (0x94000000, CALL),     // bl   strnlen
    plain(0xf100801f),      // cmp  x0, #32
    plain(0x54000388),      // b.hi the first block
    (0x90000008, PAGE),     // adrp x8, the array
    (0x91000108, IN_PAGE),  // add  x8, x8, ...
    plain(0x910003e0),      // mov  x0, sp
    plain(0xad420500),      // ldp  q0, q1, [x8, #0x40]
    plain(0x3cc00102),      // ldur q2, [x8, #(the length - 16)]
    plain(0xaa1303e1),      // mov  x1, x19
    plain(0x52800002),      // mov  w2, #(the length)
    plain(0xad0207e0),      // stp  q0, q1, [sp, #0x40]
    plain(0xad400500),      // ldp  q0, q1, [x8]
    plain(0x3c8003e2),      // stur q2, [sp, #(the length - 16)]
    plain(0xad0007e0),      // stp  q0, q1, [sp]
    plain(0xad410900),      // ldp  q0, q2, [x8, #0x20]
    plain(0xad010be0),      // stp  q0, q2, [sp, #0x20]
    (0x94000000, CALL),     // bl   __strcat_chk
    plain(0x910003e0),      // mov  x0, sp
    plain(0x52800021),      // mov  w1, #1
    (0x94000000, CALL),     // bl   dlopen
    plain(0xaa0003f3),      // mov  x19, x0
    (0x90000002, PAGE),     // adrp x2, the library
    (0x91000042, IN_PAGE),  // add  x2, x2, ...
    plain(0xaa1f03e0),      // mov  x0, xzr
    plain(0xaa1303e1),      // mov  x1, x19
    (0x94000000, CALL),     // bl   __aarch64_cas8_acq_rel
    plain(0xf100001f),      // cmp  x0, #0
    plain(0x54000060),      // b.eq the first block
    plain(0xaa1303e0),      // mov  x0, x19
    (0x94000000, CALL),     // bl   dlclose
    (0x90000014, PAGE),     // adrp x20, the library
];
#[rustfmt::skip]
const AARCH64_BLOCK: [Instruction; 16] = [
    (0xf9400288, LOAD),     // ldr  x8, [x20, ...]
    plain(0xb50001e8),      // cbnz x8, after this block
    (0x90000000, PAGE),     // adrp x0, the name of a library
    (0x91000000, IN_PAGE),  // add  x0, x0, ...
    plain(0x52800021),      // mov  w1, #1
    (0x94000000, CALL),     // bl   dlopen
    plain(0xaa0003f3),      // mov  x19, x0
    (0x90000002, PAGE),     // adrp x2, the library
    (0x91000042, IN_PAGE),  // add  x2, x2, ...
    plain(0xaa1f03e0),      // mov  x0, xzr
    plain(0xaa1303e1),      // mov  x1, x19
    (0x94000000, CALL),     // bl   __aarch64_cas8_acq_rel
    plain(0xf100001f),      // cmp  x0, #0
    plain(0x54000060),      // b.eq after this block
    plain(0xaa1303e0),      // mov  x0, x19
    (0x94000000, CALL),     // bl   dlclose
];
#[rustfmt::skip]
const AARCH64_TAIL: [Instruction; 16] = [
    (0x90000008, GOT_PAGE), // adrp x8, __stack_chk_guard
    (0xf9400108, GOT_LOAD), // ldr  x8, [x8, ...]
    plain(0xf85f83a9),      // ldur x9, [x29, #-8]
    plain(0xf9400108),      // ldr  x8, [x8]
    plain(0xeb09011f),      // cmp  x8, x9
    plain(0x54000141),      // b.ne the last instruction
    plain(0xa9494ff4),      // ldp  x20, x19, [sp, #0x90]
    plain(0xa9487bfd),      // ldp  x29, x30, [sp, #0x80]
    plain(0x910283ff),      // add  sp, sp, #0xa0
    plain(0xd2800000),      // mov  x0, #0
    plain(0xd2800001),      // mov  x1, #0
    plain(0xd2800002),      // mov  x2, #0
    plain(0xd2800008),      // mov  x8, #0
    plain(0xd2800009),      // mov  x9, #0
    plain(0xd65f03c0),      // ret
    (0x94000000, CALL),     // bl   __stack_chk_fail
];

fn aarch64(len: usize) -> Option<Form> {
    fn part(instructions: &'static [Instruction]) -> Part {
        let code = instructions.iter().flat_map(|(code, _)| code.to_le_bytes());
        let fields = instructions.iter().enumerate();
        Part {
            code: code.collect(),
            fields: fields
                .filter(|(_, (_, kind))| kind.is_some())
                .map(|(i, (_, kind))| (4 * i, kind.as_slice()))
                .collect(),
        }
    }
    let mut head = part(&AARCH64_HEAD);
    let last = u32::try_from(len.checked_sub(16)?).ok()?;
    // The fields for these numbers have 9 and 16 bits.
    for (at, number) in [
        (LOAD_LAST, last << 12),
        (STORE_LAST, last << 12),
        (COPY_SIZE, u32::try_from(len).ok()? << 5),
    ] {
        let code = AARCH64_HEAD[at].0 | number;
        head.code[4 * at..4 * at + 4].copy_from_slice(&code.to_le_bytes());
    }
    Some(Form {
        head,
        block: part(&AARCH64_BLOCK),
        tail: part(&AARCH64_TAIL),
        uses: vec![(4 * ADDRESS, 0), (4 * ADDRESS + 4, 0)],
        calls: [4 * STRCAT, 4 * DLOPEN],
        start: 0,
        ignored: 0,
    })
}

/// The functions of [Form::calls].
const CALLED: [&[u8]; 2] = [b"__strcat_chk", b"dlopen"];

/// For the version that the function appends.
const NULS: usize = 33;

/// Whether `bytes` are a path like the one that the function copies.
pub(super) fn names_library(bytes: &[u8]) -> bool {
    if !LENGTHS.contains(&bytes.len()) {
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
    names_library(bytes).then_some(())?;
    let form = form(header.e_machine(LE), bytes.len())?;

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
            (*code.get_or_insert(target) == target && uses.len() < form.uses.len()).then_some(())?;
            let start: u64 = symbol.st_value(LE).into();
            let addend: i64 = entry.r_addend(LE).into();
            let field = usize::try_from(entry.r_offset(LE).into()).ok()?;
            uses.push((field, i64::try_from(start).ok()?.checked_add(addend)?));
        }
    }
    uses.sort_unstable();
    (uses == form.uses).then_some(())?;
    is_function(sections, data, code?, &form)
}

/// Whether all of the section `index` is the function in this `form`.
fn is_function<H: FileHeader<Endian = LE>>(
    sections: &SectionTable<'_, H>,
    data: &[u8],
    index: usize,
    form: &Form,
) -> Option<()> {
    let section = sections.section(SectionIndex(index)).ok()?;
    (section.sh_type(LE) == elf::SHT_PROGBITS
        && section.sh_flags(LE).0 & !elf::SHF_GROUP.0 == elf::SHF_ALLOC.0 | elf::SHF_EXECINSTR.0)
        .then_some(())?;
    let symbols = sections.symbols(LE, data, elf::SHT_SYMTAB).ok()?;
    let code = section.data(LE, data).ok()?;
    let Form {
        head, block, tail, ..
    } = form;
    let blocks = code.len().checked_sub(head.code.len() + tail.code.len())?;
    (blocks > 0 && blocks.is_multiple_of(block.code.len())).then_some(())?;
    let end = head.code.len() + blocks;

    let starts = (head.code.len()..end).step_by(block.code.len());
    let expected = std::iter::once((0, head))
        .chain(starts.map(|start| (start, block)))
        .chain([(end, tail)])
        .flat_map(|(start, part)| {
            part.fields
                .iter()
                .map(move |(at, types)| (start + at, types))
        });
    let mut fields = Vec::new();
    let mut unread = data.len();
    for section in sections.iter() {
        if section.sh_type(LE) != elf::SHT_RELA || section.sh_info(LE) as usize != index {
            continue;
        }
        for entry in rela::<H>(section, data, &mut unread)? {
            let field = usize::try_from(entry.r_offset(LE).into()).ok()?;
            fields.push((field, entry.r_type(LE, false)));
            if let Some(call) = form.calls.iter().position(|&at| at == field) {
                let symbol = SymbolIndex(entry.r_sym(LE, false) as usize);
                let symbol = symbols.symbol(symbol).ok()?;
                let name = symbol.name(LE, symbols.strings()).ok()?;
                // One that is defined here could do something else.
                (symbol.is_undefined(LE)
                    && name == CALLED[call]
                    && entry.r_addend(LE).into() == form.start)
                    .then_some(())?;
            }
        }
    }
    fields.sort_unstable_by_key(|field| field.0);
    let mut found = fields.iter();
    for (at, types) in expected {
        let &(field, kind) = found.next()?;
        (field == at && types.contains(&kind)).then_some(())?;
    }
    found.next().is_none().then_some(())?;

    let mut code = code.to_vec();
    for (field, _) in fields {
        code[field..field + form.ignored].fill(0);
    }
    (code[..head.code.len()] == head.code
        && code[head.code.len()..end]
            .chunks_exact(block.code.len())
            .all(|code| code == block.code)
        && code[end..] == tail.code)
        .then_some(())
}
