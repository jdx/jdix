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

/// The modification time of a file that every copy writes, as its text changes.
fn written_time(copy: &Path) -> i64 {
    copy.join("etc/racket/config.rktd")
        .metadata()
        .unwrap()
        .mtime()
}

fn allow_writes(dir: &Path) {
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A directory on the way to the compiled files can be a link to another object. That
/// one is found or not depending on where the inputs are, which must not matter.
#[test]
fn a_link_on_the_way_to_the_compiled_files_counts_as_none() {
    let racket = racket();
    let other = StoreObject {
        store_path: format!("/nix/store/{}-other", "s".repeat(32)),
        nar_hash: racket.nar_hash.clone(),
    };
    let objects = [racket, other];
    let [name, other_name] =
        (objects.each_ref()).map(|object| object.store_path.strip_prefix("/nix/store/").unwrap());
    let way: Vec<_> = (ROOT.split('/')).chain(["nix", "store", name]).collect();
    for (at, absolute) in (0..way.len()).flat_map(|at| [(at, false), (at, true)]) {
        let store = match absolute {
            true => "/nix/store/".to_owned(),
            false => "../".repeat(at + 1),
        };
        let fill = |root: &Path, other: &Path| {
            let dir = root.join(way[..at].join("/"));
            fs::create_dir_all(&dir).unwrap();
            symlink(format!("{store}{other_name}/there"), dir.join(way[at])).unwrap();
            let config = root.join("etc/racket/config.rktd");
            fs::create_dir_all(config.parent().unwrap()).unwrap();
            fs::write(config, format!("/nix/store/{name}\n")).unwrap();
            let there = other.join("there").join(way[at + 1..].join("/"));
            fs::create_dir_all(&there).unwrap();
            fs::write(there.join("main_rkt.zo"), "zo\n").unwrap();
            stored(root);
            stored(other);
        };
        let prefix = private();
        let check = |report: &Report| {
            report.verify_at(prefix.path()).unwrap();
            let copy = &report.objects[0].path;
            assert_ne!(written_time(copy), 1, "{at} {absolute}");
            let entries = |dir: &str| copy.join(dir).read_dir().unwrap().count();
            assert_eq!(entries(&way[..at].join("/")), if at == 0 { 2 } else { 1 });
        };

        // Both in one folder, as in a store.
        let together = private();
        let [root, there] = objects.each_ref().map(|o| input(together.path(), o));
        fill(&root, &there);
        let first = relocate(together.path(), prefix.path(), prefix.path(), &objects).unwrap();
        check(&first);

        // Each in a folder of its own.
        let apart = private();
        let trees = [("a", &objects[0]), ("b", &objects[1])]
            .map(|(dir, object)| (object.clone(), input(&apart.path().join(dir), object)));
        fill(&trees[0].1, &trees[1].1);
        assert_eq!(
            crate::verify_relocated_trees(&trees, prefix.path()).unwrap(),
            first
        );
        for object in &first.objects {
            crate::remove_tree(&object.path).unwrap();
        }
        let second = relocate_trees(&trees, prefix.path(), prefix.path()).unwrap();
        check(&second);
        assert_eq!(second, first, "{at} {absolute}");
        assert_eq!(
            crate::verify_relocated(together.path(), prefix.path(), &objects).unwrap(),
            first
        );
    }
}

#[test]
fn another_file_beside_the_link_is_a_difference() {
    let (source, root) = extracted(&racket());
    let trees = [(racket(), root)];
    let prefix = private();
    let report = relocated(prefix.path(), source.path());
    let copy = &report.objects[0].path;
    let added = copy.strip_prefix("/").unwrap();
    // Every directory that the copy has only for the link.
    let dirs: Vec<_> = added.ancestors().skip(1).collect();
    assert!(dirs.len() > 2);
    for dir in dirs.iter().filter(|dir| !dir.as_os_str().is_empty()) {
        let dir = copy.join(ROOT).join(dir);
        allow_writes(&dir);
        fs::write(dir.join("extra"), "").unwrap();
        fs::set_permissions(dir.join("extra"), fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(report.verify_at(prefix.path()).is_err());
        assert!(crate::verify_relocated_trees(&trees, prefix.path()).is_err());

        allow_writes(&dir);
        fs::remove_file(dir.join("extra")).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        report.verify_at(prefix.path()).unwrap();
        assert_eq!(
            crate::verify_relocated_trees(&trees, prefix.path()).unwrap(),
            report
        );
    }
}

/// Only the folder at the top of the object is the one that Racket's settings name.
#[test]
fn a_deeper_folder_of_that_name_gets_no_link() {
    let object = racket();
    let source = private();
    let below = format!("share/{ROOT}");
    let root = input(source.path(), &object).join(&below);
    fs::create_dir_all(root.join(&object.store_path[1..])).unwrap();
    let prefix = private();
    let copy = relocated(prefix.path(), source.path()).objects[0]
        .path
        .join(below);
    assert_eq!(copy.read_dir().unwrap().count(), 1);
}

/// A hard link shares its time with the input, which must not change.
#[cfg(target_os = "linux")]
#[test]
fn the_time_of_a_hard_linked_input_stays() {
    let object = racket();
    let (source, root) = extracted(&object);
    let file = root.join("share/racket/collects/demo/same.rkt");
    let other = UNIX_EPOCH + Duration::from_secs(5);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::File::open(&file).unwrap().set_modified(other).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    let prefix = private();
    crate::tree::CLONES.set(0);
    crate::tree::LINKS.set(0);
    let report = crate::relocate_linked(
        source.path(),
        prefix.path(),
        prefix.path(),
        std::slice::from_ref(&object),
        &[&object.store_path],
    )
    .unwrap();
    // A filesystem that clones never needs a link.
    assert!(crate::tree::CLONES.get() + crate::tree::LINKS.get() > 0);
    assert_eq!(file.metadata().unwrap().modified().unwrap(), other);
    assert_eq!(written_time(&report.objects[0].path), 1);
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
fn a_renamed_store_gets_no_link_and_no_times() {
    let (_source, root) = extracted(&racket());
    let store = store::store_dir();
    let report = crate::relocate_store(&[(racket(), root)], store.path()).unwrap();
    let copy = store
        .path()
        .join(report.objects[0].path.file_name().unwrap());
    assert_eq!(copy.join(ROOT).read_dir().unwrap().count(), 1);
    assert_ne!(written_time(&copy), 1);
}
