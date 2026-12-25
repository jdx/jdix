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
    // Why no file can be stored.
    fails: Option<io::ErrorKind>,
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
        if let Some(kind) = self.fails {
            return Err(io::Error::new(kind, "no room in /cache"));
        }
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
    use std::os::unix::fs::DirBuilderExt;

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
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let install = |name: &str, nar: SourceNar<'_>| {
        let store = base.join(name);
        fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
        nar.install(&store, path).unwrap()
    };
    let (streamed, expected) = (install("streamed", *nar), install("bytes", loaded));
    assert_eq!(streamed.nar_hash, expected.nar_hash);
    assert!(fs::read(streamed.path.join("flake.nix")).unwrap() == flake);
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
                assert!(
                    reason.contains("too much beside the other inputs"),
                    "{reason}"
                );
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

/// As when the disk is full while it is unpacked.
#[test]
fn a_large_input_that_cannot_be_stored_is_left_out() {
    let (big, lib) = (github_tarball(&big_flake()), github_tarball(FLAKE));
    let fetch = |hash: &str, kind, ordinary, unavailable| {
        let mut cache = Spooling::new();
        cache.fails = Some(kind);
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
    for kind in [io::ErrorKind::StorageFull, io::ErrorKind::QuotaExceeded] {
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
fn an_entry_too_large_for_memory_stays_a_file() {
    use crate::sources::fetch::cache::{Cached, open};
    let cache = Spooling::new();
    for (size, stays) in [
        (LargeSource::MAX_NAR as u64, false),
        (LargeSource::MAX_NAR as u64 + 1, true),
    ] {
        let file = File::create(cache.cache.path("big")).unwrap();
        file.set_len(size).unwrap();
        let entry = open(&cache, "big", false, false).unwrap().unwrap();
        assert_eq!(matches!(entry, Cached::File(_)), stays);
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
        struct Broken;
        impl io::Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("connection lost"))
            }
        }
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
