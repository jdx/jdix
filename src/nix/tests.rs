use super::*;
use std::fs;

#[test]
fn compare_staged_names_recursively_without_following_symlinks() -> io::Result<()> {
    use std::os::unix::fs::symlink;
    let source = tempfile::tempdir()?;
    let staged = tempfile::tempdir()?;
    for root in [source.path(), staged.path()] {
        fs::create_dir(root.join("lib"))?;
        symlink("missing", root.join("dangling"))?;
        fs::write(root.join("lib/file"), b"data")?;
    }
    verify_names(source.path(), staged.path())?;
    fs::rename(
        staged.path().join("lib/file"),
        staged.path().join("lib/FILE"),
    )?;
    assert_eq!(
        verify_names(source.path(), staged.path())
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    Ok(())
}

#[test]
fn reject_overlapping_paths_before_fetch() {
    for (store, prefix) in [
        ("/private", "/private/bin"),
        ("/tmp/nix/store", "/tmp/nix"),
        ("/x", "/x"),
    ] {
        let err = install::<io::Empty>(
            &Client::default(),
            "invalid",
            Path::new(store),
            Path::new(prefix),
            |_| panic!("unexpected request"),
        )
        .unwrap_err();
        assert!(matches!(err, InstallError::Local(e) if e.kind()==io::ErrorKind::InvalidInput));
    }
}
