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
    let err = result.unwrap_err();
    assert!(err.is_missing_source(), "{err}");
    let err = err.to_string();
    assert!(
        err.contains("locked store path is not in the binary cache"),
        "{err}"
    );
    assert!(cache.0.borrow().is_empty());
    // Without a binary cache, too.
    let result = FetchedSources::fetch_cached::<&[u8]>(&lock, digest(&lock), &cache, |_| {
        panic!("a store path has no URL")
    });
    let err = result.err().unwrap();
    assert!(err.is_missing_source(), "{err}");
    // The label is quoted for Rust, which is not always JSON.
    let label = r#""a\u200b\\\"""#;
    let odd = lock.replace(r#""src""#, label);
    let result = FetchedSources::fetch_cached::<&[u8]>(&odd, digest(&odd), &cache, |_| {
        panic!("a store path has no URL")
    });
    let err = result.err().unwrap();
    assert!(err.to_string().contains(r#""a\u{200b}\\\"""#), "{err}");
    assert!(err.is_missing_source(), "{err}");
    let BuildError::Unsupported(message) = err else {
        panic!("{err}")
    };
    // Another error that ends in the same text.
    let other = format!(r#"source node "a": unpacking {message}"#);
    assert!(!BuildError::Unsupported(other).is_missing_source());
    let other = message.replacen("source node ", r#"source node "a": "#, 1);
    assert!(!BuildError::Unsupported(other).is_missing_source());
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
