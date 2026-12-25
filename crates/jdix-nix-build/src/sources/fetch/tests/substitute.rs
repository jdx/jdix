//! Locked nixpkgs store paths taken from a signed binary cache. Nix 2.36.0
//! substitutes the same path when its store lacks it.
use super::{FetchedSources, MemoryCache, digest, expected_nar, github};
use crate::BuildError;
use base64::prelude::*;
use ed25519_dalek::{Signer, SigningKey};
use jdix_store::Client;
use jdix_store::source::{LargeSource, nar_from_files, nar_hash};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::io;

const KEY: [u8; 32] = [7; 32];

fn tree() -> Vec<u8> {
    nar_from_files([("flake.nix", &b"{ outputs = _: { }; }"[..], false)]).unwrap()
}

fn store_path(nar: &[u8]) -> String {
    let source = LargeSource::verify(nar, &nar_hash(nar)).unwrap();
    source.source_path().unwrap()
}

fn lock(nar: &[u8]) -> Value {
    json!({"root":"root","version":7,"nodes":{
        "root":{"inputs":{"nixpkgs":"src"}},
        "src":{
            "original":{"type":"indirect","id":"nixpkgs"},
            "locked":{
                "type":"path","path":store_path(nar),"narHash":nar_hash(nar),"lastModified":0
            }
        }
    }})
}

/// A binary cache holding `file` as the archive of the tree `nar`.
struct Remote {
    info: String,
    file: Vec<u8>,
    requests: RefCell<Vec<String>>,
}

impl Remote {
    fn new(nar: &[u8], file: &[u8], seed: [u8; 32]) -> Self {
        Self::sized(nar, file, seed, nar.len())
    }

    /// Sign `size` as the length of `nar`.
    fn sized(nar: &[u8], file: &[u8], seed: [u8; 32], size: usize) -> Self {
        let path = store_path(nar);
        let hash = nix32(&Sha256::digest(nar));
        let signature = SigningKey::from_bytes(&seed)
            .sign(format!("1;{path};sha256:{hash};{size};").as_bytes());
        let info = format!(
            "StorePath: {path}\nReferences: \nNarHash: sha256:{hash}\nNarSize: {size}\n\
             FileSize: {size}\nFileHash: sha256:{hash}\nCompression: none\n\
             URL: nar/{hash}.nar\nSig: test:{}\n",
            BASE64_STANDARD.encode(signature.to_bytes())
        );
        Self {
            info,
            file: file.to_vec(),
            requests: RefCell::default(),
        }
    }

    fn substitute(&self, lock: &str, cache: &MemoryCache) -> Result<usize, BuildError> {
        FetchedSources::substitute_paths(lock, digest(lock), cache, &client(), |key| {
            self.requests.borrow_mut().push(key.to_owned());
            Ok(io::Cursor::new(if key.starts_with("nar/") {
                self.file.clone()
            } else {
                self.info.clone().into_bytes()
            }))
        })
    }
}

fn nix32(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";
    (0..(bytes.len() * 8).div_ceil(5))
        .rev()
        .map(|group| {
            let (byte, shift) = (group * 5 / 8, group * 5 % 8);
            let next = bytes.get(byte + 1).copied().unwrap_or(0);
            let pair = u16::from_le_bytes([bytes[byte], next]);
            DIGITS[usize::from(pair >> shift & 0x1f)] as char
        })
        .collect()
}

fn client() -> Client {
    let key = BASE64_STANDARD.encode(SigningKey::from_bytes(&KEY).verifying_key().as_bytes());
    Client::new(&format!("test:{key}")).unwrap()
}

fn offline(lock: &str, cache: &MemoryCache) -> Result<FetchedSources, BuildError> {
    FetchedSources::fetch_cached(lock, digest(lock), cache, |url| -> io::Result<io::Empty> {
        panic!("unexpected request for {url}")
    })
}

#[test]
fn a_locked_store_path_is_substituted_once_and_checked_again() {
    let nar = tree();
    let lock = lock(&nar).to_string();
    let cache = MemoryCache::default();
    let remote = Remote::new(&nar, &nar, KEY);
    assert!(offline(&lock, &cache).is_err());
    assert_eq!(remote.substitute(&lock, &cache).unwrap(), 1);
    let requests = remote.requests.borrow().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0],
        format!("{}.narinfo", &store_path(&nar)["/nix/store/".len()..][..32])
    );
    let fetched = offline(&lock, &cache).unwrap();
    assert_eq!(*fetched.archives().unwrap()["src"], nar[..]);
    // The cached tree needs no more requests.
    assert_eq!(remote.substitute(&lock, &cache).unwrap(), 0);
    assert_eq!(remote.requests.borrow().len(), 2);
}

#[test]
fn other_inputs_are_never_requested_from_the_binary_cache() {
    let nar = tree();
    let lock = json!({"root":"root","version":7,"nodes":{
        "root":{"inputs":{"lib":"lib"}},
        "lib":github(&nar_hash(&nar), json!({})),
    }})
    .to_string();
    let remote = Remote::new(&nar, &nar, KEY);
    let cache = MemoryCache::default();
    assert_eq!(remote.substitute(&lock, &cache).unwrap(), 0);
    assert!(remote.requests.borrow().is_empty());
}

#[test]
fn nothing_unverified_is_stored() {
    let nar = tree();
    let good = lock(&nar);
    let refused = |remote: &Remote, lock: &Value| {
        let cache = MemoryCache::default();
        let lock = lock.to_string();
        let err = remote.substitute(&lock, &cache).unwrap_err();
        assert!(cache.0.borrow().is_empty());
        assert!(offline(&lock, &cache).is_err());
        err.to_string()
    };

    // Signed by another key.
    let err = refused(&Remote::new(&nar, &nar, [8; 32]), &good);
    assert!(err.contains("no valid trusted signature"), "{err}");

    // The archive is another tree, or not a NAR.
    for file in [expected_nar(), b"not a nar".to_vec(), Vec::new()] {
        let err = refused(&Remote::new(&nar, &file, KEY), &good);
        assert!(err.contains("substituted source node \"src\""), "{err}");
    }

    // The archive is the tree, but its signed length is another.
    for (size, reason) in [
        (nar.len() + 8, "NAR is shorter than its signed size"),
        (nar.len() - 8, "NAR exceeds its signed size"),
    ] {
        let err = refused(&Remote::sized(&nar, &nar, KEY, size), &good);
        assert!(err.contains(reason), "{err}");
        assert!(err.contains("substituted source node \"src\""), "{err}");
    }

    // The lock's path is not the one its narHash gives, whichever tree the
    // cache would serve. Nothing is requested.
    let other = expected_nar();
    for path in [store_path(&other), "/etc/passwd".into()] {
        let mut changed = good.clone();
        changed["nodes"]["src"]["locked"]["path"] = json!(path);
        let remote = Remote::new(&other, &other, KEY);
        refused(&remote, &changed);
        assert!(remote.requests.borrow().is_empty());
    }

    // Path and narHash agree, but the cache answers with another path.
    let err = refused(&Remote::new(&other, &other, KEY), &good);
    assert!(err.contains("store path mismatch"), "{err}");
}

#[test]
fn a_path_the_binary_cache_lacks_fails() {
    let nar = tree();
    let lock = lock(&nar).to_string();
    let cache = MemoryCache::default();
    let result = FetchedSources::substitute_paths(
        &lock,
        digest(&lock),
        &cache,
        &client(),
        |_| -> io::Result<io::Empty> { Err(io::ErrorKind::NotFound.into()) },
    );
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("locked store path is not in the binary cache"),
        "{err}"
    );
    assert!(cache.0.borrow().is_empty());
}

#[test]
fn a_damaged_cache_entry_is_not_replaced() {
    let nar = tree();
    let lock = lock(&nar).to_string();
    let cache = MemoryCache::default();
    cache.0.borrow_mut().insert(nar_hash(&nar), expected_nar());
    let remote = Remote::new(&nar, &nar, KEY);
    assert_eq!(remote.substitute(&lock, &cache).unwrap(), 0);
    assert!(remote.requests.borrow().is_empty());
    assert!(offline(&lock, &cache).is_err());
}

#[test]
fn a_substituted_tree_never_skips_the_checks_of_a_git_input() {
    let nar = tree();
    let with_git = |claims: Value| {
        let mut lock = lock(&nar);
        let mut locked = json!({
            "type":"git","url":"https://example.com/r.git",
            "rev":"0123456789abcdef0123456789abcdef01234567","narHash":nar_hash(&nar)
        });
        locked
            .as_object_mut()
            .unwrap()
            .extend(claims.as_object().unwrap().clone());
        lock["nodes"]["root"]["inputs"]["lib"] = json!("lib");
        lock["nodes"]["lib"] = json!({"locked":locked});
        lock.to_string()
    };
    for claims in [
        json!({"lastModified":1}),
        json!({"revCount":2}),
        json!({"lastModified":1,"revCount":2}),
    ] {
        let lock = with_git(claims);
        let remote = Remote::new(&nar, &nar, KEY);
        let cache = MemoryCache::default();
        // A retry is refused too, since nothing was stored.
        for _ in 0..2 {
            let err = remote.substitute(&lock, &cache).unwrap_err().to_string();
            assert!(err.contains("checks of git node \"lib\""), "{err}");
        }
        assert!(remote.requests.borrow().is_empty());
        assert!(cache.0.borrow().is_empty());

        // A tree the cache already held is a hit for both, as before.
        cache.0.borrow_mut().insert(nar_hash(&nar), nar.clone());
        assert_eq!(remote.substitute(&lock, &cache).unwrap(), 0);
    }
    // Without such metadata there is nothing to skip.
    let remote = Remote::new(&nar, &nar, KEY);
    let cache = MemoryCache::default();
    assert_eq!(remote.substitute(&with_git(json!({})), &cache).unwrap(), 1);
}

#[test]
fn a_git_conflict_is_refused_before_any_other_tree_is_downloaded() {
    let trees = [tree(), expected_nar()];
    for (free, disputed) in [(0, 1), (1, 0)] {
        let mut lock = lock(&trees[free]);
        let nodes = &mut lock["nodes"];
        nodes["root"]["inputs"] = json!({"nixpkgs":"src","other":"other","lib":"lib"});
        nodes["other"] = self::lock(&trees[disputed])["nodes"]["src"].take();
        nodes["lib"] = json!({"locked":{
            "type":"git","url":"https://example.com/r.git","lastModified":1,
            "rev":"0123456789abcdef0123456789abcdef01234567","narHash":nar_hash(&trees[disputed])
        }});
        let remote = Remote::new(&trees[free], &trees[free], KEY);
        let cache = MemoryCache::default();
        let err = remote.substitute(&lock.to_string(), &cache).unwrap_err();
        assert!(
            err.to_string().contains("checks of git node \"lib\""),
            "{err}"
        );
        assert!(remote.requests.borrow().is_empty());
        assert!(cache.0.borrow().is_empty());
    }
}

type Reasons = std::collections::BTreeMap<String, String>;

/// Substitute what can be had, then fetch the same way without a network.
fn available(
    lock: &str,
    cache: &MemoryCache,
    fetch: impl FnMut(&str) -> io::Result<Box<dyn io::Read>>,
) -> Result<(Reasons, FetchedSources), BuildError> {
    let missing =
        FetchedSources::substitute_available(lock, digest(lock), cache, &client(), fetch)?;
    let mut sources = FetchedSources::fetch_available(lock, digest(lock), cache, |_| {
        Err::<io::Empty, _>(io::Error::other("offline"))
    })?;
    sources.explain(missing.clone());
    Ok((missing.reasons, sources))
}

fn serve(remote: &Remote, key: &str) -> io::Result<Box<dyn io::Read>> {
    let bytes = match key.starts_with("nar/") {
        true => remote.file.clone(),
        false => remote.info.clone().into_bytes(),
    };
    Ok(Box::new(io::Cursor::new(bytes)))
}

/// A cache whose signed size for `nar` is far over the limit.
fn oversized(nar: &[u8], seed: [u8; 32]) -> Remote {
    let mut remote = Remote::sized(nar, nar, seed, 2 << 30);
    remote.info = remote
        .info
        .replace(&format!("FileSize: {}", 2u32 << 30), "FileSize: 9")
        .replace("Compression: none", "Compression: xz")
        .replace(".nar\n", ".nar.xz\n");
    remote
}

/// Fails after the first bytes of a response.
struct Cut(bool);

impl io::Read for Cut {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if std::mem::replace(&mut self.0, true) {
            return Err(io::ErrorKind::ConnectionReset.into());
        }
        buf[0] = 0;
        Ok(1)
    }
}

#[test]
fn a_store_path_that_cannot_be_had_leaves_the_others() {
    let (nar, gone) = (tree(), expected_nar());
    let remote = Remote::new(&nar, &nar, KEY);
    let lost = Remote::new(&gone, &gone, KEY);
    let huge = oversized(&gone, KEY);
    let mut lock = lock(&nar);

    lock["nodes"]["gone"] = self::lock(&gone)["nodes"]["src"].take();
    lock["nodes"]["hg"] = json!({
        "locked":{"type":"hg","url":"https://example.com/r","narHash":nar_hash(&nar)},
        "original":{"type":"hg","url":"https://example.com/r"}
    });
    lock["nodes"]["root"]["inputs"] = json!({"nixpkgs":"src","gone":"gone","hg":"hg"});
    let lock = lock.to_string();
    let info = format!(
        "{}.narinfo",
        &store_path(&gone)["/nix/store/".len()..][..32]
    );
    let gone_nar = format!("nar/{}.nar", nix32(&Sha256::digest(&gone)));

    type Answer<'a> = &'a dyn Fn(&str) -> io::Result<Box<dyn io::Read>>;
    let cases: [(Answer<'_>, &str); 5] = [
        (
            &|_| Err(io::ErrorKind::NotFound.into()),
            "locked store path is not in the binary cache",
        ),
        (&|_| Err(io::ErrorKind::TimedOut.into()), "timed out"),
        (
            &|key| match key.starts_with("nar/") {
                true => Err(io::ErrorKind::NotFound.into()),
                false => serve(&lost, key),
            },
            "entity not found",
        ),
        (
            &|key| match key.starts_with("nar/") {
                true => Ok(Box::new(Cut(false))),
                false => serve(&lost, key),
            },
            "connection reset",
        ),
        (&|key| serve(&huge, key), "limit"),
    ];
    for (answer, expected) in cases {
        let cache = MemoryCache::default();
        let (reasons, sources) = available(&lock, &cache, |key| match key {
            key if key == info || key == gone_nar => answer(key),
            key => serve(&remote, key),
        })
        .unwrap();
        assert_eq!(reasons.keys().collect::<Vec<_>>(), ["gone"]);
        let reason = &sources.unavailable()["gone"];
        assert!(reason.contains(expected), "{expected}: {reason}");
        assert!(sources.unavailable()["hg"].contains("hg"));
        // Only the cache that has too large a path sent something unusable.
        let warnings = sources.warnings();
        assert_eq!(warnings.contains_key("gone"), expected == "limit");
        assert!(!warnings.contains_key("hg"));
        assert_eq!(sources.labels().collect::<Vec<_>>(), ["src"]);
        assert_eq!(
            cache.0.borrow().keys().collect::<Vec<_>>(),
            [&nar_hash(&nar)]
        );
        // The strict call still refuses the whole lock.
        assert!(remote.substitute(&lock, &MemoryCache::default()).is_err());
    }
}

#[test]
fn a_wrong_store_path_is_never_only_missing() {
    let nar = tree();
    let good = lock(&nar);
    let mut disputed = good.clone();
    disputed["nodes"]["root"]["inputs"]["lib"] = json!("lib");
    disputed["nodes"]["lib"] = json!({"locked":{
        "type":"git","url":"https://example.com/r.git","lastModified":1,
        "rev":"0123456789abcdef0123456789abcdef01234567","narHash":nar_hash(&nar)
    }});
    let other = expected_nar();
    for (remote, lock, expected) in [
        (
            Remote::new(&nar, &nar, [8; 32]),
            &good,
            "no valid trusted signature",
        ),
        (
            Remote::new(&other, &other, KEY),
            &good,
            "store path mismatch",
        ),
        (Remote::new(&nar, &other, KEY), &good, "signed size"),
        (
            Remote::new(&nar, &vec![0; nar.len()], KEY),
            &good,
            "substituted source node \"src\"",
        ),
        (
            Remote::sized(&nar, &nar, KEY, nar.len() + 8),
            &good,
            "NAR is shorter than its signed size",
        ),
        (
            Remote::new(&nar, &nar, KEY),
            &disputed,
            "checks of git node \"lib\"",
        ),
    ] {
        let cache = MemoryCache::default();
        let result = available(&lock.to_string(), &cache, |key| serve(&remote, key));
        let err = result.err().unwrap().to_string();
        assert!(err.contains(expected), "{expected}: {err}");
        assert!(cache.0.borrow().is_empty());
    }
}

#[test]
fn an_oversized_narinfo_stops_and_an_oversized_tree_does_not() {
    let nar = tree();
    let lock = lock(&nar).to_string();
    let large = oversized(&nar, KEY);
    let cache = MemoryCache::default();
    let (reasons, sources) = available(&lock, &cache, |key| serve(&large, key)).unwrap();
    assert!(reasons["src"].contains("limit"), "{reasons:?}");
    assert!(sources.warnings().contains_key("src"));

    // Whether its signature is good or not.
    for seed in [KEY, [8; 32]] {
        for mut remote in [Remote::new(&nar, &nar, seed), oversized(&nar, seed)] {
            remote.info += &"Padding: x\n".repeat(6000);
            let cache = MemoryCache::default();
            let err = available(&lock, &cache, |key| serve(&remote, key));
            let err = err.err().unwrap().to_string();
            assert!(err.contains("narinfo exceeds the size limit"), "{err}");
            // As in 1.2.0.
            let err = remote.substitute(&lock, &cache).unwrap_err();
            assert!(
                matches!(err, BuildError::Cache(jdix_store::Error::Limit)),
                "{err:?}"
            );
            assert!(cache.0.borrow().is_empty());
        }
    }
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn failed_store_paths_spend_the_limits_that_all_share() {
    use crate::sources::fetch::{Budget, MAX_ENTRIES, substitute::substitute};
    // Paths are requested in the order of their hashes.
    let mut trees: Vec<Vec<u8>> = (0..2u8)
        .map(|seed| nar_from_files([("zeros", vec![seed; 1 << 20].as_slice(), false)]).unwrap())
        .collect();
    trees.sort_by_key(|nar| nar_hash(nar));
    let first = Remote::new(&trees[0], &trees[0], KEY);
    let mut lock = lock(&trees[0]);
    lock["nodes"]["next"] = self::lock(&trees[1])["nodes"]["src"].take();
    lock["nodes"]["root"]["inputs"] = json!({"nixpkgs":"src","next":"next"});
    let lock = lock.to_string();
    let next = format!(
        "{}.narinfo",
        &store_path(&trees[1])["/nix/store/".len()..][..32]
    );

    // The connection breaks at the end of a small archive that unpacks to 1 MiB.
    let packed = zstd::encode_all(trees[0].as_slice(), 3).unwrap();
    assert!(packed.len() < 10_000);
    let mut broken = Remote::new(&trees[0], &packed, KEY);
    broken.info = broken
        .info
        .replace("Compression: none", "Compression: zstd")
        .replace(".nar\n", ".nar.zst\n");
    let size = trees[0].len();
    for (remote, cut, nar_bytes, entries, requested) in [
        (&broken, true, 4 * size, MAX_ENTRIES, true),
        (&broken, true, size, MAX_ENTRIES, false),
        // Each tree has two entries.
        (&first, false, 4 * size, 1, false),
    ] {
        let asked = std::cell::Cell::new(false);
        let cache = MemoryCache::default();
        let fetch = |key: &str| -> io::Result<Box<dyn io::Read>> {
            if key == next {
                asked.set(true);
                return Err(io::ErrorKind::NotFound.into());
            }
            if cut && key.starts_with("nar/") {
                let start = io::Cursor::new(remote.file.clone());
                return Ok(Box::new(io::Read::chain(start, Cut(true))));
            }
            serve(remote, key)
        };
        let budget = Budget::new(nar_bytes, entries);
        let (stored, missing) =
            substitute(&lock, digest(&lock), &cache, &client(), budget, true, fetch).unwrap();
        assert_eq!(stored, 0);
        assert_eq!(asked.get(), requested, "{missing:?}");
        assert_eq!(missing.reasons.len(), 2, "{missing:?}");
        assert_eq!(missing.reasons["next"].contains("used up"), !requested);
        // Nothing was received that a warning could blame.
        assert!(!missing.over_limit.contains("next"));
    }
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn a_damaged_compressed_store_path_is_never_only_missing() {
    let nar = tree();
    let lock = lock(&nar).to_string();
    let good = zstd::encode_all(nar.as_slice(), 3).unwrap();
    let mut changed = good.clone();
    changed[good.len() / 2] ^= 0xff;
    let page = b"<html>not found</html>".to_vec();
    for (name, suffix, file) in [
        ("zstd", "zst", changed),
        ("zstd", "zst", good[..good.len() / 2].to_vec()),
        ("zstd", "zst", page.clone()),
        ("xz", "xz", page.clone()),
        ("bzip2", "bz2", page),
    ] {
        let mut remote = Remote::new(&nar, &file, KEY);
        remote.info = remote
            .info
            .replace("Compression: none", &format!("Compression: {name}"))
            .replace(".nar\n", &format!(".nar.{suffix}\n"));
        let cache = MemoryCache::default();
        let err = available(&lock, &cache, |key| serve(&remote, key))
            .err()
            .unwrap();
        assert!(matches!(err, BuildError::Invalid(_)), "{name}: {err:?}");
        assert!(remote.substitute(&lock, &cache).is_err());
        assert!(cache.0.borrow().is_empty());
    }

    // A connection that breaks inside a good archive is only a failed transfer.
    let mut remote = Remote::new(&nar, &good, KEY);
    remote.info = remote
        .info
        .replace("Compression: none", "Compression: zstd")
        .replace(".nar\n", ".nar.zst\n");
    let start = good[..good.len() / 2].to_vec();
    let (reasons, _) = available(&lock, &MemoryCache::default(), |key| {
        match key.starts_with("nar/") {
            true => Ok(Box::new(io::Read::chain(
                io::Cursor::new(start.clone()),
                Cut(true),
            ))),
            false => serve(&remote, key),
        }
    })
    .unwrap();
    assert!(reasons["src"].contains("connection reset"), "{reasons:?}");
}

#[test]
fn a_reason_never_makes_an_input_unavailable() {
    let nar = tree();
    let lock = lock(&nar).to_string();
    let cache = MemoryCache::default();
    cache.0.borrow_mut().insert(nar_hash(&nar), nar.clone());
    let mut sources = offline(&lock, &cache).unwrap();
    sources.explain(crate::MissingPaths {
        reasons: [("src".to_owned(), "gone".to_owned())].into(),
        over_limit: ["src".to_owned()].into(),
    });
    assert!(sources.unavailable().is_empty());
    assert!(sources.warnings().is_empty());
}

// The fetch reports it. The cache then hides it, and it is substituted.
#[test]
fn an_entry_that_cannot_be_opened_is_there() {
    struct Broken(fn() -> io::Error, std::cell::RefCell<Vec<bool>>);
    impl crate::SourceCache for Broken {
        fn open(&self, _: &str) -> io::Result<Option<Box<dyn io::Read + '_>>> {
            Err(self.0())
        }
        fn store(&self, _: &str, _: &[u8]) -> io::Result<()> {
            panic!("unexpected store")
        }
        fn damaged(&self, entry: &crate::DamagedEntry<'_>) {
            self.1.borrow_mut().push(entry.substituted);
        }
    }
    let lock = lock(&tree()).to_string();
    let substitute = |cache: &Broken| {
        FetchedSources::substitute_paths(&lock, digest(&lock), cache, &client(), |key| {
            panic!("unexpected request for {key}") as io::Result<io::Empty>
        })
    };
    let damaged: [fn() -> io::Error; 2] = [
        || rustix::io::Errno::IO.into(),
        || io::Error::new(io::ErrorKind::InvalidData, "a link"),
    ];
    for error in damaged {
        let cache = Broken(error, Default::default());
        assert_eq!(substitute(&cache).unwrap(), 0);
        let fetched = FetchedSources::fetch_available(&lock, digest(&lock), &cache, |_| {
            panic!("unexpected request") as io::Result<io::Empty>
        });
        let err = fetched.err().unwrap().to_string();
        assert!(err.contains("is damaged"), "{err}");
        assert_eq!(cache.1.take(), [true]);
    }
    // Any other error stops at once.
    let cache = Broken(
        || io::ErrorKind::PermissionDenied.into(),
        Default::default(),
    );
    assert!(matches!(substitute(&cache), Err(BuildError::Io(_))));
}
