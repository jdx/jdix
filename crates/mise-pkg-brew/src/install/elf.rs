use crate::invalid;
use object::read::elf::{Dyn, FileHeader, ProgramHeader};
use object::{LittleEndian as LE, elf};
use std::io;

// Follow the loader's dynamic string table, including on stripped libraries.
// These glibc libraries need no Homebrew search path. Other runtimes
// (including libgcc_s) need a separate compatibility check or a pinned bottle.
const SYSTEM_LIBRARIES: &[&[u8]] = &[
    b"libc.so.6\0",
    b"libm.so.6\0",
    b"libpthread.so.0\0",
    b"libdl.so.2\0",
    b"librt.so.1\0",
];

// A leaf group adds each keg's lib directory to the candidate search
// paths. An alias there must not intercept another library's system imports.
pub(super) fn check_system_names(lib: &std::path::Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    for name in SYSTEM_LIBRARIES
        .iter()
        .copied()
        .chain([b"ld-linux-x86-64.so.2\0".as_slice()])
    {
        if lib
            .join(std::ffi::OsStr::from_bytes(&name[..name.len() - 1]))
            .try_exists()?
        {
            return Err(invalid("Homebrew library shadows a host runtime"));
        }
    }
    Ok(())
}

fn library_name(tail: &[u8]) -> io::Result<&str> {
    let name = std::ffi::CStr::from_bytes_until_nul(&tail[..tail.len().min(256)])
        .ok()
        .and_then(|s| s.to_str().ok())
        .ok_or_else(|| invalid("invalid SONAME"))?;
    let (stem, suffix) = name
        .rsplit_once(".so")
        .ok_or_else(|| invalid("missing .so suffix"))?;
    if !stem.starts_with("lib")
        || !stem
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c))
        || !(suffix.is_empty()
            || suffix.starts_with('.')
                && suffix[1..]
                    .split('.')
                    .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
        // The target directory may use case-insensitive lookup.
        || SYSTEM_LIBRARIES.iter().any(|lib| tail[..=name.len()].eq_ignore_ascii_case(lib))
    {
        return Err(invalid("unsupported SONAME"));
    }
    Ok(name)
}

pub(super) fn relocate(
    bytes: &mut [u8],
    pair: Option<&mut super::pair::Library<'_>>,
) -> io::Result<()> {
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
    let segment = tables
        .next()
        .ok_or_else(|| invalid("missing dynamic segment"))?;
    let dynamic = segment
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
    // Filters and audit modules can pull in shared objects without a
    // DT_NEEDED entry. Removing their search path could change what loads.
    for entry in entries {
        match entry.tag(LE) {
            elf::DT_FILTER
            | elf::DT_AUXILIARY
            | elf::DT_AUDIT
            | elf::DT_DEPAUDIT
            | elf::DT_CONFIG => {
                return Err(invalid("unsupported ELF loader directive"));
            }
            elf::DT_FLAGS_1 if entry.val(LE) & elf::DF_1_PIE.0 != 0 => {
                return Err(invalid("ELF executables are unsupported"));
            }
            elf::DT_FLAGS_1 if entry.val(LE) & elf::DF_1_NODEFLIB.0 != 0 => {
                return Err(invalid("ELF disables system library lookup"));
            }
            _ => {}
        }
    }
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
    // A string may share a suffix with any number of other entries. Validate
    // termination in O(1) per offset and only scan the single search path.
    let last_nul = strings.iter().rposition(|&b| b == 0);
    let mut search = None;
    let mut soname = None;
    let mut expected = pair.as_ref().and_then(|library| library.needed);
    for (index, entry) in entries.iter().enumerate().filter(|(_, d)| d.is_string(LE)) {
        let offset = entry.val(LE) as usize;
        if last_nul.is_none_or(|last| offset > last) {
            return Err(invalid("invalid dynamic string"));
        }
        let tail = &strings[offset..];
        match entry.tag(LE) {
            elf::DT_NEEDED if !SYSTEM_LIBRARIES.iter().any(|lib| tail.starts_with(lib)) => {
                if pair.is_some() && tail.starts_with(b"ld-linux-x86-64.so.2\0") {
                    continue;
                }
                let Some(name) = expected.take() else {
                    return Err(invalid("unexpected ELF dependency"));
                };
                if tail.strip_prefix(name.as_bytes()).and_then(|s| s.first()) != Some(&0) {
                    return Err(invalid("ELF dependency does not match pinned SONAME"));
                }
            }
            elf::DT_SONAME if pair.is_some() => {
                if soname.is_some() {
                    return Err(invalid("multiple ELF SONAMEs"));
                }
                let name = library_name(tail)?;
                soname = Some(name.to_owned());
            }
            elf::DT_RPATH | elf::DT_RUNPATH => {
                if search.is_some() || !tail.starts_with(b"@@HOMEBREW_PREFIX@@/") {
                    return Err(invalid("unsupported ELF search path"));
                }
                let value = std::ffi::CStr::from_bytes_until_nul(tail)
                    .map_err(|_| invalid("unterminated dynamic string"))?
                    .to_bytes();
                let offset = tail.as_ptr() as usize - bytes.as_ptr() as usize;
                search = Some((index, offset..offset + value.len()));
            }
            _ => {}
        }
    }
    if let Some(library) = pair {
        if expected.is_some() {
            return Err(invalid("consumer does not need the declared library"));
        }
        library.soname = soname.ok_or_else(|| invalid("missing ELF SONAME"))?;
    }
    let has_placeholder = |slice: &[u8]| slice.windows(10).any(|s| s == b"@@HOMEBREW");
    if let Some((index, range)) = search {
        if has_placeholder(&bytes[..range.start]) || has_placeholder(&bytes[range.end..]) {
            return Err(invalid("unexpected ELF placeholder"));
        }
        // Linkers can share any suffix of the search path with an exported
        // symbol. Remove just the dynamic tag, shifting through DT_NULL, and
        // leave the entire string table intact.
        let base = segment.p_offset(LE) as usize;
        let width = std::mem::size_of_val(&dynamic[0]);
        let start = base + index * width;
        bytes.copy_within(start + width..base + (end + 1) * width, start);
    } else if has_placeholder(bytes) {
        return Err(invalid("unexpected ELF placeholder"));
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
    fn removes_search_tag_without_changing_shared_suffixes() {
        let mut data = shared_object();
        // DT_SONAME shares "lib" at the end of the RPATH string.
        data.splice(256..256, [0; 16]);
        data[184..192].copy_from_slice(&272u64.to_le_bytes());
        data[152] = 96;
        let len = data.len() as u64;
        data[96..104].copy_from_slice(&len.to_le_bytes());
        data[104..112].copy_from_slice(&len.to_le_bytes());
        data[240..248].copy_from_slice(&(elf::DT_SONAME.0 as u64).to_le_bytes());
        data[248..256].copy_from_slice(&(len - 272 - 4).to_le_bytes());
        let original = data.clone();
        relocate(&mut data, None).unwrap();
        assert_eq!(&data[224..256], &original[240..272]);
        assert_eq!(&data[272..], &original[272..]);
        assert!(data.ends_with(b"lib\0"));
    }

    #[test]
    fn removes_final_search_tag() {
        let mut data = shared_object();
        relocate(&mut data, None).unwrap();
        assert_eq!(&data[224..240], &[0; 16]);
    }

    #[test]
    fn rejects_loader_directives_before_mutating_the_library() {
        for tag in [
            elf::DT_FILTER,
            elf::DT_AUXILIARY,
            elf::DT_AUDIT,
            elf::DT_DEPAUDIT,
            elf::DT_CONFIG,
        ] {
            let mut data = shared_object();
            data[208..216].copy_from_slice(&(tag.0 as u64).to_le_bytes());
            let original = data.clone();
            assert!(relocate(&mut data, None).is_err());
            assert_eq!(data, original);
        }
    }

    #[test]
    fn rejects_static_pie_without_an_interpreter() {
        let mut data = shared_object();
        data[208..216].copy_from_slice(&(elf::DT_FLAGS_1.0 as u64).to_le_bytes());
        data[216..224].copy_from_slice(&elf::DF_1_PIE.0.to_le_bytes());
        let original = data.clone();
        assert!(relocate(&mut data, None).is_err());
        assert_eq!(data, original);
    }

    #[test]
    fn rejects_unterminated_shared_strings() {
        let mut data = shared_object();
        *data.last_mut().unwrap() = b'x';
        assert!(relocate(&mut data, None).is_err());
    }

    #[test]
    fn accepts_glibc_math_library() {
        let mut data = shared_object();
        data[260] = b'm';
        relocate(&mut data, None).unwrap();
    }

    #[test]
    fn rejects_non_system_dependencies_and_bad_offsets() {
        for offset in [257, 232] {
            let mut data = shared_object();
            data[offset] = 0xff;
            assert!(relocate(&mut data, None).is_err());
        }
    }
}
