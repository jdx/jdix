use super::{input, private, support};
use crate::{Report, StoreObject, binary, paths::Paths, relocate};
use std::fs;
use std::io;
use std::path::Path;

const LIBC: &str = "/nix/store/00000000000000000000000000000001-glibc-2.42";
const PATCH: &str = "/nix/store/00000000000000000000000000000002-patch-2.7.6";
const CLANG: &str = "/nix/store/00000000000000000000000000000003-clang-21.1.8-lib";
const OTHER: &str = "/nix/store/00000000000000000000000000000004-llvm-21.1.8-lib";
const SOURCE: &str = "/nix/store/00000000000000000000000000000005-source-highlight-3.1.9";

/// Relocate an ELF file that ends with `data`, which starts at a multiple of
/// 16 bytes. Returns the new data and the aliases of the objects above.
fn relocated(runpath: &str, data: &[u8]) -> io::Result<(Vec<u8>, [String; 5])> {
    relocated_with(b"", runpath, data)
}

fn objects() -> [StoreObject; 5] {
    [LIBC, PATCH, CLANG, OTHER, SOURCE].map(|path| StoreObject {
        store_path: path.into(),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    })
}

/// The same with `code` in the executable segment.
fn program(code: &[u8], runpath: &str, data: &[u8]) -> Vec<u8> {
    let mut file = support::elf(&format!("{LIBC}/lib/ld-linux-x86-64.so.2"), runpath);
    assert!(file.len().is_multiple_of(16));
    // Between the headers and the path of the interpreter.
    let free = &mut file[0x100..0x200];
    assert!(free.iter().all(|&byte| byte == 0));
    free[..code.len()].copy_from_slice(code);
    file.extend_from_slice(data);
    file
}

fn relocated_with(code: &[u8], runpath: &str, data: &[u8]) -> io::Result<(Vec<u8>, [String; 5])> {
    let objects = objects();
    let source = private();
    for object in &objects {
        fs::create_dir(input(source.path(), object)).unwrap();
    }
    let file = program(code, runpath, data);
    let start = file.len() - data.len();
    fs::write(input(source.path(), &objects[1]).join("file"), &file).unwrap();
    let prefix = private();
    let report = relocate(source.path(), prefix.path(), prefix.path(), &objects)?;
    // Checking an installed prefix applies the same rules.
    #[cfg(target_os = "linux")]
    assert_eq!(
        crate::verify_relocated(source.path(), prefix.path(), &objects).unwrap(),
        report
    );
    let aliases = [0, 1, 2, 3, 4].map(|i| report.objects[i].path.to_str().unwrap().to_owned());
    let bytes = fs::read(report.objects[1].path.join("file")).unwrap();
    assert_eq!(bytes.len(), file.len());
    assert_eq!(bytes[0x100..0x200], file[0x100..0x200]);
    Ok((bytes[start..].to_vec(), aliases))
}

/// The constants a compiler stores for `text`: 16-byte steps, and a last one
/// that overlaps the step before it.
fn constants(text: &str) -> String {
    let steps = (text.len() - 1) / 16 * 16;
    format!("{}{}", &text[..steps], &text[text.len() - 16..])
}

#[test]
fn a_constant_after_the_path_it_continues_is_rewritten() {
    // 64 bytes in steps, then the last 16, right behind them.
    let text = format!("{CLANG}/lib/clang/21");
    let data = format!(
        "{}\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0{text}\0",
        constants(&text)
    );
    let (new, [_, _, clang, ..]) = relocated("", data.as_bytes()).unwrap();
    let local = format!("{clang}/lib/clang/21");
    assert_eq!(&new[..80], constants(&local).as_bytes());
    assert_eq!(&new[96..96 + 73], local.as_bytes());
}

#[test]
fn other_bytes_that_match_a_store_name_are_left_alone() {
    let text = format!("{CLANG}/lib/clang/21");
    let steps = &text[..64];
    let piece = &text[57..73];
    assert_eq!(piece, "lib/lib/clang/21");
    let cases = [
        // Text of its own, after a build directory or after a path that was
        // replaced with one that does not exist.
        format!("\0{piece}"),
        "clang-21.1.8-lib".to_owned(),
        "--source /build/clang-21.1.8-lib/lib/clang".to_owned(),
        format!(
            "/nix/store/{}-clang-21.1.8-lib/lib/clang/21",
            "e".repeat(32)
        ),
        // After another object's path, or not directly after this one's.
        format!("{}{piece}", &format!("{OTHER}/lib/clang")[..64]),
        format!("{steps}\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0{piece}"),
        // Not at a multiple of 16 bytes.
        format!("\0\0\0\0\0\0\0\0{steps}{piece}"),
        // It repeats too much or too little, or continues another way.
        format!("{steps}ib/lib/clang/21\0"),
        format!("{steps}/lib/lib/clang/2"),
        format!("{steps}lib/lib/clang/22"),
        // No part of a store name.
        format!("{steps}/lib/clang/21\0\0\0"),
    ];
    for case in cases {
        let data = format!("{case:\0<144}{text}\0");
        let (new, [_, _, clang, other, _]) = relocated("", data.as_bytes()).unwrap();
        // As without the rules: only whole paths change.
        let local = data.replace(CLANG, &clang).replace(OTHER, &other);
        assert_eq!(new, local.as_bytes(), "{case:?}");
    }
    // The file does not name the path elsewhere.
    let data = constants(&text);
    let (new, [_, _, clang, ..]) = relocated("", data.as_bytes()).unwrap();
    assert_eq!(new, data.replace(CLANG, &clang).as_bytes());
}

#[test]
fn a_path_that_repeats_itself_is_not_its_own_evidence() {
    let text = format!("{CLANG}/lib{}", "b/lib".repeat(4));
    assert_eq!(&text[59..75], &text[64..80]);
    let (new, [_, _, clang, ..]) = relocated("", text.as_bytes()).unwrap();
    assert_eq!(new, text.replace(CLANG, &clang).as_bytes());
}

#[test]
fn a_directory_named_after_its_package_is_left_alone() {
    // The second constant equals 16 bytes of the store name, and follows the
    // path it is part of.
    let text = format!("{SOURCE}/share/source-source-highlight");
    assert_eq!(&text[80..], &SOURCE[44..60]);
    let data = format!("{text}\0{SOURCE}/share/source-highlight\0");
    let (new, [.., local]) = relocated("", data.as_bytes()).unwrap();
    assert_eq!(new, data.replace(SOURCE, &local).as_bytes());
}

#[test]
fn a_list_of_paths_is_rewritten_as_paths() {
    // Wherever the list starts, some of it is at multiples of 16 bytes and
    // equal to pieces of another entry.
    for pad in 0..16 {
        let list = format!(
            "{}{CLANG}/lib:{OTHER}/lib:{PATCH}/lib:{CLANG}/lib64\0",
            "\0".repeat(pad)
        );
        let (new, [_, patch, clang, other, _]) = relocated("", list.as_bytes()).unwrap();
        let local = list
            .replace(CLANG, &clang)
            .replace(OTHER, &other)
            .replace(PATCH, &patch);
        assert_eq!(new, local.as_bytes());
    }
    let runpath = format!("{CLANG}/lib:{OTHER}/lib:{PATCH}/lib");
    relocated(&runpath, b"").unwrap();
}

#[test]
fn a_name_cut_between_two_constants_is_rewritten() {
    let text = format!("{PATCH}/lib");
    let data = constants(&text);
    assert_eq!(&data[43..], "-patc-patch-2.7.6/lib");
    let (new, [_, patch, ..]) = relocated("", data.as_bytes()).unwrap();
    assert_eq!(new, constants(&format!("{patch}/lib")).as_bytes());
}

#[test]
fn a_cut_name_without_its_continuation_is_not_completed() {
    let right = constants(&format!("{PATCH}/lib"));
    let prefix = &right[..48];
    let cases = [
        // Another version, a longer name, and nothing at all.
        format!("{prefix}-patch-2.7.7/lib"),
        format!("{prefix}-patch-2.7.6-lib"),
        format!("{prefix}\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0"),
        prefix.to_owned(),
        // The next constant leaves a byte out.
        format!("{prefix}-2.7.6/lib/clang"),
        // Another hash.
        right.replace("0002-", "0009-"),
        // Not at a multiple of 16 bytes.
        format!("\0\0\0\0\0\0\0\0{right}"),
        // Cut one byte later than a constant ends.
        format!("{PATCH}/lib")[..49].to_owned() + "patch-2.7.6/lib",
    ];
    for data in cases {
        let (new, [_, patch, ..]) = relocated("", data.as_bytes()).unwrap();
        let new = String::from_utf8(new).unwrap();
        assert!(!new.contains(&patch[..48]), "{data:?} became {new:?}");
        // As without the rule: the name that is there dangles.
        assert!(!new.contains("/nix/store/"), "{new:?}");
        assert_eq!(new.len(), data.len());
    }
}

#[test]
fn a_name_cut_inside_a_longer_string_is_rewritten() {
    // The path starts anywhere in a constant.
    for before in ["-", "-L", "data_path=", "-I/include -L"] {
        // The last constant starts in the hash, at the dash or in the name.
        for after in ["/l", "/lib", "/share"] {
            let data = constants(&format!("{before}{PATCH}{after}"));
            assert!(!data.contains(PATCH), "{data}");
            let (new, [_, patch, ..]) = relocated("", data.as_bytes()).unwrap();
            let local = constants(&format!("{before}{patch}{after}"));
            assert_eq!(new, local.as_bytes(), "{data}");
        }
    }
}

/// `text` in an instruction.
fn code(opcode: &[u8], text: &str) -> Vec<u8> {
    [b"\x90\x90", opcode, text.as_bytes(), b"\x0f\x11"].concat()
}

const MOVABS: &[u8] = b"\x48\xb8";

#[test]
fn a_name_that_ends_in_an_instruction_is_rewritten() {
    assert_eq!(&PATCH[47..], "ch-2.7.6");
    // What is before the path, and the code that writes the rest of the string.
    let cases = [
        ("", code(MOVABS, "ch-2.7.6")),
        ("", code(MOVABS, "h-2.7.6\0")),
        ("", code(b"\x49\xbf", "h-2.7.6/")),
        // mov dword ptr [rax + 48], and the same with rsp and r12
        ("", code(b"\xc7\x40\x30", "h-2.")),
        ("", code(b"\xc7\x44\x24\x30", "h-2.")),
        ("", code(b"\x41\xc7\x44\x24\x30", "h-2.")),
        ("", code(b"\xc7\x43\x2e", "tch-")),
        // The start of the string is 32 bytes behind the register.
        ("", code(b"\xc7\x40\x50", "h-2.")),
        // The path starts 10 to 12 bytes behind the start of a constant.
        ("012345678a", code(b"\xc6\x40\x40", "6")),
        ("012345678a", code(b"\xc7\x40\x40", "6/li")),
        ("012345678ab", code(b"\x66\xc7\x40\x40", ".6")),
        ("012345678ab", code(b"\x66\x41\xc7\x40\x40", ".6")),
        ("012345678abc", code(b"\xc7\x40\x3f", ".7.6")),
        ("012345678abc", code(b"\xc7\x40\x40", "7.6\0")),
        ("012345678abc", code(MOVABS, "7.6/lib/")),
    ];
    for (before, code) in cases {
        let text = format!("{before}{PATCH}");
        let len = text.len() / 16 * 16;
        // Followed by a number, or by a constant that starts like the rest.
        for after in ["\0\0\0\x01", "h-1.0 is too old"] {
            let data = format!("{}{after:\0<16}", &text[..len]);
            let (new, [_, patch, ..]) = relocated_with(&code, "", data.as_bytes()).unwrap();
            let local = format!("{before}{patch}");
            assert_eq!(&new[..len], &local.as_bytes()[..len], "{code:x?}");
            assert_eq!(new[len..], data.as_bytes()[len..]);
        }
    }
}

#[test]
fn a_name_without_its_end_in_the_code_is_not_completed() {
    let cases = [
        // Another version, a longer name, and one that is cut.
        code(MOVABS, "ch-2.7.7"),
        code(MOVABS, "h-2.7.6-"),
        code(MOVABS, "h-2.7\0\0\0"),
        // Part of the hash, which the new path doesn't have.
        code(MOVABS, "2-patch-"),
        // For another place in the string, and too little.
        code(b"\xc7\x40\x31", "h-2."),
        code(b"\x66\xc7\x40\x30", "h-"),
        code(b"\xc6\x40\x30", "h"),
        // Not one of these instructions.
        code(b"\x90\x90", "ch-2.7.6"),
    ];
    for code in cases {
        let (new, [_, patch, ..]) = relocated_with(&code, "", &PATCH.as_bytes()[..48]).unwrap();
        assert!(!new.starts_with(b"/nix/store/"));
        assert_ne!(new, patch.as_bytes()[..48], "{code:x?}");
    }
    // The last byte of the instruction is behind the segment, and in it.
    let data = ["6".to_owned(), "\0".repeat(15), PATCH[..48].to_owned()].concat();
    for (more, found) in [(0, false), (1, true)] {
        let mut file = program(&[], "", data.as_bytes());
        let end = file.len() - data.len();
        file[end - 9..end].copy_from_slice(&[MOVABS, b"ch-2.7."].concat());
        file[96..104].copy_from_slice(&(end as u64 + more).to_le_bytes());
        let paths = Paths::new(Path::new("/home/user/.p"), &objects()).unwrap();
        let (_, local) = paths.object(PATCH).unwrap();
        binary::rewrite(&mut file, &paths, &mut Report::default()).unwrap();
        assert_eq!(file.ends_with(&local[..48]), found, "{more}");
    }
    // The bytes are data, or code for another processor.
    let data = [&PATCH.as_bytes()[..48], &code(MOVABS, "ch-2.7.6")].concat();
    let (new, [_, patch, ..]) = relocated("", &data).unwrap();
    assert_ne!(new[..48], patch.as_bytes()[..48]);
}

#[test]
fn an_end_in_an_instruction_must_be_the_same_in_the_new_path() {
    let prefix = Path::new("/home/user/a-prefix-without-room-for-the-names");
    let paths = Paths::new(prefix, &objects()).unwrap();
    let (_, local) = paths.object(PATCH).unwrap();
    // It has lost the start of the name.
    assert!(local.ends_with(b"h-2.7.6") && !local.ends_with(b"ch-2.7.6"));
    for (text, same) in [("h-2.7.6\0", true), ("ch-2.7.6", false)] {
        let mut file = program(&code(MOVABS, text), "", &PATCH.as_bytes()[..48]);
        binary::rewrite(&mut file, &paths, &mut Report::default()).unwrap();
        assert_eq!(file.ends_with(&local[..48]), same, "{text}");
    }
    // Code for another processor.
    let mut file = program(&code(MOVABS, "h-2.7.6\0"), "", &PATCH.as_bytes()[..48]);
    file[18] = 183;
    binary::rewrite(&mut file, &paths, &mut Report::default()).unwrap();
    assert!(!file.ends_with(&local[..48]));
}
