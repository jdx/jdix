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
    verify_names(source.path(), staged.path(), None)?;
    fs::rename(
        staged.path().join("lib/file"),
        staged.path().join("lib/FILE"),
    )?;
    assert_eq!(
        verify_names(source.path(), staged.path(), None)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    Ok(())
}

/// Relocation adds a link to the compiled files of Racket, and only what it says it adds
/// is accepted.
#[test]
fn only_the_link_that_relocation_adds_can_differ() -> io::Result<()> {
    use std::os::unix::fs::symlink;
    type Change = fn(&Path, &Path) -> io::Result<()>;
    // Each gets the root of the compiled files and the directory of the link.
    let changes: [(&str, Change); 11] = [
        ("missing link", |_, dir| {
            fs::remove_file(dir.join("local-racket"))
        }),
        ("nothing added", |root, _| {
            fs::remove_dir_all(root.join("private"))
        }),
        ("another name", |_, dir| {
            fs::rename(dir.join("local-racket"), dir.join("other"))
        }),
        ("another case", |_, dir| {
            fs::rename(dir.join("local-racket"), dir.join("LOCAL-racket"))
        }),
        ("another directory name", |root, _| {
            fs::rename(root.join("private"), root.join("other"))
        }),
        ("another target", |_, dir| {
            fs::remove_file(dir.join("local-racket"))?;
            symlink("../../nix/store", dir.join("local-racket"))
        }),
        // The same place, but not the text that relocation writes.
        ("another spelling of the target", |_, dir| {
            let target = dir.join("local-racket").read_link()?;
            fs::remove_file(dir.join("local-racket"))?;
            symlink(Path::new(".").join(target), dir.join("local-racket"))
        }),
        ("a directory", |_, dir| {
            fs::remove_file(dir.join("local-racket"))?;
            fs::create_dir(dir.join("local-racket"))
        }),
        ("a link on the way", |root, _| {
            fs::rename(root.join("private"), root.join("nix/private"))?;
            symlink("nix/private", root.join("private"))
        }),
        ("one more file beside the link", |_, dir| {
            fs::write(dir.join("more"), "")
        }),
        ("one more file in the root", |root, _| {
            fs::write(root.join("more"), "")
        }),
    ];
    let name = "11111111111111111111111111111111-racket";
    let compiled = Path::new("lib/racket/compiled");
    for (reason, change) in [("unchanged", (|_, _| Ok(())) as Change)]
        .into_iter()
        .chain(changes)
    {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join(name);
        let object = source.join(compiled).join("nix/store").join(name);
        fs::create_dir_all(&object)?;
        fs::write(object.join("main_rkt.zo"), "zo")?;
        let relocated = jdix_relocate::RelocatedObject {
            source: StoreObject {
                store_path: format!("/nix/store/{name}"),
                nar_hash: String::new(),
            },
            path: "/private/store/local-racket".into(),
            tree_sha256: [0; 32],
        };
        let added = jdix_relocate::added_link(&source, &relocated).unwrap();

        let staged = dir.path().join("staged");
        let root = staged.join(compiled);
        let copy = root.join("nix/store").join(name);
        fs::create_dir_all(&copy)?;
        fs::write(copy.join("main_rkt.zo"), "zo")?;
        let link = root.join("private/store");
        fs::create_dir_all(&link)?;
        symlink(&added.target, link.join("local-racket"))?;
        change(&root, &link)?;
        let result = verify_names(&source, &staged, Some(&added));
        match reason {
            "unchanged" => result?,
            _ => assert_eq!(
                result.expect_err(reason).kind(),
                io::ErrorKind::InvalidData,
                "{reason}"
            ),
        }
        // Without it, as for any other package, the same link is refused.
        if reason != "nothing added" {
            assert!(verify_names(&source, &staged, None).is_err(), "{reason}");
        }
    }
    Ok(())
}

#[test]
fn a_package_without_compiled_files_gets_no_link() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let name = "11111111111111111111111111111111-racket";
    let object = |path: &str| jdix_relocate::RelocatedObject {
        source: StoreObject {
            store_path: format!("/nix/store/{name}"),
            nar_hash: String::new(),
        },
        path: path.into(),
        tree_sha256: [0; 32],
    };
    let store = dir.path().join("lib/racket/compiled/nix/store");
    // Those of another package.
    fs::create_dir_all(store.join("22222222222222222222222222222222-other"))?;
    assert!(jdix_relocate::added_link(dir.path(), &object("/private/a")).is_none());
    fs::create_dir(store.join(name))?;
    assert!(jdix_relocate::added_link(dir.path(), &object("/private/a")).is_some());
    // The name is taken, also on a file system that ignores case.
    assert!(jdix_relocate::added_link(dir.path(), &object("/NIX/a")).is_none());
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
