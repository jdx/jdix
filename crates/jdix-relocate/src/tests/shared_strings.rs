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
                assert!(message.contains("at most 41 bytes"), "{message}");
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
