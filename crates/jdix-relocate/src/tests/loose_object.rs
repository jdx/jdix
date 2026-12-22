//! ELF relocatable objects outside an archive, such as the one that holds all
//! of a D library. They get the checks of an archive's members.
use super::archive::{ROOT, source};
use super::archive_arrays::Object;
use super::gnu_archive::{elf, elf32, gnu, header, put, refused};
use super::large::{object_with, relocated};
use super::{Paths, Report, binary, fs, private, relocate_trees, support};
use std::io::ErrorKind;

/// An object as DMD writes one for a whole library: a section named for
/// strings that holds tables of numbers too, with a symbol for each value.
fn mixed(path: &str) -> Object {
    let mut object = Object::new(&format!("{path}/share/\0"));
    object.name = b"_TMP1\0.rodata.str1.1";
    object
}

fn mixed_bytes(object: &Object) -> Vec<u8> {
    let mut bytes = object.bytes();
    let find = |name: &[u8]| memchr::memmem::find(&bytes, name).unwrap();
    let name = find(b".rodata.str1.1\0") - find(b"\0.rodata\0.rel\0");
    let table = u64::from_le_bytes(bytes[40..48].try_into().unwrap()) as usize;
    put(&mut bytes, table + 64, name as u64, 4);
    bytes
}

#[test]
fn loose_objects_only_change_string_literals() {
    let aarch64 = |path: &str| {
        let mut bytes = elf(path, &[0x90; 8]);
        bytes[18] = 183;
        bytes
    };
    let plain = |path: &str| elf(path, &[0x90; 8]);
    let mixed = |path: &str| mixed_bytes(&mixed(path));
    for make in [&plain as &dyn Fn(&str) -> Vec<u8>, &aarch64, &elf32, &mixed] {
        let input = private();
        let file = input.path().join("libd.so.0.o");
        fs::write(&file, make(ROOT)).unwrap();
        let output = private();
        let trees = [(source(), file.clone())];
        let report = relocate_trees(&trees, output.path(), output.path()).unwrap();
        let path = &report.objects[0].path;
        assert!(fs::read(path).unwrap() == make(path.to_str().unwrap()));
        assert_eq!(report.elf_files_changed, 1);
        report.verify_at(output.path()).unwrap();
    }
}

#[test]
fn loose_objects_without_references_are_not_inspected() {
    let mut bytes = elf("/usr/lib", &[0x90; 8]);
    bytes[40..48].fill(0xff);
    let original = bytes.clone();
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
    assert!(bytes == original);
}

/// Whatever one byte of an object becomes, it is accepted alone exactly when
/// an archive with it is, and changes the same way.
#[test]
fn loose_objects_are_accepted_as_archive_members_are() {
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    let rewrite = |mut bytes: Vec<u8>| {
        binary::rewrite(&mut bytes, &paths, &mut Report::default())
            .map(|_| bytes)
            .map_err(|error| error.kind())
    };
    let mut counts = [0; 2];
    for good in [
        elf(ROOT, &[0x90; 8]),
        elf32(ROOT),
        mixed_bytes(&mixed(ROOT)),
    ] {
        for at in 0..good.len() {
            for value in [0, 1, 2, 3, 4, 8, 0x7f, 0x80, 0xff, good[at] ^ 1] {
                let mut bytes = good.clone();
                bytes[at] = value;
                // Without its magic or type it is another kind of file.
                if bytes[..4] != good[..4] || bytes[16..18] != good[16..18] {
                    continue;
                }
                let mut member = b"!<arch>\n".to_vec();
                header(&mut member, "a.o/", bytes.len());
                let start = member.len();
                let len = bytes.len();
                member.extend_from_slice(&bytes);
                let member = rewrite(member).map(|archive| archive[start..start + len].to_vec());
                let alone = rewrite(bytes);
                counts[usize::from(alone.is_ok())] += 1;
                assert!(alone == member, "byte {at} as {value}");
            }
        }
    }
    assert!(counts[0] > 100 && counts[1] > 100, "{counts:?}");
}

#[test]
fn loose_objects_refuse_references_outside_strings_and_signatures() {
    let good = elf(ROOT, &[0x90; 8]);
    let with = |tail: &[u8]| [&good, tail].concat();
    refused("in code", elf(ROOT, ROOT.as_bytes()));
    refused("after the object", with(ROOT.as_bytes()));
    refused("signed", with(b"signature~Module signature appended~\n"));
    let mut unnamed = mixed(ROOT);
    unnamed.symbols.remove(2);
    refused(
        "text beside numbers without a symbol",
        mixed_bytes(&unnamed),
    );
    let mut segments = good.clone();
    segments[56] = 1;
    refused("an object with segments", segments);
    // Other ELF files keep their own checks.
    let prefix = private();
    let paths = Paths::new(prefix.path(), &[source()]).unwrap();
    for (case, edits) in [
        ("an executable without segments", &[(16, 2)][..]),
        ("big-endian", &[(5, 2), (16, 0), (17, 1)]),
    ] {
        let mut bytes = good.clone();
        for &(at, value) in edits {
            bytes[at] = value;
        }
        let error = binary::rewrite(&mut bytes, &paths, &mut Report::default())
            .map(drop)
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{case}: {error}");
    }
}

/// An archive's member over the limit is refused too.
#[test]
fn loose_objects_over_the_limit_are_refused() {
    let object = elf(ROOT, &[0x90; 8]);
    let len = object.len() as u64;
    for (name, bytes) in [
        ("lib/a.o", object.clone()),
        ("lib/a.a", gnu(&[("a.o", object)])),
    ] {
        let dir = private();
        let trees = object_with(dir.path(), name, &bytes);
        relocated(bytes.len() as u64, &trees, private().path()).unwrap();
        let error = relocated(len - 1, &trees, private().path())
            .map(drop)
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{name}: {error}");
    }
}

/// A file over the limit is not read whole, so its sections are not checked.
#[test]
fn large_objects_with_segments_are_refused() {
    let mut bytes = support::elf(&format!("{ROOT}/ld.so"), &format!("{ROOT}/lib"));
    for kind in [2, 1] {
        bytes[16] = kind;
        let dir = private();
        let trees = object_with(dir.path(), "lib/a.o", &bytes);
        let result = relocated(bytes.len() as u64 - 1, &trees, private().path()).map(drop);
        assert_eq!(result.is_ok(), kind == 2, "{kind}: {result:?}");
    }
}
