fn put_u16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

/// Builds synthetic ELF64 little-endian x86_64 data for rewrite tests.
pub fn elf(interp: &str, runpath: &str) -> Vec<u8> {
    const BASE: u64 = 0x400000;
    const INTERP: usize = 0x200;
    const STRTAB: usize = 0x300;
    const DYNAMIC: usize = 0x380;
    const FILE_SIZE: usize = 0x400;

    let interp_bytes = interp.as_bytes();
    let mut strings = vec![0];
    let runpath_offset = strings.len() as u32;
    strings.extend_from_slice(runpath.as_bytes());
    strings.push(0);

    let mut bytes = vec![0; FILE_SIZE];
    bytes[..16].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    put_u16(&mut bytes, 16, 3); // ET_DYN
    put_u16(&mut bytes, 18, 62); // EM_X86_64
    put_u32(&mut bytes, 20, 1);
    put_u64(&mut bytes, 24, BASE + INTERP as u64);
    put_u64(&mut bytes, 32, 64);
    put_u16(&mut bytes, 52, 64);
    put_u16(&mut bytes, 54, 56);
    put_u16(&mut bytes, 56, 3);

    // PT_LOAD maps the complete synthetic file at BASE.
    put_u32(&mut bytes, 64, 1);
    put_u32(&mut bytes, 68, 5);
    put_u64(&mut bytes, 72, 0);
    put_u64(&mut bytes, 80, BASE);
    put_u64(&mut bytes, 88, BASE);
    put_u64(&mut bytes, 96, FILE_SIZE as u64);
    put_u64(&mut bytes, 104, FILE_SIZE as u64);
    put_u64(&mut bytes, 112, 0x1000);

    // PT_INTERP points at its nul-terminated path.
    put_u32(&mut bytes, 120, 3);
    put_u32(&mut bytes, 124, 4);
    put_u64(&mut bytes, 128, INTERP as u64);
    put_u64(&mut bytes, 152, (interp_bytes.len() + 1) as u64);
    put_u64(&mut bytes, 160, (interp_bytes.len() + 1) as u64);
    bytes[INTERP..INTERP + interp_bytes.len()].copy_from_slice(interp_bytes);

    // PT_DYNAMIC contains DT_STRTAB, DT_STRSZ and DT_RUNPATH.
    put_u32(&mut bytes, 176, 2);
    put_u32(&mut bytes, 180, 4);
    put_u64(&mut bytes, 184, DYNAMIC as u64);
    put_u64(&mut bytes, 192, BASE + DYNAMIC as u64);
    put_u64(&mut bytes, 200, BASE + DYNAMIC as u64);
    put_u64(&mut bytes, 208, 64);
    put_u64(&mut bytes, 216, 64);
    put_u64(&mut bytes, 224, 8);

    bytes[STRTAB..STRTAB + strings.len()].copy_from_slice(&strings);
    let entries = [
        (5_u64, BASE + STRTAB as u64), // DT_STRTAB
        (10, strings.len() as u64),    // DT_STRSZ
        (29, runpath_offset as u64),   // DT_RUNPATH
        (0, 0),                        // DT_NULL
    ];
    for (i, (tag, value)) in entries.into_iter().enumerate() {
        put_u64(&mut bytes, DYNAMIC + i * 16, tag);
        put_u64(&mut bytes, DYNAMIC + i * 16 + 8, value);
    }
    bytes
}

/// Like [elf], but ELF32 for EM_386, whose headers and dynamic entries have
/// 4-byte words and whose program headers keep their flags after the sizes.
pub fn elf32(interp: &str, runpath: &str) -> Vec<u8> {
    const BASE: u32 = 0x0804_8000;
    const INTERP: u32 = 0x200;
    const STRTAB: u32 = 0x300;
    const DYNAMIC: u32 = 0x380;
    const FILE_SIZE: u32 = 0x400;

    let interp_len = interp.len() as u32 + 1;
    let strings = [b"\0", runpath.as_bytes(), b"\0"].concat();

    let mut bytes = vec![0; FILE_SIZE as usize];
    bytes[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
    put_u16(&mut bytes, 16, 3); // ET_DYN
    put_u16(&mut bytes, 18, 3); // EM_386
    put_u32(&mut bytes, 20, 1); // EV_CURRENT
    put_u32(&mut bytes, 24, BASE + INTERP); // e_entry
    put_u32(&mut bytes, 28, 52); // e_phoff
    put_u16(&mut bytes, 40, 52); // e_ehsize
    put_u16(&mut bytes, 42, 32); // e_phentsize
    put_u16(&mut bytes, 44, 3); // e_phnum

    // Type, offset, size and flags of PT_LOAD, PT_INTERP and PT_DYNAMIC.
    let segments = [
        (1, 0, FILE_SIZE, 5),
        (3, INTERP, interp_len, 4),
        (2, DYNAMIC, 32, 4),
    ];
    for (i, (kind, offset, size, flags)) in segments.into_iter().enumerate() {
        let (vaddr, align) = (BASE + offset, 4);
        let words = [kind, offset, vaddr, vaddr, size, size, flags, align];
        for (j, word) in words.into_iter().enumerate() {
            put_u32(&mut bytes, 52 + i * 32 + j * 4, word);
        }
    }

    let (at, table) = (INTERP as usize, STRTAB as usize);
    bytes[at..at + interp.len()].copy_from_slice(interp.as_bytes());
    bytes[table..table + strings.len()].copy_from_slice(&strings);
    let entries = [
        (5, BASE + STRTAB),         // DT_STRTAB
        (10, strings.len() as u32), // DT_STRSZ
        (29, 1),                    // DT_RUNPATH
        (0, 0),                     // DT_NULL
    ];
    for (i, (tag, value)) in entries.into_iter().enumerate() {
        put_u32(&mut bytes, DYNAMIC as usize + i * 8, tag);
        put_u32(&mut bytes, DYNAMIC as usize + i * 8 + 4, value);
    }
    bytes
}

/// Builds synthetic thin little-endian arm64 Mach-O data for rewrite tests.
pub fn macho(dylib: &str, rpath: &str) -> Vec<u8> {
    const HEADER_SIZE: usize = 32;
    const LC_LOAD_DYLIB: u32 = 0xc;
    const LC_RPATH: u32 = 0x8000_001c;

    let dylib_size = (24 + dylib.len() + 1).div_ceil(8) * 8;
    let rpath_size = (12 + rpath.len() + 1).div_ceil(8) * 8;
    let sizeofcmds = dylib_size + rpath_size;
    let mut bytes = vec![0; HEADER_SIZE + sizeofcmds];
    bytes[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]); // MH_MAGIC_64
    put_u32(&mut bytes, 4, 0x0100_000c); // CPU_TYPE_ARM64
    put_u32(&mut bytes, 8, 0); // CPU_SUBTYPE_ARM64_ALL
    put_u32(&mut bytes, 12, 2); // MH_EXECUTE
    put_u32(&mut bytes, 16, 2);
    put_u32(&mut bytes, 20, sizeofcmds as u32);

    let dylib_at = HEADER_SIZE;
    put_u32(&mut bytes, dylib_at, LC_LOAD_DYLIB);
    put_u32(&mut bytes, dylib_at + 4, dylib_size as u32);
    put_u32(&mut bytes, dylib_at + 8, 24); // name offset
    put_u32(&mut bytes, dylib_at + 12, 0); // timestamp
    put_u32(&mut bytes, dylib_at + 16, 0); // current version
    put_u32(&mut bytes, dylib_at + 20, 0); // compatibility version
    bytes[dylib_at + 24..dylib_at + 24 + dylib.len()].copy_from_slice(dylib.as_bytes());

    let rpath_at = dylib_at + dylib_size;
    put_u32(&mut bytes, rpath_at, LC_RPATH);
    put_u32(&mut bytes, rpath_at + 4, rpath_size as u32);
    put_u32(&mut bytes, rpath_at + 8, 12); // path offset
    bytes[rpath_at + 12..rpath_at + 12 + rpath.len()].copy_from_slice(rpath.as_bytes());
    bytes
}
