//! Published trees are read-only, so a program cannot write caches into a
//! verified tree. Everything that later moves or removes them must cope.
use super::{Path, StoreObject, fs, input, private, relocate, symlink};
use crate::remove_tree;
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

fn objects() -> [StoreObject; 2] {
    ['3', '4'].map(|id| StoreObject {
        store_path: format!("/nix/store/{}-sealed", id.to_string().repeat(32)),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    })
}

// A directory object with nested directories, an executable, a data file
// and links, and a file object.
fn source(root: &Path, objects: &[StoreObject; 2]) {
    let tree = input(root, &objects[0]);
    fs::create_dir_all(tree.join("share/doc")).unwrap();
    fs::create_dir(tree.join("bin")).unwrap();
    let tool = tree.join("bin/tool");
    fs::write(&tool, format!("#!{}\n", objects[1].store_path)).unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(tree.join("share/doc/readme"), b"text").unwrap();
    symlink("share", tree.join("data")).unwrap();
    symlink(&objects[1].store_path, tree.join("other")).unwrap();
    fs::write(input(root, &objects[1]), b"file object").unwrap();
}

fn mode(path: &Path) -> u32 {
    path.symlink_metadata().unwrap().mode() & 0o7777
}

fn root() -> bool {
    rustix::process::geteuid().is_root()
}

#[test]
fn published_trees_are_read_only_and_removable() {
    let objects = objects();
    let sources = private();
    source(sources.path(), &objects);
    let prefix = private();
    let report = relocate(sources.path(), prefix.path(), prefix.path(), &objects).unwrap();
    let tree = &report.objects[0].path;
    assert_eq!(mode(prefix.path()), 0o700);
    for (path, expected) in [
        (tree.to_owned(), 0o555),
        (tree.join("bin"), 0o555),
        (tree.join("share/doc"), 0o555),
        (tree.join("bin/tool"), 0o555),
        (tree.join("share/doc/readme"), 0o444),
        (report.objects[1].path.clone(), 0o444),
    ] {
        assert_eq!(mode(&path), expected, "{}", path.display());
    }
    assert!(tree.join("data").is_symlink());
    report.verify_at(prefix.path()).unwrap();

    if !root() {
        let denied = |result: std::io::Result<()>| {
            assert_eq!(result.unwrap_err().kind(), ErrorKind::PermissionDenied);
        };
        // CPython would write `__pycache__` here.
        denied(fs::create_dir(tree.join("share/__pycache__")));
        denied(fs::write(tree.join("share/doc/readme"), b"edit"));
        denied(fs::remove_file(tree.join("bin/tool")));
        // A sealed directory keeps its `..` entry, so it cannot move to
        // another parent. Publication renames the private prefix instead.
        denied(fs::rename(tree, prefix.path().with_extension("moved")));
        denied(fs::remove_dir_all(tree));
    }
    report.verify_at(prefix.path()).unwrap();
    remove_tree(prefix.path()).unwrap();
    assert!(!prefix.path().exists());
}

#[test]
fn staged_trees_publish_move_and_reinstall() {
    let objects = objects();
    let sources = private();
    source(sources.path(), &objects);
    // As `mise_pkg::nix::install` does: relocate into a stage, then
    // replace the reserved empty prefix with it in one rename.
    let prefix = private();
    let stage = private();
    let report = relocate(sources.path(), stage.path(), prefix.path(), &objects).unwrap();
    fs::rename(stage.path(), prefix.path()).unwrap();
    report.verify_at(prefix.path()).unwrap();

    // Collection moves the whole prefix aside before removing it.
    let parent = private();
    let detached = parent.path().join("detached");
    fs::rename(prefix.path(), &detached).unwrap();
    assert_eq!(
        mode(&detached.join(report.objects[0].path.file_name().unwrap())),
        0o555
    );
    remove_tree(&detached).unwrap();
    assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 0);

    // Reinstall into the same, now empty, prefix.
    fs::create_dir(prefix.path()).unwrap();
    fs::set_permissions(prefix.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let again = relocate(sources.path(), prefix.path(), prefix.path(), &objects).unwrap();
    assert_eq!(again, report);
    again.verify_at(prefix.path()).unwrap();
}

#[test]
fn removal_never_follows_links_or_opens_other_directories() {
    let dir = private();
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep"), b"keep").unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o555)).unwrap();

    let tree = dir.path().join("tree");
    fs::create_dir_all(tree.join("nested")).unwrap();
    symlink(&outside, tree.join("nested/link")).unwrap();
    fs::write(tree.join("nested/file"), b"x").unwrap();
    // An interrupted mkdir can leave an empty directory without access.
    fs::create_dir(tree.join("masked")).unwrap();
    fs::set_permissions(tree.join("masked"), fs::Permissions::from_mode(0o000)).unwrap();
    // Or a populated one, after an interrupted chmod.
    fs::create_dir_all(tree.join("closed/inner")).unwrap();
    fs::write(tree.join("closed/inner/file"), b"x").unwrap();
    fs::set_permissions(tree.join("closed"), fs::Permissions::from_mode(0o000)).unwrap();
    for path in [tree.join("nested"), tree.clone()] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
    }
    // A link given as the path is removed itself.
    let link = dir.path().join("link");
    symlink(&tree, &link).unwrap();
    remove_tree(&link).unwrap();
    assert!(!link.exists() && tree.is_dir());
    assert_eq!(mode(&tree), 0o555);

    remove_tree(&tree).unwrap();
    assert!(!tree.exists());
    assert_eq!(mode(&outside), 0o555);
    assert_eq!(fs::read(outside.join("keep")).unwrap(), b"keep");
    remove_tree(&tree).unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o700)).unwrap();
}
