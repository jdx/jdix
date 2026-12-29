// Mach-O objects with gaps between the addresses of their sections. The `strip` that
// nixpkgs runs closes the place of the debug information it removes in the file, but
// leaves the addresses of the sections behind it as they were. (That of Xcode changes
// them too.) From Apple's description of the format in <mach-o/loader.h>,
// <mach-o/nlist.h> and <mach-o/reloc.h>, and from the objects in nixpkgs' packages.
//
// An address then says nothing about a place in the file, except through the section
// that has it. Nothing here is rewritten. This checks the addresses of symbols, of
// relocations and what those without a symbol point to, of linker hints and of data in
// code: none may lie in a gap, in no section or in another one than the object names for
// it. Not checked are the numbers that a relocation adds to a symbol, and distances
// without a relocation, as `__eh_frame` can have. Relocation reads neither.

use super::archive::leb128;
use object::read::macho::{MachHeader, Nlist, Section};
use object::{LittleEndian as LE, macho, pod};

/// The sections and tables have to be inside the object, as the caller checked. Contents
/// of the kinds that no stripped object has are refused.
pub(super) fn check(
    header: &macho::MachHeader64<LE>,
    sections: &[macho::Section64<LE>],
    object: &[u8],
) -> Option<()> {
    // Whether the section with this number, counted from one, has `len` bytes at
    // `address`.
    let holds = |number: usize, address: u64, len: u64| {
        let section = sections.get(number.checked_sub(1)?)?;
        let at = address.checked_sub(section.addr.get(LE))?;
        (at.checked_add(len)? <= section.size.get(LE)).then_some(section)
    };
    // As above for what refers to a place. The start of an empty section counts too.
    let names = |number: usize, address: u64| {
        holds(number, address, 1)
            .or_else(|| holds(number, address, 0).filter(|section| section.size.get(LE) == 0))
    };
    // Where instructions are, in the order of their addresses.
    let mut code: Vec<_> = (sections.iter())
        .filter(|section| (section.flags.get(LE)).contains(macho::S_ATTR_SOME_INSTRUCTIONS))
        .map(|section| (section.addr.get(LE), section.size.get(LE)))
        .collect();
    code.sort_unstable();
    let in_code = |address: u64, len: u64| {
        let after = code.partition_point(|&(start, _)| start <= address);
        let (start, size) = code[after.checked_sub(1)?];
        (address - start <= size && len <= size - (address - start)).then_some(())
    };
    // Tables can share their bytes, which each of them reads.
    let mut unread = object.len();
    let mut read = |len: usize| {
        unread = unread.checked_sub(len)?;
        Some(())
    };
    for section in sections {
        let contents = section
            .data(LE, object, section.offset.get(LE).into())
            .ok()?;
        let relocations = section.relocations(LE, object).ok()?;
        read(size_of_val(relocations))?;
        for relocation in relocations {
            let info = relocation.info(LE);
            let at = info.r_address as usize;
            let field = contents.get(at..at.checked_add(1 << info.r_length)?)?;
            // The other kinds name a symbol, or hold a number instead.
            if !info.r_extern && info.r_type != macho::ARM64_RELOC_ADDEND {
                (info.r_type == macho::ARM64_RELOC_UNSIGNED && !info.r_pcrel).then_some(())?;
                let address = u64::from_le_bytes(field.try_into().ok()?);
                names(info.r_symbolnum as usize, address)?;
            }
        }
    }
    let mut commands = header.load_commands(LE, object, 0).ok()?;
    while let Some(command) = commands.next().ok()? {
        let mut table = || {
            let table = command.data::<macho::LinkeditDataCommand<LE>>().ok()?;
            let (start, len) = (
                table.dataoff.get(LE) as usize,
                table.datasize.get(LE) as usize,
            );
            read(len)?;
            object.get(start..start.checked_add(len)?)
        };
        match command.cmd() {
            macho::LC_SYMTAB => {
                let symbols = command.symtab().ok()??;
                let symbols = symbols.symbols::<macho::MachHeader64<LE>, _>(LE, object);
                let symbols = symbols.ok()?;
                read(symbols.len().checked_mul(size_of::<macho::Nlist64<LE>>())?)?;
                for symbol in symbols.iter() {
                    // Debugger symbols use the other fields for other things.
                    if !symbol.is_stab() && symbol.n_type.typ() == macho::N_SECT {
                        names(symbol.n_sect.into(), symbol.n_value.get(LE))?;
                    }
                }
            }
            macho::LC_DATA_IN_CODE => {
                let entries = pod::slice_from_all_bytes::<macho::DataInCodeEntry<LE>>(table()?);
                for entry in entries.ok()? {
                    in_code(entry.offset.get(LE).into(), entry.length.get(LE).into())?;
                }
            }
            // For each hint its kind, how many instructions it is about, and their
            // addresses. Zeros fill the rest.
            macho::LC_LINKER_OPTIMIZATION_HINT => {
                let hints = table()?;
                let mut at = 0;
                while at < hints.len() && leb128(hints, &mut at)? != 0 {
                    for _ in 0..leb128(hints, &mut at)? {
                        in_code(leb128(hints, &mut at)? as u64, 4)?;
                    }
                }
            }
            _ => {}
        }
    }
    Some(())
}
