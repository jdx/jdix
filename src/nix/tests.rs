use super::*;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::PathBuf;

#[test]
fn compare_staged_names_recursively_without_following_symlinks() -> io::Result<()> {
    use std::os::unix::fs::symlink;
    let source = tempfile::tempdir()?;
    let staged = tempfile::tempdir()?;
    let copied = copied("/private/store")?;
    for root in [source.path(), staged.path()] {
        fs::create_dir(root.join("lib"))?;
        symlink("missing", root.join("dangling"))?;
        fs::write(root.join("lib/file"), b"data")?;
    }
    verify_names(source.path(), staged.path(), &copied, STORE_PATH)?;
    fs::rename(
        staged.path().join("lib/file"),
        staged.path().join("lib/FILE"),
    )?;
    assert_eq!(
        verify_names(source.path(), staged.path(), &copied, STORE_PATH)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    Ok(())
}

const STORE_PATH: &str = "/nix/store/11111111111111111111111111111111-package";

fn copied(prefix: &str) -> io::Result<CopiedNames> {
    let closure = [StoreObject {
        store_path: STORE_PATH.into(),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    }];
    CopiedNames::new(Path::new(prefix), &closure)
}

type Change = fn(&Path, &Path) -> io::Result<()>;

/// Accepts the copy that `make` makes in the new directory `staged`, and refuses it after
/// each of `changes`.
fn refused_after(
    source: &Path,
    make: impl Fn(&Path) -> io::Result<[PathBuf; 2]>,
    changes: &[(&str, Change)],
) -> io::Result<()> {
    let copied = copied("/private/store")?;
    let verify = |staged: &Path| verify_names(source, staged, &copied, STORE_PATH);
    let dir = tempfile::tempdir()?;
    make(&dir.path().join("same"))?;
    verify(&dir.path().join("same"))?;
    for (at, (reason, change)) in changes.iter().enumerate() {
        let staged = dir.path().join(at.to_string());
        let [first, second] = make(&staged)?;
        change(&first, &second)?;
        let error = verify(&staged).expect_err(reason);
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{reason}");
    }
    Ok(())
}

/// Relocation adds a link to the compiled files of Racket.
#[test]
fn only_the_link_that_relocation_adds_can_be_new() -> io::Result<()> {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir()?;
    let compiled = Path::new("lib/racket/compiled");
    let files = compiled.join(&STORE_PATH[1..]);
    fs::create_dir_all(dir.path().join(&files))?;
    fs::write(dir.path().join(&files).join("main_rkt.zo"), "zo")?;
    let changes = copied("/private/store")?.changes(&dir.path().join(compiled), 3, STORE_PATH)?;
    let added = changes.added.unwrap();
    assert!(added.parts[..2] == ["private", "store"] && added.parts.len() == 3);
    let make = |staged: &Path| {
        fs::create_dir_all(staged.join(&files))?;
        fs::write(staged.join(&files).join("main_rkt.zo"), "zo")?;
        let root = staged.join(compiled);
        let link = root.join(added.parts.iter().collect::<PathBuf>());
        fs::create_dir_all(link.parent().unwrap())?;
        symlink(&added.target, &link)?;
        Ok([root, link])
    };
    refused_after(
        dir.path(),
        make,
        &[
            ("missing link", |_, link| fs::remove_file(link)),
            ("nothing added", |root, _| {
                fs::remove_dir_all(root.join("private"))
            }),
            ("another name", |_, link| {
                fs::rename(link, link.with_file_name("other"))
            }),
            ("another directory name", |root, _| {
                fs::rename(root.join("private"), root.join("other"))
            }),
            ("another case", |root, _| {
                fs::rename(root.join("private"), root.join("PRIVATE"))
            }),
            ("another target", |_, link| {
                fs::remove_file(link)?;
                symlink("../../nix/store", link)
            }),
            // The same place, but not the text that relocation writes.
            ("another spelling of the target", |_, link| {
                let target = Path::new(".").join(link.read_link()?);
                fs::remove_file(link)?;
                symlink(target, link)
            }),
            ("a directory", |_, link| {
                fs::remove_file(link)?;
                fs::create_dir(link)
            }),
            ("a link on the way", |root, _| {
                fs::rename(root.join("private"), root.join("nix/private"))?;
                symlink("nix/private", root.join("private"))
            }),
            ("one more file beside the link", |_, link| {
                fs::write(link.with_file_name("more"), "")
            }),
            ("one more file in the root", |root, _| {
                fs::write(root.join("more"), "")
            }),
        ],
    )?;

    // The same link in a package that gets none.
    let other = tempfile::tempdir()?;
    fs::create_dir_all(other.path().join("lib/racket/compiled/nix/store"))?;
    refused_after(
        other.path(),
        |staged| {
            fs::create_dir_all(staged.join("lib/racket/compiled/nix/store"))?;
            Ok([staged.join(compiled), added.target.clone()])
        },
        &[("the link of another package", |root, target| {
            fs::create_dir_all(root.join("private/store"))?;
            symlink(target, root.join("private/store/link"))
        })],
    )?;
    // The name is taken, also on a file system that ignores case.
    let changes = copied("/NIX/a")?.changes(&dir.path().join(compiled), 3, STORE_PATH)?;
    assert!(changes.added.is_none());
    Ok(())
}

/// Relocation renames ConTeXt's caches and leaves out the tables they have compiled.
#[test]
fn only_the_names_that_relocation_changes_can_differ() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let context = Path::new("share/texmf-var/luatex-cache/context");
    // The MD5 of the paths of the configuration and of the tree.
    let trees = context.join("e0c2129263b952b06fab0578d52e368d/trees");
    let tree = format!("{STORE_PATH}/share/texmf-var");
    let table = "571d0d10e36d002e6d64a7e85353952a";
    fs::create_dir_all(dir.path().join(&trees))?;
    let file = |extension: &str| dir.path().join(&trees).join(format!("{table}{extension}"));
    fs::write(
        file(".lua"),
        format!("return {{\n [\"root\"]=\"{tree}\",\n}}"),
    )?;
    fs::write(file(".luc"), format!("\x1bLua{tree}"))?;
    let new = |below: &Path, depth, name: &str| -> io::Result<OsString> {
        let changes =
            copied("/private/store")?.changes(&dir.path().join(below), depth, STORE_PATH)?;
        Ok(changes.renamed[OsStr::new(name)].clone().unwrap())
    };
    let configuration = new(context, 4, "e0c2129263b952b06fab0578d52e368d")?;
    let text = new(&trees, 6, &format!("{table}.lua"))?;
    assert_ne!(text, *format!("{table}.lua"));
    let make = |staged: &Path| {
        let configuration = staged.join(context).join(&configuration);
        let text = configuration.join("trees").join(&text);
        fs::create_dir_all(configuration.join("trees"))?;
        fs::write(&text, "")?;
        Ok([configuration, text])
    };
    refused_after(
        dir.path(),
        make,
        &[
            ("the old name of a directory", |configuration, _| {
                fs::rename(
                    configuration,
                    configuration.with_file_name("e0c2129263b952b06fab0578d52e368d"),
                )
            }),
            ("the old name of a file", |_, text| {
                fs::rename(
                    text,
                    text.with_file_name("571d0d10e36d002e6d64a7e85353952a.lua"),
                )
            }),
            ("both names", |_, text| {
                fs::write(
                    text.with_file_name("571d0d10e36d002e6d64a7e85353952a.lua"),
                    "",
                )
            }),
            ("a missing file", |_, text| fs::remove_file(text)),
            ("another type", |_, text| {
                fs::remove_file(text)?;
                fs::create_dir(text)
            }),
            ("a file that the copy leaves out", |_, text| {
                fs::write(
                    text.with_file_name("571d0d10e36d002e6d64a7e85353952a.luc"),
                    "",
                )
            }),
            ("one more file", |_, text| {
                fs::write(text.with_file_name("more"), "")
            }),
        ],
    )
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
