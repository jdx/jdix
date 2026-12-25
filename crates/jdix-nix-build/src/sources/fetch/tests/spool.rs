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

/// As above, with an ordinary input that takes the room that both would need.
#[test]
fn a_large_download_does_not_replace_a_cached_input_beside_an_ordinary_one() {
    let flake = |size: usize, end: &[u8]| {
        let mut flake = FLAKE.to_vec();
        flake.extend(b"# line\n".repeat(size / 7));
        flake.extend(end);
        github_tarball(&flake)
    };
    let size = 16 << 18;
    let trees = [flake(size, b""), flake(size, b"#\n"), flake(9 << 18, b"")];
    let names = ["a", "b", "s"];
    let nodes = names.map(|name| {
        let at = names.iter().position(|other| *other == name).unwrap();
        let mut node = github(&hash_of(&trees[at]), json!({}));
        for part in ["locked", "original"] {
            node[part]["repo"] = json!(name);
        }
        node
    });
    let lock = json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"a": "a", "b": "b", "s": "s"}},
        "a": nodes[0], "b": nodes[1], "s": nodes[2],
    }})
    .to_string();
    let accept = Accept {
        nar_bytes: 40 << 18,
        ordinary: 10 << 18,
        ..Accept::AVAILABLE
    };
    // The first fetch stores both, so then the order in the lock decides.
    for (cached, kept) in [(0, ["a", "a"]), (1, ["b", "a"])] {
        let cache = Spooling::new();
        let tree = &trees[cached];
        fetch(&cache, &super::lock(&hash_of(tree)), tree).unwrap();
        for kept in kept {
            let inputs =
                FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 64, |request| {
                    let at = names
                        .iter()
                        .position(|name| request.url.contains(&format!("/{name}/")));
                    Ok(io::Cursor::new(&trees[at.unwrap()]))
                })
                .unwrap();
            let found = inputs.labels().collect::<Vec<_>>();
            assert_eq!(found, [kept, "s"], "{:?}", inputs.unavailable());
        }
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
