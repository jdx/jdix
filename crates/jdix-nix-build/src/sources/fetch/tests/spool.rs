//! Large inputs go through temporary files.
use super::*;
use crate::SourceCache;
use crate::sources::fetch::peak;
use jdix_store::source::Spool;
use std::fs::{self, File};

// Keeps entries apart from the temporary files.
struct Spooling {
    cache: FileCache,
    temporary: tempfile::TempDir,
    // The hashes that came as a file.
    files: RefCell<Vec<String>>,
    // Why nothing over this size can be stored.
    fails: Option<(io::ErrorKind, u64)>,
}

impl Spooling {
    fn new() -> Self {
        Self {
            cache: FileCache(tempfile::tempdir().unwrap()),
            temporary: tempfile::tempdir().unwrap(),
            files: RefCell::default(),
            fails: None,
        }
    }

    fn check_room(&self, size: u64) -> io::Result<()> {
        match self.fails {
            Some((kind, most)) if size > most => Err(io::Error::new(kind, "no room in /cache")),
            _ => Ok(()),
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
        self.check_room(nar.len() as u64)?;
        self.cache.store(hash, nar)
    }

    fn open_file(&self, hash: &str) -> io::Result<Option<File>> {
        self.cache.open_file(hash)
    }

    fn spool(&self) -> Option<Spool> {
        Some(Spool::new(self.temporary.path()))
    }

    fn store_file(&self, hash: &str, nar: &File) -> io::Result<()> {
        self.check_room(nar.metadata()?.len())?;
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

#[test]
fn a_plan_reads_a_large_input_from_its_file() {
    use crate::sources::SourceNar;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let flake = big_flake();
    let tarball = github_tarball(&flake);
    let root_flake = r#"{
      inputs.lib = { url = "github:demo/lib/REV"; flake = false; };
      outputs = inputs: {
        packages.x86_64-linux.default = derivation {
          name = "demo"; system = "x86_64-linux"; builder = "/never"; src = inputs.lib;
        };
      };
    }"#
    .replace("REV", REV);
    let locked = crate::FlakeLocker::new(&root_flake, None)
        .resolve(|_: &Request<'_>| Ok(io::Cursor::new(&tarball)))
        .unwrap();
    let lock = locked.lock();
    let cache = Spooling::new();
    let inputs = fetch(&cache, lock, &tarball).unwrap();
    let root = jdix_store::source::nar_from_files([
        ("flake.lock", lock.as_bytes(), false),
        ("flake.nix", root_flake.as_bytes(), false),
    ])
    .unwrap();
    let closure = inputs
        .closure(&root, &sri(&root), "x86_64-linux", "default")
        .unwrap();
    let planned = inputs.plan_sources(&closure).unwrap();
    let [(path, nar)] = &planned.into_iter().collect::<Vec<_>>()[..] else {
        panic!("expected one source")
    };
    assert!(matches!(nar, SourceNar::Archive(_)));
    assert!(nar.bytes().is_none());

    let bytes = inputs.nar("lib").unwrap().unwrap();
    let loaded = SourceNar::from(&*bytes);
    assert!(nar.is(&bytes) && !nar.is(b"other"));
    #[cfg(target_os = "linux")]
    {
        let name = path.split_once('-').unwrap().1;
        assert_eq!(nar.store_path(name).unwrap(), *path);
        assert_eq!(loaded.store_path(name).unwrap(), *path);
        assert_eq!(nar.index().unwrap().file("bin/run").unwrap(), RUN);
    }
    let dir = crate::test_support::temp_dir();
    let base = dir.path().canonicalize().unwrap();
    let install = |name: &str, nar: SourceNar<'_>| {
        let store = base.join(name);
        fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
        nar.install(&store, path, false).unwrap()
    };
    let (streamed, expected) = (install("streamed", *nar), install("bytes", loaded));
    assert_eq!(streamed.nar_hash, expected.nar_hash);
    assert!(fs::read(streamed.path.join("flake.nix")).unwrap() == flake);

    // One that plans share. Without the lock on it, they only look.
    let SourceNar::Archive(archive) = *nar else {
        panic!("expected an archive")
    };
    let store = base.join("shared").join("store");
    let share = |present| SourceNar::Input(archive).install_shared(&store, path, present, None);
    assert_eq!(share(true).unwrap_err().kind(), io::ErrorKind::NotFound);
    assert!(!base.join("shared").exists());
    let object = share(false).unwrap().path;
    let entries = || fs::read_dir(base.join("shared")).unwrap().count();
    let before = entries();
    assert_eq!(share(true).unwrap().nar_hash, expected.nar_hash);
    // A bad name of the directory damages nothing in it.
    let other = base.join("shared").join("..").join("shared").join("store");
    assert!(
        SourceNar::Input(archive)
            .install_shared(&other, path, false, None)
            .is_err()
    );
    let file = object.join("flake.nix");
    assert!(file.exists());
    let writable = |mode| fs::set_permissions(&object, fs::Permissions::from_mode(mode)).unwrap();
    writable(0o755);
    fs::remove_file(&file).unwrap();
    writable(0o555);
    assert!(share(true).is_err());
    assert!(object.exists() && !file.exists() && entries() == before);
    share(false).unwrap();
    assert!(fs::read(&file).unwrap() == flake);
    // Moving a directory changes its `..`.
    writable(0o755);
    fs::rename(&object, base.join("away")).unwrap();
    assert_eq!(share(true).unwrap_err().kind(), io::ErrorKind::NotFound);
    assert!(!object.exists());
}

#[test]
fn a_plan_finds_a_renamed_input_without_its_exported_copy() {
    let tarball = github_tarball(&big_flake());
    let root_flake = r#"{
      inputs.lib = { url = "github:demo/lib/REV"; flake = false; };
      outputs = inputs: {
        packages.x86_64-linux.default = derivation {
          name = "demo"; system = "x86_64-linux"; builder = "/never";
          src = map (name: builtins.path { path = inputs.lib; inherit name; }) [ "a" "b" ];
        };
      };
    }"#
    .replace("REV", REV);
    let locked = crate::FlakeLocker::new(&root_flake, None)
        .resolve(|_: &Request<'_>| Ok(io::Cursor::new(&tarball)))
        .unwrap();
    let lock = locked.lock();
    let cache = Spooling::new();
    let inputs = fetch(&cache, lock, &tarball).unwrap();
    let root = jdix_store::source::nar_from_files([
        ("flake.lock", lock.as_bytes(), false),
        ("flake.nix", root_flake.as_bytes(), false),
    ])
    .unwrap();
    let mut closure = inputs
        .closure(&root, &sri(&root), "x86_64-linux", "default")
        .unwrap();
    // As evaluation leaves it for an input over 1 GiB.
    let exported = std::mem::take(&mut closure.generated_sources);
    assert_eq!(exported.len(), 2);
    let planned = inputs.plan_sources(&closure).unwrap();
    assert!(planned.keys().eq(exported.keys()));
    for (path, nar) in planned {
        assert!(matches!(nar, crate::sources::SourceNar::Archive(_)));
        assert!(nar.is(&exported[&path]));
    }
}

// Has files for downloads, but serves its entries only as streams.
struct Streaming(Spooling);

impl SourceCache for Streaming {
    fn open(&self, hash: &str) -> io::Result<Option<Box<dyn io::Read + '_>>> {
        self.0.open(hash)
    }
    fn store(&self, hash: &str, nar: &[u8]) -> io::Result<()> {
        self.0.store(hash, nar)
    }
    fn spool(&self) -> Option<Spool> {
        self.0.spool()
    }
    fn store_file(&self, hash: &str, nar: &File) -> io::Result<()> {
        self.0.store_file(hash, nar)
    }
}

#[test]
fn a_large_entry_that_comes_as_a_stream_is_a_miss() {
    let tarball = github_tarball(&big_flake());
    let hash = hash_of(&tarball);
    let lock = lock(&hash);
    let cache = Streaming(Spooling::new());
    let fetch = |ordinary| {
        let accept = Accept {
            ordinary,
            ..Accept::AVAILABLE
        };
        FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 64, |_| {
            Ok(io::Cursor::new(&tarball))
        })
        .unwrap()
    };
    for _ in 0..2 {
        let inputs = fetch(1 << 20);
        assert_eq!(inputs.downloads(), 1);
        assert_eq!(inputs.source("lib").unwrap().nar_hash(), hash);
    }
    let inputs = fetch(LargeSource::MAX_NAR);
    assert_eq!(inputs.downloads(), 0);
    assert_eq!(inputs.source("lib").unwrap().nar_hash(), hash);
}

#[test]
fn a_damaged_entry_of_a_large_input_is_replaced() {
    let tarball = github_tarball(&big_flake());
    let hash = hash_of(&tarball);
    let lock = lock(&hash);
    let cache = Spooling::new();
    let accept = Accept {
        ordinary: 1 << 20,
        ..Accept::AVAILABLE
    };
    let fetch = |online: bool| {
        FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 64, |_| {
            if online {
                Ok(io::Cursor::new(&tarball))
            } else {
                Err(io::ErrorKind::NotConnected.into())
            }
        })
    };
    fetch(true).unwrap();
    let path = cache.cache.path(&hash);
    let mut entry = fs::read(&path).unwrap();
    let middle = entry.len() / 2;
    entry[middle] ^= 1;
    fs::remove_file(&path).unwrap();
    fs::write(&path, &entry).unwrap();
    // It is not one that cannot be had, although nothing needs it.
    let err = fetch(false).err().unwrap();
    assert!(err.to_string().contains("damaged"), "{err}");
    assert!(fs::read(&path).unwrap() == entry);
    let inputs = fetch(true).unwrap();
    assert_eq!(inputs.downloads(), 1);
    assert_eq!(inputs.source("lib").unwrap().nar_hash(), hash);
}

// A lock of "big" and "lib", which both come from GitHub.
fn two_inputs(big: &str, lib: &str) -> String {
    let mut node = github(big, json!({}));
    for part in ["locked", "original"] {
        node[part]["repo"] = json!("big");
    }
    json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"big": "big", "lib": "lib"}},
        "big": node,
        "lib": github(lib, json!({})),
    }})
    .to_string()
}

#[test]
fn a_large_input_does_not_take_the_room_of_the_others() {
    let (big, lib) = (github_tarball(&big_flake()), github_tarball(FLAKE));
    let size = |tarball: &[u8]| {
        let (nar, _) =
            jdix_store::source::nar_from_unpinned_tarball(tarball, Default::default()).unwrap();
        (nar.archive.nar_size(), nar.archive.entries())
    };
    let ((big_size, big_entries), (lib_size, lib_entries)) = (size(&big), size(&lib));
    let lock = two_inputs(&hash_of(&big), &hash_of(&lib));
    // An input over this size is a large one.
    let ordinary = 2 * lib_size;
    let both = (big_size + lib_size, big_entries + lib_entries);
    for (nar_bytes, fits) in [(both.0, true), (both.0 - 1, false)] {
        let accept = Accept {
            nar_bytes,
            entries: both.1,
            ordinary,
            ..Accept::AVAILABLE
        };
        let cache = Spooling::new();
        for round in ["downloaded", "cached"] {
            let fetch = |accept| {
                FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 64, |request| {
                    assert_eq!(round, "downloaded");
                    let big_one = request.url.contains("/big/");
                    Ok(io::Cursor::new(if big_one { &big } else { &lib }))
                })
            };
            let inputs = fetch(accept).unwrap();
            let found = inputs.unavailable();
            // The other input is there in any case.
            assert!(!found.contains_key("lib"), "{round}: {found:?}");
            assert!(inputs.source("lib").is_ok());
            assert_eq!(inputs.source("big").is_ok(), fits, "{round}: {found:?}");
            if !fits {
                let reason = &found["big"];
                // The size of a cached one is known before it is read.
                let text = match round {
                    "downloaded" => "too much beside the other inputs",
                    _ => "exceeds the remaining byte budget",
                };
                assert!(reason.contains(text), "{reason}");
                assert!(reason.contains("for all inputs"), "{reason}");
                let warned = inputs.warnings().contains_key("big");
                assert_eq!(warned, round == "downloaded");
            }
            let strict = fetch(Accept {
                unavailable: false,
                ..accept
            });
            assert_eq!(strict.is_ok(), fits, "{round}");
        }
    }
}

/// The room beyond what may be in memory is only for inputs in files.
#[test]
fn all_inputs_may_have_more_with_temporary_files() {
    const { assert!(MAX_FILE_NAR_BYTES >= MAX_NAR_BYTES) };
    #[cfg(target_pointer_width = "64")]
    const {
        assert!(MAX_NAR_BYTES == 4 << 30 && MAX_FILE_NAR_BYTES == 6 << 30)
    };
    let trees = [
        ("a", sized_flake(9 << 18, b"")),
        ("b", sized_flake(16 << 18, b"")),
    ];
    let [a, b] = [0, 1].map(|at: usize| nar_size(&trees[at].1));
    let lock = lock_of(&trees);
    let accept = |nar_bytes, in_memory| Accept {
        nar_bytes,
        in_memory,
        ..Accept::AVAILABLE
    };
    let left_out = |cache: &dyn SourceCache, accept, files| {
        let inputs =
            FetchedSources::fetch_inner(&lock, digest(&lock), cache, accept, files, serve(&trees))
                .unwrap();
        inputs.unavailable().keys().cloned().collect::<Vec<_>>()
    };
    let none: [&str; 0] = [];
    // Each is in memory while it is read, and then in a file of the cache.
    let (all, memory) = (a + b, b);
    assert_eq!(left_out(&Spooling::new(), accept(all, memory), 64), none);
    assert_eq!(
        left_out(&Spooling::new(), accept(all - 1, memory), 64),
        ["b"]
    );
    // Without free descriptors both stay in memory.
    assert_eq!(left_out(&Spooling::new(), accept(all, all), 0), none);
    let cache = Spooling::new();
    assert_eq!(left_out(&cache, accept(all, all - 1), 0), none);
    assert_eq!(left_out(&cache, accept(all, all - 1), 64), none);
    // Without a directory for files, all of them only have what may be in memory.
    let plain = || FileCache(tempfile::tempdir().unwrap());
    assert_eq!(left_out(&plain(), accept(all, all), 64), none);
    assert_eq!(left_out(&plain(), accept(all, all - 1), 64), ["b"]);
}

/// As when the disk is full while it is unpacked.
#[test]
fn a_large_input_that_cannot_be_stored_is_left_out() {
    let (big, lib) = (github_tarball(&big_flake()), github_tarball(FLAKE));
    let fetch = |hash: &str, kind, ordinary, unavailable| {
        let mut cache = Spooling::new();
        cache.fails = Some((kind, 1 << 20));
        let lock = two_inputs(hash, &hash_of(&lib));
        let accept = Accept {
            ordinary,
            unavailable,
            ..Accept::AVAILABLE
        };
        let inputs =
            FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 64, |request| {
                let big_one = request.url.contains("/big/");
                Ok(io::Cursor::new(if big_one { &big } else { &lib }))
            });
        assert_eq!(fs::read_dir(cache.temporary.path()).unwrap().count(), 0);
        inputs
    };
    let hash = hash_of(&big);
    // The input is over the first size and under the second.
    let (small, all) = (1 << 20, LargeSource::MAX_NAR);
    for kind in [
        io::ErrorKind::StorageFull,
        io::ErrorKind::QuotaExceeded,
        io::ErrorKind::FileTooLarge,
    ] {
        let inputs = fetch(&hash, kind, small, true).unwrap();
        assert!(inputs.source("lib").is_ok());
        let reason = &inputs.unavailable()["big"];
        assert!(reason.contains("no room in /cache"), "{reason}");
        assert!(inputs.warnings().contains_key("big"));
        // An ordinary input stops the fetch, and so does one that must be there.
        for (ordinary, unavailable) in [(all, true), (small, false)] {
            let err = fetch(&hash, kind, ordinary, unavailable).err().unwrap();
            assert!(matches!(&err, BuildError::Io(err) if err.kind() == kind));
        }
    }
    let err = fetch(&hash, io::ErrorKind::PermissionDenied, small, true);
    assert!(matches!(err, Err(BuildError::Io(_))));
    // Wrong contents are never just left out.
    let wrong = hash_of(&lib);
    let err = fetch(&wrong, io::ErrorKind::StorageFull, small, true);
    assert!(err.err().unwrap().to_string().contains("mismatch"));
}

#[test]
fn a_cache_without_store_file_never_reads_a_large_input_into_memory() {
    let cache = FileCache(tempfile::tempdir().unwrap());
    let file = tempfile::tempfile().unwrap();
    file.set_len(LargeSource::MAX_NAR as u64 + 1).unwrap();
    let err = cache.store_file("sha256-", &file).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::FileTooLarge);
}

/// Neither Git nor a binary cache can use what a large input in a file may read.
#[test]
fn only_an_input_that_stays_in_a_file_holds_a_share() {
    let trees = [
        ("a", sized_flake(9 << 18, b"")),
        ("b", sized_flake(16 << 18, b"")),
    ];
    let mut lock: serde_json::Value = serde_json::from_str(&lock_of(&trees)).unwrap();
    let hash = lock["nodes"]["a"]["locked"]["narHash"].clone();
    let git = json!({"type": "git", "url": "https://example.org/a.git", "rev": REV});
    lock["nodes"]["a"]["original"] = git.clone();
    lock["nodes"]["a"]["locked"] = git;
    lock["nodes"]["a"]["locked"]["narHash"] = hash.clone();
    let lock = lock.to_string();
    let cache = Replaced {
        cache: Spooling::new(),
        hash: hash.as_str().unwrap().to_owned(),
        size: 30 << 18,
        opened: Cell::new(false),
        there: true,
    };
    let tree = &trees[0].1;
    fetch(&cache.cache, &super::lock(&cache.hash), tree).unwrap();
    let accept = Accept {
        nar_bytes: 40 << 18,
        ordinary: 10 << 18,
        ..Accept::AVAILABLE
    };
    let inputs =
        FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 64, serve(&trees))
            .unwrap();
    assert!(cache.opened.get());
    assert!(inputs.source("b").is_ok(), "{:?}", inputs.unavailable());
}

/// The tar is over the size of an ordinary input, but its NAR is not.
#[test]
fn an_ordinary_input_that_cannot_be_stored_stops_the_fetch() {
    let tarball = github_tarball(FLAKE);
    let hash = hash_of(&tarball);
    let lock = lock(&hash);
    let ordinary = nar_size(&tarball);
    let mut cache = Spooling::new();
    cache.fails = Some((io::ErrorKind::StorageFull, 0));
    let accept = Accept {
        ordinary,
        ..Accept::AVAILABLE
    };
    let err = FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 64, |_| {
        Ok(io::Cursor::new(&tarball))
    });
    assert!(matches!(err, Err(BuildError::Io(_))));
}

fn nar_size(tarball: &[u8]) -> usize {
    let limits = TarballLimits::default();
    let (nar, _) = jdix_store::source::nar_from_unpinned_tarball(tarball, limits).unwrap();
    nar.archive.nar_size()
}

/// Fetch the inputs "big" and "lib", with only `cached` in the cache.
fn fetch_with_cached(
    big: &[u8],
    lib: &[u8],
    cached: &[u8],
    accept: Accept<'_>,
) -> (FetchedSources, usize) {
    let cache = Spooling::new();
    fetch(&cache, &lock(&hash_of(cached)), cached).unwrap();
    let lock = two_inputs(&hash_of(big), &hash_of(lib));
    let inputs = FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 64, |request| {
        let big_one = request.url.contains("/big/");
        Ok(io::Cursor::new(if big_one { big } else { lib }))
    })
    .unwrap();
    let downloads = inputs.downloads();
    (inputs, downloads)
}

#[test]
fn a_large_input_in_the_cache_does_not_take_the_room_of_the_others() {
    let (big, lib) = (github_tarball(&big_flake()), github_tarball(FLAKE));
    let size = nar_size(&lib);
    let accept = Accept {
        // Too little for both once a large input has cost its share.
        nar_bytes: 2 * size + size / 2,
        ordinary: 2 * size,
        ..Accept::AVAILABLE
    };
    let (inputs, downloads) = fetch_with_cached(&big, &lib, &big, accept);
    assert!(inputs.source("lib").is_ok(), "{:?}", inputs.unavailable());
    assert!(inputs.unavailable().contains_key("big"));
    assert_eq!(downloads, 1);
}

/// Otherwise one fetch would leave out what the last one used, and the other way round.
#[test]
fn a_large_input_in_the_cache_comes_before_a_large_download() {
    let big = github_tarball(&big_flake());
    let mut other = big_flake();
    other.extend(b"# other\n");
    let other = github_tarball(&other);
    let accept = Accept {
        nar_bytes: nar_size(&big) * 3 / 2,
        ordinary: 1 << 20,
        ..Accept::AVAILABLE
    };
    for (first, second) in [(&big, &other), (&other, &big)] {
        for (cached, kept, left_out) in [(first, "big", "lib"), (second, "lib", "big")] {
            let (inputs, _) = fetch_with_cached(first, second, cached, accept);
            assert!(inputs.source(kept).is_ok(), "{:?}", inputs.unavailable());
            assert!(inputs.unavailable().contains_key(left_out));
        }
    }
}

// A tree of nearly `size` bytes that ends with `end`.
fn sized_flake(size: usize, end: &[u8]) -> Vec<u8> {
    let mut flake = FLAKE.to_vec();
    flake.extend(b"# line\n".repeat(size / 7));
    flake.extend(end);
    github_tarball(&flake)
}

// A lock with these inputs, and a transport for them.
fn lock_of(trees: &[(&str, Vec<u8>)]) -> String {
    let mut nodes = json!({"root": {"inputs": {}}});
    for (name, tree) in trees {
        let mut node = github(&hash_of(tree), json!({}));
        for part in ["locked", "original"] {
            node[part]["repo"] = json!(name);
        }
        nodes[*name] = node;
        nodes["root"]["inputs"][*name] = json!(name);
    }
    json!({"version": 7, "root": "root", "nodes": nodes}).to_string()
}

fn serve<'a>(
    trees: &'a [(&str, Vec<u8>)],
) -> impl FnMut(&Request<'_>) -> io::Result<io::Cursor<&'a [u8]>> {
    move |request| {
        let mut trees = trees.iter();
        let tree = trees.find(|(name, _)| request.url.contains(&format!("/{name}/")));
        Ok(io::Cursor::new(tree.unwrap().1.as_slice()))
    }
}

/// As above, with an ordinary input that takes the room that both would need.
#[test]
fn a_large_download_does_not_replace_a_cached_input_beside_an_ordinary_one() {
    let size = 16 << 18;
    let trees = [
        ("a", sized_flake(size, b"")),
        ("b", sized_flake(size, b"#\n")),
        ("s", sized_flake(9 << 18, b"")),
    ];
    let lock = lock_of(&trees);
    let accept = Accept {
        nar_bytes: 40 << 18,
        ordinary: 10 << 18,
        ..Accept::AVAILABLE
    };
    // The first fetch stores both, so then the order in the lock decides.
    for (cached, kept) in [(0, ["a", "a"]), (1, ["b", "a"])] {
        let cache = Spooling::new();
        let tree = &trees[cached].1;
        fetch(&cache, &super::lock(&hash_of(tree)), tree).unwrap();
        for kept in kept {
            let send = serve(&trees);
            let inputs =
                FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 64, send)
                    .unwrap();
            let found = inputs.labels().collect::<Vec<_>>();
            assert_eq!(found, [kept, "s"], "{:?}", inputs.unavailable());
        }
    }
}

/// As when it was refused for its size.
#[test]
fn a_large_input_that_cannot_be_stored_costs_what_an_ordinary_one_can() {
    let trees = [
        ("a", sized_flake(30 << 18, b"")),
        ("s", sized_flake(9 << 18, b"")),
    ];
    let lock = lock_of(&trees);
    let mut cache = Spooling::new();
    cache.fails = Some((io::ErrorKind::StorageFull, 10 << 18));
    let accept = Accept {
        nar_bytes: 32 << 18,
        ordinary: 22 << 18,
        ..Accept::AVAILABLE
    };
    let inputs =
        FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 64, serve(&trees))
            .unwrap();
    let found = inputs.unavailable();
    assert!(found["a"].contains("no room in /cache"), "{found:?}");
    assert!(inputs.source("s").is_ok(), "{found:?}");
}

/// A cache in which one entry looks large until it is opened for the second time.
struct Replaced {
    cache: Spooling,
    hash: String,
    size: u64,
    opened: Cell<bool>,
    // What the second time finds: the right entry, or none.
    there: bool,
}

impl SourceCache for Replaced {
    fn open(&self, hash: &str) -> io::Result<Option<Box<dyn io::Read + '_>>> {
        self.cache.open(hash)
    }

    fn store(&self, hash: &str, nar: &[u8]) -> io::Result<()> {
        self.cache.store(hash, nar)
    }

    fn open_file(&self, hash: &str) -> io::Result<Option<File>> {
        if hash != self.hash || (self.opened.get() && self.there) {
            return self.cache.open_file(hash);
        }
        if self.opened.replace(true) {
            return Ok(None);
        }
        let file = tempfile::tempfile()?;
        file.set_len(self.size)?;
        Ok(Some(file))
    }

    fn spool(&self) -> Option<Spool> {
        self.cache.spool()
    }

    fn store_file(&self, hash: &str, nar: &File) -> io::Result<()> {
        self.cache.store_file(hash, nar)
    }
}

/// An ordinary input must not get the room that a large one has reserved.
#[test]
fn an_entry_that_is_replaced_after_the_order_is_set_has_its_own_limits() {
    let trees = [
        ("a", sized_flake(15 << 18, b"")),
        ("s", sized_flake(9 << 18, b"")),
        ("t", sized_flake(9 << 18, b"#\n")),
    ];
    let lock = lock_of(&trees);
    let accept = Accept {
        nar_bytes: 26 << 18,
        ordinary: 10 << 18,
        ..Accept::AVAILABLE
    };
    for there in [true, false] {
        let cache = Replaced {
            cache: Spooling::new(),
            hash: hash_of(&trees[1].1),
            size: (10 << 18) + 1,
            opened: Cell::new(false),
            there,
        };
        if there {
            fetch(&cache.cache, &super::lock(&cache.hash), &trees[1].1).unwrap();
        }
        let send = serve(&trees);
        let inputs =
            FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 64, send).unwrap();
        assert!(cache.opened.get());
        assert!(inputs.source("t").is_ok());
        let reason = &inputs.unavailable()["s"];
        assert!(reason.contains("for all inputs"), "{reason}");
        // Its limits refuse it, and not only the check at the end.
        assert!(!reason.contains("too much beside"), "{reason}");
        let used: usize = inputs.nars.iter().map(PinnedArchive::nar_size).sum();
        assert!(used <= accept.nar_bytes);
    }
}

#[test]
fn an_archive_too_large_for_memory_is_not_released() {
    use crate::sources::fetch::release_up_to;
    let tarball = github_tarball(&big_flake());
    let cache = Spooling::new();
    let mut inputs = fetch(&cache, &lock(&hash_of(&tarball)), &tarball).unwrap();
    let archive = &mut inputs.nars[0];
    let size = archive.nar_size();
    for (most, released) in [(size - 1, false), (size, true)] {
        release_up_to(archive, most).unwrap();
        assert_eq!(archive.is_resident(), released);
    }
}

#[test]
fn an_entry_too_large_for_memory_stays_a_file() {
    use crate::sources::fetch::cache::{Cached, open};
    let cache = Spooling::new();
    for (size, stays) in [
        (LargeSource::MAX_NAR as u64, false),
        (LargeSource::MAX_NAR as u64 + 1, true),
    ] {
        let file = File::create(cache.cache.path("big")).unwrap();
        file.set_len(size).unwrap();
        let entry = open(&cache, "big", false, usize::MAX).unwrap().unwrap();
        assert_eq!(matches!(entry, Cached::File(_)), stays);
    }
}

struct Broken;

impl io::Read for Broken {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("connection lost"))
    }
}

#[test]
fn a_transfer_that_breaks_off_leaves_nothing_and_is_the_error() {
    let tarball = github_tarball(&big_flake());
    let lock = lock(&hash_of(&tarball));
    // The unpacker has seen something invalid before the connection breaks.
    let mut invalid = tarball.clone();
    invalid.truncate(tarball.len() / 2);
    invalid.extend([0xff; 4096]);
    for sent in [&tarball[..], &tarball[..tarball.len() / 2], &invalid, b""] {
        let cache = Spooling::new();
        let err = FetchedSources::fetch_cached(&lock, digest(&lock), &cache, |_| {
            Ok(io::Read::chain(io::Cursor::new(sent), Broken))
        })
        .err()
        .unwrap();
        assert!(
            matches!(&err, BuildError::Fetch { source, .. } if source.to_string() == "connection lost"),
            "{err}"
        );
        assert_eq!(cache.entries(), 0);
        assert_eq!(fs::read_dir(cache.temporary.path()).unwrap().count(), 0);
    }
}

const UNIT: usize = 1 << 18;

// A tree of about this many [UNIT]s. A transfer needs about half as many bytes for it.
fn text_flake(name: &str, units: usize) -> Vec<u8> {
    use sha2::Digest;
    let mut flake = FLAKE.to_vec();
    for line in 0..units * UNIT / 67 {
        let digest = sha2::Sha256::digest(format!("{name}{line}"));
        flake.extend(format!("# {}\n", hex::encode(digest)).as_bytes());
    }
    github_tarball(&flake)
}

// Fetch these trees. The connection breaks at the end of each but the last.
fn fetch_broken(
    cache: &Spooling,
    trees: &[(&str, Vec<u8>)],
    nar_bytes: usize,
    ordinary: usize,
) -> FetchedSources {
    let lock = lock_of(trees);
    let last = trees.last().unwrap().0;
    let accept = Accept {
        nar_bytes,
        ordinary,
        ..Accept::AVAILABLE
    };
    let mut serve = serve(trees);
    let inputs = FetchedSources::fetch_inner(&lock, digest(&lock), cache, accept, 64, |request| {
        let tree = serve(request)?;
        let whole = tree.get_ref().len() as u64;
        let most = whole + u64::from(!request.url.contains(&format!("/{last}/")));
        Ok(io::Read::take(io::Read::chain(tree, Broken), most))
    })
    .unwrap();
    for (name, _) in &trees[..trees.len() - 1] {
        let reason = &inputs.unavailable()[*name];
        assert!(reason.contains("connection lost"), "{reason}");
    }
    inputs
}

#[test]
fn what_broken_transfers_unpacked_counts_for_all_inputs() {
    let trees = ["a", "b", "c", "d"].map(|name| (name, text_flake(name, 10)));
    assert!(trees.iter().all(|(_, tree)| tree.len() < 6 * UNIT));
    // Three break off after about 10 units each, and the last one needs 10.
    for (units, fits) in [(44, true), (35, false)] {
        let cache = Spooling::new();
        let inputs = fetch_broken(&cache, &trees, units * UNIT, units * UNIT);
        assert_eq!(inputs.source("d").is_ok(), fits);
        assert_eq!(cache.entries(), usize::from(fits));
        if !fits {
            let reason = &inputs.unavailable()["d"];
            // Trying again can help.
            for part in ["for all inputs", "\"c\" broke off", "trying again can help"] {
                assert!(reason.contains(part), "{reason}");
            }
        }
    }
}

#[test]
fn a_broken_transfer_costs_at_most_what_an_ordinary_input_can() {
    // Of these 32 units, a broken input of 30 leaves 10 if it is charged 22.
    let trees = [("a", text_flake("a", 30)), ("s", text_flake("s", 9))];
    let inputs = fetch_broken(&Spooling::new(), &trees, 32 * UNIT, 22 * UNIT);
    assert!(inputs.source("s").is_ok(), "{:?}", inputs.unavailable());
    // It is charged that much.
    let trees = [("a", text_flake("a", 30)), ("s", text_flake("s", 11))];
    let inputs = fetch_broken(&Spooling::new(), &trees, 32 * UNIT, 22 * UNIT);
    assert!(inputs.source("s").is_err());
}

// Six inputs, of which two may be in memory and one more file may be open or none.
#[test]
fn no_more_is_in_memory_than_allowed_at_any_time() {
    let names = ["a", "b", "c", "d", "e", "f"];
    let trees: Vec<_> = (0..names.len())
        .map(|i| (names[i], sized_flake((100 + 7 * i) << 10, b"")))
        .collect();
    let sizes: Vec<_> = trees.iter().map(|(_, tree)| nar_size(tree)).collect();
    let (all, two) = (sizes.iter().sum(), 2 * sizes[5]);
    let lock = lock_of(&trees);
    // The inputs are ordinary ones, or large by their entries.
    for ordinary_entries in [1000, 1] {
        for (files, cached) in [(0, false), (0, true), (1, false), (1, true), (64, true)] {
            let cache = Spooling::new();
            let fetch = |accept, files| {
                FetchedSources::fetch_inner(
                    &lock,
                    digest(&lock),
                    &cache,
                    accept,
                    files,
                    serve(&trees),
                )
                .unwrap()
            };
            if cached {
                fetch(Accept::AVAILABLE, 64);
            }
            peak::take();
            let accept = Accept {
                nar_bytes: all,
                in_memory: two,
                ordinary_entries,
                ..Accept::AVAILABLE
            };
            let inputs = fetch(accept, files);
            let peak = peak::take();
            let what = format!("{ordinary_entries} {files} {cached}: {peak:?}");
            assert!(peak.limited <= two, "{what}");
            assert!(peak.all <= two + sizes[5], "{what}");
            // The others stay in files.
            assert!(
                inputs.unavailable().is_empty(),
                "{:?}",
                inputs.unavailable()
            );
        }
    }
}

fn file_nar(contents: &[u8]) -> Vec<u8> {
    let mut nar = Vec::new();
    for token in [
        b"nix-archive-1".as_slice(),
        b"(",
        b"type",
        b"regular",
        b"contents",
        contents,
        b")",
    ] {
        nar.extend((token.len() as u64).to_le_bytes());
        nar.extend(token);
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
    nar
}

// A file input is always in memory, so the limit for that is the one to name.
#[test]
fn an_error_names_the_limit_that_was_reached() {
    let contents = vec![b'x'; 3 << 19];
    let nar = file_nar(&contents);
    let mut nodes = json!({ "root": { "inputs": { "a": "a", "b": "b" } } });
    for name in ["a", "b"] {
        let original = json!({ "type": "file", "url": format!("https://example.org/{name}") });
        nodes[name] = json!({ "flake": false, "original": original, "locked": original });
        nodes[name]["locked"]["narHash"] = sri(&nar).into();
    }
    let lock = json!({ "version": 7, "root": "root", "nodes": nodes }).to_string();
    let reason = |nar_bytes, in_memory| {
        let accept = Accept {
            nar_bytes,
            in_memory,
            ..Accept::AVAILABLE
        };
        let cache = Spooling::new();
        let inputs = FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 0, |_| {
            Ok(io::Cursor::new(&contents))
        })
        .unwrap();
        inputs.unavailable().values().next().cloned()
    };
    assert_eq!(reason(8 << 20, 8 << 20), None);
    let memory = reason(8 << 20, 1 << 20).unwrap();
    assert!(
        memory.contains(", 1 MiB and 2,000,000 entries for all inputs"),
        "{memory}"
    );
    let all = reason(1 << 20, 8 << 20).unwrap();
    assert!(all.contains(", 1 MiB and"), "{all}");
}

// An input is only counted in memory once others had to go there to free descriptors.
#[test]
fn an_error_names_the_memory_that_others_took_for_descriptors() {
    let contents = vec![b'x'; 1 << 20];
    let tree = [("a", sized_flake(3 << 19, b""))];
    let nar = file_nar(&contents);
    let mut lock: serde_json::Value = serde_json::from_str(&lock_of(&tree)).unwrap();
    let original = json!({ "type": "file", "url": "https://example.org/b" });
    lock["nodes"]["b"] = json!({ "flake": false, "original": original, "locked": original });
    lock["nodes"]["b"]["locked"]["narHash"] = sri(&nar).into();
    lock["nodes"]["root"]["inputs"]["b"] = "b".into();
    let lock = lock.to_string();
    let accept = Accept {
        // Less is left of this than of the memory, until the cached one goes there.
        nar_bytes: 3 << 20,
        in_memory: 2 << 20,
        ..Accept::AVAILABLE
    };
    let left_out = |headroom| {
        let cache = Spooling::new();
        // A cached input comes first.
        let cached = lock_of(&tree);
        FetchedSources::fetch_available(&cached, digest(&cached), &cache, serve(&tree)).unwrap();
        HEADROOM.set(Some(headroom));
        let inputs = FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 64, |_| {
            Ok(io::Cursor::new(&contents))
        });
        HEADROOM.set(None);
        inputs.unwrap().unavailable().clone()
    };
    assert!(left_out(Some(1000)).is_empty());
    let reasons = left_out(Some(0));
    assert_eq!(reasons.keys().collect::<Vec<_>>(), ["b"]);
    assert!(
        reasons["b"].contains(", 2 MiB and 2,000,000 entries for all inputs"),
        "{reasons:?}"
    );
}

// Without a free descriptor, a cached input is read into memory although it could be
// in a file.
#[test]
fn an_error_names_the_limit_for_a_cached_input_that_no_file_may_be_open_for() {
    let trees = ["a", "b"].map(|name| (name, sized_flake(4 << 20, name.as_bytes())));
    let lock = lock_of(&trees);
    let cache = Spooling::new();
    FetchedSources::fetch_available(&lock, digest(&lock), &cache, serve(&trees)).unwrap();
    // What is left beside the first one is 1 MiB in memory, or 1 MiB in all and more in
    // memory, which is not enough either.
    for (nar_bytes, in_memory, named) in [(16, 5, 5), (5, 6, 5), (6, 5, 5), (5, 5, 5), (6, 7, 6)] {
        let accept = Accept {
            nar_bytes: nar_bytes << 20,
            in_memory: in_memory << 20,
            ..Accept::AVAILABLE
        };
        HEADROOM.set(Some(None));
        let inputs = FetchedSources::fetch_inner(
            &lock,
            digest(&lock),
            &cache,
            accept,
            0,
            |request| -> io::Result<io::Empty> { panic!("requested {}", request.url) },
        );
        HEADROOM.set(None);
        let inputs = inputs.unwrap();
        let reasons = inputs.unavailable();
        assert_eq!(reasons.len(), 1, "{nar_bytes} {in_memory}: {reasons:?}");
        for reason in reasons.values() {
            let limit = format!(", {named} MiB and 2,000,000 entries for all inputs");
            assert!(reason.contains(&limit), "{nar_bytes} {in_memory}: {reason}");
        }
    }
}

#[test]
fn an_unlimited_number_of_descriptors_is_enough() {
    use crate::sources::fetch::free_descriptors;
    assert_eq!(free_descriptors(Some(256), 40), 216);
    assert_eq!(free_descriptors(Some(16), 40), 0);
    assert!(free_descriptors(None, 40) > 1 << 30);
}

#[test]
fn no_more_files_are_open_than_usual_if_their_number_is_unknown() {
    // Large enough for a file of their own while they are downloaded.
    let trees = ["a", "b", "c", "d"].map(|name| (name, sized_flake(9 << 20, name.as_bytes())));
    let lock = lock_of(&trees);
    let size = nar_size(&trees[0].1);
    let accept = Accept {
        nar_bytes: 5 * size,
        in_memory: size,
        ..Accept::AVAILABLE
    };
    for cached in [false, true] {
        let cache = Spooling::new();
        if cached {
            FetchedSources::fetch_available(&lock, digest(&lock), &cache, serve(&trees)).unwrap();
        }
        for (headroom, open, left_out) in [(Some(1000), 3, 0), (None, 1, 2), (Some(16), 1, 2)] {
            let empty = Spooling::new();
            let cache = if cached { &cache } else { &empty };
            HEADROOM.set(Some(headroom));
            let inputs =
                FetchedSources::fetch_inner(&lock, digest(&lock), cache, accept, 1, |request| {
                    assert!(!cached, "a cached input is requested");
                    serve(&trees)(request)
                });
            HEADROOM.set(None);
            let inputs = inputs.unwrap();
            let files = inputs.nars.iter().filter(|nar| !nar.is_resident()).count();
            let reasons = inputs.unavailable();
            assert_eq!(
                (files, reasons.len()),
                (open, left_out),
                "{cached} {headroom:?}: {reasons:?}"
            );
            for reason in reasons.values() {
                assert!(reason.contains("(limits: "), "{reason}");
            }
        }
    }
}

#[test]
fn random_locks_keep_to_the_memory_limit() {
    let names = ["a", "b", "c", "d", "e", "f", "g"];
    let mut state = std::env::var("SEED").map_or(1u64, |seed| seed.parse().unwrap());
    let mut random = |below: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % below as u64) as usize
    };
    let runs = std::env::var("RUNS").map_or(100, |runs| runs.parse().unwrap());
    for run in 0..runs {
        let trees: Vec<_> = names[..2 + random(6)]
            .iter()
            .map(|name| (*name, sized_flake((5 + random(60)) << 10, name.as_bytes())))
            .collect();
        let sizes: Vec<_> = trees.iter().map(|(_, tree)| nar_size(tree)).collect();
        let sum: usize = sizes.iter().sum();
        let in_memory = sum / 4 + random(sum);
        let ordinary_entries = [1, 1000][random(2)];
        let ordinary = [LargeSource::MAX_NAR, 40 << 10][random(2)];
        let files = [0, 1, 2, 64][random(4)];
        let cached: Vec<_> = trees.iter().filter(|_| random(2) == 0).cloned().collect();
        let fetch = |nar_bytes| {
            let cache = Spooling::new();
            if !cached.is_empty() {
                let lock = lock_of(&cached);
                let send = serve(&cached);
                FetchedSources::fetch_available(&lock, digest(&lock), &cache, send).unwrap();
            }
            peak::take();
            let accept = Accept {
                nar_bytes,
                in_memory,
                ordinary_entries,
                ordinary,
                ..Accept::AVAILABLE
            };
            let lock = lock_of(&trees);
            let inputs = FetchedSources::fetch_inner(
                &lock,
                digest(&lock),
                &cache,
                accept,
                files,
                serve(&trees),
            )
            .unwrap();
            (inputs.unavailable().len(), peak::take())
        };
        let (before, now) = (fetch(in_memory), fetch(in_memory * 3 / 2));
        let what = format!(
            "run {run}: {sizes:?}, {in_memory} in memory, {files} files, {ordinary_entries} \
             entries, {ordinary} bytes, {} cached: {before:?} {now:?}",
            cached.len()
        );
        assert!(now.1.limited <= in_memory, "{what}");
        // One download more, which is small if it is in memory.
        let one = sizes.iter().max().unwrap();
        assert!(now.1.all <= in_memory + one, "{what}");
        assert!(before.0 > 0 || now.0 == 0, "{what}");
    }
}
