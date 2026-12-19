use super::{StoreObject, fs, input, private, relocate, relocate_trees, symlink};
use crate::{paths::Paths, terminfo};
use std::os::unix::fs::PermissionsExt;

fn object() -> StoreObject {
    StoreObject {
        store_path: format!("/nix/store/{}-terminal", "0".repeat(32)),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    }
}

// One boolean and a number, then an ordinary capability and two tabset paths.
pub(super) fn record(root: &str, extension: bool) -> Vec<u8> {
    let init = format!("{root}/share/tabset/std\0");
    let reset = format!("{root}/share/tabset/vt100\0");
    let table = format!("abc\0{init}{reset}");
    let mut bytes: Vec<u8> = [0x011a, 2, 1, 1, 126, table.len() as u16]
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .collect();
    bytes.extend_from_slice(b"x\0\x01\0\x50\0");
    let mut offsets = [0xffff; 126];
    offsets[0] = 0;
    offsets[1] = 0xfffe;
    offsets[51] = 4;
    offsets[125] = 4 + init.len() as u16;
    bytes.extend(offsets.into_iter().flat_map(u16::to_le_bytes));
    bytes.extend(table.bytes());
    if extension {
        // One boolean, one string, two names with offsets relative to the names.
        bytes.extend(
            [1, 0, 1, 3, 9, 1, 0, 0, 3]
                .into_iter()
                .flat_map(u16::to_le_bytes),
        );
        bytes.extend_from_slice(b"ok\0AX\0TS\0");
    }
    bytes
}

#[test]
fn only_the_two_path_fields_change() {
    let source = private();
    let output = private();
    let objects = [object()];
    let root = input(source.path(), &objects[0]);
    let entries = root.join("share/terminfo/x");
    fs::create_dir_all(&entries).unwrap();
    fs::create_dir(root.join("share/tabset")).unwrap();
    for name in ["std", "vt100"] {
        fs::write(root.join("share/tabset").join(name), b"data").unwrap();
    }
    // Also as a macOS build restores a path it found through `realpath`.
    const PADS: [&str; 2] = ["", "////////"];
    for ext in [false, true] {
        for pad in PADS {
            fs::write(
                entries.join(format!("x{ext}{}", pad.len())),
                record(&format!("{pad}{}", objects[0].store_path), ext),
            )
            .unwrap();
        }
    }
    let report = relocate(source.path(), output.path(), output.path(), &objects).unwrap();
    assert_eq!(report.terminfo_files_changed, 4);
    #[cfg(target_os = "linux")]
    super::existing::check_reuse(
        output.path(),
        crate::verify_relocated(source.path(), output.path(), &objects),
        &report,
    );
    let target = &report.objects[0].path;
    for ext in [false, true] {
        for pad in PADS {
            let file = format!("share/terminfo/x/x{ext}{}", pad.len());
            assert_eq!(
                fs::read(root.join(&file)).unwrap(),
                record(&format!("{pad}{}", objects[0].store_path), ext)
            );
            assert_eq!(
                fs::read(target.join(file)).unwrap(),
                record(&format!("{pad}{}", target.display()), ext)
            );
        }
    }
}

#[test]
fn malformed_or_aliased_fields_fail_before_any_edit() {
    let source = private();
    let output = private();
    let objects = [object()];
    let root = input(source.path(), &objects[0]);
    let tabset = root.join("share/tabset");
    fs::create_dir_all(&tabset).unwrap();
    for name in ["std", "vt100"] {
        fs::write(tabset.join(name), b"data").unwrap();
    }
    let paths = Paths::new(output.path(), &objects).unwrap();
    let reject = |mut bytes: Vec<u8>| {
        let original = bytes.clone();
        let entry = root.join("share/terminfo/x/x");
        let source = &objects[0].store_path;
        assert!(terminfo::rewrite(&entry, &mut bytes, &paths, source).is_err());
        assert_eq!(bytes, original);
    };
    let plain = record(&objects[0].store_path, false);
    let full = record(&objects[0].store_path, true);
    for n in 0..full.len() {
        if n != plain.len() {
            reject(full[..n].to_vec());
        }
    }
    for (index, byte) in [
        (0, 0),
        (2, 255),
        (4, 255),
        (6, 255),
        (8, 255),
        (10, 255),
        (13, 1),
        (14, 2),
        (15, 1),
        (18 + 51 * 2, 5),
        (18 + 125 * 2, 4),
        (plain.len() - 1, 1),
        (plain.len() + 2, 1),
        (plain.len() + 6, 4),
        (plain.len() + 11, 1),
        (plain.len() + 14, 1),
        (full.len() - 1, 1),
    ] {
        let mut bytes = full.clone();
        bytes[index] = byte;
        reject(bytes);
    }
    let mut wrong_slot = plain.clone();
    wrong_slot[18 + 50 * 2..18 + 52 * 2].rotate_left(2);
    reject(wrong_slot);
    reject(record("/nix/store/other", false));
    reject(record(&format!("{}/..", objects[0].store_path), false));
    // Only the eight slashes a macOS build restores.
    for pad in ["/", "///////", "/////////"] {
        reject(record(&format!("{pad}{}", objects[0].store_path), false));
    }
    reject(record("/////////nix/store/other", false));
    let mut extra = full.clone();
    extra.extend_from_slice(b"/nix/store/");
    reject(extra);
    fs::remove_file(tabset.join("vt100")).unwrap();
    reject(plain.clone());
    symlink("std", tabset.join("vt100")).unwrap();
    reject(plain.clone());
    fs::rename(&tabset, root.join("share/other")).unwrap();
    symlink("other", &tabset).unwrap();
    reject(plain);
}

#[test]
fn refuses_executable_or_misplaced_records() {
    for (name, mode) in [("share/terminfo/x/x", 0o755), ("share/data/x/x", 0o644)] {
        let source = private();
        let output = private();
        let objects = [object()];
        let root = input(source.path(), &objects[0]);
        let file = root.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::create_dir(root.join("share/tabset")).unwrap();
        for target in ["std", "vt100"] {
            fs::write(root.join("share/tabset").join(target), b"data").unwrap();
        }
        fs::write(&file, record(&objects[0].store_path, false)).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(mode)).unwrap();
        assert!(relocate(source.path(), output.path(), output.path(), &objects).is_err());
    }
}

#[test]
fn separate_trees_use_the_declared_identity() {
    let source = private();
    let output = private();
    let object = object();
    // The unrelocated tree's own name says nothing about its store path.
    let root = source.path().join("out");
    fs::create_dir_all(root.join("share/terminfo/x")).unwrap();
    fs::create_dir(root.join("share/tabset")).unwrap();
    for name in ["std", "vt100"] {
        fs::write(root.join("share/tabset").join(name), b"data").unwrap();
    }
    fs::write(
        root.join("share/terminfo/x/x"),
        record(&object.store_path, false),
    )
    .unwrap();
    let report = relocate_trees(&[(object.clone(), root)], output.path(), output.path()).unwrap();
    assert_eq!(report.terminfo_files_changed, 1);
    let target = &report.objects[0].path;
    assert_eq!(
        fs::read(target.join("share/terminfo/x/x")).unwrap(),
        record(target.to_str().unwrap(), false)
    );
}
