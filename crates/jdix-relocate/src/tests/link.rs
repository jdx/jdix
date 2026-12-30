//! With [relocate_linked], files relocation leaves unchanged and that are
//! already read-only are hard-linked where the filesystem cannot clone
//! them. Reuse checks accept a link only to the file's own input.
use super::existing::check_reuse;
use super::{StoreObject, fs, input, private, store::pyc};
use crate::{relocate, relocate_beside, relocate_linked, verify_relocated};
use std::os::unix::fs::{MetadataExt, PermissionsExt};

fn objects() -> [StoreObject; 2] {
    ['7', '8'].map(|id| StoreObject {
        store_path: format!("/nix/store/{}-linked", id.to_string().repeat(32)),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    })
}

fn write(path: &std::path::Path, bytes: &[u8], mode: u32) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn only_unchanged_read_only_files_are_linked() {
    let objects = objects();
    let sources = private();
    let tree = input(sources.path(), &objects[0]);
    fs::create_dir_all(tree.join("bin")).unwrap();
    fs::create_dir(tree.join("share")).unwrap();
    let script = format!("#!{}/bin/sh\n", objects[1].store_path);
    write(&tree.join("bin/tool"), script.as_bytes(), 0o555);
    write(&tree.join("share/data"), b"no store paths", 0o444);
    write(&tree.join("share/run"), b"#!/bin/sh\n", 0o555);
    write(&tree.join("share/writable"), b"plain", 0o644);
    write(&input(sources.path(), &objects[1]), b"file object", 0o444);

    let prefix = private();
    crate::tree::CLONES.set(0);
    crate::tree::LINKS.set(0);
    let all = objects.each_ref().map(|o| o.store_path.as_str());
    let report =
        relocate_linked(sources.path(), prefix.path(), prefix.path(), &objects, &all).unwrap();
    let (cloned, linked) = (crate::tree::CLONES.get(), crate::tree::LINKS.get());
    report.verify_at(prefix.path()).unwrap();
    let output = report.objects[0].path.clone();
    let candidates = [
        (tree.join("share/data"), output.join("share/data")),
        (tree.join("share/run"), output.join("share/run")),
        (
            input(sources.path(), &objects[1]),
            report.objects[1].path.clone(),
        ),
    ];
    // A filesystem that clones never needs a link.
    assert_eq!(linked, if cloned == 0 { candidates.len() } else { 0 });
    for (source, copy) in &candidates {
        let (source, copy) = (source.metadata().unwrap(), copy.metadata().unwrap());
        assert_eq!(source.ino() == copy.ino(), linked != 0);
        assert_eq!(copy.nlink(), if linked != 0 { 2 } else { 1 });
    }
    // Rewritten and writable inputs are always written.
    for name in ["bin/tool", "share/writable"] {
        let (source, copy) = (tree.join(name), output.join(name));
        assert_ne!(
            source.metadata().unwrap().ino(),
            copy.metadata().unwrap().ino()
        );
        assert_eq!(copy.metadata().unwrap().nlink(), 1);
    }
    assert_eq!(
        output.join("share/writable").metadata().unwrap().mode() & 0o777,
        0o444
    );
    assert_eq!(
        tree.join("share/writable").metadata().unwrap().mode() & 0o777,
        0o644
    );
    assert_ne!(
        fs::read(output.join("bin/tool")).unwrap(),
        script.as_bytes()
    );

    // Reuse accepts links back to each file's input, and the same report.
    check_reuse(
        prefix.path(),
        verify_relocated(sources.path(), prefix.path(), &objects),
        &report,
    );
    // A written file with an extra link anywhere else is refused.
    let elsewhere = private();
    fs::hard_link(output.join("share/writable"), elsewhere.path().join("copy")).unwrap();
    assert!(verify_relocated(sources.path(), prefix.path(), &objects).is_err());
}

#[test]
fn plain_relocation_never_links() {
    let objects = objects();
    let sources = private();
    write(&input(sources.path(), &objects[1]), b"file object", 0o444);
    fs::create_dir(input(sources.path(), &objects[0])).unwrap();
    let prefix = private();
    crate::tree::LINKS.set(0);
    let report = relocate(sources.path(), prefix.path(), prefix.path(), &objects).unwrap();
    assert_eq!(crate::tree::LINKS.get(), 0);
    assert_eq!(report.objects[1].path.metadata().unwrap().nlink(), 1);
}

// Objects the caller could not record are written even where links work.
#[test]
fn only_the_named_objects_are_linked() {
    let objects = objects();
    let sources = private();
    let tree = input(sources.path(), &objects[0]);
    fs::create_dir(&tree).unwrap();
    write(&tree.join("data"), b"no store paths", 0o444);
    write(&input(sources.path(), &objects[1]), b"file object", 0o444);
    let prefix = private();
    crate::tree::CLONES.set(0);
    crate::tree::LINKS.set(0);
    let named = [objects[1].store_path.as_str()];
    let report = relocate_linked(
        sources.path(),
        prefix.path(),
        prefix.path(),
        &objects,
        &named,
    );
    let report = report.unwrap();
    let ino = |path: &std::path::Path| path.metadata().unwrap().ino();
    assert_ne!(
        ino(&tree.join("data")),
        ino(&report.objects[0].path.join("data"))
    );
    if crate::tree::CLONES.get() == 0 {
        assert_eq!(crate::tree::LINKS.get(), 1);
        let file = input(sources.path(), &objects[1]);
        assert_eq!(ino(&file), ino(&report.objects[1].path));
    }
}

/// CPython loads a timestamp-based cache only if it records the time and the
/// size of its source. Relocation keeps what it records, so that must not
/// fit the copy of a source whose text changed. An unchanged source can keep
/// the store's time, and its cache then names the prefix.
#[test]
fn timestamp_based_python_caches_never_fit_a_changed_source() {
    let objects = objects();
    let reference = objects[1].store_path.as_str();
    let sources = private();
    let tree = input(sources.path(), &objects[0]);
    fs::create_dir_all(tree.join("__pycache__")).unwrap();
    fs::create_dir(input(sources.path(), &objects[1])).unwrap();
    let store_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
    // The second one's constant is computed, so only its cache has the path.
    let texts = [format!("P = '{reference}'\n"), "P = f()\n".to_owned()];
    for (name, text) in ["changed", "same"].iter().zip(&texts) {
        let mut cache = pyc(0, &[reference]);
        cache[8..12].copy_from_slice(&1u32.to_le_bytes());
        cache[12..16].copy_from_slice(&(text.len() as u32).to_le_bytes());
        for (path, bytes) in [
            (format!("{name}.py"), text.as_bytes()),
            (format!("__pycache__/{name}.cpython-312.pyc"), &cache),
        ] {
            let path = tree.join(path);
            write(&path, bytes, 0o444);
            let file = fs::File::open(&path).unwrap();
            file.set_modified(store_time).unwrap();
        }
    }
    let all = objects.each_ref().map(|o| o.store_path.as_str());
    for link in [false, true] {
        let prefix = private();
        let (root, to) = (sources.path(), prefix.path());
        let report = match link {
            true => relocate_linked(root, to, to, &objects, &all),
            false => relocate(root, to, to, &objects),
        }
        .unwrap();
        assert_eq!(report.python_bytecode_changed, 2);
        let output = &report.objects[0].path;
        let local = report.objects[1].path.to_str().unwrap();
        for (name, text) in ["changed", "same"].iter().zip(&texts) {
            let source = output.join(format!("{name}.py"));
            let cache = output.join(format!("__pycache__/{name}.cpython-312.pyc"));
            let original = tree.join(format!("__pycache__/{name}.cpython-312.pyc"));
            let (cache, original) = (fs::read(cache).unwrap(), fs::read(original).unwrap());
            assert_eq!(cache[..16], original[..16]);
            let constants = String::from_utf8_lossy(&cache);
            assert!(constants.contains(local) && !constants.contains(reference));
            let changed = fs::read_to_string(&source).unwrap() != *text;
            assert_eq!(changed, *name == "changed");
            // An unchanged one keeps the time as a hard link, but not as a
            // reflink, and its cache is right with either.
            let time = source.metadata().unwrap().modified().unwrap();
            assert!(!changed || time != store_time);
        }
        check_reuse(to, verify_relocated(root, to, &objects), &report);
    }
}

#[test]
fn a_copy_beside_a_package_is_the_same_and_leaves_it_alone() {
    let objects = objects();
    let sources = private();
    let tree = input(sources.path(), &objects[0]);
    fs::create_dir(&tree).unwrap();
    write(&tree.join("self"), objects[1].store_path.as_bytes(), 0o444);
    write(&input(sources.path(), &objects[1]), b"file object", 0o444);
    let (prefix, stage) = (private(), private());
    let report = relocate(sources.path(), prefix.path(), prefix.path(), &objects).unwrap();

    let beside = |output: &std::path::Path| {
        relocate_beside(sources.path(), output, prefix.path(), &objects, &[])
    };
    assert_eq!(beside(stage.path()).unwrap(), report);
    report.verify_at(prefix.path()).unwrap();
    for object in &report.objects {
        let copy = stage.path().join(object.path.file_name().unwrap());
        assert_eq!(crate::tree::digest(&copy, 0).unwrap(), object.tree_sha256);
    }
    // The output has to be empty and somewhere else, and others still refuse this prefix.
    assert!(beside(stage.path()).is_err());
    assert!(beside(prefix.path()).is_err());
    let empty = private();
    assert!(relocate(sources.path(), empty.path(), prefix.path(), &objects).is_err());
    report.verify_at(prefix.path()).unwrap();
}
