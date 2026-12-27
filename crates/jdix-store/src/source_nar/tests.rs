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
            "bzip2" => ".bz2",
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

    fn reader(&self, nar: &[u8], max: u64) -> Result<Option<Box<dyn Read>>, Error> {
        client().open_source_nar(sha256(nar), max, |key| {
            self.requests.borrow_mut().push(key.to_owned());
            let hash = path_hash(&self.path).unwrap();
            if key == format!("{hash}.narinfo") {
                Ok(io::Cursor::new(self.info().into_bytes()))
            } else if key.starts_with("nar/") {
                Ok(io::Cursor::new(self.file.clone()))
            } else {
                Err(io::ErrorKind::NotFound.into())
            }
        })
    }

    fn open(&self, nar: &[u8], max: u64) -> Result<Option<Vec<u8>>, Error> {
        Ok(self.reader(nar, max)?.map(|mut reader| {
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

    // Parallel compressors write several streams one after another.
    let bzip2 = |bytes: &[u8]| {
        let level = bzip2::Compression::best();
        let mut writer = bzip2::write::BzEncoder::new(Vec::new(), level);
        writer.write_all(bytes).unwrap();
        writer.finish().unwrap()
    };
    let (head, tail) = nar.split_at(nar.len() / 2);
    cache.file = [bzip2(head), bzip2(tail)].concat();
    cache.compression = "bzip2";
    assert_eq!(cache.open(&nar, u64::MAX).unwrap().unwrap(), nar);
    // The checksum at the end of the last stream is read too.
    let last = cache.file.len() - 2;
    cache.file[last] ^= 0xff;
    let mut reader = cache.reader(&nar, u64::MAX).unwrap().unwrap();
    assert!(reader.read_to_end(&mut Vec::new()).is_err());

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

    // An oversized narinfo is refused before its signature is looked at.
    let padded = Cache::new(&nar).info() + &"Padding: x\n".repeat(6000);
    let err = client().open_source_nar(sha256(&nar), u64::MAX, |_| Ok(io::Cursor::new(&padded)));
    assert!(matches!(err.err(), Some(Error::Limit)));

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
    assert_eq!(length_error(&cache, &nar), "NAR exceeds its signed size");

    cache.file.truncate(nar.len() - 8);
    assert_eq!(
        length_error(&cache, &nar),
        "NAR is shorter than its signed size"
    );
}

/// The error at the end of an archive whose length is not the signed one.
fn length_error(cache: &Cache, nar: &[u8]) -> String {
    let mut reader = cache.reader(nar, u64::MAX).unwrap().unwrap();
    let mut out = Vec::new();
    let err = reader.read_to_end(&mut out).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(out.len() <= cache.size);
    err.to_string()
}

#[test]
fn refuses_the_right_tree_under_a_wrong_signed_size() {
    let nar = tree();
    let limits = TarballLimits::default();
    let options = lzma_rust2::XzOptions::with_preset(1);
    let mut xz = lzma_rust2::XzWriter::new(Vec::new(), options).unwrap();
    xz.write_all(&nar).unwrap();
    let mut files = vec![("none", nar.clone()), ("xz", xz.finish().unwrap())];
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    files.push(("zstd", zstd::encode_all(&nar[..], 1).unwrap()));

    for (compression, file) in files {
        for (size, expected) in [
            (nar.len(), None),
            (nar.len() + 8, Some("NAR is shorter than its signed size")),
            (nar.len() + 1, Some("NAR is shorter than its signed size")),
            (nar.len() - 1, Some("NAR exceeds its signed size")),
            (nar.len() - 8, Some("NAR exceeds its signed size")),
        ] {
            let mut cache = Cache::new(&nar);
            cache.compression = compression;
            cache.file = file.clone();
            cache.size = size;
            // The contents have the locked hash, so only the length is wrong.
            let reader = cache.reader(&nar, u64::MAX).unwrap().unwrap();
            let read = limits.read_nar(reader, &nar_hash(&nar));
            assert_eq!(
                read.err().map(|e| e.to_string()).as_deref(),
                expected,
                "{compression} {size}"
            );
            if let Some(expected) = expected {
                assert_eq!(length_error(&cache, &nar), expected);
            }
        }
    }
}

#[test]
fn checks_the_length_when_the_tree_fills_the_callers_limit() {
    let nar = tree();
    let limits = TarballLimits {
        nar_bytes: nar.len(),
        ..TarballLimits::default()
    };
    let mut cache = Cache::new(&nar);
    let read = |cache: &Cache| {
        let reader = cache.reader(&nar, u64::MAX).unwrap().unwrap();
        limits.read_nar(reader, &nar_hash(&nar))
    };
    assert!(read(&cache).is_ok());
    cache.size = nar.len() + 8;
    assert_eq!(
        read(&cache).err().unwrap().to_string(),
        "NAR is shorter than its signed size"
    );
}

#[test]
fn an_interrupted_read_is_no_failed_check() {
    struct Failing(Vec<io::ErrorKind>);
    impl Read for Failing {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if let Some(kind) = self.0.pop() {
                return Err(kind.into());
            }
            buf[0] = b'x';
            Ok(1)
        }
    }
    let read = |errors| {
        let inner = Failing(errors).take(1);
        let mut nar = SignedSize {
            inner,
            size: 1,
            read: 0,
        };
        checks::watch(|| nar.read_to_end(&mut Vec::new()))
    };
    let (read_all, noted) = read(vec![io::ErrorKind::Interrupted]);
    assert_eq!(read_all.unwrap(), 1);
    assert_eq!(noted, None);
    let (failed, noted) = read(vec![io::ErrorKind::InvalidData]);
    assert!(failed.is_err() && noted.is_some());
}
