#![cfg(any(target_os = "linux", target_os = "macos"))]

use jdix_store::source::{
    Entry, LargeSource, nar_from_directory, nar_from_directory_with_empty_dirs, nar_from_files,
    nar_hash,
};
use std::fs::{self, File, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::Path;

#[test]
fn snapshot_preserves_only_owner_execute_and_orders_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("z"), b"data").unwrap();
    fs::set_permissions(root.join("z"), Permissions::from_mode(0o611)).unwrap();
    fs::create_dir(root.join("a")).unwrap();
    fs::write(root.join("a/run"), b"run").unwrap();
    fs::set_permissions(root.join("a/run"), Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        nar_from_directory(root, |_| true).unwrap(),
        nar_from_files([("a/run", b"run".as_slice(), true), ("z", b"data", false)]).unwrap()
    );
}

#[test]
fn snapshot_retains_empty_dirs_and_links_as_data() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    fs::create_dir_all(root.join("empty")).unwrap();
    fs::write(dir.path().join("outside"), b"must never be read").unwrap();
    symlink("../outside", root.join("link")).unwrap();
    symlink(&root, dir.path().join("alias")).unwrap();
    assert!(nar_from_directory(&dir.path().join("alias"), |_| true).is_err());
    let nar = nar_from_directory(&root, |_| true).unwrap();
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    assert_eq!(source.read_dir("empty").unwrap().count(), 0);
    assert!(source.file("link").is_err());
    let (_, link) = source
        .read_dir("")
        .unwrap()
        .find(|(name, _)| *name == b"link")
        .unwrap();
    assert!(matches!(link, Entry::Symlink {target} if target==b"../outside"));
}

#[test]
fn excluded_subtrees_are_never_opened() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("skip")).unwrap();
    let _socket = UnixListener::bind(root.join("skip/ipc")).unwrap();
    assert!(nar_from_directory(root, |_| true).is_err());
    let nar = nar_from_directory(root, |p| {
        assert_eq!(p, Path::new("skip"));
        false
    })
    .unwrap();
    assert_eq!(nar, nar_from_files([]).unwrap());
}

#[test]
fn refuses_oversized_sparse_file_before_reading() {
    #[cfg(target_pointer_width = "64")]
    const {
        assert!(LargeSource::MAX_NAR == 1 << 30);
    }
    let dir = tempfile::tempdir().unwrap();
    File::create(dir.path().join("large"))
        .unwrap()
        .set_len(LargeSource::MAX_NAR as u64 + 1)
        .unwrap();
    assert!(nar_from_directory(dir.path(), |_| true).is_err());
}

#[test]
fn empty_directory_overrides_never_open_entries_or_follow_links() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    fs::create_dir_all(root.join("sub")).unwrap();
    let expected = nar_from_directory(&root, |_| true).unwrap();
    let paths = ["sub".into()].into();
    let snapshot = || {
        nar_from_directory_with_empty_dirs(
            &root,
            |p| {
                assert_eq!(p, Path::new("sub"));
                true
            },
            &paths,
        )
        .unwrap()
    };
    fs::write(root.join("sub/private"), "must not be visited").unwrap();
    assert_eq!(snapshot(), expected);
    fs::remove_dir_all(root.join("sub")).unwrap();
    File::create(root.join("sub"))
        .unwrap()
        .set_len(LargeSource::MAX_NAR as u64 + 1)
        .unwrap();
    assert_eq!(snapshot(), expected);
    fs::remove_file(root.join("sub")).unwrap();
    fs::write(dir.path().join("outside"), "private").unwrap();
    symlink("../outside", root.join("sub")).unwrap();
    assert_eq!(snapshot(), expected);
    fs::remove_file(dir.path().join("outside")).unwrap();
    assert_eq!(snapshot(), expected);
    fs::remove_file(root.join("sub")).unwrap();
    assert_eq!(snapshot(), nar_from_files([]).unwrap());
}
