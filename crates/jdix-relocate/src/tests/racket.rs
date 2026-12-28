//! A synthetic object with the layout of nixpkgs' `racket`.
use super::*;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::time::{Duration, UNIX_EPOCH};

const ROOT: &str = "lib/racket/compiled";
const SOURCE: &str = "share/racket/collects/demo/main.rkt";
const COMPILED: &str = "share/racket/collects/demo/compiled/main_rkt.zo";

fn racket() -> StoreObject {
    StoreObject {
        store_path: format!("/nix/store/{}-racket-9.3", "r".repeat(32)),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    }
}

/// The object as it is in a store, where everything has the time 1.
fn extracted(object: &StoreObject) -> (Temp, PathBuf) {
    let source = private();
    let root = input(source.path(), object);
    let store_path = &object.store_path;
    for (name, text) in [
        ("bin/racket", "#!/bin/sh\n".to_owned()),
        (
            "etc/racket/config.rktd",
            format!("(\"{store_path}/{ROOT}\")\n"),
        ),
        (SOURCE, format!("(define here \"{store_path}\")\n")),
        (
            "share/racket/collects/demo/same.rkt",
            "(define x 1)\n".into(),
        ),
        (
            &format!("{ROOT}{store_path}/{COMPILED}"),
            format!("zo {store_path}\n"),
        ),
        (
            &format!("{ROOT}{store_path}/share/racket/collects/demo/compiled/same_rkt.zo"),
            "zo\n".into(),
        ),
    ] {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    symlink("racket", root.join("bin/mred")).unwrap();
    stored(&root);
    (source, root)
}

fn stored(path: &Path) {
    let meta = path.symlink_metadata().unwrap();
    if meta.is_symlink() {
        return;
    }
    if meta.is_dir() {
        for entry in path.read_dir().unwrap() {
            stored(&entry.unwrap().path());
        }
    }
    let file = fs::File::open(path).unwrap();
    file.set_modified(UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    let mode = if meta.is_dir() { 0o555 } else { 0o444 };
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// What is at every path below `path`, with its time.
fn all(path: &Path, found: &mut BTreeMap<PathBuf, (Vec<u8>, i64, i64)>) {
    let meta = path.symlink_metadata().unwrap();
    let content = if meta.is_dir() {
        for entry in path.read_dir().unwrap() {
            all(&entry.unwrap().path(), found);
        }
        Vec::new()
    } else if meta.is_symlink() {
        fs::read_link(path)
            .unwrap()
            .into_os_string()
            .into_encoded_bytes()
    } else {
        fs::read(path).unwrap()
    };
    found.insert(path.into(), (content, meta.mtime(), meta.mtime_nsec()));
}

fn copied(root: &Path) -> BTreeMap<PathBuf, (Vec<u8>, i64, i64)> {
    let mut found = BTreeMap::new();
    all(root, &mut found);
    found
}

/// Where Racket looks for the compiled file: the full path of the source below the root.
fn wanted(root: &Path) -> PathBuf {
    let below = root.strip_prefix("/").unwrap();
    root.join(ROOT).join(below).join(COMPILED)
}

fn relocated(prefix: &Path, source: &Path) -> Report {
    let objects = [racket()];
    let report = relocate(source, prefix, prefix, &objects).unwrap();
    report.verify_at(prefix).unwrap();
    assert_eq!(
        crate::verify_relocated(source, prefix, &objects).unwrap(),
        report
    );
    report
}

#[test]
fn compiled_files_are_found_at_the_new_path() {
    for len in [25, 50] {
        let (source, _) = extracted(&racket());
        let prefix = private_prefix(len);
        let root = relocated(prefix.path(), source.path()).objects[0]
            .path
            .clone();
        let text = fs::read_to_string(wanted(&root)).unwrap();
        assert_eq!(text, format!("zo {}\n", root.display()));
        let real = wanted(&root).canonicalize().unwrap();
        assert!(real.starts_with(root.canonicalize().unwrap()));
        // Racket ignores a compiled file that is older than the source.
        for (path, (_, seconds, nanoseconds)) in copied(&root) {
            assert_eq!((seconds, nanoseconds), (1, 0), "{}", path.display());
        }
    }
}

#[test]
fn every_copy_is_the_same() {
    let (source, _) = extracted(&racket());
    let prefix = private();
    let copy = || {
        let report = relocated(prefix.path(), source.path());
        let found = copied(&report.objects[0].path);
        crate::remove_tree(&report.objects[0].path).unwrap();
        (report, found)
    };
    let first = copy();
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(copy(), first);
}

#[test]
fn a_changed_link_is_a_difference() {
    let (source, _) = extracted(&racket());
    for target in [None, Some("/nix/store")] {
        let prefix = private();
        let report = relocated(prefix.path(), source.path());
        let link = wanted(&report.objects[0].path);
        let link = link.ancestors().find(|path| path.is_symlink()).unwrap();
        let dir = link.parent().unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_file(link).unwrap();
        if let Some(target) = target {
            symlink(target, link).unwrap();
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(report.verify_at(prefix.path()).is_err());
        assert!(crate::verify_relocated(source.path(), prefix.path(), &[racket()]).is_err());
    }
}

#[test]
fn other_directories_get_no_link() {
    // Compiled files of another object, and none at all.
    let other = format!("nix/store/{}-other", "s".repeat(32));
    for below in [other.as_str(), "share"] {
        let source = private();
        let root = input(source.path(), &racket()).join(ROOT);
        fs::create_dir_all(root.join(below)).unwrap();
        let prefix = private();
        let copy = relocated(prefix.path(), source.path()).objects[0]
            .path
            .join(ROOT);
        assert_eq!(copy.read_dir().unwrap().count(), 1);
        assert_ne!(copy.join(below).metadata().unwrap().mtime(), 1);
    }
}

#[test]
fn an_entry_with_the_name_of_the_link_stays() {
    let (source, root) = extracted(&racket());
    let prefix = private();
    let first = prefix.path().components().nth(1).unwrap();
    let dir = root.join(ROOT);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    // The same name on a file system that ignores case.
    let name = first.as_os_str().to_ascii_uppercase();
    fs::write(dir.join(&name), "kept").unwrap();
    let copy = relocated(prefix.path(), source.path()).objects[0]
        .path
        .join(ROOT);
    assert_eq!(fs::read_to_string(copy.join(&name)).unwrap(), "kept");
    assert_eq!(copy.read_dir().unwrap().count(), 2);
}

// Every name stays the same in a store for a build.
#[test]
fn a_renamed_store_gets_no_link() {
    let (_source, root) = extracted(&racket());
    let store = store::store_dir();
    let report = crate::relocate_store(&[(racket(), root)], store.path()).unwrap();
    let copy = store
        .path()
        .join(report.objects[0].path.file_name().unwrap());
    assert_eq!(copy.join(ROOT).read_dir().unwrap().count(), 1);
}
