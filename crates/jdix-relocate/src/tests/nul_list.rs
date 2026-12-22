//! Lists of NUL-ended strings, such as arguments saved for bubblewrap.

use super::{input, jq, private, relocate};
use crate::{Report, binary, paths::Paths};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

fn list(strings: &[&str]) -> Vec<u8> {
    strings
        .iter()
        .flat_map(|s| [s, "\0"].concat().into_bytes())
        .collect()
}

fn paths() -> Paths {
    Paths::new(Path::new("/home/user/.p"), &jq()).unwrap()
}

#[test]
fn a_list_of_nul_ended_strings_is_relocated() {
    let objects = jq();
    let (a, b) = (&objects[0].store_path, &objects[5].store_path);
    let file = |a: &str, b: &str| {
        list(&[
            "--ro-bind",
            a,
            a,
            "--ro-bind",
            b,
            b,
            "--setenv",
            "NAME",
            "ü ß",
            "/nix/store",
        ])
    };
    let (source, output) = (private(), private());
    for object in &objects {
        fs::create_dir(input(source.path(), object)).unwrap();
    }
    let root = input(source.path(), &objects[5]);
    fs::write(root.join("args"), file(a, b)).unwrap();
    fs::write(root.join("one"), list(&[a])).unwrap();
    let report = relocate(source.path(), output.path(), output.path(), &objects).unwrap();
    assert_eq!(report.text_files_changed, 2);
    report.verify_at(output.path()).unwrap();
    let local = |i: usize| report.objects[i].path.to_str().unwrap();
    let read = |name: &str| fs::read(report.objects[5].path.join(name)).unwrap();
    assert_eq!(read("args"), file(local(0), local(5)));
    assert_eq!(read("one"), list(&[local(0)]));
}

#[test]
fn other_files_with_nuls_are_refused() {
    let path = &jq()[0].store_path;
    let strings = |strings: &[&str]| list(strings);
    let bytes = |parts: &[&[u8]]| parts.concat();
    let cases = [
        ("no NUL at the end", bytes(&[b"--bind\0", path.as_bytes()])),
        (
            "a newline after the last NUL",
            bytes(&[path.as_bytes(), b"\0\n"]),
        ),
        ("an empty string", strings(&["--setenv", "", path])),
        ("an empty first string", strings(&["", path])),
        ("an empty last string", strings(&[path, ""])),
        ("a line break", strings(&["a\nb", path])),
        ("a control character", strings(&["\u{1}", path])),
        ("a C1 control character", strings(&["\u{85}", path])),
        ("not UTF-8", bytes(&[b"\xff\0", path.as_bytes(), b"\0"])),
        ("a variable", strings(&[&format!("DEP={path}")])),
        ("a path below", strings(&[&format!("{path}/bin")])),
        ("a search path", strings(&[&format!("{path}:{path}")])),
        ("text after a path", strings(&[path, &format!("{path} ")])),
        (
            "a 32-bit number",
            bytes(&[&45_u32.to_le_bytes(), path.as_bytes(), b"\0"]),
        ),
        (
            "an ELF signature",
            bytes(&[b"\x7fELF\0", path.as_bytes(), b"\0"]),
        ),
        (
            "a Mach-O signature",
            bytes(&[b"\xcf\xfa\xed\xfe\0", path.as_bytes(), b"\0"]),
        ),
        (
            "a Java class signature",
            bytes(&[b"\xca\xfe\xba\xbe\0", path.as_bytes(), b"\0"]),
        ),
    ];
    for (what, mut file) in cases {
        let error = binary::rewrite(&mut file, &paths(), &mut Report::default()).expect_err(what);
        let expected = [ErrorKind::Unsupported, ErrorKind::InvalidData];
        assert!(expected.contains(&error.kind()), "{what}: {error}");
    }
}
