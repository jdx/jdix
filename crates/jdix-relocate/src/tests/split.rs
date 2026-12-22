use super::{input, private, support};
use crate::{StoreObject, relocate, verify_relocated};
use std::fs;
use std::io;

const LIBC: &str = "/nix/store/00000000000000000000000000000001-glibc-2.42";
const PATCH: &str = "/nix/store/00000000000000000000000000000002-patch-2.7.6";
const CLANG: &str = "/nix/store/00000000000000000000000000000003-clang-21.1.8-lib";
const OTHER: &str = "/nix/store/00000000000000000000000000000004-llvm-21.1.8-lib";

/// Relocate an ELF file that ends with `data`, which starts at a multiple of
/// 16 bytes. Returns the new data and the aliases of the objects above.
fn relocated(runpath: &str, data: &[u8]) -> io::Result<(Vec<u8>, [String; 4])> {
    let objects = [LIBC, PATCH, CLANG, OTHER].map(|path| StoreObject {
        store_path: path.into(),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    });
    let source = private();
    for object in &objects {
        fs::create_dir(input(source.path(), object)).unwrap();
    }
    let mut file = support::elf(&format!("{LIBC}/lib/ld-linux-x86-64.so.2"), runpath);
    let start = file.len();
    assert!(start.is_multiple_of(16));
    file.extend_from_slice(data);
    fs::write(input(source.path(), &objects[1]).join("file"), &file).unwrap();
    let prefix = private();
    let report = relocate(source.path(), prefix.path(), prefix.path(), &objects)?;
    // Checking an installed prefix applies the same rules.
    assert_eq!(
        verify_relocated(source.path(), prefix.path(), &objects).unwrap(),
        report
    );
    let aliases = [0, 1, 2, 3].map(|i| report.objects[i].path.to_str().unwrap().to_owned());
    let bytes = fs::read(report.objects[1].path.join("file")).unwrap();
    assert_eq!(bytes.len(), file.len());
    Ok((bytes[start..].to_vec(), aliases))
}

/// The constants a compiler stores for `text`: 16-byte steps, and a last one
/// that overlaps the step before it.
fn constants(text: &str) -> String {
    let steps = (text.len() - 1) / 16 * 16;
    format!("{}{}", &text[..steps], &text[text.len() - 16..])
}

#[test]
fn a_constant_that_repeats_a_named_path_is_rewritten() {
    // The file names the path whole, and elsewhere stores its last 16 bytes.
    let text = format!("{CLANG}/lib/clang/21");
    let piece = &text[57..73];
    assert_eq!(piece, "lib/lib/clang/21");
    let mut data = format!("{text}\0").into_bytes();
    data.resize(data.len().next_multiple_of(16), 0);
    let at = data.len();
    data.extend_from_slice(piece.as_bytes());
    data.extend_from_slice(b"\0not a store path");
    let (new, [_, _, clang, _]) = relocated("", &data).unwrap();
    let local = format!("{clang}/lib/clang/21");
    assert_eq!(&new[..73], local.as_bytes());
    assert_eq!(&new[at..at + 16], &local.as_bytes()[57..73]);
    assert_eq!(new[at + 16..], data[at + 16..]);
    // The bytes that repeat the name changed.
    assert_ne!(&new[at..at + 3], b"lib");
}

#[test]
fn a_constant_after_the_path_it_continues_is_rewritten() {
    // 64 bytes in steps, then the last 16, right behind them.
    let text = format!("{CLANG}/lib/clang/21");
    let data = format!(
        "{}\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0{text}\0",
        constants(&text)
    );
    let (new, [_, _, clang, _]) = relocated("", data.as_bytes()).unwrap();
    let local = format!("{clang}/lib/clang/21");
    assert_eq!(&new[..80], constants(&local).as_bytes());
    assert_eq!(&new[96..96 + 73], local.as_bytes());
}

#[test]
fn a_constant_that_could_be_part_of_two_paths_is_refused() {
    let data = |first: &str, second: &str| {
        let mut data = format!("{first}/lib/clang/21\0{second}/lib/clang/21\0").into_bytes();
        data.resize(data.len().next_multiple_of(16), 0);
        data.extend_from_slice(b"lib/lib/clang/21");
        data
    };
    let error = relocated("", &data(CLANG, OTHER)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert!(error.to_string().contains("several store paths"), "{error}");
    // One path named twice is not ambiguous.
    relocated("", &data(CLANG, CLANG)).unwrap();
}

#[test]
fn other_bytes_that_match_a_piece_are_left_alone() {
    // At an offset no constant has.
    let named = format!("{CLANG}/lib/clang/21\0");
    let mut data = named.clone().into_bytes();
    data.resize(data.len().next_multiple_of(16) + 8, 0);
    let at = data.len();
    data.extend_from_slice(b"lib/lib/clang/21\0");
    let (new, _) = relocated("", &data).unwrap();
    assert_eq!(new[at..], data[at..]);

    // The file does not name the path.
    let (new, _) = relocated("", b"lib/lib/clang/21").unwrap();
    assert_eq!(new, b"lib/lib/clang/21");

    // Only the directory is shared: no part of a store name.
    let mut data = named.into_bytes();
    data.resize(data.len().next_multiple_of(16), 0);
    let at = data.len();
    data.extend_from_slice(b"/lib/clang/21\0\0\0");
    let (new, _) = relocated("", &data).unwrap();
    assert_eq!(new[at..], data[at..]);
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
        let (new, [_, patch, clang, other]) = relocated("", list.as_bytes()).unwrap();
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
