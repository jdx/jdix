use super::*;
use crate::source::{TarballLimits, nar_from_files, nar_hash};
use base64::prelude::*;
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::io::Write;

const KEY: [u8; 32] = [7; 32];

/// A cache with one object, whose signed fields a test can falsify.
struct Cache {
    path: String,
    hash: String,
    size: usize,
    references: &'static str,
    compression: &'static str,
    file: Vec<u8>,
    seed: [u8; 32],
    requests: RefCell<Vec<String>>,
}

fn tree() -> Vec<u8> {
    nar_from_files([("flake.nix", &b"{ outputs = _: { }; }"[..], false)]).unwrap()
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn nix32(bytes: &[u8]) -> String {
    let mut out = String::from("sha256:");
    append_nix32(&mut out, &sha256(bytes));
    out
}

fn client() -> Client {
    let key = BASE64_STANDARD.encode(SigningKey::from_bytes(&KEY).verifying_key().as_bytes());
    Client::new(&format!("test:{key}")).unwrap()
}

impl Cache {
    fn new(nar: &[u8]) -> Self {
        Self {
            path: identity::nar("source", sha256(nar), &[]).unwrap(),
            hash: nix32(nar),
            size: nar.len(),
            references: "",
            compression: "none",
            file: nar.to_vec(),
            seed: KEY,
            requests: RefCell::default(),
        }
    }

    fn info(&self) -> String {
        let Self {
            path, hash, size, ..
        } = self;
        let references = match self.references {
            "" => String::new(),
            name => format!("/nix/store/{name}"),
        };
        let signature = SigningKey::from_bytes(&self.seed)
            .sign(format!("1;{path};{hash};{size};{references}").as_bytes());
        let suffix = match self.compression {
            "zstd" => ".zst",
            "xz" => ".xz",
            _ => "",
        };
        // The unsigned FileHash and FileSize are deliberately wrong: only
        // signed fields and the NAR itself decide.
        format!(
            "StorePath: {path}\nReferences: {}\nNarHash: {hash}\nNarSize: {size}\n\
             FileSize: 1\nFileHash: {hash}\nCompression: {}\nURL: nar/{}.nar{suffix}\n\
             Sig: test:{}\n",
            self.references,
            self.compression,
            &hash[7..],
            BASE64_STANDARD.encode(signature.to_bytes()),
        )
    }

    fn open(&self, nar: &[u8], max: u64) -> Result<Option<Vec<u8>>, Error> {
        let reader = client().open_source_nar(sha256(nar), max, |key| {
            self.requests.borrow_mut().push(key.to_owned());
            let hash = path_hash(&self.path).unwrap();
            if key == format!("{hash}.narinfo") {
                Ok(io::Cursor::new(self.info().into_bytes()))
            } else if key.starts_with("nar/") {
                Ok(io::Cursor::new(self.file.clone()))
            } else {
                Err(io::ErrorKind::NotFound.into())
            }
        })?;
        Ok(reader.map(|mut reader| {
            let mut out = Vec::new();
            reader.read_to_end(&mut out).unwrap();
            out
        }))
    }

    /// The reason a narinfo is refused, before any archive is requested.
    fn refused(&self, nar: &[u8]) -> &'static str {
        let err = self.open(nar, u64::MAX).unwrap_err();
        let Error::Metadata { reason, .. } = err else {
            panic!("{err}")
        };
        assert_eq!(self.requests.borrow().len(), 1);
        reason
    }
}

#[test]
fn opens_a_signed_source_in_every_compression() {
    let nar = tree();
    let mut cache = Cache::new(&nar);
    assert_eq!(cache.open(&nar, u64::MAX).unwrap().unwrap(), nar);
    assert_eq!(
        *cache.requests.borrow(),
        [
            format!("{}.narinfo", path_hash(&cache.path).unwrap()),
            format!("nar/{}.nar", &cache.hash[7..]),
        ]
    );

    let options = lzma_rust2::XzOptions::with_preset(1);
    let mut xz = lzma_rust2::XzWriter::new(Vec::new(), options).unwrap();
    xz.write_all(&nar).unwrap();
    cache.file = xz.finish().unwrap();
    cache.compression = "xz";
    assert_eq!(cache.open(&nar, u64::MAX).unwrap().unwrap(), nar);

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        cache.file = zstd::encode_all(&nar[..], 1).unwrap();
        cache.compression = "zstd";
        assert_eq!(cache.open(&nar, u64::MAX).unwrap().unwrap(), nar);
    }
}

#[test]
fn a_missing_narinfo_is_a_miss_and_a_missing_archive_an_error() {
    let nar = tree();
    let digest = sha256(&nar);
    let none = client().open_source_nar(digest, u64::MAX, |_| -> io::Result<io::Empty> {
        Err(io::ErrorKind::NotFound.into())
    });
    assert!(none.unwrap().is_none());
    let info = Cache::new(&nar).info();
    let archive = client().open_source_nar(digest, u64::MAX, |key| {
        if key.starts_with("nar/") {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(io::Cursor::new(info.clone()))
    });
    assert!(matches!(archive.err(), Some(Error::Fetch { .. })));
    let down = client().open_source_nar(digest, u64::MAX, |_| -> io::Result<io::Empty> {
        Err(io::Error::other("down"))
    });
    assert!(matches!(down.err(), Some(Error::Fetch { .. })));
}

#[test]
fn refuses_metadata_for_anything_but_the_requested_tree() {
    let nar = tree();
    let mut cache = Cache::new(&nar);
    cache.seed = [8; 32];
    assert_eq!(cache.refused(&nar), "no valid trusted signature");

    // Signed for the path, but with another tree's hash.
    let mut cache = Cache::new(&nar);
    cache.hash = nix32(b"other");
    assert_eq!(
        cache.refused(&nar),
        "signed NAR hash is not the expected one"
    );

    let mut cache = Cache::new(&nar);
    cache.references = "00000000000000000000000000000000-dependency";
    assert_eq!(cache.refused(&nar), "source tree has references");

    // Another path's valid narinfo served under the requested key.
    let other = Cache::new(&nar_from_files([("other", &b""[..], false)]).unwrap()).info();
    let err = client().open_source_nar(sha256(&nar), u64::MAX, |_| Ok(io::Cursor::new(&other)));
    assert!(matches!(
        err.err(),
        Some(Error::Metadata {
            reason: "store path mismatch",
            ..
        })
    ));

    let cache = Cache::new(&nar);
    let err = cache.open(&nar, nar.len() as u64 - 1).unwrap_err();
    assert!(matches!(err, Error::Limit), "{err}");
    assert_eq!(cache.requests.borrow().len(), 1);
}

#[test]
fn an_archive_that_is_not_the_tree_fails_the_callers_check() {
    let nar = tree();
    let limits = TarballLimits::default();
    let mut cache = Cache::new(&nar);
    let read = |cache: &Cache| cache.open(&nar, u64::MAX).unwrap().unwrap();
    assert!(limits.read_nar(&read(&cache)[..], &nar_hash(&nar)).is_ok());

    let mut changed = nar.clone();
    *changed.iter_mut().find(|b| **b == b'_').unwrap() = b'x';
    cache.file = changed;
    assert!(limits.read_nar(&read(&cache)[..], &nar_hash(&nar)).is_err());

    // Trailing data is neither dropped nor read without bound.
    cache.file = [&nar[..], &[0; 4096]].concat();
    assert_eq!(read(&cache).len(), nar.len() + 1);
    assert!(limits.read_nar(&read(&cache)[..], &nar_hash(&nar)).is_err());

    cache.file.truncate(nar.len() - 8);
    assert!(limits.read_nar(&read(&cache)[..], &nar_hash(&nar)).is_err());
}
