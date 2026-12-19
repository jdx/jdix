//! Files that relocation leaves byte-for-byte unchanged are cloned from the
//! input where the filesystem shares blocks (APFS, btrfs, XFS) and copied
//! otherwise. A clone is a separate inode, so neither side sees later
//! changes to the other.
use super::{StoreObject, fs, input, private, relocate};
use std::os::unix::fs::{MetadataExt, PermissionsExt};

fn objects() -> [StoreObject; 2] {
    ['5', '6'].map(|id| StoreObject {
        store_path: format!("/nix/store/{}-cloned", id.to_string().repeat(32)),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    })
}

// Several chunks of data with no store path, so comparisons cross the
// boundaries of the 1 MiB read buffer.
fn large() -> Vec<u8> {
    (0..(2 << 20) + 17).map(|i| (i % 251) as u8).collect()
}

#[test]
fn unchanged_files_are_clones_or_copies_with_their_own_inode() {
    let objects = objects();
    let sources = private();
    let tree = input(sources.path(), &objects[0]);
    fs::create_dir_all(tree.join("share")).unwrap();
    fs::create_dir(tree.join("bin")).unwrap();
    let script = format!("#!{}/bin/sh\n", objects[1].store_path);
    fs::write(tree.join("bin/tool"), &script).unwrap();
    fs::set_permissions(tree.join("bin/tool"), fs::Permissions::from_mode(0o555)).unwrap();
    fs::write(tree.join("share/data"), large()).unwrap();
    fs::write(tree.join("share/readme"), b"no store paths here").unwrap();
    fs::write(tree.join("share/empty"), b"").unwrap();
    fs::set_permissions(tree.join("share/readme"), fs::Permissions::from_mode(0o444)).unwrap();
    fs::write(input(sources.path(), &objects[1]), b"file object").unwrap();

    let prefix = private();
    let report = relocate(sources.path(), prefix.path(), prefix.path(), &objects).unwrap();
    report.verify_at(prefix.path()).unwrap();
    let output = &report.objects[0].path;
    assert_eq!(report.text_files_changed, 1);
    let tool = fs::read_to_string(output.join("bin/tool")).unwrap();
    assert_ne!(tool, script);
    assert!(tool.starts_with(&format!("#!{}", report.objects[1].path.display())));

    let unchanged = [
        (tree.join("share/data"), output.join("share/data"), 0o444),
        (
            tree.join("share/readme"),
            output.join("share/readme"),
            0o444,
        ),
        (tree.join("share/empty"), output.join("share/empty"), 0o444),
        (
            input(sources.path(), &objects[1]),
            report.objects[1].path.clone(),
            0o444,
        ),
    ];
    // Only filesystems that share blocks clone. Others get plain copies.
    let expected = if cfg!(target_os = "macos") || report.cloned_files != 0 {
        unchanged.len()
    } else {
        0
    };
    assert_eq!(report.cloned_files, expected);
    for (source, copy, mode) in &unchanged {
        assert_eq!(fs::read(source).unwrap(), fs::read(copy).unwrap());
        let (source, copy) = (source.metadata().unwrap(), copy.metadata().unwrap());
        assert_ne!(source.ino(), copy.ino());
        assert_eq!(copy.nlink(), 1);
        assert_eq!(copy.mode() & 0o7777, *mode);
    }

    // The input keeps its bytes when the published copy changes.
    let copy = output.join("share/data");
    fs::set_permissions(&copy, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&copy, b"changed").unwrap();
    assert_eq!(fs::read(tree.join("share/data")).unwrap(), large());
    assert!(report.verify_at(prefix.path()).is_err());
}

#[test]
fn an_input_without_relocated_bytes_is_never_cloned_after_it_changes() {
    let objects = objects();
    let sources = private();
    let tree = input(sources.path(), &objects[0]);
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("data"), b"before").unwrap();
    fs::write(input(sources.path(), &objects[1]), b"file object").unwrap();
    let prefix = private();
    let report = relocate(sources.path(), prefix.path(), prefix.path(), &objects).unwrap();
    assert_eq!(
        fs::read(report.objects[0].path.join("data")).unwrap(),
        b"before"
    );
    // A changed input in a later relocation gives its new bytes.
    let data = tree.join("data");
    fs::write(&data, b"after!").unwrap();
    let again = private();
    let report = relocate(sources.path(), again.path(), again.path(), &objects).unwrap();
    assert_eq!(
        fs::read(report.objects[0].path.join("data")).unwrap(),
        b"after!"
    );
}
