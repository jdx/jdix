//! Strings that share the end of a store path, as linkers lay them out.
use super::{input, private, private_prefix, support};
use crate::{StoreObject, relocate};
use std::fs;
use std::io::{self, ErrorKind};

const GCC: &str = "/nix/store/ncm6czynk3p8zdfrq9azc2xk36mbw0s5-gcc-16.2.0";
/// A path outside the closure.
const DANGLING: &str = "/nix/store/zhl06xkpkjr8mwnzkgh5xlz0hjxcrwg6-hello-2.12.1";
/// Where [relocated] puts the text, and where the file is in memory.
const TEXT: usize = 0x400;
const BASE: u64 = 0x40_0000;
const CODE: usize = 0x240;

/// Relocate a program with `text` into a prefix of `len` bytes. `code` makes
/// what is at the entry from the address there and that of the text. Returns
/// the new text.
fn relocated(
    len: usize,
    text: &str,
    machine: u16,
    code: impl Fn(u64, u64) -> Vec<u8>,
) -> io::Result<String> {
    relocated_as(len, text, machine, code, |_| ())
}

/// [relocated], after `change` to the program.
fn relocated_as(
    len: usize,
    text: &str,
    machine: u16,
    code: impl Fn(u64, u64) -> Vec<u8>,
    change: impl Fn(&mut Vec<u8>),
) -> io::Result<String> {
    let object = StoreObject {
        store_path: GCC.into(),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    };
    let source = private();
    let tree = input(source.path(), &object);
    fs::create_dir(&tree).unwrap();
    let mut file = support::elf("/lib/ld.so", "");
    assert_eq!(file.len(), TEXT);
    file.extend(text.as_bytes());
    let size = (file.len() as u64).to_le_bytes();
    file[96..104].copy_from_slice(&size);
    file[104..112].copy_from_slice(&size);
    file[18..20].copy_from_slice(&machine.to_le_bytes());
    // A fixed address.
    file[16..18].copy_from_slice(&2_u16.to_le_bytes());
    let code = code(BASE + CODE as u64, BASE + TEXT as u64);
    file[CODE..CODE + code.len()].copy_from_slice(&code);
    change(&mut file);
    fs::write(tree.join("file"), &file).unwrap();
    let prefix = private_prefix(len);
    let report = relocate(source.path(), prefix.path(), prefix.path(), &[object])?;
    let new = fs::read(report.objects[0].path.join("file")).unwrap();
    assert_eq!(new.len(), file.len());
    assert_eq!(new[..TEXT], file[..TEXT]);
    Ok(String::from_utf8(new[TEXT..].to_vec()).unwrap())
}

const X86_64: u16 = 62;
const AARCH64: u16 = 183;

/// `lea rdi, [rip + ...]` for `at` in the text.
fn lea(at: usize) -> impl Fn(u64, u64) -> Vec<u8> {
    move |here, text| {
        let distance = (text + at as u64 - (here + 7)) as i32;
        [&[0x48, 0x8d, 0x3d][..], &distance.to_le_bytes()].concat()
    }
}

/// `adrp x1, ...`, another instruction and `add x0, x1, ...`.
fn adrp(at: usize) -> impl Fn(u64, u64) -> Vec<u8> {
    move |here, text| {
        let to = text + at as u64;
        let pages = ((to >> 12) - (here >> 12)) as u32;
        let adrp = 0x9000_0001 | (pages & 3) << 29 | (pages >> 2) << 5;
        let add = 0x9100_0020 | ((to & 0xfff) as u32) << 10;
        [adrp, 0xd503_201f, add].map(u32::to_le_bytes).concat()
    }
}

fn pointer(at: usize) -> impl Fn(u64, u64) -> Vec<u8> {
    move |_, text| (text + at as u64).to_le_bytes().to_vec()
}

#[test]
fn a_string_that_shares_the_end_of_a_name_stays() {
    let text = format!("{GCC}\0{DANGLING}\0{GCC}/lib\0{GCC}-config\0");
    for len in [25, 34, 35, 41] {
        let new = relocated(len, &text, AARCH64, adrp(GCC.len() - 6)).unwrap();
        assert!(!new.contains("/nix/store/"));
        // Everything from the dash before each name on.
        for (at, _) in text.match_indices("/nix/store/") {
            let end = at + text[at..].find('\0').unwrap();
            assert_eq!(new[at + 43..=end], text[at + 43..=end], "{len}");
        }
    }
}

#[test]
fn a_string_without_room_is_refused_and_no_other() {
    let text = format!("{GCC}\0{GCC}/lib/x\0{DANGLING}\0");
    let at = |of: &str| text.find(of).unwrap();
    // The digit replaces the dash and the start of the name: these are
    // `ACC-16.2.0` and `_ello-2.12.1`, then `A6.2.0` and `_-2.12.1`.
    for (len, lost, kept) in [
        (
            43,
            vec!["-gcc", "gcc-16", "gcc-16.2.0/", "hello"],
            ["cc-16.2.0", "ello"],
        ),
        (
            47,
            vec!["-gcc", "c-16", "16.2.0", "16.2.0/", "o-2.12.1"],
            ["6.2.0", "-2.12.1"],
        ),
    ] {
        let refused = |code: &dyn Fn(u64, u64) -> Vec<u8>, machine: u16| {
            relocated(len, &text, machine, code).map(|new| {
                assert!(!new.contains("/nix/store/"));
                kept.iter()
                    .for_each(|kept| assert!(new.contains(kept), "{new}"));
            })
        };
        for part in lost {
            let at = at(part);
            let immediate = |_: u64, text: u64| {
                [&[0xbf][..], &((text + at as u64) as u32).to_le_bytes()].concat()
            };
            for error in [
                refused(&lea(at), X86_64),
                refused(&immediate, X86_64),
                refused(&adrp(at), AARCH64),
                refused(&pointer(at), X86_64),
                refused(&pointer(at), AARCH64),
            ] {
                let error = error.unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Unsupported);
                let message = error.to_string();
                assert!(
                    message.contains("shares the end of /nix/store/"),
                    "{message}"
                );
                assert!(message.contains("bytes keep that string"), "{message}");
            }
        }
        // The path itself, a piece of its hash and the end that is kept.
        for at in [0, 8, 40, at(kept[0]), at(kept[1])] {
            refused(&lea(at), X86_64).unwrap();
            refused(&adrp(at), AARCH64).unwrap();
            refused(&pointer(at), AARCH64).unwrap();
        }
        refused(&|_, _| Vec::new(), X86_64).unwrap();
    }
}

/// Any number can look like a low address, so in a program that can be loaded
/// anywhere only what the loader relocates counts.
#[test]
fn only_relocated_words_of_a_movable_program_are_addresses() {
    let text = format!("{GCC}\0{GCC}/lib/x\0");
    let at = text.find("gcc-16").unwrap();
    let here = BASE + CODE as u64;
    let to = BASE + (TEXT + at) as u64;
    // The relocation tables, with the tags of their address and size.
    let rela = |kind: u64| (7, 8, [here, kind, to].map(u64::to_le_bytes).concat());
    let rel = |kind: u64| {
        let words = [to, here, kind].map(u64::to_le_bytes);
        (17, 18, words.concat())
    };
    // One address, and with the bits of the next word the two after it.
    let relr = |bits: u64| {
        let words = [0, 0, to, here, bits].map(u64::to_le_bytes);
        (36, 35, words.concat())
    };
    for (tables, skip, machine, refused) in [
        (rela(8), 0, X86_64, true),
        (rela(1027), 0, AARCH64, true),
        (rela(8), 0, AARCH64, false),
        (rela(1), 0, X86_64, false),
        (rel(8), 8, X86_64, true),
        (rel(1), 8, X86_64, false),
        (relr(0b101), 24, X86_64, true),
        (relr(0b011), 24, X86_64, false),
        ((0, 0, to.to_le_bytes().to_vec()), 0, X86_64, false),
    ] {
        let (address, size, table) = tables;
        let movable = |file: &mut Vec<u8>| {
            file[16] = 3;
            file[CODE..CODE + table.len()].copy_from_slice(&table);
            // Over the run path of the dynamic section.
            let length = table.len() - skip;
            let entries = [address, here + skip as u64, size, length as u64, 0, 0];
            for (at, word) in entries.into_iter().enumerate() {
                file[0x380 + at * 8..][..8].copy_from_slice(&word.to_le_bytes());
            }
        };
        let new = relocated_as(43, &text, machine, |_, _| Vec::new(), movable);
        assert_eq!(new.is_err(), refused, "{address} {machine}: {new:?}");
        if let Err(error) = new {
            assert!(error.to_string().contains("shares the end"), "{error}");
        }
    }
    // Neither is a constant in the code of one.
    let push = [&[0x68][..], &(to as u32).to_le_bytes()].concat();
    let code = |_, _| push.clone();
    relocated(43, &text, X86_64, code).unwrap_err();
    relocated_as(43, &text, X86_64, code, |file| file[16] = 3).unwrap();
}

/// Numbers in the data of a program with a fixed address can look like
/// addresses in its first page, where the path of the interpreter is. No
/// linker lets another string share that.
#[test]
fn a_number_that_looks_like_an_address_in_the_interpreter_is_none() {
    let text = format!("{GCC}\0");
    let part = text.find("gcc-16").unwrap();
    // The interpreter is the text itself, or another string.
    for (interpreter, refused) in [(TEXT, false), (0x200, true)] {
        let set = |file: &mut Vec<u8>| {
            let size = (file.len() - TEXT) as u64;
            file[128..136].copy_from_slice(&(interpreter as u64).to_le_bytes());
            file[152..160].copy_from_slice(&size.to_le_bytes());
        };
        let new = relocated_as(43, &text, X86_64, pointer(part), set);
        assert_eq!(new.is_err(), refused, "{new:?}");
    }
}

/// Segments that all have the whole file would multiply the work.
#[test]
fn segments_that_repeat_the_file_are_refused_first() {
    const SEGMENTS: usize = 200;
    let text = format!("{GCC}/lib/x\0").repeat(1 << 14);
    let repeat = |file: &mut Vec<u8>| {
        let at = file.len() as u64;
        let segment = file[64..120].to_vec();
        file.extend(segment.repeat(SEGMENTS));
        file[32..40].copy_from_slice(&at.to_le_bytes());
        file[56..58].copy_from_slice(&(SEGMENTS as u16).to_le_bytes());
    };
    let start = std::time::Instant::now();
    let error = relocated_as(43, &text, X86_64, |_, _| Vec::new(), repeat).unwrap_err();
    assert!(error.to_string().contains("segments"), "{error}");
    assert!(start.elapsed().as_secs() < 20);
}

/// Code for i386 counts from its global offset table, which only the section
/// headers name if the loader does not need it.
#[test]
fn an_i386_program_finds_its_offset_table_by_its_sections() {
    let text = format!("{GCC}\0");
    let part = text.find("gcc-16").unwrap();
    const HEADER: usize = 52;
    const SEGMENT: usize = 32;
    const SECTION: usize = 40;
    let table = 0x3000_u32;
    let put = |file: &mut Vec<u8>, at: usize, words: &[u32]| {
        for (i, word) in words.iter().enumerate() {
            file[at + i * 4..][..4].copy_from_slice(&word.to_le_bytes());
        }
    };
    let object = StoreObject {
        store_path: GCC.into(),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    };
    // Without `add`, any section with data can be the table.
    for (flags, base, refused) in [
        (3, None, true),
        (2, None, false),
        (3, Some(table), true),
        (3, Some(0x3800), false),
    ] {
        let mut file = vec![0; TEXT];
        file.extend(text.as_bytes());
        file[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
        file[16..20].copy_from_slice(&[3, 0, 3, 0]);
        put(&mut file, 20, &[1, 0, HEADER as u32, 0x100, 0]);
        // Another section with data.
        put(
            &mut file,
            0x100 + 3 * SECTION,
            &[0, 1, 3, 0x3800, 0x300, 4, 0, 0, 4, 0],
        );
        for (at, size) in [HEADER, SEGMENT, 1, SECTION, 4, 0].into_iter().enumerate() {
            file[40 + at * 2..][..2].copy_from_slice(&(size as u16).to_le_bytes());
        }
        let size = file.len() as u32;
        put(&mut file, HEADER, &[1, 0, 0, 0, size, size, 5, 0x1000]);
        // The code, and a section with data or constants.
        put(
            &mut file,
            0x100 + SECTION,
            &[0, 1, 6, CODE as u32, CODE as u32, 16, 0, 0, 1, 0],
        );
        put(
            &mut file,
            0x100 + 2 * SECTION,
            &[0, 1, flags, table, 0x300, 4, 0, 0, 4, 0],
        );
        // `lea ...(%ebx), %eax`
        let distance = (TEXT + part) as u32;
        file[CODE + 10..CODE + 12].copy_from_slice(&[0x8d, 0x83]);
        put(&mut file, CODE + 12, &[distance.wrapping_sub(table)]);
        if let Some(base) = base {
            // `call` and `pop %ebx`, then `add $..., %ebx`
            file[CODE + 1..CODE + 4].copy_from_slice(&[0x5b, 0x81, 0xc3]);
            put(&mut file, CODE + 4, &[base - (CODE as u32 + 1)]);
        }
        let source = private();
        let tree = input(source.path(), &object);
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("file"), &file).unwrap();
        let prefix = private_prefix(43);
        let objects = std::slice::from_ref(&object);
        let report = relocate(source.path(), prefix.path(), prefix.path(), objects);
        assert_eq!(report.is_err(), refused, "{report:?}");
    }
}

/// Vector loads copy text without its address in a register. One in the lost
/// part is a string of its own, unless the code also copies the start of the
/// path.
#[test]
fn a_copy_of_a_whole_path_is_no_string_of_its_own() {
    let text = format!("{GCC}/lib/x\0");
    let part = text.find("gcc-16").unwrap();
    // `movups ...(%rip), %xmm0`
    let x86 = |parts: &[usize]| {
        let parts = parts.to_vec();
        move |here: u64, text: u64| {
            let load = |(i, &at): (usize, &usize)| {
                let next = here + 7 * (i as u64 + 1);
                let distance = (text + at as u64).wrapping_sub(next) as u32;
                [&[0x0f, 0x10, 0x05][..], &distance.to_le_bytes()].concat()
            };
            parts.iter().enumerate().flat_map(load).collect()
        }
    };
    // `adrp x1, ...` and `ldr x0, [x1, ...]`
    let arm = |parts: &[usize]| {
        let parts = parts.to_vec();
        move |here: u64, text: u64| {
            let page = ((text >> 12) - (here >> 12)) as u32;
            let adrp = 0x9000_0001 | (page & 3) << 29 | (page >> 2) << 5;
            let load = |&at: &usize| {
                let to = (text + at as u64) as u32 & 0xfff;
                [adrp, 0xf940_0020 | (to >> 3) << 10]
            };
            let code = parts.iter().flat_map(load);
            code.flat_map(u32::to_le_bytes).collect()
        }
    };
    let error = relocated(43, &text, X86_64, x86(&[part])).unwrap_err();
    assert!(error.to_string().contains("shares the end"), "{error}");
    relocated(43, &text, X86_64, x86(&[part, 32, 16, 0])).unwrap();
    // The whole name is lost from here on, so 48 is in the lost part.
    relocated(50, &text, AARCH64, arm(&[48])).unwrap_err();
    relocated(50, &text, AARCH64, arm(&[0, 8, 48])).unwrap();
}

#[test]
fn the_error_names_the_longest_prefix_for_that_string() {
    let text = format!("{GCC}\0{DANGLING}\0");
    for (name, longest) in [("-gcc-16", 41), ("gcc-16", 42), ("16.2.0", 46)] {
        let at = text.find(name).unwrap();
        relocated(longest, &text, X86_64, pointer(at)).unwrap();
        let error = relocated(longest + 1, &text, X86_64, pointer(at)).unwrap_err();
        let limit = format!("at most {longest} bytes");
        assert!(error.to_string().contains(&limit), "{error}");
    }
}
