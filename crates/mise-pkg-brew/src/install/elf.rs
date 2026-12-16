use crate::invalid;
use object::read::elf::{Dyn, FileHeader, ProgramHeader};
use object::{LittleEndian as LE, elf};
use std::io;

// Follow the loader's dynamic string table, including on stripped libraries.
// A leaf library can use its own directory in place of Homebrew's search path.
pub(super) fn relocate(bytes: &mut [u8]) -> io::Result<()> {
    let malformed = |err: object::Error| invalid(err.to_string());
    let header = elf::FileHeader64::<LE>::parse(&*bytes).map_err(malformed)?;
    if !bytes.starts_with(b"\x7fELF\x02\x01")
        || header.e_type(LE) != elf::ET_DYN
        || header.e_machine(LE) != elf::EM_X86_64
    {
        return Err(invalid("expected an x86-64 shared library"));
    }
    let segments = header.program_headers(LE, &*bytes).map_err(malformed)?;
    if segments.iter().any(|p| p.p_type(LE) == elf::PT_INTERP) {
        return Err(invalid("ELF executables are unsupported"));
    }
    let mut tables = segments.iter().filter(|p| p.p_type(LE) == elf::PT_DYNAMIC);
    let dynamic = tables
        .next()
        .ok_or_else(|| invalid("missing dynamic segment"))?
        .dynamic(LE, &*bytes)
        .map_err(malformed)?
        .ok_or_else(|| invalid("missing dynamic entries"))?;
    if tables.next().is_some() {
        return Err(invalid("multiple dynamic segments"));
    }
    let end = dynamic
        .iter()
        .position(|d| d.tag(LE) == elf::DT_NULL)
        .ok_or_else(|| invalid("unterminated dynamic table"))?;
    let entries = &dynamic[..end];
    let get = |tag| {
        entries
            .iter()
            .find(|d| d.tag(LE) == tag)
            .map(|d| d.val(LE))
            .ok_or_else(|| invalid("missing dynamic string table"))
    };
    let addr = get(elf::DT_STRTAB)?;
    let size = get(elf::DT_STRSZ)?;
    let strings = segments
        .iter()
        .filter(|p| p.p_type(LE) == elf::PT_LOAD)
        .find_map(|p| p.data_range(LE, &*bytes, addr, size).ok().flatten())
        .ok_or_else(|| invalid("invalid dynamic string table"))?;
    let mut search = None;
    for entry in entries.iter().filter(|d| d.is_string(LE)) {
        let tail = strings
            .get(entry.val(LE) as usize..)
            .ok_or_else(|| invalid("invalid dynamic string"))?;
        let value = std::ffi::CStr::from_bytes_until_nul(tail)
            .map_err(|_| invalid("unterminated dynamic string"))?
            .to_bytes();
        match entry.tag(LE) {
            elf::DT_NEEDED if value != b"libc.so.6" => {
                return Err(invalid("unexpected ELF dependency"));
            }
            elf::DT_RPATH | elf::DT_RUNPATH => {
                if search.is_some() || !value.starts_with(b"@@HOMEBREW_PREFIX@@/") {
                    return Err(invalid("unsupported ELF search path"));
                }
                let offset = tail.as_ptr() as usize - bytes.as_ptr() as usize;
                search = Some(offset..offset + value.len());
            }
            _ => {}
        }
    }
    if let Some(range) = search {
        let slot = &mut bytes[range];
        slot.fill(0);
        slot[..7].copy_from_slice(b"$ORIGIN");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Minimal little-endian ELF64 with two program headers, no sections, and
    // a dynamic table followed by the strings it references.
    fn shared_object() -> Vec<u8> {
        let strings = b"\0libc.so.6\0@@HOMEBREW_PREFIX@@/lib\0";
        let mut data = vec![0; 256];
        data.extend_from_slice(strings);
        data[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        data[16..18].copy_from_slice(&elf::ET_DYN.0.to_le_bytes());
        data[18..20].copy_from_slice(&elf::EM_X86_64.0.to_le_bytes());
        data[32] = 64;
        data[54] = 56;
        data[56] = 2;
        let len = data.len() as u64;
        for (offset, value) in [
            (64, elf::PT_LOAD.0 as u64),
            (96, len),
            (104, len),
            (120, elf::PT_DYNAMIC.0 as u64),
            (128, 176),
            (152, 80),
            (176, elf::DT_STRTAB.0 as u64),
            (184, 256),
            (192, elf::DT_STRSZ.0 as u64),
            (200, strings.len() as u64),
            (208, elf::DT_NEEDED.0 as u64),
            (216, 1),
            (224, elf::DT_RPATH.0 as u64),
            (232, 11),
        ] {
            data[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        data
    }

    #[test]
    fn rewrites_only_the_search_path() {
        let mut data = shared_object();
        relocate(&mut data).unwrap();
        assert_eq!(&data[256..275], b"\0libc.so.6\0$ORIGIN\0");
        assert!(data[275..].iter().all(|&b| b == 0));
    }

    #[test]
    fn rejects_non_system_dependencies_and_bad_offsets() {
        for offset in [257, 232] {
            let mut data = shared_object();
            data[offset] = 0xff;
            assert!(relocate(&mut data).is_err());
        }
    }
}
