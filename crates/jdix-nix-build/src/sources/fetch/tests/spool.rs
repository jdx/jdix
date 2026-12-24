//! Large inputs go through temporary files.
use super::*;
use crate::SourceCache;
use jdix_store::source::Spool;
use std::fs::{self, File};

// Keeps entries apart from the temporary files.
struct Spooling {
    cache: FileCache,
    temporary: tempfile::TempDir,
    // The hashes that came as a file.
    files: RefCell<Vec<String>>,
}

impl Spooling {
    fn new() -> Self {
        Self {
            cache: FileCache(tempfile::tempdir().unwrap()),
            temporary: tempfile::tempdir().unwrap(),
            files: RefCell::default(),
        }
    }

    fn entries(&self) -> usize {
        fs::read_dir(self.cache.0.path()).unwrap().count()
    }
}

impl SourceCache for Spooling {
    fn open(&self, hash: &str) -> io::Result<Option<Box<dyn io::Read + '_>>> {
        self.cache.open(hash)
    }

    fn store(&self, hash: &str, nar: &[u8]) -> io::Result<()> {
        assert_eq!(sri(nar), hash);
        self.cache.store(hash, nar)
    }

    fn open_file(&self, hash: &str) -> io::Result<Option<File>> {
        self.cache.open_file(hash)
    }

    fn spool(&self) -> Option<Spool> {
        Some(Spool::new(self.temporary.path()))
    }

    fn store_file(&self, hash: &str, nar: &File) -> io::Result<()> {
        self.files.borrow_mut().push(hash.to_owned());
        // What a cache gets that only has `store`.
        struct Plain<'a>(&'a Spooling);
        impl SourceCache for Plain<'_> {
            fn open(&self, _: &str) -> io::Result<Option<Box<dyn io::Read + '_>>> {
                unreachable!()
            }
            fn store(&self, hash: &str, nar: &[u8]) -> io::Result<()> {
                self.0.store(hash, nar)
            }
        }
        Plain(self).store_file(hash, nar)
    }
}

fn big_flake() -> Vec<u8> {
    let mut flake = FLAKE.to_vec();
    flake.extend(b"# line\n".repeat((9 << 20) / 7));
    flake
}

fn hash_of(tarball: &[u8]) -> String {
    jdix_store::source::nar_from_unpinned_tarball(tarball, Default::default())
        .unwrap()
        .1
}

fn fetch(cache: &Spooling, lock: &str, tarball: &[u8]) -> Result<FetchedSources, BuildError> {
    FetchedSources::fetch_available(lock, digest(lock), cache, |_| Ok(io::Cursor::new(tarball)))
}

#[test]
fn a_large_input_is_stored_from_its_temporary_file() {
    let flake = big_flake();
    let tarball = github_tarball(&flake);
    let hash = hash_of(&tarball);
    let lock = lock(&hash);
    let cache = Spooling::new();
    let fetched = fetch(&cache, &lock, &tarball).unwrap();
    assert_eq!(cache.files.borrow().as_slice(), std::slice::from_ref(&hash));
    assert!(fetched.nars.iter().all(|nar| nar.nar_file().is_some()));
    assert_eq!(fs::read_dir(cache.temporary.path()).unwrap().count(), 0);
    let cached = FetchedSources::fetch_cached::<&[u8]>(&lock, digest(&lock), &cache, |_| {
        panic!("unexpected network")
    })
    .unwrap();
    for inputs in [&fetched, &cached] {
        let source = inputs.source("lib").unwrap();
        assert_eq!(source.nar_hash(), hash);
        assert!(source.file("flake.nix").unwrap() == flake);
        assert_eq!(source.file("bin/run").unwrap(), RUN);
    }
    // A small one never becomes a file of its own.
    let small = github_tarball(FLAKE);
    let lock = super::lock(&hash_of(&small));
    fetch(&cache, &lock, &small).unwrap();
    assert_eq!((cache.files.borrow().len(), cache.entries()), (1, 2));
}

#[test]
fn a_large_input_with_another_hash_is_not_stored() {
    let tarball = github_tarball(&big_flake());
    let lock = lock(&hash_of(&github_tarball(FLAKE)));
    let cache = Spooling::new();
    let err = fetch(&cache, &lock, &tarball).err().unwrap();
    assert!(err.to_string().contains("mismatch"), "{err}");
    assert!(cache.files.borrow().is_empty());
    assert_eq!(cache.entries(), 0);
    assert_eq!(fs::read_dir(cache.temporary.path()).unwrap().count(), 0);
}

#[test]
fn a_disk_failure_stops_the_flake_instead_of_the_input() {
    let tarball = github_tarball(&big_flake());
    let lock = lock(&hash_of(&tarball));
    let cache = Spooling::new();
    fs::remove_dir(cache.temporary.path()).unwrap();
    let err = fetch(&cache, &lock, &tarball).err().unwrap();
    assert!(matches!(err, BuildError::Io(_)), "{err}");
    assert!(err.to_string().contains("temporary file in "), "{err}");
}

#[test]
fn a_lock_is_the_same_with_and_without_temporary_files() {
    let tarball = github_tarball(&big_flake());
    let hash = hash_of(&tarball);
    let flake = format!(
        "{{ inputs.lib = {{ url = \"github:NixOS/lib/{REV}\"; flake = false; }}; outputs = _: {{ }}; }}"
    );
    let dir = tempfile::tempdir().unwrap();
    let locker = crate::FlakeLocker::new(&flake, None);
    let resolve = |locker: &crate::FlakeLocker| {
        locker.resolve(|_: &Request<'_>| Ok(io::Cursor::new(&tarball)))
    };
    let expected = resolve(&locker).unwrap();
    assert!(expected.lock().contains(&hash));
    let spooled = resolve(&locker.clone().with_spool(Spool::new(dir.path()))).unwrap();
    assert_eq!(spooled, expected);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    let gone = locker.with_spool(Spool::new(dir.path().join("gone")));
    let err = resolve(&gone).unwrap_err();
    assert!(matches!(err, BuildError::Io(_)), "{err}");
}
