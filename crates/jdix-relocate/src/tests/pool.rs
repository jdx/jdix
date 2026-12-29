use super::store::{LIB, TOOL, sources, store_dir};
use super::*;
use crate::{SharedObject, StorePool, relocate_store, remove_tree, tree};
use std::collections::BTreeSet;
use std::io;
use std::io::{Seek, Write};

/// A single file, as a fetched archive is.
const FILE: &str = "/nix/store/0000000000000000000000000000000d-file";

/// A store directory with the state of its pool beside it, as builds have them.
struct Pool {
    source: TempDir,
    store: Temp,
    beside: Temp,
}

fn name(path: &str) -> &str {
    path.strip_prefix("/nix/store/").unwrap()
}

/// A canonical directory for the records and the objects that are written.
fn beside() -> Temp {
    let tmp = Path::new("/tmp").canonicalize().unwrap();
    let dir = Builder::new().tempdir_in(tmp).unwrap();
    chmod(dir.path(), 0o700);
    for name in ["records", "stage"] {
        fs::create_dir(dir.path().join(name)).unwrap();
        chmod(&dir.path().join(name), 0o700);
    }
    dir.into()
}

impl Pool {
    fn new() -> Self {
        let source = tempfile::tempdir().unwrap();
        sources(source.path());
        fs::write(source.path().join("file"), format!("{LIB}/lib\n")).unwrap();
        Self {
            source,
            store: store_dir(),
            beside: beside(),
        }
    }

    fn records(&self) -> PathBuf {
        self.beside.path().join("records")
    }

    fn stage(&self) -> PathBuf {
        self.beside.path().join("stage")
    }

    fn objects(&self) -> Vec<SharedObject> {
        let object = |path: &str, tree: &str, references: &[&str]| {
            let source = StoreObject {
                store_path: path.into(),
                nar_hash: format!("sha256:{}", "0".repeat(52)),
            };
            let references = references.iter().map(|path| (*path).to_owned()).collect();
            SharedObject::new(source, self.source.path().join(tree), references)
        };
        vec![
            object(TOOL, "tool", &[TOOL, LIB]),
            object(LIB, "lib", &[]),
            object(FILE, "file", &[LIB]),
        ]
    }

    fn with(&self, objects: Vec<SharedObject>) -> StorePool {
        let dir = self.store.path().canonicalize().unwrap();
        StorePool::new(self.store.path(), &dir, &self.records(), objects).unwrap()
    }

    fn open(&self) -> StorePool {
        self.with(self.objects())
    }

    fn add(&self, wanted: &[&str]) -> io::Result<BTreeSet<String>> {
        self.open().add(&set(wanted), &self.stage())
    }

    fn at(&self, path: &str) -> PathBuf {
        self.store.path().join(name(path))
    }
}

fn set(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|path| (*path).to_owned()).collect()
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_pool_holds_what_a_private_store_directory_would() {
    let pool = Pool::new();
    assert_eq!(pool.open().missing().unwrap(), set(&[TOOL, LIB, FILE]));
    // One by one, by builds that need different objects.
    assert_eq!(pool.add(&[LIB]).unwrap(), set(&[]));
    assert_eq!(pool.open().missing().unwrap(), set(&[TOOL, FILE]));
    assert_eq!(pool.add(&[TOOL, FILE]).unwrap(), set(&[]));
    assert_eq!(pool.open().missing().unwrap(), set(&[]));
    assert_eq!(pool.open().changed().unwrap(), set(&[]));
    assert_eq!(fs::read_dir(pool.stage()).unwrap().count(), 0);

    let trees: Vec<_> = (pool.objects().into_iter())
        .map(|shared| (shared.object, shared.tree))
        .collect();
    let digests = |dir: &Path| -> Vec<_> {
        let digest = |path: &str| tree::digest(&dir.join(name(path)), 0).unwrap();
        [TOOL, LIB, FILE].map(digest).into()
    };
    let shared = digests(pool.store.path());
    let run = fs::read(pool.at(TOOL).join("bin/run")).unwrap();
    for path in [TOOL, LIB, FILE] {
        remove_tree(&pool.at(path)).unwrap();
    }

    // A private directory at the same path, first through a pool and then without.
    pool.open().fill(&pool.stage()).unwrap();
    assert_eq!(digests(&pool.stage()), shared);
    // Its records are for the place that it is renamed to.
    assert_eq!(pool.open().missing().unwrap().len(), 3);
    fs::rename(pool.stage(), pool.store.path()).unwrap();
    assert_eq!(pool.open().changed().unwrap(), set(&[]));
    for path in [TOOL, LIB, FILE] {
        remove_tree(&pool.at(path)).unwrap();
    }
    relocate_store(&trees, pool.store.path()).unwrap();
    assert_eq!(digests(pool.store.path()), shared);
    assert_eq!(fs::read(pool.at(TOOL).join("bin/run")).unwrap(), run);
}

/// Fontconfig's caches keep their names in a store directory, so links to them do, too.
/// Where the names change, one object can't tell: see
/// [shared::a_refused_link_to_a_font_cache_keeps_the_fingerprint].
#[test]
fn a_link_to_a_font_cache_can_be_shared() {
    let pool = Pool::new();
    let cache = "0123456789abcdef0123456789abcdef-le64.cache-";
    for (target, version) in [
        (format!("{cache}9"), 8),
        (format!("{TOOL}/lib/{cache}9"), 7),
    ] {
        let link = pool.objects()[1].tree.join(format!("{cache}{version}"));
        symlink(target, link).unwrap();
    }
    assert_eq!(pool.add(&[LIB]).unwrap(), set(&[]));
    let link = |version: u32| fs::read_link(pool.at(LIB).join(format!("{cache}{version}")));
    assert_eq!(link(8).unwrap(), Path::new(&format!("{cache}9")));
    let other = link(7).unwrap();
    assert!(other.ends_with(Path::new(name(TOOL)).join(format!("lib/{cache}9"))));
    assert!(!other.starts_with("/nix/store"));
}

#[test]
fn an_object_with_other_contents_is_missing() {
    let pool = Pool::new();
    assert_eq!(pool.add(&[TOOL, LIB, FILE]).unwrap(), set(&[]));
    // A build of the same derivation can give other bytes.
    let mut objects = pool.objects();
    objects[1].object.nar_hash = format!("sha256:{}", "1".repeat(52));
    let other = pool.with(objects);
    assert_eq!(other.missing().unwrap(), set(&[LIB]));
    // Nothing replaces an object that a build may use.
    assert_eq!(other.add(&set(&[LIB]), &pool.stage()).unwrap(), set(&[LIB]));
    assert_eq!(pool.open().missing().unwrap(), set(&[]));
}

#[test]
fn every_change_of_an_object_shows() {
    type Change = fn(&Pool);
    let changes: [(&str, Change); 6] = [
        (LIB, |pool| {
            // The same size, mode and modification time.
            let file = pool.at(LIB).join("lib/data");
            let modified = file.metadata().unwrap().modified().unwrap();
            chmod(&file, 0o644);
            fs::write(&file, "other\n").unwrap();
            let opened = fs::File::open(&file).unwrap();
            opened.set_modified(modified).unwrap();
            chmod(&file, 0o444);
        }),
        (LIB, |pool| {
            // Changed and changed back while a build runs.
            let file = pool.at(LIB).join("lib/data");
            chmod(&file, 0o644);
            fs::write(&file, "other\n").unwrap();
            fs::write(&file, "plain\n").unwrap();
            chmod(&file, 0o444);
        }),
        (TOOL, |pool| {
            // Another file in its place for a moment.
            let dir = pool.at(TOOL).join("bin");
            chmod(&dir, 0o755);
            fs::rename(dir.join("run"), dir.join("kept")).unwrap();
            fs::write(dir.join("run"), "").unwrap();
            fs::rename(dir.join("kept"), dir.join("run")).unwrap();
            chmod(&dir, 0o555);
        }),
        (TOOL, |pool| {
            let dir = pool.at(TOOL);
            chmod(&dir, 0o755);
            fs::rename(&dir, pool.stage().join("kept")).unwrap();
            fs::rename(pool.stage().join("kept"), &dir).unwrap();
            chmod(&dir, 0o555);
        }),
        (FILE, |pool| {
            fs::rename(pool.at(FILE), pool.stage().join("kept")).unwrap();
            fs::rename(pool.stage().join("kept"), pool.at(FILE)).unwrap();
        }),
        (FILE, |pool| fs::remove_file(pool.at(FILE)).unwrap()),
    ];
    for (number, (path, change)) in changes.into_iter().enumerate() {
        let pool = Pool::new();
        assert_eq!(pool.add(&[TOOL, LIB, FILE]).unwrap(), set(&[]));
        change(&pool);
        assert_eq!(pool.open().missing().unwrap(), set(&[path]), "{number}");
        assert_eq!(pool.open().changed().unwrap(), set(&[path]), "{number}");
    }
}

/// What the metadata of a file can't tell: a process opened it for writing between its
/// rename and its record, and writes later. Only an object that is a file can have this.
/// The caller must not let it happen, and its bytes are read again all the same.
#[test]
fn a_changed_file_shows_without_new_metadata() {
    let pool = Pool::new();
    assert_eq!(pool.add(&[TOOL, LIB, FILE]).unwrap(), set(&[]));
    let file = pool.at(FILE);
    chmod(&file, 0o644);
    let mut opened = fs::OpenOptions::new().write(true).open(&file).unwrap();
    opened.rewind().unwrap();
    opened.write_all(b"X").unwrap();
    chmod(&file, 0o444);
    // As if that had been before the record.
    let record = pool.records().join(name(FILE));
    crate::fingerprint::record_again(&record, &file.canonicalize().unwrap());
    assert_eq!(pool.open().missing().unwrap(), set(&[]));
    assert_eq!(pool.open().changed().unwrap(), set(&[FILE]));
}

#[test]
fn a_file_added_during_the_rename_is_not_recorded() {
    let pool = Pool::new();
    let dir = pool.at(LIB);
    crate::fingerprint::MOVED.set(Some(Box::new(move || {
        chmod(&dir, 0o755);
        fs::write(dir.join("more"), "").unwrap();
        chmod(&dir, 0o555);
    })));
    assert_eq!(pool.add(&[TOOL, LIB]).unwrap(), set(&[LIB]));
    assert_eq!(pool.open().missing().unwrap(), set(&[LIB, FILE]));
}

#[test]
fn records_know_the_size_of_their_object() {
    let pool = Pool::new();
    assert_eq!(pool.add(&[LIB, FILE]).unwrap(), set(&[]));
    let size = |path: &str| StorePool::recorded_size(&pool.records().join(name(path)));
    assert_eq!(size(LIB), Some("plain\n".len() as u64));
    assert_eq!(size(FILE), Some(format!("{LIB}/lib\n").len() as u64));
    assert_eq!(size(TOOL), None);
    fs::write(pool.records().join(name(TOOL)), "x").unwrap();
    assert_eq!(size(TOOL), None);
}

#[test]
fn others_may_not_write_where_a_pool_is() {
    let pool = Pool::new();
    for dir in [pool.store.path().to_owned(), pool.records(), pool.stage()] {
        chmod(&dir, 0o755);
        let added = StorePool::new(
            pool.store.path(),
            &pool.store.path().canonicalize().unwrap(),
            &pool.records(),
            pool.objects(),
        )
        .and_then(|open| open.add(&set(&[LIB]), &pool.stage()));
        assert_eq!(added.unwrap_err().kind(), ErrorKind::InvalidData);
        chmod(&dir, 0o700);
    }
}

/// As for objects that someone may write to at the place of the directory.
#[test]
fn objects_can_be_added_while_the_directory_is_elsewhere() {
    let pool = Pool::new();
    let held = pool.stage().join("held");
    let stage = pool.stage().join("stage");
    for dir in [&held, &stage] {
        fs::create_dir(dir).unwrap();
        chmod(dir, 0o700);
    }
    let there = pool.open().held_at(&held);
    assert_eq!(there.add(&set(&[LIB, FILE]), &stage).unwrap(), set(&[]));
    assert_eq!(there.changed().unwrap(), set(&[TOOL]));
    assert_eq!(pool.open().missing().unwrap(), set(&[TOOL, LIB, FILE]));
    let place = pool.store.path().canonicalize().unwrap();
    fs::rename(&held, &place).unwrap();
    assert_eq!(pool.open().changed().unwrap(), set(&[TOOL]));
    // Nobody can list it there, and others can still be added.
    chmod(&place, 0o300);
    assert_eq!(pool.open().add(&set(&[TOOL]), &stage).unwrap(), set(&[]));
    assert_eq!(pool.open().changed().unwrap(), set(&[]));
    chmod(&place, 0o700);
}

/// A list can give others the access that the mode denies.
#[cfg(target_os = "macos")]
#[test]
fn an_access_control_list_is_refused() {
    let pool = Pool::new();
    let list = |change: &str, path: &Path| {
        let mut chmod = std::process::Command::new("/bin/chmod");
        chmod.arg(change);
        if change == "+a" {
            chmod.arg("everyone allow write,delete_child");
        }
        assert!(chmod.arg(path).status().unwrap().success());
    };
    let dir = pool.store.path().canonicalize().unwrap();
    assert!(!StorePool::has_access_list(&dir));
    list("+a", &dir);
    assert!(StorePool::has_access_list(&dir));
    let error = pool.add(&[LIB]).unwrap_err();
    assert!(error.to_string().contains("access control list"), "{error}");
    list("-N", &dir);
    fs::read_dir(pool.stage()).unwrap().for_each(|entry| {
        remove_tree(&entry.unwrap().path()).unwrap();
    });
    // One of an object, set in the moment after its rename.
    let lib = pool.at(LIB);
    crate::fingerprint::MOVED.set(Some(Box::new(move || list("+a", &lib))));
    assert_eq!(pool.add(&[LIB, FILE]).unwrap(), set(&[LIB]));
}
