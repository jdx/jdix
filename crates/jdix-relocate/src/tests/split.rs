use super::{input, private, support};
use crate::{StoreObject, relocate};
use std::fs;
use std::io;

const LIBC: &str = "/nix/store/00000000000000000000000000000001-glibc-2.42";
const PATCH: &str = "/nix/store/00000000000000000000000000000002-patch-2.7.6";
const CLANG: &str = "/nix/store/00000000000000000000000000000003-clang-21.1.8-lib";
const OTHER: &str = "/nix/store/00000000000000000000000000000004-llvm-21.1.8-lib";
const SOURCE: &str = "/nix/store/00000000000000000000000000000005-source-highlight-3.1.9";

/// Relocate an ELF file that ends with `data`, which starts at a multiple of
/// 16 bytes. Returns the new data and the aliases of the objects above.
fn relocated(runpath: &str, data: &[u8]) -> io::Result<(Vec<u8>, [String; 5])> {
    let objects = [LIBC, PATCH, CLANG, OTHER, SOURCE].map(|path| StoreObject {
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
    #[cfg(target_os = "linux")]
    assert_eq!(
        crate::verify_relocated(source.path(), prefix.path(), &objects).unwrap(),
        report
    );
    let aliases = [0, 1, 2, 3, 4].map(|i| report.objects[i].path.to_str().unwrap().to_owned());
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
