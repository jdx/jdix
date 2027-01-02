mod gc;
mod replay;

use super::*;
use base64::prelude::*;
use ed25519_dalek::{Signer, SigningKey};
use std::os::unix::fs::symlink;
use std::sync::{Arc, Barrier};

mod compression;
mod fingerprint;
mod link_times;
mod links;
#[cfg(target_os = "linux")]
mod syncs;

const NAME: &str = "00000000000000000000000000000000-example";
const ROOT: &str = "/nix/store/00000000000000000000000000000000-example";

// Generate independent test inputs, including the signature, without Nix or a network.
fn nar(tokens: &[&str]) -> Vec<u8> {
    let mut bytes = vec![];
    for token in std::iter::once(&"nix-archive-1").chain(tokens) {
        bytes.extend((token.len() as u64).to_le_bytes());
        bytes.extend(token.as_bytes());
        bytes.resize(bytes.len().next_multiple_of(8), 0);
    }
    bytes
}

fn tree(name: &str, target: &str) -> Vec<u8> {
    nar(&[
        "(",
        "type",
        "directory",
        "entry",
        "(",
        "name",
        name,
        "node",
        "(",
        "type",
        "regular",
        "executable",
        "",
        "contents",
        "data",
        ")",
        ")",
        "entry",
        "(",
        "name",
        "link",
        "node",
        "(",
        "type",
        "symlink",
        "target",
        target,
        ")",
        ")",
        ")",
    ])
}

struct Cache {
    client: Client,
    info: String,
    file: Vec<u8>,
}

impl Cache {
    fn new(signed: &[u8], payload: &[u8]) -> Self {
        Self::signed(ROOT, "", signed, payload)
    }

    fn signed(path: &str, reference: &str, signed: &[u8], payload: &[u8]) -> Self {
        Self::signed_by(path, reference, signed, payload, 7)
    }

    fn signed_by(path: &str, reference: &str, signed: &[u8], payload: &[u8], seed: u8) -> Self {
        let signer = SigningKey::from_bytes(&[seed; 32]);
        let public = BASE64_STANDARD.encode(signer.verifying_key().as_bytes());
        let client = Client::new(&format!("test:{public}")).unwrap();
        let file = zstd::encode_all(payload, 1).unwrap();
        let file_hash = nix_hash(&Sha256::digest(&file).into());
        let size = signed.len();
        let hash = nix_hash(&Sha256::digest(signed).into());
        let signature = signer.sign(format!("1;{path};{hash};{size};{reference}").as_bytes());
        let sig = BASE64_STANDARD.encode(signature.to_bytes());
        let info = format!(
            "StorePath: {path}\nReferences: {name}\nNarHash: {hash}\nNarSize: {size}\n\
            FileSize: {}\nFileHash: {file_hash}\nCompression: zstd\n\
            URL: nar/{}.nar.zst\nSig: test:{sig}\n",
            file.len(),
            &hash[7..],
            name = reference.trim_start_matches(PREFIX)
        );
        Self { client, info, file }
    }

    /// As from a cache that doesn't state the hash and size of the transfer.
    fn without_file_fields(mut self) -> Self {
        let lines = self.info.lines().filter(|line| !line.starts_with("File"));
        self.info = lines.map(|line| format!("{line}\n")).collect();
        self
    }

    fn fetch(&self, key: &str) -> &[u8] {
        if key.starts_with("nar/") {
            &self.file
        } else {
            self.info.as_bytes()
        }
    }

    fn install(&self, store: &Path) -> Result<Vec<Installed>, Error> {
        self.client.install(ROOT, store, |key| Ok(self.fetch(key)))
    }
}

#[test]
fn a_tree_check_refuses_an_object_before_it_is_published() {
    let bytes = tree("bin", "bin");
    let cache = Cache::new(&bytes, &bytes);
    let refusing = cache.client.clone().with_tree_check(|path, tree| {
        assert_eq!(path, ROOT);
        assert!(tree.is_dir(), "{}", tree.display());
        Err(io::Error::other("refused here"))
    });
    let install = |client: &Client, store: &Path, concurrent: bool| {
        let fetch = |key: &str| Ok(cache.fetch(key));
        let mut verified = VerifiedObjects::default();
        let check = |_: &[crate::CachedObject]| Ok::<_, Error>(());
        match concurrent {
            true => client.install_verbatim_many_checked_after_concurrent(
                &[ROOT],
                store,
                &mut verified,
                4,
                fetch,
                check,
            ),
            false => client.install_verbatim_many_checked_after(
                &[ROOT],
                store,
                &mut verified,
                fetch,
                check,
            ),
        }
    };
    for concurrent in [false, true] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let error = install(&refusing, &store, concurrent).unwrap_err();
        assert!(
            matches!(&error, Error::Store { path, source }
                if path == ROOT && source.to_string() == "refused here"),
            "{error}"
        );
        assert!(!store.join(&ROOT[PREFIX.len()..]).exists());
        let stages = fs::read_dir(&store).unwrap();
        assert_eq!(
            stages
                .filter(|e| is_stage_name(&e.as_ref().unwrap().file_name()))
                .count(),
            0
        );
        // One that is there already is not checked.
        install(&cache.client, &store, concurrent).unwrap();
        install(&refusing, &store, concurrent).unwrap();
        // A replacement is, and the old one stays.
        let path = store.join(&ROOT[PREFIX.len()..]);
        let before = path.symlink_metadata().unwrap().ino();
        let error = refusing.replace_damaged(&store, ROOT, |key| Ok(cache.fetch(key)));
        assert!(error.unwrap_err().to_string().contains("refused here"));
        assert_eq!(path.symlink_metadata().unwrap().ino(), before);
        // A second check doesn't replace the first.
        let both = refusing.clone().with_tree_check(|_, _| Ok(()));
        let other = temp.path().join("other");
        assert!(install(&both, &other, concurrent).is_err());
    }
}

/// Concurrent installs check each object, with its own path and tree, before any object
/// that needs it is published.
#[test]
fn a_tree_check_sees_every_object_of_a_concurrent_install() {
    const DEP: &str = "/nix/store/11111111111111111111111111111111-dependency";
    let root = tree("bin", "bin");
    let dep = nar(&["(", "type", "regular", "contents", "dependency", ")"]);
    let root = Cache::signed(ROOT, DEP, &root, &root);
    let dep = Cache::signed(DEP, "", &dep, &dep);
    let fetch = |key: &str| {
        let is_root = root.info.contains(&format!("URL: {key}\n")) || key.starts_with("000");
        Ok(if is_root { &root } else { &dep }.fetch(key))
    };
    for refused in [None, Some(ROOT), Some(DEP)] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let seen = Arc::new(Mutex::new(Vec::new()));
        // Both are checked at the same time, unless the second waits in vain.
        let (log, both) = (seen.clone(), Arc::new(Barrier::new(2)));
        let client = root.client.clone().with_tree_check(move |path, tree| {
            both.wait();
            let right = match path {
                ROOT => fs::read(tree.join("bin"))? == b"data",
                _ => fs::read(tree)? == b"dependency",
            };
            assert!(right, "{path}");
            let thread = std::thread::current().id();
            log.lock().unwrap().push((path.to_owned(), thread));
            match refused == Some(path) {
                true => Err(io::Error::other("refused here")),
                false => Ok(()),
            }
        });
        let result = client.install_verbatim_many_checked_after_concurrent(
            &[ROOT],
            &store,
            &mut VerifiedObjects::default(),
            4,
            fetch,
            |_| Ok::<_, Error>(()),
        );
        let mut seen = std::mem::take(&mut *seen.lock().unwrap());
        seen.sort_by(|a, b| a.0.cmp(&b.0));
        let paths: Vec<_> = seen.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(paths, [ROOT, DEP]);
        assert_ne!(seen[0].1, seen[1].1);
        let there = |path: &str| store.join(&path[PREFIX.len()..]).exists();
        match refused {
            None => {
                assert_eq!(result.unwrap().len(), 2);
                assert!(there(ROOT) && there(DEP));
            }
            Some(refused) => {
                let error = result.unwrap_err();
                assert!(
                    matches!(&error, Error::Store { path, source }
                        if path == refused && source.to_string() == "refused here"),
                    "{error}"
                );
                assert!(!there(ROOT) && !there(refused));
            }
        }
    }
}

#[test]
fn a_narinfo_is_compared_with_the_object_that_is_there() {
    const KEY: &str = "00000000000000000000000000000000.narinfo";
    let (bytes, other) = (tree("bin", "bin"), tree("bin", "other"));
    let cache = Cache::new(&bytes, &bytes);
    let another = Cache::new(&other, &other);
    let stranger = Cache::signed_by(ROOT, "", &bytes, &bytes, 8);
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().canonicalize().unwrap().join("store");
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    let check = |cache: &Cache, client: &Client| Present(&store).narinfo(client, KEY, &cache.info);
    let missing = check(&cache, &cache.client).unwrap_err();
    assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    let fetch = |key: &str| Ok(cache.fetch(key));
    cache.client.install_verbatim(ROOT, &store, fetch).unwrap();
    let path = store.join(NAME);
    // With what the install recorded, and without.
    for forget in [false, true] {
        if forget {
            forget_verbatim_fingerprints(&store).unwrap();
        }
        assert_eq!(check(&cache, &cache.client).unwrap(), path);
        assert!(check(&another, &cache.client).is_err());
        assert!(check(&stranger, &cache.client).is_err());
        assert!(check(&stranger, &stranger.client).is_ok());
    }
}

#[test]
fn mixed_cache_install_keeps_each_archive_on_its_signing_origin() {
    const ROOT_INFO: &str = "00000000000000000000000000000000.narinfo";
    const DEP_INFO: &str = "11111111111111111111111111111111.narinfo";
    const DEP: &str = "/nix/store/11111111111111111111111111111111-dependency";
    const ARCHIVE: &str = "nar/0000000000000000000000000000000000000000000000000000.nar.zst";
    let root = tree("bin", "bin");
    let dep = nar(&["(", "type", "regular", "contents", "dependency", ")"]);
    let mut first = Cache::signed(ROOT, DEP, &root, &root);
    let mut second = Cache::signed_by(DEP, "", &dep, &dep, 8);
    for cache in [&mut first, &mut second] {
        let previous = cache
            .info
            .lines()
            .find_map(|line| line.strip_prefix("URL: "))
            .unwrap();
        cache.info = cache.info.replace(previous, ARCHIVE);
    }
    let mut primary = |key: &str| match key {
        ROOT_INFO | ARCHIVE => Ok(first.fetch(key)),
        DEP_INFO => Err(io::ErrorKind::NotFound.into()),
        _ => panic!("unexpected primary cache request {key}"),
    };
    let mut fallback = |key: &str| match key {
        DEP_INFO | ARCHIVE => Ok(second.fetch(key)),
        _ => panic!("unexpected fallback cache request {key}"),
    };
    let mut caches = [
        CacheSource::new(&first.client, &mut primary),
        CacheSource::new(&second.client, &mut fallback),
    ];
    let metadata = Client::resolve_from_caches(ROOT, &mut caches).unwrap();
    assert_eq!(
        metadata
            .iter()
            .map(|entry| entry.cache_index)
            .collect::<Vec<_>>(),
        [0, 1]
    );

    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let (installed, events) = jdix_core::progress::Recorder::record(|| {
        Client::install_verbatim_from_caches(ROOT, &store, &mut caches)
    });
    let installed = installed.unwrap().unwrap();
    assert_eq!(installed.len(), 2);
    // Dependencies install first, each counted once.
    use jdix_core::progress::{Event, Outcome, outcomes};
    let progress: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Message { message, .. } => Some(message.clone()),
            Event::Advance { by, .. } => Some(format!("+{by}")),
            _ => None,
        })
        .collect();
    assert_eq!(progress, [DEP, "+1", ROOT, "+1"]);
    assert_eq!(
        outcomes(&events),
        [
            ("looking up store paths".to_owned(), Outcome::Done),
            ("installing store paths".to_owned(), Outcome::Done),
        ]
    );
    assert_eq!(fs::read(installed[0].path.join("bin")).unwrap(), b"data");
    assert_eq!(fs::read(&installed[1].path).unwrap(), b"dependency");
}

#[test]
fn a_cache_cannot_use_another_cache_key_for_its_response() {
    let bytes = tree("bin", "bin");
    let first = Cache::new(&bytes, &bytes);
    let second = Cache::signed_by(ROOT, "", &bytes, &bytes, 8);
    let mut wrong_origin = |_: &str| Ok(second.info.as_bytes());
    let mut unused =
        |_: &str| -> io::Result<&[u8]> { panic!("an invalid signature must stop lookup") };
    let result = Client::resolve_from_caches(
        ROOT,
        &mut [
            CacheSource::new(&first.client, &mut wrong_origin),
            CacheSource::new(&second.client, &mut unused),
        ],
    );
    assert!(matches!(
        result,
        Err(Error::Metadata {
            reason: "no valid trusted signature",
            ..
        })
    ));
}

#[test]
fn source_mtimes_are_normalized_and_verified_on_reuse() {
    use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, UTIME_OMIT, utimensat};

    let tmp = crate::temp::tempdir().unwrap();
    let store = tmp.path().canonicalize().unwrap().join("store");
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    let source = tree("bin", "bin");
    let identity = crate::identity::nar("source", Sha256::digest(&source).into(), &[]).unwrap();
    let installed = install_source(&store, &identity, &source).unwrap();
    let file = installed.path.join("bin");
    let link = installed.path.join("link");
    for path in [&installed.path, &file, &link] {
        let meta = path.symlink_metadata().unwrap();
        assert_eq!((meta.mtime(), meta.mtime_nsec()), (1, 0));
        utimensat(
            CWD,
            path,
            &Timestamps {
                last_access: Timespec {
                    tv_sec: 0,
                    tv_nsec: UTIME_OMIT,
                },
                last_modification: Timespec {
                    tv_sec: 2,
                    tv_nsec: 0,
                },
            },
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .unwrap();
        if path == &link {
            // A power cut can do that on ZFS, so an install sets it again.
            install_source(&store, &identity, &source).unwrap();
            assert_eq!(path.symlink_metadata().unwrap().mtime(), 1);
            continue;
        }
        let error = install_source(&store, &identity, &source).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("modification time"));
        assert_eq!(path.symlink_metadata().unwrap().mtime(), 2);
        nar::normalize_mtime(path).unwrap();
    }
    assert_eq!(
        install_source(&store, &identity, &source).unwrap(),
        installed
    );
    assert_eq!(fs::read(&file).unwrap(), b"data");
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("bin"));
    fs::set_permissions(&installed.path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn a_recovered_cache_cannot_replace_a_conflicting_fallback_object() {
    use std::cell::Cell;

    let primary_nar = nar(&["(", "type", "regular", "contents", "primary", ")"]);
    let fallback_nar = nar(&["(", "type", "regular", "contents", "back-up", ")"]);
    let primary = Cache::new(&primary_nar, &primary_nar);
    let fallback = Cache::signed_by(ROOT, "", &fallback_nar, &fallback_nar, 8);
    let recovered = Cell::new(false);
    let primary_archive_requests = Cell::new(0);
    let mut fetch_primary = |key: &str| {
        if key.starts_with("nar/") {
            primary_archive_requests.set(primary_archive_requests.get() + 1);
        }
        if recovered.get() {
            Ok(primary.fetch(key))
        } else {
            Err(io::ErrorKind::NotFound.into())
        }
    };
    let mut fetch_fallback = |key: &str| {
        assert!(
            !recovered.get(),
            "conflicting content must stop substitution"
        );
        Ok(fallback.fetch(key))
    };
    let mut caches = [
        CacheSource::new(&primary.client, &mut fetch_primary),
        CacheSource::new(&fallback.client, &mut fetch_fallback),
    ];
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    Client::install_verbatim_from_caches(ROOT, &store, &mut caches)
        .unwrap()
        .unwrap();

    recovered.set(true);
    let result = Client::install_verbatim_from_caches(ROOT, &store, &mut caches);
    assert!(matches!(result, Err(Error::Store { path, source })
        if path == ROOT && source.kind() == io::ErrorKind::InvalidData));
    assert_eq!(fs::read(store.join(NAME)).unwrap(), b"back-up");
    assert_eq!(primary_archive_requests.get(), 0);

    let separate = temp.path().join("separate");
    Client::install_verbatim_from_caches(ROOT, &separate, &mut caches)
        .unwrap()
        .unwrap();
    assert_eq!(fs::read(separate.join(NAME)).unwrap(), b"primary");
    assert_eq!(primary_archive_requests.get(), 1);
}

#[test]
fn only_definite_narinfo_misses_advance_to_the_next_cache() {
    struct Unreadable;
    impl Read for Unreadable {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::NotFound.into())
        }
    }
    let client = Client::default();
    let mut miss = |_: &str| -> io::Result<Unreadable> { Err(io::ErrorKind::NotFound.into()) };
    let mut opened = |_: &str| Ok(Unreadable);
    let mut unused = |_: &str| -> io::Result<Unreadable> { panic!("unexpected fallback") };
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let result = Client::install_verbatim_from_caches(
        ROOT,
        &store,
        &mut [
            CacheSource::new(&client, &mut miss),
            CacheSource::new(&client, &mut opened),
            CacheSource::new(&client, &mut unused),
        ],
    );
    assert!(
        matches!(result, Err(Error::Fetch { source, .. }) if source.kind() == io::ErrorKind::NotFound)
    );
    assert!(!store.exists());
}

#[test]
fn concurrent_publish_and_warm_verification() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let bytes = tree("bin", "bin");
    let cache = Cache::new(&bytes, &bytes);
    let barrier = Barrier::new(2);
    let install = || {
        cache
            .client
            .install(ROOT, &store, |key| {
                if key.starts_with("nar/") {
                    barrier.wait();
                }
                Ok(cache.fetch(key))
            })
            .unwrap()
    };
    std::thread::scope(|scope| {
        let other = scope.spawn(install);
        assert_eq!(install(), other.join().unwrap());
    });
    assert_eq!(fs::read_dir(&store).unwrap().count(), 1);
    let root = store.join(NAME);
    let file = root.join("bin");
    assert_eq!(fs::read(root.join("link")).unwrap(), b"data");
    for path in [&file, &root] {
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o555);
    }

    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&file, b"edit").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o555)).unwrap();
    nar::normalize_mtime(&file).unwrap();
    let err = cache.install(&store).unwrap_err();
    assert!(err.to_string().contains("SHA-256 mismatch"));
    assert_eq!(fs::read(file).unwrap(), b"edit");
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn uncompressed_file_roots_are_read_only_and_reused() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let mut cache = Cache::new(&bytes, &bytes);
    // Fixed digest computed independently of the store's base32 implementation.
    let hash = "1wqx8a5qs99r29xk5zqwq3gbm4f9ffq1g54wj3qwjckia6036l2m";
    let sig = cache.info.lines().last().unwrap();
    cache.info = format!(
        "StorePath: {ROOT}\nNarHash: sha256:{hash}\nNarSize: 120\n\
         FileSize: 120\nFileHash: sha256:{hash}\nCompression: none\n\
         URL: nar/{hash}.nar\nSig: unknown:garbage\n{sig}\n"
    );
    cache.file = bytes;
    let installed = cache.install(&store).unwrap();
    assert_eq!(store.join(NAME).metadata().unwrap().mode() & 0o777, 0o444);
    let again = cache
        .client
        .install(ROOT, &store, |key| {
            assert!(key.ends_with(".narinfo"));
            Ok(cache.info.as_bytes())
        })
        .unwrap();
    assert_eq!(installed, again);
}

#[test]
fn transport_and_signed_bytes_are_both_checked_before_publication() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let bytes = tree("bin", "bin");
    // A damaged transfer fails to decode, or decodes to unsigned bytes.
    let mut corrupt = Cache::new(&bytes, &bytes);
    corrupt.file[0] ^= 1;
    let mut damaged = Cache::new(&bytes, &bytes);
    let middle = damaged.file.len() / 2;
    damaged.file[middle] ^= 1;
    for (cache, reason) in [
        (corrupt, "private store"),
        (damaged, "private store"),
        (Cache::new(&bytes, &tree("bad", "bad")), "SHA-256 mismatch"),
        (Cache::new(&bytes, &[0; 65536]), "size exceeded"),
        (Cache::new(&bytes, b"short"), "size mismatch"),
    ] {
        let error = cache.install(&store).unwrap_err().to_string();
        assert!(error.contains(reason), "{error}");
        assert_eq!(fs::read_dir(&store).unwrap().count(), 0);
    }
}

#[test]
fn unsigned_transfer_fields_may_be_stale() {
    // A cache recompressed the archive without updating FileHash and
    // FileSize, which the signature does not cover.
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let bytes = tree("bin", "bin");
    let mut cache = Cache::new(&bytes, &bytes);
    let recompressed = zstd::encode_all(&bytes[..], 19).unwrap();
    cache.file = recompressed.clone();
    cache.file.extend(zstd::encode_all(&[][..], 1).unwrap());
    assert_ne!(cache.file.len(), recompressed.len());
    let installed = cache.install(&store).unwrap();
    assert_eq!(fs::read(installed[0].path.join("bin")).unwrap(), b"data");

    // The signed NAR still decides: the same stale fields with other
    // contents never publish.
    let mut other = Cache::new(&bytes, &bytes);
    other.file = zstd::encode_all(&tree("bad", "bad")[..], 19).unwrap();
    let other_store = temp.path().join("other");
    let error = other.install(&other_store).unwrap_err().to_string();
    assert!(error.contains("SHA-256 mismatch"), "{error}");
    assert_eq!(fs::read_dir(&other_store).unwrap().count(), 0);
}

#[test]
fn a_transfer_without_a_stated_hash_and_size_is_checked_as_any_other() {
    let temp = crate::temp::tempdir().unwrap();
    let bytes = tree("bin", "bin");
    let cache = Cache::new(&bytes, &bytes).without_file_fields();
    assert!(!cache.info.contains("File"), "{}", cache.info);
    let installed = cache.install(&temp.path().join("store")).unwrap();
    assert_eq!(fs::read(installed[0].path.join("bin")).unwrap(), b"data");
    assert_eq!(installed[0].object.file_size, 0);
    let mut cut = Cache::new(&bytes, &bytes);
    cut.file.truncate(cut.file.len() / 2);
    let store = temp.path().join("other");
    for (cache, reason) in [
        (cut, "private store"),
        (Cache::new(&bytes, &tree("bad", "bad")), "SHA-256 mismatch"),
        (Cache::new(&bytes, &[0; 65536]), "size exceeded"),
        (Cache::new(&bytes, b"short"), "size mismatch"),
    ] {
        let cache = cache.without_file_fields();
        let error = cache.install(&store).unwrap_err().to_string();
        assert!(error.contains(reason), "{error}");
        assert_eq!(fs::read_dir(&store).unwrap().count(), 0);
    }
}

#[test]
fn transferred_bytes_count_against_the_closure_budget() {
    // FileSize no longer bounds a transfer, so the closure limit counts
    // the bytes actually read, and an object over the NAR limit is never
    // transferred, whoever made it.
    let cache = || Cache::new(&tree("bin", "bin"), &tree("bin", "bin"));
    for cache in [cache(), cache().without_file_fields()] {
        transferred_bytes_count(&cache);
    }
}

fn transferred_bytes_count(cache: &Cache) {
    let temp = crate::temp::tempdir().unwrap();
    // The store's state is beside it.
    let store = &temp.path().join("store");
    fs::create_dir(store).unwrap();
    let object = cache
        .client
        .resolve(ROOT, |key| Ok(cache.fetch(key)))
        .unwrap()[0]
        .clone();
    let path = store.join(&object.store_path[PREFIX.len()..]);
    let links = nar::Links {
        max_nodes: crate::nar::MAX_NODES,
        store,
        dependencies: HashSet::new(),
        own: None,
        references: &nar::no_references,
        verbatim: true,
        check_root_reference: true,
        fingerprinted: false,
        deferred: None,
        tree_check: None,
    };
    let size = cache.file.len() as u64;
    let mut fetch = |key: &str| Ok(cache.fetch(key));
    let budget = TransferBudget::new(size - 1);
    let error = install_one(&object, &path, &links, &mut fetch, &budget, None, || Ok(()))
        .err()
        .unwrap();
    assert_eq!(error.to_string(), "closure transfer limit exceeded");
    assert!(!path.exists());
    let budget = TransferBudget::new(size + 7);
    install_one(&object, &path, &links, &mut fetch, &budget, None, || Ok(())).unwrap();
    assert_eq!(budget.remaining(), 7);

    let uncompressed = Object {
        compression: Compression::None,
        nar_size: MAX_NAR_SIZE + 1,
        ..object.clone()
    };
    let mut never = |_: &str| -> io::Result<&[u8]> { unreachable!("no transfer") };
    let path = store.join("11111111111111111111111111111111-large");
    let error = install_one(
        &uncompressed,
        &path,
        &links,
        &mut never,
        &budget,
        None,
        || Ok(()),
    )
    .err()
    .unwrap();
    assert_eq!(error.to_string(), "size exceeded");
    assert_eq!(budget.remaining(), 7);
}

/// Where objects are installed one after the other, as on macOS.
#[test]
fn an_install_of_one_object_reports_what_is_wrong_with_it() {
    let temp = crate::temp::tempdir().unwrap();
    let store = &temp.path().join("store");
    fs::create_dir(store).unwrap();
    let bytes = tree("bin", "bin");
    let cache = Cache::new(&bytes, &bytes);
    let object = (cache.client.resolve(ROOT, |key| Ok(cache.fetch(key)))).unwrap()[0].clone();
    let path = store.join(&object.store_path[PREFIX.len()..]);
    let links = nar::Links {
        max_nodes: crate::nar::MAX_NODES,
        store,
        dependencies: HashSet::new(),
        own: None,
        references: &nar::no_references,
        verbatim: true,
        check_root_reference: true,
        fingerprinted: false,
        deferred: None,
        tree_check: None,
    };
    let install = |file: io::Result<&[u8]>, admitted: bool| {
        let mut file = Some(file);
        let mut fetch = |_: &str| file.take().unwrap();
        let admit = || match admitted {
            true => Ok(()),
            false => Err(io::Error::other("not wanted")),
        };
        let budget = TransferBudget::new(1 << 20);
        let (installed, refused) = checks::watch(|| {
            install_one(&object, &path, &links, &mut fetch, &budget, None, admit).map(drop)
        });
        (installed.is_ok(), refused)
    };
    // Something else than the object is wrong.
    let unsent = Err(io::Error::other("not sent"));
    assert_eq!(install(unsent, true), (false, None));
    assert_eq!(install(Ok(&cache.file), false), (false, None));
    let other = zstd::encode_all(&tree("bad", "bad")[..], 1).unwrap();
    let (installed, refused) = install(Ok(&other), true);
    assert!(!installed && refused.unwrap().starts_with(&object.store_path));
    assert_eq!(install(Ok(&cache.file), true), (true, None));
    // It is there, and damaged.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    let (installed, refused) = install(Ok(&cache.file), true);
    assert!(!installed && refused.unwrap().starts_with(&object.store_path));
}

#[test]
fn even_signed_malformed_archives_never_escape_or_publish() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let mut padding = tree("bin", "bin");
    padding[23] = 1;
    let mut trailing = tree("bin", "bin");
    trailing.push(0);
    let mut deep = vec![];
    for _ in 0..66 {
        deep.extend(["(", "type", "directory", "entry", "(", "name", "d", "node"]);
    }
    for bytes in [
        padding,
        trailing,
        u64::MAX.to_le_bytes().to_vec(),
        nar(&deep),
        tree("../escape", "bin"),
        tree(".", "bin"),
        tree("", "bin"),
        tree("a/b", "bin"),
        tree("link", "bin"),
        tree("out-of-order", "bin"),
        tree("bin", "/etc/passwd"),
        tree("bin", "../escape"),
        tree("bin", "bin/../escape"),
        nar(&["(", "type", "regular", "contents", "data"]),
    ] {
        let cache = Cache::new(&bytes, &bytes);
        assert!(cache.install(&store).is_err());
        assert_eq!(fs::read_dir(&store).unwrap().count(), 0);
    }
}

#[test]
fn reject_nonprivate_store_and_preexisting_symlinks() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let bytes = tree("bin", "bin");
    let cache = Cache::new(&bytes, &bytes);
    fs::create_dir(&store).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(cache.install(&store).is_err());
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
    let alias = temp.path().join("alias");
    symlink(&store, &alias).unwrap();
    for path in [alias.clone(), alias.join(""), alias.join(".")] {
        assert!(cache.install(&path).is_err(), "{}", path.display());
    }
    assert_eq!(fs::read_dir(&store).unwrap().count(), 0);
    symlink(temp.path(), store.join(NAME)).unwrap();
    assert!(cache.install(&store).is_err());
    assert!(store.join(NAME).is_symlink());
}

#[test]
fn reclaims_abandoned_read_only_stages_without_following_links() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    private_dir(&store).unwrap();
    let other = store.join("other");
    fs::create_dir(&other).unwrap();
    let stage = store.join(format!("{STAGE_PREFIX}{}", "x".repeat(32)));
    let nested = stage.join("nested");
    fs::create_dir_all(&nested).unwrap();
    symlink(&other, nested.join("link")).unwrap();
    for path in [&other, &nested, &stage] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
    }
    let active = try_lock_stage(&stage).unwrap().unwrap();
    // Model a concurrent spawn between fork and close-on-exec.
    let inherited = active.file().try_clone().unwrap();
    private_dir(&store).unwrap();
    assert!(stage.exists());
    drop(active);
    private_dir(&store).unwrap();
    assert!(!stage.exists());
    drop(inherited);
    assert_eq!(other.metadata().unwrap().mode() & 0o777, 0o555);
}

#[test]
fn rejects_descendants_that_only_fit_under_a_short_stage_name() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let path_max = if cfg!(target_os = "macos") {
        1024
    } else {
        4096
    };
    // The last directory would need exactly PATH_MAX bytes at its final
    // location, leaving no space for the terminating NUL.
    let mut left = path_max - store.join(NAME).as_os_str().len();
    let mut names = Vec::new();
    while left > 0 {
        let component = left.min(240);
        let component = if left == component + 1 {
            component - 1
        } else {
            component
        };
        names.push("x".repeat(component - 1));
        left -= component;
    }
    let mut tokens = vec!["(", "type", "directory"];
    for name in &names {
        tokens.extend(["entry", "(", "name", name, "node", "(", "type", "directory"]);
    }
    tokens.extend(std::iter::repeat_n(")", names.len() * 2 + 1));
    let bytes = nar(&tokens);
    let cache = Cache::new(&bytes, &bytes);
    assert!(cache.install(&store).is_err());
    assert_eq!(fs::read_dir(&store).unwrap().count(), 0);
}

// What a process that dies while [jdix_core::sealed] has a directory opened up
// leaves behind: before the rename a stage, after it an unsealed object.
#[test]
fn a_publication_that_died_opened_up_is_cleared_or_refused() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    private_dir(&store).unwrap();
    let writable = fs::Permissions::from_mode(0o755);
    let stage = Stage::new(&store, NAME.len()).unwrap().dir.keep();
    fs::create_dir(stage.join("bin")).unwrap();
    fs::set_permissions(stage.join("bin"), fs::Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(&stage, writable.clone()).unwrap();
    let archive = tree("bin", "bin");
    let cache = Cache::new(&archive, &archive);
    let object = store.join(NAME);
    cache.install(&store).unwrap();
    assert!(!stage.exists());
    assert_eq!(object.metadata().unwrap().mode() & 0o7777, 0o555);

    fs::set_permissions(&object, writable).unwrap();
    assert!(cache.install(&store).is_err());
    // Refused, not taken for the object or changed.
    assert_eq!(object.metadata().unwrap().mode() & 0o7777, 0o755);
}

#[test]
fn a_tree_that_cannot_be_sealed_again_fails_with_that_error() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let archive = tree("bin", "bin");
    let cache = Cache::new(&archive, &archive);
    FAIL_RESEAL.set(true);
    let failed = cache.install(&store);
    FAIL_RESEAL.set(false);
    // Not that the tree is gone from its stage.
    let error = failed.unwrap_err().to_string();
    assert!(error.contains("could not seal it again"), "{error}");
    let mode = store.join(NAME).metadata().unwrap().mode();
    assert_eq!(mode & 0o7777, 0o755);
    assert!(cache.install(&store).is_err());
}

#[test]
fn stalled_cleanup_does_not_block_an_unrelated_install() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    private_dir(&store).unwrap();
    let busy = Stage::new(&store, NAME.len()).unwrap();
    let abandoned = Stage::new(&store, NAME.len()).unwrap().dir.keep();
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let installed = Cache::new(&bytes, &bytes).install(&store).unwrap();
    assert_eq!(fs::read(&installed[0].path).unwrap(), b"data");
    assert!(busy.dir.path().is_dir());
    assert!(!abandoned.exists());
}

#[test]
fn file_and_directory_stages_match_the_final_path_length() {
    let store = crate::temp::tempdir().unwrap();
    let dep_name = &DEP[PREFIX.len()..];
    fs::create_dir(store.path().join(dep_name)).unwrap();
    let mut dependencies = HashSet::new();
    dependencies.insert(dep_name);
    for bytes in [
        nar(&["(", "type", "regular", "contents", "data", ")"]),
        nar(&["(", "type", "directory", ")"]),
        nar(&["(", "type", "symlink", "target", DEP, ")"]),
    ] {
        for len in [34, 244] {
            let (_stage, tree) = nar::extract(
                bytes.as_slice(),
                &nar::Links {
                    max_nodes: crate::nar::MAX_NODES,
                    store: store.path(),
                    dependencies: dependencies.clone(),
                    own: None,
                    references: &nar::no_references,
                    verbatim: false,
                    check_root_reference: true,
                    fingerprinted: false,
                    deferred: None,
                    tree_check: None,
                },
                len,
                &mut vec![],
                &mut super::syncs::Syncs::new(false),
            )
            .unwrap();
            assert_eq!(
                tree.as_os_str().len(),
                store.path().as_os_str().len() + 1 + len
            );
        }
    }
}

#[test]
fn relative_store_returns_absolute_paths() {
    let dir = crate::temp::tempdir_in(".").unwrap();
    let relative = Path::new(dir.path().file_name().unwrap()).join("store");
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let installed = Cache::new(&bytes, &bytes).install(&relative).unwrap();
    assert_eq!(
        installed[0].path,
        std::env::current_dir().unwrap().join(relative).join(NAME)
    );
}

const DEP: &str = "/nix/store/11111111111111111111111111111111-library";

fn install_link(
    store: &Path,
    dep: &Cache,
    target: &str,
    reference: &str,
) -> Result<Vec<Installed>, Error> {
    let bytes = tree("bin", target);
    let root = Cache::signed(ROOT, reference, &bytes, &bytes);
    root.client.install(ROOT, store, |key| {
        if key.starts_with('1') || dep.info.contains(&format!("URL: {key}\n")) {
            Ok(dep.fetch(key))
        } else {
            Ok(root.fetch(key))
        }
    })
}

#[test]
fn dependency_links_are_relative_and_rehashed_as_signed() {
    let dep_name = &DEP[PREFIX.len()..];
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let bytes = tree("file", ".");
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    let install = |target: &str, reference: &str| install_link(&store, &dep, target, reference);
    let target = format!("{DEP}/file");
    for bad in [
        format!("{DEP}/link/missing"),
        format!("{DEP}/link/."),
        format!("{DEP}/../{dep_name}/file"),
        format!("{DEP}//file"),
        format!("{DEP}/link/../file"),
        format!("{DEP}/file/."),
    ] {
        assert!(install(&bad, DEP).is_err(), "{bad}");
        assert!(!store.join(NAME).exists());
    }
    assert!(install(&target, "").is_err());
    let installed = install(&target, DEP).unwrap();
    assert_eq!(installed[0].object.store_path, ROOT);
    assert_eq!(installed[1].object.store_path, DEP);
    let root = &installed[0].path;
    let link = root.join("link");
    assert_eq!(
        fs::read_link(&link).unwrap(),
        PathBuf::from(format!("../{dep_name}/file"))
    );
    assert_eq!(fs::read(&link).unwrap(), b"data");
    assert_eq!(install(&target, DEP).unwrap(), installed);
    assert!(install(&target, "").is_err());
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(&link).unwrap();
    symlink(&target, &link).unwrap();
    fs::set_permissions(root, fs::Permissions::from_mode(0o555)).unwrap();
    assert!(install(&target, DEP).is_err());
    for entry in installed {
        fs::set_permissions(entry.path, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

/// gnat-wrapper has a link that names another package and nothing in it.
#[test]
fn a_link_can_name_a_whole_dependency() {
    let folder = tree("file", ".");
    let file = nar(&["(", "type", "regular", "contents", "data", ")"]);
    for (bytes, inside) in [(folder, "file"), (file, "")] {
        let dep = Cache::signed(DEP, "", &bytes, &bytes);
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let install = |target: &str, reference| install_link(&store, &dep, target, reference);
        for bad in [format!("{DEP}/"), format!("{DEP}/."), PREFIX.to_owned()] {
            assert!(install(&bad, DEP).is_err(), "{bad}");
        }
        assert!(install(DEP, "").is_err());
        assert!(!store.join(NAME).exists());
        let installed = install(DEP, DEP).unwrap();
        let link = installed[0].path.join("link");
        let expected = PathBuf::from(format!("../{}", &DEP[PREFIX.len()..]));
        assert_eq!(fs::read_link(&link).unwrap(), expected);
        let data = match inside {
            "" => link,
            inside => link.join(inside),
        };
        assert_eq!(fs::read(data).unwrap(), b"data");
        // Again from the store, where it is encoded as signed.
        assert_eq!(install(DEP, DEP).unwrap(), installed);
        assert!(install(DEP, "").is_err());
    }
}

#[test]
fn relative_links_into_a_referenced_object_keep_the_signed_spelling() {
    use std::os::unix::ffi::OsStrExt;

    // glibc-bin's `bin/ld.so -> ../../<glibc>/lib/ld-linux-x86-64.so.2`
    // climbs to the store directory and continues into a reference.
    let dep_name = &DEP[PREFIX.len()..];
    let bytes = tree("file", ".");
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    for (target, on_disk) in [
        (
            format!("../{dep_name}/file"),
            format!("./../{dep_name}/file"),
        ),
        (
            format!("./../{dep_name}/file"),
            format!("././../{dep_name}/file"),
        ),
        (
            format!("..//{dep_name}/file"),
            format!("./..//{dep_name}/file"),
        ),
    ] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let install = |reference| install_link(&store, &dep, &target, reference);
        // The object it names must be a verified reference.
        assert!(install("").is_err(), "{target}");
        let installed = install(DEP).unwrap();
        let root = &installed[0].path;
        let link = root.join("link");
        // It resolves as signed, and its spelling differs from the `../`
        // form of an absolute link, so reuse encodes it as signed.
        assert_eq!(
            fs::read_link(&link).unwrap().as_os_str().as_bytes(),
            on_disk.as_bytes()
        );
        assert_eq!(fs::read(&link).unwrap(), b"data");
        assert_eq!(install(DEP).unwrap(), installed);
        // Respelled as an absolute link's private form, it no longer matches.
        fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_file(&link).unwrap();
        symlink(format!("../{dep_name}/file"), &link).unwrap();
        nar::normalize_mtime(&link).unwrap();
        fs::set_permissions(root, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(install(DEP).is_err(), "{target}");
        for entry in installed {
            fs::set_permissions(entry.path, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    // Such a link still cannot leave the store, take a parent after naming
    // an object, lead to nothing, or name a whole object.
    for bad in [
        format!("../../{dep_name}/file"),
        format!("../{dep_name}/../{dep_name}/file"),
        format!("../{dep_name}/link/missing"),
        format!("../{dep_name}//file"),
        format!("../{dep_name}"),
        "../missing/file".to_owned(),
    ] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        assert!(install_link(&store, &dep, &bad, DEP).is_err(), "{bad}");
        assert!(!store.join(NAME).exists());
        if let Ok(entries) = fs::read_dir(&store) {
            for entry in entries {
                let _ =
                    fs::set_permissions(entry.unwrap().path(), fs::Permissions::from_mode(0o700));
            }
        }
    }
}

#[test]
fn only_the_links_nixos_makes_may_leave_the_store() {
    let install = |bytes: &[u8], store: &Path| Cache::new(bytes, bytes).install(store);
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let bytes = tree("bin", "/dev/null");
    let installed = install(&bytes, &store).unwrap();
    let link = installed[0].path.join("link");
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("/dev/null"));
    assert_eq!(link.symlink_metadata().unwrap().mtime(), 1);
    // Verified again from the disk, with the same NAR hash.
    assert_eq!(install(&bytes, &store).unwrap(), installed);
    // A link changed to another spelling is damage.
    let root = &installed[0].path;
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(&link).unwrap();
    symlink("/dev//null", &link).unwrap();
    nar::normalize_mtime(&link).unwrap();
    fs::set_permissions(root, fs::Permissions::from_mode(0o555)).unwrap();
    assert!(install(&bytes, &store).is_err());
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();

    for bad in [
        "/dev//null",
        "/dev/./null",
        "/dev/null/",
        "/dev/null/x",
        "//dev/null",
        "../../dev/null",
        "../../../../dev/null",
        "/dev/zero",
        "/proc/mounts/",
        "../../proc/mounts",
        "/etc/fonts/local.conf",
        "/etc/zoneinfo/",
        "/etc/zoneinfo/../passwd",
        "/etc/passwd",
        "/var/lib/cups/",
        "/var/lib//cups",
        "/var/lib/cups/x",
        "/var/lib/cups/../cups",
        "/var/lib",
        "../../var/lib/cups",
        "/run/systemd/resolve/stub-resolv.conf/",
        "/run/systemd/resolve/resolv.conf/x",
        "/run/systemd/resolve",
        "../../run/systemd/resolve/resolv.conf",
        "/run/opengl-driver/share/egl/egl_external_platform.d",
        "/run/opengl-driver/share/egl/egl_external_platform.d//",
        "/run/opengl-driver/share/egl/egl_external_platform.d/x",
        "/run/opengl-driver/share/egl/",
        "../../run/opengl-driver/share/egl/egl_external_platform.d/",
        "/etc/environment/",
        "/etc//environment",
        "/etc/environment.d",
        "/etc/bluetooth",
        "/etc/bluetooth/",
        "/etc/bluetooth/main.conf/",
        "/etc/bluetooth/../bluetooth/main.conf",
        "/etc/bluetooth/mesh.conf",
        "../../../etc/bluetooth/main.conf",
        "/etc",
        "../etc/environment",
        "../../etc/environment",
        "../../../../etc/environment",
        "../../../../../etc/environment",
        "./../../../etc/environment",
        "../.././../etc/environment",
        "../..//../etc/environment",
        "../../../etc/environment/",
        "../../../etc/../etc/environment",
        "../../../etc/passwd",
        "../../../dev/null",
        "bin/../../../../etc/environment",
    ] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        assert!(install(&tree("bin", bad), &store).is_err(), "{bad}");
        assert!(!store.join(NAME).exists());
    }

    for target in [
        "/proc/mounts",
        "/etc/fonts/fonts.conf",
        "/etc/zoneinfo/Europe/Berlin",
        "/var/lib/cups",
        "/run/systemd/resolve/stub-resolv.conf",
        "/run/systemd/resolve/resolv.conf",
        "/run/opengl-driver/share/egl/egl_external_platform.d/",
        "/etc/environment",
        "../../../etc/environment",
        "/etc/bluetooth/input.conf",
        "/etc/bluetooth/main.conf",
        "/etc/bluetooth/network.conf",
    ] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let bytes = tree("bin", target);
        let installed = install(&bytes, &store).unwrap();
        let link = installed[0].path.join("link");
        assert_eq!(fs::read_link(&link).unwrap().as_os_str(), target);
        assert_eq!(link.symlink_metadata().unwrap().mtime(), 1);
        assert_eq!(install(&bytes, &store).unwrap(), installed);
        fs::set_permissions(&installed[0].path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    // Never as the object itself, in either layout.
    for (target, verbatim) in [
        ("/dev/null", false),
        ("/dev/null", true),
        ("/proc/mounts", false),
        ("/proc/mounts", true),
        ("/etc/zoneinfo/UTC", false),
        ("/etc/zoneinfo/UTC", true),
        ("/var/lib/cups", false),
        ("/var/lib/cups", true),
        ("/etc/environment", false),
        ("/etc/environment", true),
        ("/etc/bluetooth/main.conf", false),
        ("/etc/bluetooth/main.conf", true),
        ("../../etc/environment", false),
        ("../../etc/environment", true),
        ("/run/systemd/resolve/stub-resolv.conf", false),
        ("/run/systemd/resolve/stub-resolv.conf", true),
        ("/run/systemd/resolve/resolv.conf", false),
        ("/run/systemd/resolve/resolv.conf", true),
        (
            "/run/opengl-driver/share/egl/egl_external_platform.d/",
            false,
        ),
        (
            "/run/opengl-driver/share/egl/egl_external_platform.d/",
            true,
        ),
    ] {
        let bytes = nar(&["(", "type", "symlink", "target", target, ")"]);
        let cache = Cache::new(&bytes, &bytes);
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let fetch = |key: &str| Ok(cache.fetch(key));
        let result = match verbatim {
            true => cache.client.install_verbatim(ROOT, &store, fetch),
            false => cache.client.install(ROOT, &store, fetch),
        };
        assert!(result.is_err());
        assert!(store.join(NAME).symlink_metadata().is_err());
    }
}

/// Tells whether anything opens, reads, writes or changes a file, by whatever
/// path it gets there.
#[cfg(target_os = "linux")]
struct Watch(std::os::fd::OwnedFd);

#[cfg(target_os = "linux")]
impl Watch {
    fn new(path: &Path) -> Self {
        use rustix::fs::inotify;
        let watch = inotify::init(inotify::CreateFlags::NONBLOCK).unwrap();
        inotify::add_watch(&watch, path, inotify::WatchFlags::ALL_EVENTS).unwrap();
        Self(watch)
    }

    fn touched(&self) -> bool {
        match rustix::io::read(&self.0, &mut [0; 4096][..]) {
            Ok(_) => true,
            Err(error) => {
                assert_eq!(error, rustix::io::Errno::AGAIN);
                false
            }
        }
    }
}

/// systemd has `lib/environment.d/99-environment.conf`, which climbs from its
/// place in the Nix store to `/`. In a private store the same text leads to
/// some other file, which nothing may read or change.
#[test]
fn a_link_climbing_to_etc_environment_is_only_text() {
    const TARGET: &str = "../../../../../etc/environment";
    let archive = |target: &str| {
        let directory = ["(", "type", "directory", "entry", "(", "name"];
        let mut parts = Vec::new();
        for name in ["lib", "environment.d"] {
            parts.extend(directory);
            parts.extend([name, "node"]);
        }
        parts.extend(directory);
        parts.extend(["99-environment.conf", "node"]);
        parts.extend(["(", "type", "symlink", "target", target, ")"]);
        parts.extend([")"; 6]);
        nar(&parts)
    };
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("a/b/store");
    fs::create_dir_all(store.parent().unwrap()).unwrap();
    // Where the link leads from there, with a mode that a repair would change.
    let decoy = temp.path().join("a/etc/environment");
    fs::create_dir(decoy.parent().unwrap()).unwrap();
    fs::write(&decoy, "decoy").unwrap();
    fs::set_permissions(&decoy, fs::Permissions::from_mode(0o600)).unwrap();
    let before = decoy.metadata().unwrap();
    #[cfg(target_os = "linux")]
    let watch = Watch::new(&decoy);

    let bytes = archive(TARGET);
    let cache = Cache::new(&bytes, &bytes);
    let installed = cache.install(&store).unwrap();
    let root = &installed[0].path;
    let link = root.join("lib/environment.d/99-environment.conf");
    assert_eq!(fs::read_link(&link).unwrap().as_os_str(), TARGET);
    // Hashed again from the disk, as signed.
    assert_eq!(cache.install(&store).unwrap(), installed);
    #[cfg(target_os = "linux")]
    assert!(!watch.touched());
    let after = decoy.metadata().unwrap();
    assert_eq!(
        (after.mode(), after.mtime(), after.mtime_nsec()),
        (before.mode(), before.mtime(), before.mtime_nsec())
    );
    // It does lead there, and the watch would have told.
    assert_eq!(fs::read(&link).unwrap(), b"decoy");
    #[cfg(target_os = "linux")]
    assert!(watch.touched());
    // The absolute form isn't what the cache signed.
    let directory = link.parent().unwrap();
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(&link).unwrap();
    symlink("/etc/environment", &link).unwrap();
    nar::normalize_mtime(&link).unwrap();
    nar::normalize_mtime(directory).unwrap();
    fs::set_permissions(directory, fs::Permissions::from_mode(0o555)).unwrap();
    assert!(cache.install(&store).is_err());

    for bad in [
        "../../../etc/environment",
        "../../../../etc/environment",
        "../../../../../../etc/environment",
        "../../../../../etc/passwd",
    ] {
        let bytes = archive(bad);
        let store = temp.path().join("bad");
        assert!(Cache::new(&bytes, &bytes).install(&store).is_err(), "{bad}");
        assert!(!store.join(NAME).exists());
    }
    jdix_core::sealed::wait_until_sealed(root);
    for path in [root.clone(), root.join("lib"), directory.to_owned()] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

#[test]
fn verbatim_installs_keep_every_signed_link_target() {
    let dep_name = &DEP[PREFIX.len()..];
    let bytes = tree("file", ".");
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    // Targets the relocating layout refuses: links between objects, chains,
    // and links that only resolve at the original store path.
    for target in [
        format!("{DEP}/file"),
        format!("{DEP}/link/file"),
        format!("../{dep_name}/file"),
        "../../elsewhere".to_owned(),
        "/etc/passwd".to_owned(),
    ] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let link_bytes = tree("bin", &target);
        let root = Cache::signed(ROOT, DEP, &link_bytes, &link_bytes);
        let fetch = |key: &str| -> io::Result<&[u8]> {
            if key.starts_with('1') || dep.info.contains(&format!("URL: {key}\n")) {
                Ok(dep.fetch(key))
            } else {
                Ok(root.fetch(key))
            }
        };
        let installed = root.client.install_verbatim(ROOT, &store, fetch).unwrap();
        let link = installed[0].path.join("link");
        assert_eq!(fs::read_link(&link).unwrap(), PathBuf::from(&target));
        // Rehashed without downloading again, and never in the other layout.
        assert_eq!(
            root.client.install_verbatim(ROOT, &store, fetch).unwrap(),
            installed
        );
        if target.starts_with(PREFIX) {
            assert!(root.client.install(ROOT, &store, fetch).is_err());
        }
        for entry in installed {
            fs::set_permissions(entry.path, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
}

#[test]
fn dependency_directory_and_library_alias_keep_the_signed_spelling() {
    use std::os::unix::ffi::OsStrExt;

    let mut bytes = nar(&[
        "(",
        "type",
        "directory",
        "entry",
        "(",
        "name",
        "lib",
        "node",
    ]);
    let inner = tree("file", "file");
    // Nest a directory node without the archive header.
    let header = nar(&[]).len();
    bytes.extend(&inner[header..]);
    bytes.extend(&nar(&[")", ")"])[header..]);
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    for suffix in ["lib", "lib/./link", "./lib/file"] {
        let tmp = crate::temp::tempdir().unwrap();
        let store = tmp.path().join("store");
        let target = format!("{DEP}/{suffix}");
        let install = || install_link(&store, &dep, &target, DEP);
        let installed = install().unwrap();
        let link = installed[0].path.join("link");
        let expected = format!("../{}/{suffix}", &DEP[PREFIX.len()..]);
        assert_eq!(
            fs::read_link(&link).unwrap().as_os_str().as_bytes(),
            expected.as_bytes()
        );
        let file = if suffix == "lib" {
            link.join("file")
        } else {
            link
        };
        assert_eq!(fs::read(file).unwrap(), b"data");
        assert_eq!(install().unwrap(), installed);
        fs::set_permissions(&installed[0].path, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&installed[1].path, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(
            installed[1].path.join("lib"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
    }
}

#[test]
fn an_unclear_alias_in_a_dependency_is_refused() {
    for alias in ["link", "missing", "file/", "file/../file"] {
        let tmp = crate::temp::tempdir().unwrap();
        let store = tmp.path().join("store");
        let bytes = tree("file", alias);
        let dep = Cache::signed(DEP, "", &bytes, &bytes);
        assert!(
            install_link(&store, &dep, &format!("{DEP}/link"), DEP).is_err(),
            "{alias}"
        );
        assert!(!store.join(NAME).exists());
        if store.join(&DEP[PREFIX.len()..]).exists() {
            fs::set_permissions(
                store.join(&DEP[PREFIX.len()..]),
                fs::Permissions::from_mode(0o700),
            )
            .unwrap();
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn local_source_requires_the_exact_recursive_identity_and_a_confined_tree() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().canonicalize().unwrap().join("store");
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    let identity =
        |nar: &[u8]| crate::identity::nar("demo-src", Sha256::digest(nar).into(), &[]).unwrap();
    let bytes = tree("bin", "bin");
    let path = identity(&bytes);
    for wrong in [
        ROOT.to_owned(),
        path.replace("demo-src", "demo-alt"),
        format!("{path}/../escape"),
        crate::identity::nar("demo-src", Sha256::digest(&bytes).into(), &[ROOT]).unwrap(),
        crate::identity::flat("demo-src", Sha256::digest(&bytes).into()).unwrap(),
    ] {
        assert!(install_source(&store, &wrong, &bytes).is_err(), "{wrong}");
    }
    for bad in [
        tree("../escape", "bin"),
        tree("bin", "../escape"),
        tree("bin", "/absolute"),
        [bytes.as_slice(), b"extra"].concat(),
    ] {
        assert!(install_source(&store, &identity(&bad), &bad).is_err());
    }
    assert_eq!(fs::read_dir(&store).unwrap().count(), 0);

    let object = install_source(&store, &path, &bytes).unwrap();
    assert_eq!(object.path, store.join(&path[PREFIX.len()..]));
    assert_eq!(object.nar_hash, nix_hash(&Sha256::digest(&bytes).into()));
    assert_eq!(
        fs::read_link(object.path.join("link")).unwrap(),
        Path::new("bin")
    );
    assert_eq!(
        object.path.join("bin").metadata().unwrap().mode() & 0o777,
        0o555
    );
    fs::set_permissions(object.path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn local_file_rejects_symlink_store_and_preexisting_symlink_root() {
    let temp = crate::temp::tempdir().unwrap();
    let parent = temp.path().canonicalize().unwrap();
    let store = parent.join("store");
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    let bytes = nar(&["(", "type", "regular", "contents", "data", ")"]);
    let path = crate::identity::nar("data", Sha256::digest(&bytes).into(), &[]).unwrap();
    let alias = parent.join("alias");
    symlink(&store, &alias).unwrap();
    assert!(install_source(&alias, &path, &bytes).is_err());
    let target = parent.join("target");
    fs::write(&target, b"data").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o444)).unwrap();
    let file = store.join(&path[PREFIX.len()..]);
    symlink(&target, &file).unwrap();
    assert!(install_source(&store, &path, &bytes).is_err());
    assert_eq!(fs::read_link(&file).unwrap(), target);
    fs::remove_file(&file).unwrap();
    assert_eq!(install_source(&store, &path, &bytes).unwrap().path, file);
    assert_eq!(fs::read(file).unwrap(), b"data");
}

#[test]
fn verbatim_roots_share_one_traversal_even_with_a_cycle() {
    const OTHER: &str = "/nix/store/11111111111111111111111111111111-other";
    const SHARED: &str = "/nix/store/22222222222222222222222222222222-shared";
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let bytes = tree("bin", "bin");
    let first = Cache::signed(ROOT, SHARED, &bytes, &bytes);
    let other = Cache::signed(OTHER, SHARED, &bytes, &bytes);
    let shared = Cache::signed(SHARED, ROOT, &bytes, &bytes);
    let mut requests = HashSet::new();
    let installed = first
        .client
        .install_verbatim_many(&[OTHER, ROOT, OTHER], &store, |key| {
            if key.starts_with("nar/") {
                return Ok(first.file.as_slice());
            }
            assert!(requests.insert(key.to_owned()), "duplicate lookup {key}");
            Ok(match key.as_bytes()[0] {
                b'0' => first.info.as_bytes(),
                b'1' => other.info.as_bytes(),
                b'2' => shared.info.as_bytes(),
                _ => panic!("unexpected key {key}"),
            })
        })
        .unwrap();
    assert_eq!(requests.len(), 3);
    let paths: Vec<_> = installed
        .iter()
        .map(|entry| {
            assert_eq!(fs::read(entry.path.join("bin")).unwrap(), b"data");
            entry.object.store_path.as_str()
        })
        .collect();
    assert_eq!(paths, [OTHER, ROOT, SHARED]);
}

#[test]
fn verbatim_roots_share_the_path_limit_before_fetching() {
    let roots: Vec<_> = (0..4097).map(|n| format!("{ROOT}-{n}")).collect();
    let paths: Vec<_> = roots.iter().map(String::as_str).collect();
    let temp = crate::temp::tempdir().unwrap();
    let result =
        Client::default().install_verbatim_many(&paths, temp.path(), |_| -> io::Result<&[u8]> {
            panic!("excessive roots should fail before fetching")
        });
    assert!(matches!(result, Err(Error::Limit)));
}

#[cfg(target_os = "linux")]
thread_local! {
    /// What [batched_sync] says on this thread, in place of the filesystem.
    pub(super) static BATCHED: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
thread_local! {
    pub(super) static DEVICE_FLUSHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

thread_local! {
    /// Replaces the batch size of the concurrent installs this thread commits.
    pub(super) static BATCH_SIZE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// Each rename into the store and each sync that covers renames, in order.
    pub(super) static SYNC_LOG: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Leave a published tree writable, as if sealing it again had failed.
    pub(super) static FAIL_RESEAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// What another process does after the next check of a published object
    /// asked whether prefixes may link it.
    pub(super) static DURING_CHECK: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

// A batched installation may leave a rename to a later sync, so reusing a
// source object syncs it before returning, as publishing one does.
#[test]
fn reused_sources_are_durable() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().canonicalize().unwrap().join("store");
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    let bytes = tree("bin", "bin");
    let path = crate::identity::nar("demo-src", Sha256::digest(&bytes).into(), &[]).unwrap();
    SYNC_LOG.with(|log| log.borrow_mut().clear());
    let installed = install_source(&store, &path, &bytes).unwrap();
    let published = SYNC_LOG.with(|log| log.take());
    let renamed = published
        .iter()
        .position(|e| e.starts_with("rename "))
        .unwrap();
    assert_eq!(published.last().unwrap(), "sync", "{published:?}");
    assert!(renamed < published.len() - 1);
    assert_eq!(install_source(&store, &path, &bytes).unwrap(), installed);
    let reused = SYNC_LOG.with(|log| log.take());
    let batched = super::batched_sync(&fs::File::open(&store).unwrap()).unwrap();
    let expected: &[&str] = if batched { &["sync"] } else { &[] };
    assert_eq!(reused, expected);
    fs::set_permissions(&installed.path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn verified_objects_are_durable() {
    let dep_name = &DEP[PREFIX.len()..];
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let bytes = tree("file", ".");
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    let bytes = tree("bin", &format!("{DEP}/file"));
    let root = Cache::signed(ROOT, DEP, &bytes, &bytes);
    let install = || {
        SYNC_LOG.with(|log| log.borrow_mut().clear());
        root.client
            .install_roots(
                &[ROOT],
                &store,
                |key| {
                    if key.starts_with('1') || dep.info.contains(&format!("URL: {key}\n")) {
                        Ok(dep.fetch(key))
                    } else {
                        Ok(root.fetch(key))
                    }
                },
                false,
                |event| {
                    if let InstallEvent::Verified(object, _) = event {
                        let name = &object.store_path[PREFIX.len()..];
                        SYNC_LOG.with(|log| log.borrow_mut().push(format!("verified {name}")));
                    }
                    Ok(())
                },
            )
            .unwrap();
        SYNC_LOG.with(|log| log.take())
    };
    let log = install();
    // Each object is reported once, dependency first, and only after a
    // sync that followed its rename.
    let at = |entry: &str| log.iter().position(|e| e == entry).unwrap();
    for name in [dep_name, NAME] {
        let (renamed, verified) = (
            at(&format!("rename {name}")),
            at(&format!("verified {name}")),
        );
        assert!(
            log[renamed..verified].iter().any(|e| e == "sync"),
            "{name}: {log:?}"
        );
    }
    assert!(at(&format!("verified {dep_name}")) < at(&format!("verified {NAME}")));
    let batched = super::batched_sync(&fs::File::open(&store).unwrap()).unwrap();
    // Batched, each object's staging sync covers the rename before it and
    // one last sync covers the root: no sync per rename.
    if batched {
        let syncs = log.iter().filter(|e| *e == "sync").count();
        assert_eq!(syncs, 3, "{log:?}");
    }
    // Reuse renames nothing. Batched, another installer may have left a
    // reused rename to a sync of its own, so one sync precedes the reports.
    let log = install();
    let reports = [format!("verified {dep_name}"), format!("verified {NAME}")];
    if batched {
        assert_eq!(log[0], "sync");
        assert_eq!(log[1..], reports);
    } else {
        assert_eq!(log, reports);
    }
    for name in [NAME, dep_name] {
        fs::set_permissions(store.join(name), fs::Permissions::from_mode(0o700)).unwrap();
    }
}

#[test]
fn batched_verbatim_install_flushes_device_once() {
    let dep_name = &DEP[PREFIX.len()..];
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let bytes = tree("file", ".");
    let dep = Cache::signed(DEP, "", &bytes, &bytes);
    let bytes = tree("bin", &format!("{DEP}/file"));
    let root = Cache::signed(ROOT, DEP, &bytes, &bytes);
    let install = || {
        DEVICE_FLUSHES.with(|n| n.set(0));
        SYNC_LOG.with(|log| log.borrow_mut().clear());
        root.client
            .install_roots(
                &[ROOT],
                &store,
                |key| {
                    if key.starts_with('1') || dep.info.contains(&format!("URL: {key}\n")) {
                        Ok(dep.fetch(key))
                    } else {
                        Ok(root.fetch(key))
                    }
                },
                true,
                |event| {
                    if let InstallEvent::Verified(object, _) = event {
                        let name = &object.store_path[PREFIX.len()..];
                        SYNC_LOG.with(|log| log.borrow_mut().push(format!("verified {name}")));
                    }
                    Ok(())
                },
            )
            .unwrap();
        (
            DEVICE_FLUSHES.with(|n| n.get()),
            SYNC_LOG.with(|log| log.take()),
        )
    };
    let (flushes, log) = install();
    let at = |entry: &str| log.iter().position(|e| e == entry).unwrap();
    for name in [dep_name, NAME] {
        let (renamed, verified) = (
            at(&format!("rename {name}")),
            at(&format!("verified {name}")),
        );
        assert!(
            log[renamed..verified].iter().any(|e| e == "sync"),
            "{name}: {log:?}"
        );
    }
    assert!(at(&format!("verified {dep_name}")) < at(&format!("verified {NAME}")));
    #[cfg(target_os = "linux")]
    {
        let batched = super::batched_sync(&fs::File::open(&store).unwrap()).unwrap();
        if batched {
            // One batch syncfs before both renames, and one closing fsync after.
            assert_eq!(flushes, 1, "{log:?}");
            assert_eq!(log.iter().filter(|e| *e == "sync").count(), 2, "{log:?}");
        }
    }
    #[cfg(target_os = "macos")]
    assert_eq!(flushes, 2, "{log:?}");
    // Warm reuse flushes nothing.
    let (flushes, _) = install();
    assert_eq!(flushes, 0);
}

#[test]
fn batched_verbatim_reused_dependent_waits_for_staged_dependency() {
    let dep_name = &DEP[PREFIX.len()..];
    let reused_path = "/nix/store/22222222222222222222222222222222-reused";
    let reused_name = &reused_path[PREFIX.len()..];
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let dep_bytes = tree("file", ".");
    let dep = Cache::signed(DEP, "", &dep_bytes, &dep_bytes);
    let reused_bytes = tree("file", &format!("{DEP}/file"));
    let reused = Cache::signed(reused_path, DEP, &reused_bytes, &reused_bytes);
    let root_bytes = tree("bin", &format!("{reused_path}/file"));
    let root = Cache::signed(ROOT, reused_path, &root_bytes, &root_bytes);

    let fetch = |key: &str| {
        if key == format!("{}.narinfo", &DEP[PREFIX.len()..PREFIX.len() + 32])
            || dep.info.contains(&format!("URL: {key}\n"))
        {
            Ok(dep.fetch(key))
        } else if key == format!("{}.narinfo", &reused_path[PREFIX.len()..PREFIX.len() + 32])
            || reused.info.contains(&format!("URL: {key}\n"))
        {
            Ok(reused.fetch(key))
        } else {
            Ok(root.fetch(key))
        }
    };

    // Pre-populate the middle object so `dep` and `root` are staged while
    // `reused` takes the existing-object path between them.
    let _activity = private_dir(&store).unwrap();
    let links = nar::Links {
        max_nodes: crate::nar::MAX_NODES,
        store: &store,
        dependencies: HashSet::new(),
        own: None,
        references: &nar::no_references,
        verbatim: true,
        check_root_reference: true,
        fingerprinted: false,
        deferred: None,
        tree_check: None,
    };
    let reused_hash = nix_hash(&Sha256::digest(&reused_bytes).into());
    install_archive(
        &store.join(reused_name),
        &links,
        (reused_bytes.len() as u64, reused_hash.as_str()),
        &never_linked,
        None,
        || Ok(()),
        || Ok(reused_bytes.as_slice()),
    )
    .unwrap();
    drop(_activity);

    SYNC_LOG.with(|log| log.borrow_mut().clear());
    root.client
        .install_roots(&[ROOT], &store, fetch, true, |event| {
            if let InstallEvent::Verified(object, _) = event {
                let name = &object.store_path[PREFIX.len()..];
                SYNC_LOG.with(|log| log.borrow_mut().push(format!("verified {name}")));
            }
            Ok(())
        })
        .unwrap();
    let log = SYNC_LOG.with(|log| log.take());
    let at = |entry: &str| {
        log.iter()
            .position(|e| e == entry)
            .unwrap_or_else(|| panic!("missing {entry:?} in {log:?}"))
    };
    for name in [dep_name, NAME] {
        let (renamed, verified) = (
            at(&format!("rename {name}")),
            at(&format!("verified {name}")),
        );
        assert!(
            log[renamed..verified].iter().any(|e| e == "sync"),
            "{name}: {log:?}"
        );
    }
    assert!(
        at(&format!("verified {dep_name}")) < at(&format!("verified {reused_name}")),
        "{log:?}"
    );
    assert!(
        at(&format!("verified {reused_name}")) < at(&format!("verified {NAME}")),
        "{log:?}"
    );
}

#[test]
fn dropping_staged_restores_sealed_dirs_before_cleanup() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let _activity = private_dir(&store).unwrap();
    let bytes = nar(&[
        "(",
        "type",
        "directory",
        "entry",
        "(",
        "name",
        "sub",
        "node",
        "(",
        "type",
        "directory",
        "entry",
        "(",
        "name",
        "file",
        "node",
        "(",
        "type",
        "regular",
        "executable",
        "",
        "contents",
        "data",
        ")",
        ")",
        ")",
        ")",
        ")",
    ]);
    let links = nar::Links {
        max_nodes: crate::nar::MAX_NODES,
        store: &store,
        dependencies: HashSet::new(),
        own: None,
        references: &nar::no_references,
        verbatim: true,
        check_root_reference: true,
        fingerprinted: false,
        deferred: None,
        tree_check: None,
    };
    let hash = nix_hash(&Sha256::digest(&bytes).into());
    let expected = (bytes.len() as u64, hash.as_str());
    let staged = stage_archive(&links, NAME, expected, false, || Ok(bytes.as_slice())).unwrap();
    let stage_path = staged.stage.dir.path().to_path_buf();
    assert!(stage_path.exists());
    assert_eq!(
        fs::symlink_metadata(&staged.tree)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o555
    );
    assert_eq!(
        fs::symlink_metadata(staged.tree.join("sub"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o555
    );
    drop(staged);
    assert!(
        !stage_path.exists(),
        "sealed stage directory left behind at {}",
        stage_path.display()
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn one_device_flush_publishes_an_object_with_many_files() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let names = ["a", "b", "c", "d"];
    let mut tokens = vec!["(", "type", "directory"];
    for name in names {
        tokens.extend([
            "entry", "(", "name", name, "node", "(", "type", "regular", "contents", "data", ")",
            ")",
        ]);
    }
    tokens.push(")");
    let bytes = nar(&tokens);
    DEVICE_FLUSHES.with(|n| n.set(0));
    let installed = Cache::new(&bytes, &bytes).install(&store).unwrap();
    for name in names {
        assert_eq!(fs::read(installed[0].path.join(name)).unwrap(), b"data");
    }
    // Not one per file: a file is at most handed to the device. Linux
    // syncs each node instead before 5.8 or on a stacked filesystem.
    #[cfg(target_os = "linux")]
    let flushes = usize::from(super::batched_sync(&fs::File::open(&store).unwrap()).unwrap());
    #[cfg(target_os = "macos")]
    let flushes = 1;
    assert_eq!(DEVICE_FLUSHES.with(|n| n.get()), flushes);
    // Reusing the published object writes and flushes nothing.
    Cache::new(&bytes, &bytes).install(&store).unwrap();
    assert_eq!(DEVICE_FLUSHES.with(|n| n.get()), flushes);
}

#[cfg(target_os = "linux")]
#[test]
fn only_kernels_that_report_writeback_errors_sync_once() {
    for (release, batched) in [
        ("5.8.0", true),
        ("5.15.0-91-generic", true),
        ("6.1.0+", true),
        ("7.0.0-48-generic", true),
        ("10.0", true),
        ("5.7.19", false),
        ("4.19.0-27-amd64", false),
        ("3.10.0-1160.el7.x86_64", false),
        ("5", false),
        ("", false),
        ("linux", false),
    ] {
        assert_eq!(
            super::reports_writeback_errors(release.as_bytes()),
            batched,
            "{release}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn stacked_and_remote_filesystems_sync_each_node() {
    for magic in [0xEF53, 0x5846_5342, 0x9123_683E, 0x0102_1994] {
        assert!(super::records_own_errors(magic), "{magic:#x}");
    }
    // OverlayFS, FUSE, NFS, ZFS and SMB2.
    for magic in [0x794C_7630, 0x6573_5546, 0x6969, 0x2FC1_2FC1, 0xFE53_4D42] {
        assert!(!super::records_own_errors(magic), "{magic:#x}");
    }
}

#[test]
fn a_refused_store_keeps_its_stages_and_is_never_created() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let refuse = || Err(io::Error::other("refused"));
    assert!(super::locked_existing(&store, || Ok(())).is_err());
    assert!(!store.exists());
    private_dir(&store).unwrap();
    let stage = store.join(format!("{STAGE_PREFIX}{}", "x".repeat(32)));
    fs::create_dir(&stage).unwrap();
    let error = super::locked_existing(&store, refuse).err().unwrap();
    assert_eq!(error.to_string(), "refused");
    assert!(stage.exists());
    drop(super::locked_existing(&store, || Ok(())).unwrap());
    assert!(!stage.exists());
}

#[test]
fn install_text_checks_name_contents_and_references_before_publishing() {
    use crate::derivation::{Derivation, Input};
    use std::collections::{BTreeMap, BTreeSet};

    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().canonicalize().unwrap().join("store");
    private_dir(&store).unwrap();

    let src = crate::identity::text("fixture.txt", b"hello\n", &[]).unwrap();
    let dep = Derivation {
        name: "dep",
        system: "x86_64-linux",
        builder: "/bin/sh",
        outputs: BTreeSet::from(["out"]),
        args: vec![],
        env: BTreeMap::from([
            ("builder", "/bin/sh"),
            ("name", "dep"),
            ("system", "x86_64-linux"),
        ]),
        inputs: BTreeMap::new(),
        sources: BTreeSet::from([src.as_str()]),
    }
    .compute()
    .unwrap();
    let drv = Derivation {
        name: "fixture",
        system: "x86_64-linux",
        builder: "/bin/sh",
        outputs: BTreeSet::from(["out"]),
        args: vec![],
        env: BTreeMap::from([
            ("builder", "/bin/sh"),
            ("name", "fixture"),
            ("system", "x86_64-linux"),
        ]),
        inputs: BTreeMap::from([(
            dep.drv_path.as_str(),
            Input {
                input_hash: dep.input_hash,
                outputs: BTreeSet::from(["out"]),
            },
        )]),
        sources: BTreeSet::from([src.as_str()]),
    }
    .compute()
    .unwrap();

    // Tampered contents, missing/extra references, wrong name, or self-reference fail closed.
    assert!(
        super::install_text(&store, &drv.drv_path, b"Derive()", &[&dep.drv_path, &src]).is_err()
    );
    assert!(
        super::install_text(
            &store,
            &drv.drv_path,
            drv.aterm.as_bytes(),
            &[&dep.drv_path]
        )
        .is_err()
    );
    assert!(
        super::install_text(
            &store,
            &drv.drv_path,
            drv.aterm.as_bytes(),
            &[&dep.drv_path, &src, &drv.outputs["out"]],
        )
        .is_err()
    );
    assert!(
        super::install_text(
            &store,
            &drv.drv_path,
            drv.aterm.as_bytes(),
            &[&dep.drv_path, &src, &drv.drv_path],
        )
        .is_err()
    );
    let renamed = format!("{}-other.drv", &drv.drv_path[.."/nix/store/".len() + 32]);
    assert!(
        super::install_text(
            &store,
            &renamed,
            drv.aterm.as_bytes(),
            &[&dep.drv_path, &src]
        )
        .is_err()
    );
    assert_eq!(fs::read_dir(&store).unwrap().count(), 0);

    let first = super::install_text(
        &store,
        &drv.drv_path,
        drv.aterm.as_bytes(),
        &[&dep.drv_path, &src],
    )
    .unwrap();
    assert_eq!(fs::read_to_string(&first.path).unwrap(), drv.aterm);
    assert!(first.path.metadata().unwrap().permissions().readonly());
    let reused = super::install_text(
        &store,
        &drv.drv_path,
        drv.aterm.as_bytes(),
        &[&src, &dep.drv_path],
    )
    .unwrap();
    assert_eq!(reused, first);
}

#[test]
fn root_symlinks_into_verified_dependencies_install_and_rehash_as_signed() {
    let dep_name = &DEP[PREFIX.len()..];
    let dep_bytes = tree("file", ".");
    let dep = Cache::signed(DEP, "", &dep_bytes, &dep_bytes);
    let root_nar = |target: &str| nar(&["(", "type", "symlink", "target", target, ")"]);

    for (target, local_target) in [
        (format!("{DEP}/file"), format!("{dep_name}/file")),
        (DEP.to_owned(), dep_name.to_owned()),
    ] {
        let bytes = root_nar(&target);
        let root = Cache::signed(ROOT, DEP, &bytes, &bytes);
        let fetch = |key: &str| -> io::Result<&[u8]> {
            if key.starts_with('1') || dep.info.contains(&format!("URL: {key}\n")) {
                Ok(dep.fetch(key))
            } else {
                Ok(root.fetch(key))
            }
        };

        // Relocating private store layout: relative to the store directory,
        // and re-encoded byte-for-byte as signed on warm reuse.
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let installed = root.client.install(ROOT, &store, fetch).unwrap();
        assert!(installed[0].path.symlink_metadata().unwrap().is_symlink());
        assert_eq!(
            fs::read_link(&installed[0].path).unwrap(),
            PathBuf::from(&local_target)
        );
        if target.ends_with("/file") {
            assert_eq!(fs::read(&installed[0].path).unwrap(), b"data");
        } else {
            assert_eq!(fs::read(installed[0].path.join("file")).unwrap(), b"data");
        }
        assert_eq!(root.client.install(ROOT, &store, fetch).unwrap(), installed);
        // Never interchangeable with the verbatim layout.
        assert!(root.client.install_verbatim(ROOT, &store, fetch).is_err());
        fs::set_permissions(&installed[1].path, fs::Permissions::from_mode(0o700)).unwrap();

        // Verbatim store layout: keeps the signed /nix/store target.
        let verbatim_store = temp.path().join("verbatim");
        let verbatim = root
            .client
            .install_verbatim(ROOT, &verbatim_store, fetch)
            .unwrap();
        assert_eq!(
            fs::read_link(&verbatim[0].path).unwrap(),
            PathBuf::from(&target)
        );
        assert_eq!(
            root.client
                .install_verbatim(ROOT, &verbatim_store, fetch)
                .unwrap(),
            verbatim
        );
        assert!(root.client.install(ROOT, &verbatim_store, fetch).is_err());
        fs::set_permissions(&verbatim[1].path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    // Refuse unreferenced dependencies, self links, external targets,
    // relative root links and noncanonical suffixes in both layouts.
    for (target, reference) in [
        (format!("{DEP}/file"), ""),
        (DEP.to_owned(), ""),
        (ROOT.to_owned(), ROOT),
        ("/etc/passwd".to_owned(), DEP),
        ("file".to_owned(), DEP),
        (format!("{dep_name}/file"), DEP),
        (format!("../{dep_name}/file"), DEP),
        (format!("./{dep_name}/file"), DEP),
        (format!("{DEP}/"), DEP),
        (format!("{DEP}/."), DEP),
        (format!("{DEP}/file/."), DEP),
        (format!("{DEP}//file"), DEP),
        (format!("{DEP}/../{dep_name}/file"), DEP),
    ] {
        let bytes = root_nar(&target);
        let root = Cache::signed(ROOT, reference, &bytes, &bytes);
        let fetch = |key: &str| -> io::Result<&[u8]> {
            if key.starts_with('1') || dep.info.contains(&format!("URL: {key}\n")) {
                Ok(dep.fetch(key))
            } else {
                Ok(root.fetch(key))
            }
        };
        for verbatim in [false, true] {
            let temp = crate::temp::tempdir().unwrap();
            let store = temp.path().join("store");
            let result = if verbatim {
                root.client.install_verbatim(ROOT, &store, fetch)
            } else {
                root.client.install(ROOT, &store, fetch)
            };
            assert!(result.is_err(), "verbatim={verbatim} target={target}");
            assert!(!store.join(NAME).exists());
            if let Ok(entries) = fs::read_dir(&store) {
                for entry in entries {
                    let path = entry.unwrap().path();
                    if path.symlink_metadata().unwrap().is_dir() {
                        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
                    }
                }
            }
        }
    }

    // Reference-free source NARs never accept a symlink root.
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().canonicalize().unwrap().join("sources");
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    let link_nar = root_nar(DEP);
    let digest: [u8; 32] = Sha256::digest(&link_nar).into();
    let fixed = crate::identity::FixedOutput::from_hash("link", FixedHash::Nar(digest)).unwrap();
    assert!(install_source(&store, &fixed.path, &link_nar).is_err());
}

#[test]
fn links_through_symlink_root_dependencies_install_and_rehash_as_signed() {
    const MID: &str = "/nix/store/22222222222222222222222222222222-mid";
    let dep_bytes = tree("file", ".");
    let dep = Cache::signed(DEP, "", &dep_bytes, &dep_bytes);
    let root_nar = |target: &str| nar(&["(", "type", "symlink", "target", target, ")"]);
    let mid_whole = root_nar(DEP);
    let mid_file = root_nar(&format!("{DEP}/file"));

    for (mid_bytes, root_bytes, is_file) in [
        // Whole-object root link to a whole-object symlink-root dependency.
        (mid_whole.clone(), root_nar(MID), false),
        // Subpath root link to a suffix beneath a whole-object symlink-root dependency.
        (mid_whole.clone(), root_nar(&format!("{MID}/file")), true),
        // Whole-object root link to a file symlink-root dependency.
        (mid_file.clone(), root_nar(MID), true),
        // Interior link inside a directory root pointing into a symlink-root dependency.
        (
            mid_whole.clone(),
            tree("file", &format!("{MID}/file")),
            true,
        ),
    ] {
        let mid = Cache::signed(MID, DEP, &mid_bytes, &mid_bytes);
        let root = Cache::signed(ROOT, MID, &root_bytes, &root_bytes);
        let fetch = |key: &str| -> io::Result<&[u8]> {
            if key.starts_with('1') || dep.info.contains(&format!("URL: {key}\n")) {
                Ok(dep.fetch(key))
            } else if key.starts_with('2') || mid.info.contains(&format!("URL: {key}\n")) {
                Ok(mid.fetch(key))
            } else {
                Ok(root.fetch(key))
            }
        };
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let installed = root.client.install(ROOT, &store, fetch).unwrap();
        if root_bytes == tree("file", &format!("{MID}/file")) {
            assert_eq!(fs::read(installed[0].path.join("link")).unwrap(), b"data");
        } else if is_file {
            assert_eq!(fs::read(&installed[0].path).unwrap(), b"data");
        } else {
            assert_eq!(fs::read(installed[0].path.join("file")).unwrap(), b"data");
        }
        // Warm reuse re-encodes through check_dependency and matches the signed NAR.
        assert_eq!(root.client.install(ROOT, &store, fetch).unwrap(), installed);
        for entry in &installed {
            if entry.path.symlink_metadata().unwrap().is_dir() {
                let _ = fs::set_permissions(&entry.path, fs::Permissions::from_mode(0o700));
            }
        }
    }

    // Traversing a suffix beneath a file symlink-root dependency fails closed.
    let mid = Cache::signed(MID, DEP, &mid_file, &mid_file);
    let bad_root = root_nar(&format!("{MID}/extra"));
    let root = Cache::signed(ROOT, MID, &bad_root, &bad_root);
    let fetch = |key: &str| -> io::Result<&[u8]> {
        if key.starts_with('1') || dep.info.contains(&format!("URL: {key}\n")) {
            Ok(dep.fetch(key))
        } else if key.starts_with('2') || mid.info.contains(&format!("URL: {key}\n")) {
            Ok(mid.fetch(key))
        } else {
            Ok(root.fetch(key))
        }
    };
    let temp = crate::temp::tempdir().unwrap();
    assert!(
        root.client
            .install(ROOT, &temp.path().join("store"), fetch)
            .is_err()
    );
}

#[test]
fn early_archives_use_window_slots_and_are_never_assigned_twice() {
    let mut window = StageWindow::new(8);
    let sizes = |i| match i {
        7 => MAX_NAR_SIZE / 2,
        9 => MAX_NAR_SIZE * 3 / 4,
        12 => MAX_NAR_SIZE / 4,
        15 => MAX_NAR_SIZE / 8,
        _ => 1,
    };
    // The first archive is slow. Two workers can start large archives,
    // but the two largest together exceed the allowance.
    let mut order = Vec::new();
    while window.outstanding() < 8 {
        order.push(window.claim(8, 16, sizes));
    }
    assert_eq!(order, [0, 9, 12, 1, 2, 3, 4, 5]);
    // Even after learning of a later failure, finish every earlier gap.
    window.first_err = 12;
    while window.next < window.first_err {
        window.commit += 1;
        order.push(window.claim(8, 16, sizes));
        assert_eq!(window.outstanding(), 8);
    }
    assert_eq!(window.next, 13);
    assert!(window.early.is_empty());
    order.sort_unstable();
    assert_eq!(order, (0..13).collect::<Vec<_>>());
}

#[test]
fn staging_keeps_small_and_distant_archives_in_order() {
    let mut window = StageWindow::new(4);
    let sizes = |i| {
        if i == 130 {
            MAX_NAR_SIZE
        } else {
            1024 + i as u64
        }
    };
    for pos in 0..3 {
        assert_eq!(window.claim(4, 131, sizes), pos);
    }
    assert_eq!(window.claim(4, 131, sizes), 130);
}

#[test]
fn concurrent_staging_enforces_transfer_budget() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let _activity = install_lock(&store, false).unwrap();
    let store_dir = File::open(&store).unwrap();
    let batched = batched_sync(&store_dir).unwrap();

    let count = 6usize;
    let mut caches_data = Vec::with_capacity(count);
    let mut cached_objects = Vec::with_capacity(count);
    let mut total_bytes = 0u64;
    for i in 0..count {
        let store_path = format!("{PREFIX}{:0>32}-pkg-{i}", i + 1);
        let bytes = tree(&format!("file-{i}"), ".");
        let cache = Cache::signed(&store_path, "", &bytes, &bytes);
        let object = cache.client.parse(&store_path, &cache.info).unwrap();
        total_bytes += cache.file.len() as u64;
        caches_data.push((object.url.clone(), cache.file.clone()));
        cached_objects.push(CachedObject {
            object,
            cache_index: 0,
        });
    }
    let client = Client::default();
    let fetch = |key: &str| -> io::Result<io::Cursor<Vec<u8>>> {
        std::thread::sleep(std::time::Duration::from_millis(2));
        caches_data
            .iter()
            .find(|(url, _)| url == key)
            .map(|(_, data)| io::Cursor::new(data.clone()))
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    };
    let shared_caches = [SharedCacheSource::new(&client, &fetch)];
    let plan: Vec<PlannedObject<'_>> = cached_objects
        .iter()
        .map(|record| {
            let name = &record.object.store_path[PREFIX.len()..];
            PlannedObject {
                record,
                name,
                path: store.join(name),
                links: nar::Links {
                    max_nodes: crate::nar::MAX_NODES,
                    store: &store,
                    dependencies: HashSet::new(),
                    own: None,
                    references: &nar::no_references,
                    verbatim: true,
                    check_root_reference: true,
                    fingerprinted: false,
                    deferred: None,
                    tree_check: None,
                },
                needs_fetch: true,
            }
        })
        .collect();
    let fetch_indices: Vec<usize> = (0..plan.len()).collect();
    let missing = HashSet::new();
    let install_ctx = InstallContext {
        store: &store,
        verbatim: true,
        batched,
        system: false,
        missing: &missing,
    };

    let installs = AtomicUsize::new(0);
    let share = StagingShare::new(&installs);

    // Tight budget (1 byte short) must fail closed and leave no leaked stage dirs.
    let tight = TransferBudget::new(total_bytes - 1);
    let mut trusted = VerifiedObjects::default();
    let mut unsynced = Vec::new();
    let mut verified = HashSet::new();
    let mut staged_batch = Vec::new();
    let mut check = |_: InstallEvent<'_>| Ok(());
    let task = Task::counted("test", count as u64);
    let mut commit = CommitState {
        store_dir: &store_dir,
        ctx: &install_ctx,
        trusted: &mut trusted,
        unsynced: &mut unsynced,
        verified: &mut verified,
        staged_batch: &mut staged_batch,
        share: &share,
        check: &mut check,
    };
    let err: Error = install_plan_concurrent(
        &plan,
        &fetch_indices,
        &shared_caches,
        4,
        &tight,
        &task,
        &mut commit,
    )
    .unwrap_err();
    match err {
        Error::Store { source, .. } => {
            assert_eq!(source.to_string(), "closure transfer limit exceeded");
        }
        other => panic!("expected Store transfer limit error, got {other:?}"),
    }
    let leaked_stages: Vec<_> = fs::read_dir(&store)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| is_stage_name(&e.file_name()))
        .collect();
    assert!(
        leaked_stages.is_empty(),
        "expected no leaked stages, found {leaked_stages:?}"
    );

    // Exact budget succeeds with 0 remaining bytes.
    let exact = TransferBudget::new(total_bytes);
    let mut trusted = VerifiedObjects::default();
    let mut unsynced = Vec::new();
    let mut verified = HashSet::new();
    let mut staged_batch = Vec::new();
    let mut check = |_: InstallEvent<'_>| Ok(());
    let mut commit = CommitState {
        store_dir: &store_dir,
        ctx: &install_ctx,
        trusted: &mut trusted,
        unsynced: &mut unsynced,
        verified: &mut verified,
        staged_batch: &mut staged_batch,
        share: &share,
        check: &mut check,
    };
    install_plan_concurrent::<_, Error>(
        &plan,
        &fetch_indices,
        &shared_caches,
        4,
        &exact,
        &task,
        &mut commit,
    )
    .unwrap();
    flush_staged_batch::<Error>(
        &mut staged_batch,
        &store_dir,
        &install_ctx,
        &mut trusted,
        &mut unsynced,
        &mut verified,
        &mut check,
    )
    .unwrap();
    assert_eq!(exact.remaining(), 0);
    for item in &plan {
        assert!(item.path.exists(), "missing {}", item.path.display());
    }
}

#[test]
fn concurrent_installs_share_the_open_file_limit() {
    // One install keeps two full batches where the usual limit allows them.
    assert_eq!(stage_batch(1, None), STAGE_BATCH);
    assert_eq!(stage_batch(1, Some(1024)), STAGE_BATCH);
    // Two batches of every install stay within a quarter of the limit.
    for (installs, limit) in [(1, 256), (3, 1024), (4, 1024), (8, 1024), (8, 10240)] {
        let batch = stage_batch(installs, Some(limit));
        assert!(batch >= 1);
        assert!(
            (2 * batch * installs) as u64 <= limit / 4,
            "{installs} of {limit}"
        );
    }
    // An install can always make progress.
    assert_eq!(stage_batch(1000, Some(256)), 1);

    let installs = AtomicUsize::new(0);
    let first = StagingShare::new(&installs);
    let second = StagingShare::new(&installs);
    assert_eq!(installs.load(Ordering::Relaxed), 2);
    drop((first, second));
    assert_eq!(installs.load(Ordering::Relaxed), 0);
}

// Publishing a batch waits for the disk. Workers stage the next batch
// meanwhile, and no more than that.
#[test]
fn staging_continues_while_a_batch_is_published() {
    const WORKERS: usize = 4;
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let _activity = install_lock(&store, false).unwrap();
    let store_dir = File::open(&store).unwrap();
    // A low limit of open files makes for smaller batches.
    let installs = AtomicUsize::new(0);
    let share = StagingShare::new(&installs);
    let batch = share.batch();
    let count = 3 * batch;
    let mut archives = HashMap::new();
    let mut records = Vec::with_capacity(count);
    for i in 0..count {
        let store_path = format!("{PREFIX}{:0>32}-pkg-{i}", i + 1);
        let bytes = tree(&format!("file-{i}"), ".");
        let cache = Cache::signed(&store_path, "", &bytes, &bytes);
        let object = cache.client.parse(&store_path, &cache.info).unwrap();
        archives.insert(object.url.clone(), cache.file);
        records.push(CachedObject {
            object,
            cache_index: 0,
        });
    }
    let client = Client::default();
    let fetched = std::sync::atomic::AtomicUsize::new(0);
    let fetch = |key: &str| {
        fetched.fetch_add(1, Ordering::SeqCst);
        Ok(archives[key].as_slice())
    };
    let shared_caches = [SharedCacheSource::new(&client, &fetch)];
    let plan: Vec<PlannedObject<'_>> = records
        .iter()
        .map(|record| {
            let name = &record.object.store_path[PREFIX.len()..];
            PlannedObject {
                record,
                name,
                path: store.join(name),
                links: nar::Links {
                    max_nodes: crate::nar::MAX_NODES,
                    store: &store,
                    dependencies: HashSet::new(),
                    own: None,
                    references: &nar::no_references,
                    verbatim: true,
                    check_root_reference: true,
                    fingerprinted: false,
                    deferred: None,
                    tree_check: None,
                },
                needs_fetch: true,
            }
        })
        .collect();
    let fetch_indices: Vec<usize> = (0..plan.len()).collect();
    let missing = HashSet::new();
    let install_ctx = InstallContext {
        store: &store,
        verbatim: true,
        batched: true,
        system: false,
        missing: &missing,
    };
    // Hold the first publication until the workers have gone as far as they
    // may, then a little longer to see that they stop there.
    let limit = batch + WORKERS + batch;
    let mut during_first = None;
    let mut published = Vec::new();
    let mut check = |event: InstallEvent<'_>| {
        if let InstallEvent::Publishing([object]) = event {
            if during_first.is_none() {
                let start = std::time::Instant::now();
                while fetched.load(Ordering::SeqCst) < limit && start.elapsed().as_secs() < 10 {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
                during_first = Some(fetched.load(Ordering::SeqCst));
            }
            published.push(object.store_path.clone());
        }
        Ok(())
    };
    let mut trusted = VerifiedObjects::default();
    let (mut unsynced, mut verified) = (Vec::new(), HashSet::new());
    let mut staged_batch = Vec::new();
    install_plan_concurrent::<_, Error>(
        &plan,
        &fetch_indices,
        &shared_caches,
        WORKERS,
        &TransferBudget::new(MAX_CLOSURE_SIZE),
        &Task::counted("test", count as u64),
        &mut CommitState {
            store_dir: &store_dir,
            ctx: &install_ctx,
            trusted: &mut trusted,
            unsynced: &mut unsynced,
            verified: &mut verified,
            staged_batch: &mut staged_batch,
            share: &share,
            check: &mut check,
        },
    )
    .unwrap();
    assert!(staged_batch.is_empty());
    assert_eq!(during_first, Some(limit));
    let planned: Vec<_> = records
        .iter()
        .map(|r| r.object.store_path.clone())
        .collect();
    assert_eq!(published, planned);
}

// Only a tree that matches its signed NAR on disk leaves staging, so that a
// publication never has to read it again.
#[test]
fn staging_verifies_the_extracted_tree() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let _activity = install_lock(&store, false).unwrap();
    let links = nar::Links {
        max_nodes: crate::nar::MAX_NODES,
        store: &store,
        dependencies: HashSet::new(),
        own: None,
        references: &nar::no_references,
        verbatim: true,
        check_root_reference: true,
        fingerprinted: false,
        deferred: None,
        tree_check: None,
    };
    let bytes = tree("bin", "bin");
    let other = tree("bin", "other");
    let hash = nix_hash(&Sha256::digest(&bytes).into());
    let expected = (bytes.len() as u64, hash.as_str());
    let stage = |nar: &[u8]| stage_archive(&links, NAME, expected, true, || Ok(nar));
    let staged = stage(&bytes).unwrap();
    assert!(staged.fingerprint.is_some());
    drop(staged);
    assert!(stage(&other).is_err());
    let left: Vec<_> = fs::read_dir(&store).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
}

// Staged objects wait for their batch with their snapshots in memory. Past a
// shared budget an object goes without one, but never without its full check.
#[test]
fn staged_snapshots_share_a_budget() {
    use super::fingerprint::{Budget, STAGED};
    static BUDGET: Budget = Budget::new(800);
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    let _activity = install_lock(&store, false).unwrap();
    let links = nar::Links {
        max_nodes: crate::nar::MAX_NODES,
        store: &store,
        dependencies: HashSet::new(),
        own: None,
        references: &nar::no_references,
        verbatim: true,
        check_root_reference: true,
        fingerprinted: false,
        deferred: None,
        tree_check: None,
    };
    let bytes = tree("bin", "bin");
    let other = tree("bin", "other");
    let hash = nix_hash(&Sha256::digest(&bytes).into());
    let expected = (bytes.len() as u64, hash.as_str());
    let stage = |nar: &[u8]| stage_archive(&links, NAME, expected, true, || Ok(nar));

    let shared = STAGED.replace(&BUDGET);
    let mut held = Vec::new();
    loop {
        let staged = stage(&bytes).unwrap();
        let recorded = staged.fingerprint.is_some();
        held.push(staged);
        if !recorded {
            break;
        }
    }
    assert!(held.len() > 1, "the first snapshot must fit");
    // The refused snapshot's first entry fit, and its share came back.
    let left = BUDGET.left();
    assert_eq!(left, 340);
    assert!(stage(&other).is_err());
    assert_eq!(BUDGET.left(), left);

    held.remove(0);
    assert!(stage(&bytes).unwrap().fingerprint.is_some());
    held.clear();
    assert_eq!(BUDGET.left(), 800);
    STAGED.set(shared);
}

#[test]
fn install_source_verbatim_preserves_interior_links_and_rejects_root_links() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().canonicalize().unwrap().join("sources");
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    let identity =
        |nar: &[u8]| crate::identity::nar("demo-src", Sha256::digest(nar).into(), &[]).unwrap();

    for target in ["../escape", "../../escape", "/absolute"] {
        let bytes = tree("bin", target);
        let path = identity(&bytes);
        let digest: [u8; 32] = Sha256::digest(&bytes).into();

        // Non-verbatim install_source still rejects escaping/external links.
        assert!(install_source(&store, &path, &bytes).is_err(), "{target}");

        let installed = install_source_verbatim(&store, &path, &bytes).unwrap();
        assert_eq!(
            fs::read_link(installed.path.join("link")).unwrap(),
            Path::new(target)
        );
        // Reuse succeeds on the same verbatim source and via install_fixed_nar_verbatim.
        assert_eq!(
            install_source_verbatim(&store, &path, &bytes).unwrap(),
            installed
        );
        assert_eq!(
            install_fixed_nar_verbatim(&store, &path, FixedHash::Nar(digest), &bytes).unwrap(),
            installed
        );
    }

    // Reference-free source NARs still reject a symlink root even when verbatim.
    let root_link = nar(&["(", "type", "symlink", "target", DEP, ")"]);
    let digest: [u8; 32] = Sha256::digest(&root_link).into();
    let fixed = crate::identity::FixedOutput::from_hash("link", FixedHash::Nar(digest)).unwrap();
    assert!(install_source_verbatim(&store, &fixed.path, &root_link).is_err());
    assert!(
        install_fixed_nar_verbatim(&store, &fixed.path, FixedHash::Nar(digest), &root_link)
            .is_err()
    );
}

#[test]
fn a_publication_keeps_to_the_entry_limit_it_is_given() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().canonicalize().unwrap().join("store");
    fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    let bytes = crate::source::nar_from_files([("a/b", &b""[..], false)]).unwrap();
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    let name = format!("{}-demo-src", "0".repeat(32));
    // The root, a directory and a file.
    let publish = |most| {
        publish_verified_nar(
            &store,
            &name,
            &*bytes,
            (bytes.len(), digest),
            Keep::Verbatim,
            most,
            None,
        )
    };
    assert!(publish(2).unwrap_err().to_string().contains("entry limit"));
    assert!(!store.join(&name).exists());
    publish(3).unwrap();
}

#[test]
fn a_verified_nar_file_installs_like_its_bytes() {
    use crate::source::{TarballLimits, nar_from_files, nar_hash};
    let temp = crate::temp::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let new_store = |name: &str| {
        let store = root.join(name);
        fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
        store
    };
    let body = vec![7; 3 << 20];
    let bytes = nar_from_files([
        ("bin/run", &b"#!/bin/sh\n"[..], true),
        ("data", &body[..], false),
    ])
    .unwrap();
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    let path = crate::identity::nar("demo-src", digest, &[]).unwrap();
    let file = root.join("demo.nar");
    let open = |bytes: &[u8]| {
        fs::write(&file, bytes).unwrap();
        TarballLimits::default()
            .read_nar_file(File::open(&file).unwrap(), &nar_hash(bytes))
            .unwrap()
    };
    let archive = open(&bytes);
    assert!(!archive.is_resident());

    let store = new_store("streamed");
    let installed = install_pinned_source_verbatim(&store, &path, &archive).unwrap();
    let expected = install_source_verbatim(&new_store("memory"), &path, &bytes).unwrap();
    assert_eq!(installed.nar_hash, expected.nar_hash);
    assert!(fs::read(installed.path.join("data")).unwrap() == body);
    // Either one reuses the other's object.
    for reused in [
        install_pinned_source_verbatim(&store, &path, &archive).unwrap(),
        install_source_verbatim(&store, &path, &bytes).unwrap(),
    ] {
        assert_eq!(reused, installed);
    }

    // Another identity, or bytes changed after verification, publish nothing.
    let store = new_store("refused");
    let empty = || fs::read_dir(&store).unwrap().next().is_none();
    let other = crate::identity::nar("demo-src", [1; 32], &[]).unwrap();
    let err = install_pinned_source_verbatim(&store, &other, &archive).unwrap_err();
    assert!(err.to_string().contains("does not match its store path"));
    let at = bytes.len() / 2;
    std::os::unix::fs::FileExt::write_all_at(
        &File::options().write(true).open(&file).unwrap(),
        b"!",
        at as u64,
    )
    .unwrap();
    let err = install_pinned_source_verbatim(&store, &path, &archive).unwrap_err();
    assert!(
        err.to_string().contains("changed after verification"),
        "{err}"
    );
    assert!(empty());
}

/// An object with a link at `place` and nothing else.
fn placed(place: &str, target: &str) -> Vec<u8> {
    let names: Vec<_> = place.split('/').collect();
    let mut tokens = vec![];
    for name in &names {
        tokens.extend(["(", "type", "directory", "entry", "(", "name", name, "node"]);
    }
    tokens.extend(["(", "type", "symlink", "target", target, ")"]);
    tokens.extend([")"].repeat(2 * names.len()));
    nar(&tokens)
}

#[test]
fn fhs_links_are_kept_only_in_their_place() {
    const FHS: [(&str, &str); 9] = [
        ("bin", "/usr/bin"),
        ("sbin", "/usr/sbin"),
        ("lib", "/usr/lib"),
        ("lib32", "/usr/lib32"),
        ("lib64", "/usr/lib64"),
        ("libexec", "/usr/libexec"),
        ("usr/lib", "/usr/lib64"),
        ("usr/lib", "/usr/lib32"),
        ("usr/lib64/ld-linux.so.2", "/usr/lib32/ld-linux.so.2"),
    ];
    const NEAR_MISSES: [(&str, &str); 14] = [
        ("bin", "/usr/sbin"),
        ("bin", "/usr/bin/"),
        ("bin", "/usr//bin"),
        ("bin", "/usr/bin/env"),
        ("bin", "/bin"),
        ("bin", "../../../usr/bin"),
        ("lib", "/usr/lib64"),
        ("lib64", "/usr/lib"),
        ("share", "/usr/share"),
        ("share/bin", "/usr/bin"),
        ("usr/bin", "/usr/bin"),
        ("usr/lib", "/usr/lib"),
        ("usr/lib64", "/usr/lib64"),
        ("usr/lib/ld-linux.so.2", "/usr/lib32/ld-linux.so.2"),
    ];
    let install = |bytes: &[u8], store: &Path| Cache::new(bytes, bytes).install(store);
    for (place, target) in FHS {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let bytes = placed(place, target);
        let installed = install(&bytes, &store).unwrap();
        let link = installed[0].path.join(place);
        assert_eq!(fs::read_link(&link).unwrap().as_os_str(), target);
        // Verified again from the disk, with the same NAR hash.
        assert_eq!(install(&bytes, &store).unwrap(), installed);
        // Another spelling on the disk is damage.
        let folder = link.parent().unwrap();
        fs::set_permissions(folder, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_file(&link).unwrap();
        symlink(format!("{target}/"), &link).unwrap();
        nar::normalize_mtime(&link).unwrap();
        nar::normalize_mtime(folder).unwrap();
        fs::set_permissions(folder, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(install(&bytes, &store).is_err(), "{place}");
    }
    for (place, target) in NEAR_MISSES {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let result = install(&placed(place, target), &store);
        assert!(result.is_err(), "{place} -> {target}");
        assert!(!store.join(NAME).exists());
    }
    // Never as the object itself.
    let bytes = nar(&["(", "type", "symlink", "target", "/usr/bin", ")"]);
    let temp = crate::temp::tempdir().unwrap();
    assert!(install(&bytes, &temp.path().join("store")).is_err());
}

/// A link to a file through such a folder would lead to the user's computer.
#[test]
fn no_object_links_through_the_fhs_link_of_a_dependency() {
    for (place, target) in [("bin", "/usr/bin"), ("usr/lib", "/usr/lib64")] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let bytes = placed(place, target);
        let dep = Cache::signed(DEP, "", &bytes, &bytes);
        let through = format!("{DEP}/{place}/env");
        let result = install_link(&store, &dep, &through, DEP);
        assert!(result.is_err(), "{place}");
        assert!(!store.join(NAME).exists());
        // The package itself can be named.
        assert!(install_link(&store, &dep, DEP, DEP).is_ok(), "{place}");
    }
}
