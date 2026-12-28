//! Files over the limit for reading one whole are streamed into a prefix.
//! Every case compares that with the same file read whole.
use super::archive::{ROOT, archive, object, source};
use super::gnu_archive::{elf as elf_object, gnu, header};
use super::{
    StoreObject, checked_pyc, fs, macho_archive, ocaml_archive, private, relocate_trees, support,
};
use crate::{Report, tree, verify_relocated_trees};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

/// More than one streamed chunk.
const LIMIT: u64 = 2 << 20;
const DANGLING: &str = "/nix/store/11111111111111111111111111111111-dangling";

type Trees = [(StoreObject, PathBuf)];

pub(super) fn object_with(dir: &Path, name: &str, bytes: &[u8]) -> Vec<(StoreObject, PathBuf)> {
    let root = dir.join("object");
    let file = root.join(name);
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, bytes).unwrap();
    vec![(source(), root)]
}

fn only_file(dir: &Path) -> Vec<u8> {
    let mut entries = fs::read_dir(dir).unwrap();
    let path = entries.next().unwrap().unwrap().path();
    assert!(entries.next().is_none());
    match path.is_dir() {
        true => only_file(&path),
        false => fs::read(path).unwrap(),
    }
}

/// Relocate for `prefix` into a new directory, and return the one file.
pub(super) fn relocated(limit: u64, trees: &Trees, prefix: &Path) -> io::Result<(Vec<u8>, Report)> {
    let output = private();
    tree::with_input_limit(limit, || relocate_trees(trees, output.path(), prefix))
        .map(|report| (only_file(output.path()), report))
}

/// `bytes` streamed is what it is read whole, or is refused as that is.
#[track_caller]
fn same(limit: u64, name: &str, bytes: &[u8]) -> io::Result<(Vec<u8>, Report)> {
    assert!(bytes.len() as u64 > limit);
    let dir = private();
    let trees = object_with(dir.path(), name, bytes);
    let prefix = private();
    // Only the bytes are compared, up to hundreds of times in one test.
    let run = |limit| tree::without_sync(|| relocated(limit, &trees, prefix.path()));
    let (whole, streamed) = (run(tree::INPUT_LIMIT), run(limit));
    match (whole, streamed) {
        (Ok((expected, report)), Ok((bytes, streamed))) => {
            assert!(bytes == expected, "streamed bytes differ");
            let digests = |r: &Report| r.objects.iter().map(|o| o.tree_sha256).collect::<Vec<_>>();
            assert_eq!(digests(&streamed), digests(&report));
            assert_eq!(streamed.dangling, report.dangling);
            assert_eq!(streamed.archives_changed, report.archives_changed);
            assert_eq!(streamed.elf_files_changed, report.elf_files_changed);
            assert_eq!(streamed.text_files_changed, report.text_files_changed);
            Ok((bytes, streamed))
        }
        (Err(whole), Err(streamed)) => {
            assert_eq!(streamed.kind(), whole.kind(), "{streamed}, whole: {whole}");
            Err(streamed)
        }
        (whole, streamed) => panic!(
            "whole: {:?}, streamed: {:?}",
            whole.map(drop),
            streamed.map(drop)
        ),
    }
}

/// An ELF whose loadable segment holds `extra`, `size` bytes in all.
fn elf(size: usize, extra: &[(usize, &str)]) -> Vec<u8> {
    let mut bytes = support::elf(&format!("{ROOT}/ld.so"), &format!("{ROOT}/lib"));
    bytes.resize(size, 0);
    for at in [96, 104] {
        bytes[at..at + 8].copy_from_slice(&(size as u64).to_le_bytes());
    }
    for (at, text) in extra {
        bytes[*at..at + text.len()].copy_from_slice(text.as_bytes());
    }
    bytes
}

#[test]
fn large_elf_changes_every_reference_across_chunks() {
    let suffixed = format!("{ROOT}.with-a-longer-name");
    for reference in [ROOT, DANGLING, &suffixed] {
        let len = reference.len();
        // Every way a chunk can split a reference and the bytes after it.
        for before in (0..=len + 1)
            .step_by(7)
            .chain([1, 44, 45, 46, len - 1, len])
        {
            let extra = [
                (tree::CHUNK - before, reference),
                (2 * tree::CHUNK - before, reference),
                (LIMIT as usize + 100, reference),
            ];
            let bytes = elf(LIMIT as usize + 4096, &extra);
            let (out, report) = same(LIMIT, "bin/tool", &bytes).unwrap();
            assert_eq!(report.elf_files_changed, 1);
            assert!(memchr::memmem::find(&out, b"/nix/store/").is_none());
        }
    }
}

#[test]
fn large_elf_tables_are_validated() {
    let size = LIMIT as usize + 1;
    // Fields of the file header, program headers, dynamic table and strings.
    let mut cases = vec![(56, 0_u8), (54, 1), (32, 0xff), (39, 0xff), (4, 1), (5, 2)];
    cases.extend([
        (64, 9),
        (128, 1),
        (134, 0xff),
        (152, 1),
        (184, 1),
        (208, 16),
    ]);
    cases.extend([
        (0x380, 6),
        (0x388, 0xff),
        (0x390, 9),
        (0x39e, 0xff),
        (0x3a8, 0xff),
    ]);
    cases.push((0x3b0, 1));
    let mut refused = 0;
    for (at, value) in cases {
        let mut bytes = elf(size, &[]);
        bytes[at] = value;
        refused += usize::from(same(LIMIT, "bin/tool", &bytes).is_err());
    }
    assert!(refused >= 12, "{refused}");
}

fn gnu_library(path: &str) -> Vec<u8> {
    let mut objects = Vec::new();
    // Objects small enough to read one at a time, together over the limit.
    for i in 0..5 {
        let name: &str = ["a.o", "b.o", "an-object-with-a-long-name.o", "d.o", "e.o"][i];
        let path = if i == 1 { "no reference" } else { path };
        objects.push((name, elf_object(path, &vec![0x90; (600 << 10) + 8 * i])));
    }
    gnu(&objects)
}

#[test]
fn large_archives_only_change_string_literals() {
    let bytes = gnu_library(ROOT);
    let (_, report) = same(LIMIT, "lib/libghc_p.a", &bytes).unwrap();
    assert_eq!(report.archives_changed, 1);
    let (out, report) = same(LIMIT, "lib/libghc_p.a", &gnu_library("nothing")).unwrap();
    assert_eq!(report.archives_changed, 0);
    assert!(out == gnu_library("nothing"));

    // In code, which has no string to delimit it.
    let mut bytes = gnu_library(ROOT);
    let at = memchr::memmem::rfind(&bytes, &[0x90; 1024]).unwrap();
    bytes[at..at + ROOT.len()].copy_from_slice(ROOT.as_bytes());
    let error = same(LIMIT, "lib/libghc_p.a", &bytes).unwrap_err();
    assert!(
        error.to_string().contains("outside object strings"),
        "{error}"
    );
}

/// Damage every byte that frames an archive's members. Small ones, with a
/// limit that still holds each member.
#[test]
fn large_archives_are_refused_like_small_ones() {
    let gnu = gnu(&[
        ("getpath.o", elf_object(ROOT, &[0x90; 8])),
        ("a-rather-long-object-name.o", elf_object(ROOT, &[0x90; 8])),
        ("token.o", elf_object("no references", &[0xc3; 8])),
    ]);
    for (bytes, members) in [(gnu, 5), (archive(ROOT), 3)] {
        let limit = bytes.len() as u64 - 1;
        same(limit, "lib/lib.a", &bytes).unwrap();
        let mut at = 8;
        let mut refused = 0;
        for _ in 0..members {
            let field = std::str::from_utf8(&bytes[at + 48..at + 58]).unwrap();
            let size: usize = field.trim_end().parse().unwrap();
            for offset in (0..20).chain(48..size.min(84) + 60) {
                let Some(byte) = bytes.get(at + offset) else {
                    break;
                };
                for value in [byte ^ 1, b' ', b'9'] {
                    let mut bytes = bytes.clone();
                    bytes[at + offset] = value;
                    refused += usize::from(same(limit, "lib/lib.a", &bytes).is_err());
                }
            }
            at = (at + 60 + size).next_multiple_of(2);
        }
        assert!(refused > 50, "{refused}");
        for len in [bytes.len() - 1, bytes.len() - 100, 200, 100, 67] {
            let _ = same(len as u64 - 1, "lib/lib.a", &bytes[..len]);
        }
    }
}

/// The limit is on a member, not on the header, padding and start of the next
/// member that are read with it.
#[test]
fn an_archive_member_at_the_limit_is_accepted() {
    let even = elf_object(ROOT, &[0x90; 4096]);
    let mut odd = even.clone();
    odd.push(0);
    for object in [even, odd] {
        let limit = object.len() as u64;
        let bytes = gnu(&[("a.o", object), ("b.o", elf_object(ROOT, &[0x90; 8]))]);
        let (_, report) = same(limit, "lib/lib.a", &bytes).unwrap();
        assert_eq!(report.archives_changed, 1);
    }
}

/// Even by less than what frames it, and at the end of the archive, where
/// less of that is read.
#[test]
fn an_archive_member_just_over_the_limit_is_refused() {
    let small = || elf_object(ROOT, &[0x90; 8]);
    let large = || elf_object(ROOT, &[0x90; 4096]);
    let last = |bytes: &[u8]| {
        let at = memchr::memmem::rfind(bytes, b"`\n").unwrap();
        bytes.len() - at - 2
    };
    let gnu_size = large().len();
    let bsd = archive(ROOT);
    let bsd_size = last(&bsd);
    for (bytes, size) in [
        (gnu(&[("a.o", small()), ("b.o", large())]), gnu_size),
        (gnu(&[("a.o", large()), ("b.o", small())]), gnu_size),
        // Its extended name is part of the member.
        (bsd, bsd_size),
    ] {
        let size = size as u64;
        same(size, "lib/lib.a", &bytes).unwrap();
        for limit in [size - 1, size - 2] {
            let dir = private();
            let trees = object_with(dir.path(), "lib/lib.a", &bytes);
            let error = relocated(limit, &trees, private().path())
                .map(drop)
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Unsupported);
            assert!(
                error.to_string().contains("archive member exceeds"),
                "{error}"
            );
        }
    }
}

/// The GNU names are still held where a BSD name would be read, so the change
/// of style comes first. This name is over the limit, to tell the two apart.
#[test]
fn an_archive_of_both_styles_is_refused_before_its_bsd_name_is_read() {
    let names = format!("{ROOT}/\n");
    let long = LIMIT as usize + 4096;
    let mut bytes = b"!<arch>\n".to_vec();
    header(&mut bytes, "//", names.len());
    bytes.extend_from_slice(names.as_bytes());
    bytes.resize(bytes.len().next_multiple_of(2), b'\n');
    header(&mut bytes, &format!("#1/{long}"), long);
    bytes.resize(bytes.len() + long, 0);
    let error = same(LIMIT, "lib/lib.a", &bytes).unwrap_err();
    assert!(
        error.to_string().contains("unsupported static archive"),
        "{error}"
    );
}

/// A record is held of each section beside the member they are in.
#[test]
fn an_archive_member_with_too_many_sections_is_refused() {
    let object = |sections: usize| {
        let mut object = elf_object(ROOT, &[0x90; 8]);
        let table = object.len() - 4 * 64;
        object.resize(table + sections * 64, 0);
        // The count is in the first header when the ELF header cannot hold it.
        object[60..62].fill(0);
        object[table + 32..table + 40].copy_from_slice(&(sections as u64).to_le_bytes());
        object
    };
    const MOST: usize = 1 << 20;
    for sections in [MOST, MOST + 1] {
        let bytes = gnu(&[("a.o", object(sections))]);
        let dir = private();
        let trees = object_with(dir.path(), "lib/lib.a", &bytes);
        let limit = bytes.len() as u64 - 1;
        let result = relocated(limit, &trees, private().path());
        if sections <= MOST {
            assert_eq!(result.unwrap().1.archives_changed, 1);
            continue;
        }
        let error = result.map(drop).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported);
        assert!(
            error.to_string().contains("unsupported static archive"),
            "{error}"
        );
    }
}

/// The tables of an ELF are held together, so they share one limit.
#[test]
fn large_ocaml_archives_only_change_whole_strings() {
    let filler = elf_object("none", &vec![0x90; LIMIT as usize / 2]);
    let library = |unit| {
        gnu(&[
            ("a.o", filler.clone()),
            ("b.o", unit),
            ("c.o", filler.clone()),
        ])
    };
    let good = library(ocaml_archive::strings(ROOT, 1));
    let (out, report) = same(LIMIT, "lib/a.a", &good).unwrap();
    assert_eq!(report.archives_changed, 1);
    assert!(memchr::memmem::find(&out, b"/nix/store/").is_none());
    // The length in the string's block header.
    let mut bad = good;
    let text = memchr::memmem::find(&bad, ROOT.as_bytes()).unwrap();
    bad[text - 7] ^= 0x10;
    let e = same(LIMIT, "lib/a.a", &bad).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Unsupported);
}

#[test]
fn an_ocaml_archive_member_with_too_many_records_is_refused() {
    let most = 1 << 20;
    let prefix = private();
    let dir = private();
    type Make = fn(usize) -> Vec<u8>;
    let cases: [(&str, Make); 3] = [
        ("strings", |n| ocaml_archive::strings(ROOT, n)),
        ("addresses", |n| ocaml_archive::addresses(ROOT, n)),
        ("marks", |n| ocaml_archive::units(ROOT, n / 2)),
    ];
    for (case, make) in cases {
        for (records, accepted) in [(most, true), (most + 2, false)] {
            let member = make(records);
            let limit = member.len() as u64;
            let bytes = gnu(&[("a.o", member)]);
            let trees = object_with(dir.path(), "lib/a.a", &bytes);
            let run = |limit| tree::without_sync(|| relocated(limit, &trees, prefix.path()));
            match run(limit) {
                Ok((streamed, _)) => {
                    assert!(accepted, "{case}");
                    assert!(streamed == run(tree::INPUT_LIMIT).unwrap().0, "{case}");
                }
                Err(e) => {
                    assert!(!accepted, "{case}: {e}");
                    assert_eq!(e.kind(), ErrorKind::Unsupported, "{case}");
                }
            }
        }
    }
}

/// Split paths are looked for in the whole archive.
#[test]
fn macho_archives_that_are_not_read_whole_are_refused() {
    let prefix = private();
    for bytes in [
        macho_archive::with_debug_strings(ROOT),
        ocaml_archive::macho_strings(ROOT),
    ] {
        let dir = private();
        let trees = object_with(dir.path(), "lib/a.a", &bytes);
        let limit = bytes.len() as u64;
        let (_, report) = relocated(limit, &trees, prefix.path()).unwrap();
        assert_eq!(report.archives_changed, 1);
        let error = relocated(limit - 1, &trees, prefix.path())
            .map(drop)
            .unwrap_err();
        assert!(
            error.to_string().contains("unsupported static archive"),
            "{error}"
        );
    }
}

#[test]
fn elf_tables_over_the_limit_together_are_refused() {
    let with_strings = |size: u64| {
        let mut bytes = elf(LIMIT as usize + 4096, &[]);
        bytes[0x398..0x3a0].copy_from_slice(&size.to_le_bytes());
        bytes
    };
    let (_, report) = same(LIMIT, "bin/tool", &with_strings(LIMIT - 4096)).unwrap();
    assert_eq!(report.elf_files_changed, 1);

    let dir = private();
    let trees = object_with(dir.path(), "bin/tool", &with_strings(LIMIT - 64));
    let error = relocated(LIMIT, &trees, private().path()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    assert!(
        error
            .to_string()
            .contains("tables together exceed the 2 MiB limit"),
        "{error}"
    );
}

#[test]
fn an_archive_member_over_the_limit_is_refused() {
    let path = format!("{ROOT}/x");
    let bytes = gnu(&[("a.o", elf_object(&path, &vec![0x90; LIMIT as usize]))]);
    let dir = private();
    let trees = object_with(dir.path(), "lib/lib.a", &bytes);
    let error = relocated(LIMIT, &trees, private().path()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    assert!(
        error
            .to_string()
            .contains("archive member exceeds the 2 MiB limit"),
        "{error}"
    );
}

#[test]
fn large_text_and_unreferenced_files() {
    let line = format!("see {ROOT}/bin/x, {DANGLING} and é\n");
    let text = line.repeat(LIMIT as usize / line.len() + 2);
    let (_, report) = same(LIMIT, "share/index.json", text.as_bytes()).unwrap();
    assert_eq!(report.text_files_changed, 1);
    assert_eq!(report.dangling.len(), 1);
    // No reference: any format, unchanged.
    for magic in [&b"\0data"[..], b"\x7fELF", b"PK\x03\x04"] {
        let mut bytes = vec![0xfe; LIMIT as usize + 9];
        bytes[..magic.len()].copy_from_slice(magic);
        let (out, _) = same(LIMIT, "share/data", &bytes).unwrap();
        assert!(out == bytes);
    }
}

#[test]
fn large_files_that_need_a_whole_read_are_refused() {
    let padded = |mut head: Vec<u8>| {
        head.resize(LIMIT as usize + 1, 0);
        head.extend_from_slice(ROOT.as_bytes());
        head
    };
    let cases = [
        ("lib/x.dylib", support::macho(ROOT, ROOT)),
        ("lib/x.o", object(ROOT)),
        ("lib/x.typelib", b"GOBJ\nMETADATA\r\n\x1a".to_vec()),
        ("lib/x.bin", b"\0binary".to_vec()),
        ("share/terminfo/x/xterm", vec![0x1a, 0x01]),
        (
            "lib/x.pyc",
            [&[0xcb, 0x0d, 0x0d, 0x0a][..], &[0; 12], &[0xe3]].concat(),
        ),
    ];
    for (name, head) in cases {
        let dir = private();
        let trees = object_with(dir.path(), name, &padded(head));
        let error = relocated(LIMIT, &trees, private().path()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{name}: {error}");
        assert!(error.to_string().contains("MiB"), "{name}: {error}");
    }
}

/// A checked cache records its source's hash, which needs the whole source.
#[test]
fn a_checked_python_cache_of_a_large_source_is_refused() {
    let text = format!("PATH = \"{ROOT}\"\n").repeat(LIMIT as usize / ROOT.len());
    let dir = private();
    let trees = object_with(dir.path(), "lib/x.py", text.as_bytes());
    let cache = trees[0].1.join("lib/__pycache__");
    fs::create_dir(&cache).unwrap();
    let pyc = checked_pyc(text.as_bytes());
    fs::write(cache.join("x.cpython-312.pyc"), pyc).unwrap();
    let run = |limit| {
        let output = private();
        tree::with_input_limit(limit, || {
            relocate_trees(&trees, output.path(), private().path())
        })
    };
    let report = run(tree::INPUT_LIMIT).unwrap();
    assert_eq!(report.python_source_hashes_changed, 1);
    let error = run(LIMIT).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
    let error = error.to_string();
    assert!(error.contains("x.cpython-312.pyc: "), "{error}");
    assert!(
        error.contains("x.py exceeds the 2 MiB file limit"),
        "{error}"
    );
}

/// A reused prefix is compared with what a new relocation would write.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn large_files_are_compared_on_reuse() {
    use super::existing::{check_reuse, supports_reuse};
    use std::os::unix::fs::{FileExt, PermissionsExt};
    let dir = private();
    let size = LIMIT as usize + 4096;
    let trees = object_with(dir.path(), "tool", &elf(size, &[(tree::CHUNK - 9, ROOT)]));
    let prefix = private();
    let prefix = prefix.path();
    tree::with_input_limit(LIMIT, || {
        let report = relocate_trees(&trees, prefix, prefix).unwrap();
        report.verify_at(prefix).unwrap();
        let verify = || verify_relocated_trees(&trees, prefix);
        check_reuse(prefix, verify(), &report);
        if !supports_reuse(prefix) {
            return;
        }
        let file = report.objects[0].path.join("tool");
        let set = |mode| fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
        let edit = |byte: u8| {
            set(0o644);
            let file = fs::File::options().write(true).open(&file).unwrap();
            file.write_all_at(&[byte], size as u64 - 1).unwrap();
            set(0o444);
        };
        edit(1);
        let error = verify().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData, "{error}");
        edit(0);
        check_reuse(prefix, verify(), &report);
    });
}
