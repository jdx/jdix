use super::{input, jq, private, relocate};
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[test]
fn completed_trees_match_the_ordered_report_before_publication() {
    let objects = jq();
    let source = private();
    let output = private();
    for (i, object) in objects.iter().enumerate() {
        let root = input(source.path(), object);
        fs::create_dir(&root).unwrap();
        for j in 0..3 {
            fs::write(root.join(j.to_string()), format!("{i}-{j}")).unwrap();
        }
    }
    let prefix = output.path();
    let report = relocate(source.path(), prefix, prefix, &objects).unwrap();
    report.verify_at(prefix).unwrap();
    assert_eq!(report.objects.len(), objects.len());
    for (i, relocated) in report.objects.iter().enumerate() {
        assert_eq!(relocated.source, objects[i]);
        for j in 0..3 {
            let file = relocated.path.join(j.to_string());
            assert_eq!(fs::read_to_string(file).unwrap(), format!("{i}-{j}"));
        }
    }
    let last = report.objects.last().unwrap().path.join("2");
    fs::set_permissions(&last, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(last, "bad").unwrap();
    assert!(report.verify_at(prefix).is_err());
}

#[cfg(target_os = "macos")]
#[test]
fn scratch_never_reuses_an_existing_tree() {
    use crate::{relocate_scratch, relocate_trees};

    let object = jq().remove(0);
    let source = private();
    let file = source.path().join("tool");
    fs::write(&file, format!("{}/bin/tool", object.store_path)).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    let trees = [(object, source.path().to_path_buf())];
    let output = private();
    let prefix = output.path();

    let installed = relocate_trees(&trees, prefix, prefix).unwrap();
    let dir = &installed.objects[0].path;
    let tool = dir.join("tool");
    let expected = fs::read(&tool).unwrap();
    assert!(relocate_scratch(&trees, prefix).is_err());
    assert_eq!(
        tool.metadata().unwrap().permissions().mode() & 0o7777,
        0o555
    );
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(&tool, "edited").unwrap();
    assert!(relocate_scratch(&trees, prefix).is_err());
    assert_eq!(fs::read(&tool).unwrap(), b"edited");

    crate::remove_tree(dir).unwrap();
    fs::set_permissions(prefix, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(relocate_scratch(&trees, prefix).is_err());
    fs::set_permissions(prefix, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(relocate_scratch(&trees, prefix).unwrap(), installed.objects);
    assert_eq!(fs::read(&tool).unwrap(), expected);
    installed.verify_at(prefix).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn durable_relocation_flushes_the_device_cache_once() {
    use crate::relocate_scratch;
    use crate::tree::DEVICE_FLUSHES;

    let objects = jq();
    let source = private();
    for object in &objects {
        let root = input(source.path(), object);
        fs::create_dir(&root).unwrap();
        for j in 0..3 {
            fs::write(root.join(j.to_string()), j.to_string()).unwrap();
        }
    }
    let output = private();
    let prefix = output.path();
    DEVICE_FLUSHES.with(|n| n.set(0));
    crate::tree::SEALED_UNFLUSHED.with(|n| n.set(0));
    let report = relocate(source.path(), prefix, prefix, &objects).unwrap();
    // Not one per file: each file is only handed to the device.
    assert_eq!(DEVICE_FLUSHES.with(|n| n.get()), 1);
    // The output is sealed, and the flush came after sealing, so it covers
    // the sealed modes and cleared ACLs too.
    let root = prefix.join(report.objects[0].path.file_name().unwrap());
    assert_eq!(
        root.symlink_metadata().unwrap().permissions().mode() & 0o7777,
        0o555
    );
    assert_eq!(crate::tree::SEALED_UNFLUSHED.with(|n| n.get()), 0);

    // Scratch is discarded after use and never asks for a flush.
    let trees: Vec<_> = objects
        .iter()
        .map(|object| (object.clone(), input(source.path(), object)))
        .collect();
    let scratch = private();
    relocate_scratch(&trees, scratch.path()).unwrap();
    assert_eq!(DEVICE_FLUSHES.with(|n| n.get()), 1);
}

/// A durable copy of only directories and symbolic links, which are never
/// synced, still ends with the one device cache flush, after sealing.
#[cfg(target_os = "macos")]
#[test]
fn durable_relocation_of_directories_and_links_flushes_the_device_cache() {
    use crate::relocate_scratch;
    use crate::tree::{DEVICE_FLUSHES, SEALED_UNFLUSHED};

    let objects = jq();
    let source = private();
    for object in &objects {
        let root = input(source.path(), object);
        fs::create_dir_all(root.join("share/empty")).unwrap();
        std::os::unix::fs::symlink("share", root.join("link")).unwrap();
    }
    let output = private();
    let prefix = output.path();
    DEVICE_FLUSHES.with(|n| n.set(0));
    SEALED_UNFLUSHED.with(|n| n.set(0));
    relocate(source.path(), prefix, prefix, &objects).unwrap();
    assert_eq!(DEVICE_FLUSHES.with(|n| n.get()), 1);
    assert_eq!(SEALED_UNFLUSHED.with(|n| n.get()), 0);

    // Scratch still never asks for one.
    let trees: Vec<_> = objects
        .iter()
        .map(|object| (object.clone(), input(source.path(), object)))
        .collect();
    let scratch = private();
    relocate_scratch(&trees, scratch.path()).unwrap();
    assert_eq!(DEVICE_FLUSHES.with(|n| n.get()), 1);
}

/// A durable Linux copy of only directories and symbolic links, which are
/// never synced, still ends with one syncfs on both the batched and the
/// fallback path.
#[cfg(target_os = "linux")]
#[test]
fn durable_relocation_of_directories_and_links_syncs() {
    use crate::tree::sync::{FORCE_BATCHED, SYNCS};

    let objects = jq();
    let source = private();
    for object in &objects {
        let root = input(source.path(), object);
        fs::create_dir_all(root.join("share/empty")).unwrap();
        std::os::unix::fs::symlink("share", root.join("link")).unwrap();
    }
    for batched in [true, false] {
        let output = private();
        let prefix = output.path();
        SYNCS.with(|n| n.set(0));
        FORCE_BATCHED.with(|b| b.set(Some(batched)));
        let result = relocate(source.path(), prefix, prefix, &objects);
        FORCE_BATCHED.with(|b| b.set(None));
        result.unwrap();
        assert_eq!(SYNCS.with(|n| n.get()), 1, "batched={batched}");
    }
}
