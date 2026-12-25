//! Cache entries that do not have the pinned contents.
use super::*;
use crate::{DamagedEntry, SourceCache};
use std::fs::{self, File};
use std::path::PathBuf;

const OTHER: &str = "https://example.com/other.tar.gz";

#[derive(Debug, PartialEq)]
struct Report {
    hash: String,
    message: String,
    substituted: bool,
    // What the entry had at that time.
    contents: Vec<u8>,
}

struct Watched {
    files: FileCache,
    // Whether an entry can be a file, or else is only a stream.
    reopen: bool,
    full: bool,
    reports: RefCell<Vec<Report>>,
}

impl Watched {
    fn new(reopen: bool) -> Self {
        Self {
            files: FileCache(tempfile::tempdir().unwrap()),
            reopen,
            full: false,
            reports: RefCell::default(),
        }
    }

    fn with(self, hash: &str, contents: &[u8]) -> Self {
        fs::write(self.files.path(hash), contents).unwrap();
        self
    }

    fn contents(&self, hash: &str) -> Vec<u8> {
        fs::read(self.files.path(hash)).unwrap()
    }
}

impl SourceCache for Watched {
    fn open(&self, hash: &str) -> io::Result<Option<Box<dyn io::Read + '_>>> {
        let path = self.files.path(hash);
        if path.is_symlink() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "a link"));
        }
        self.files.open(hash)
    }

    fn open_file(&self, hash: &str) -> io::Result<Option<File>> {
        match self.reopen && !self.files.path(hash).is_symlink() {
            true => self.files.open_file(hash),
            false => Ok(None),
        }
    }

    fn store(&self, hash: &str, nar: &[u8]) -> io::Result<()> {
        assert_eq!(sri(nar), hash);
        if self.full {
            return Err(io::ErrorKind::ReadOnlyFilesystem.into());
        }
        let _ = fs::remove_file(self.files.path(hash));
        self.files.store(hash, nar)
    }

    fn entry_path(&self, hash: &str) -> Option<PathBuf> {
        Some(self.files.path(hash))
    }

    fn damaged(&self, entry: &DamagedEntry<'_>) {
        self.reports.borrow_mut().push(Report {
            hash: entry.nar_hash.to_owned(),
            message: entry.message.clone(),
            substituted: entry.substituted,
            contents: fs::read(self.files.path(entry.nar_hash)).unwrap(),
        });
    }
}

// Every way in which the entry can differ from the archive.
fn damage(nar: &[u8]) -> Vec<Vec<u8>> {
    let flipped = |at: usize| {
        let mut nar = nar.to_vec();
        nar[at] ^= 1;
        nar
    };
    let run = nar.windows(RUN.len()).position(|w| w == RUN).unwrap();
    let mut longer = nar.to_vec();
    longer.extend([0; 8]);
    vec![
        flipped(0),
        flipped(run),
        flipped(nar.len() - 1),
        nar[..nar.len() - 8].to_vec(),
        longer,
        Vec::new(),
        jdix_store::source::nar_from_files([("flake.nix", FLAKE, false)]).unwrap(),
    ]
}

fn fetch(
    cache: &Watched,
    lock: &str,
    mut send: impl FnMut(&str) -> io::Result<Vec<u8>>,
) -> Result<FetchedSources, BuildError> {
    FetchedSources::fetch_available(lock, digest(lock), cache, |request| {
        send(request.url).map(io::Cursor::new)
    })
}

#[test]
fn a_damaged_entry_is_fetched_again_and_replaced() {
    let nar = expected_nar();
    let hash = sri(&nar);
    let lock = lock(&hash);
    for reopen in [false, true] {
        for bad in damage(&nar) {
            let cache = Watched::new(reopen).with(&hash, &bad);
            let fetched = fetch(&cache, &lock, |url| {
                assert_eq!(url, URL);
                // It stays until the download has been verified.
                assert_eq!(cache.contents(&hash), bad);
                Ok(github_tarball(FLAKE))
            })
            .unwrap();
            assert_eq!(fetched.downloads(), 1);
            for label in ["lib", "lib_2", "other"] {
                assert_eq!(fetched.nar(label).unwrap().unwrap(), nar);
            }
            assert_eq!(cache.contents(&hash), nar);
            let path = cache.files.path(&hash);
            let message = format!(
                "the cached copy {} of 'lib' is damaged and gets fetched again",
                path.display()
            );
            let expected = Report {
                hash: hash.clone(),
                message,
                substituted: false,
                contents: bad,
            };
            assert_eq!(cache.reports.take(), [expected]);
            // Now it is a hit.
            let cached = fetch(&cache, &lock, |_| panic!("unexpected network")).unwrap();
            assert_eq!(cached.nar("lib").unwrap().unwrap(), nar);
            assert!(cache.reports.take().is_empty());
        }
    }
}

#[test]
fn a_link_is_no_entry() {
    let nar = expected_nar();
    let hash = sri(&nar);
    let cache = Watched::new(true);
    let target = cache.files.0.path().join("target");
    // Also if it leads to the right contents.
    fs::write(&target, &nar).unwrap();
    std::os::unix::fs::symlink(&target, cache.files.path(&hash)).unwrap();
    fetch(&cache, &lock(&hash), |_| Ok(github_tarball(FLAKE))).unwrap();
    assert_eq!(cache.reports.borrow().len(), 1);
    assert!(!cache.files.path(&hash).is_symlink());
    assert_eq!(cache.contents(&hash), nar);
}

#[test]
fn a_damaged_entry_stays_and_stops_the_flake_if_it_cannot_be_replaced() {
    let nar = expected_nar();
    let hash = sri(&nar);
    let lock = lock(&hash);
    let bad = &damage(&nar)[1];
    type Send = fn(&str) -> io::Result<Vec<u8>>;
    let cases: [(Send, bool, &[&str]); 4] = [
        (
            |_| Err(io::Error::other("offline")),
            false,
            &["offline", "Run this again with network access"],
        ),
        // The download is checked like any other.
        (
            |_| Ok(github_tarball(b"{ outputs = _: { }; }")),
            false,
            &["SHA-256 mismatch", "it was fetched because"],
        ),
        (
            |_| Ok(b"<html>".to_vec()),
            false,
            &["unsupported source archive", "it was fetched because"],
        ),
        (
            |_| Ok(github_tarball(FLAKE)),
            true,
            &["is damaged and was not replaced"],
        ),
    ];
    for (send, full, expected) in cases {
        let mut cache = Watched::new(true).with(&hash, bad);
        cache.full = full;
        let err = fetch(&cache, &lock, send).err().unwrap().to_string();
        let path = cache.files.path(&hash).display().to_string();
        for part in expected
            .iter()
            .copied()
            .chain([path.as_str(), "is damaged"])
        {
            assert!(err.contains(part), "{part}: {err}");
        }
        assert_eq!(&cache.contents(&hash), bad);
        assert_eq!(cache.reports.borrow().len(), 1);
    }
}

// A lock whose "lib" is a GitHub commit and whose "other" is something else.
fn two(hash: &str, other_hash: &str, locked: serde_json::Value) -> String {
    let mut locked = locked;
    locked["narHash"] = json!(other_hash);
    let original = json!({"type": locked["type"], "url": locked["url"]});
    json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"lib": "lib", "other": "other"}},
        "lib": github(hash, json!({})),
        "other": {"flake": false, "locked": locked, "original": original},
    }})
    .to_string()
}

#[test]
fn inputs_with_a_damaged_entry_are_fetched_last() {
    let nar = expected_nar();
    let hash = sri(&nar);
    let other = flake_tarball(FLAKE);
    let other_hash = jdix_store::source::nar_from_unpinned_tarball(&other, Default::default())
        .unwrap()
        .1;
    let lock = two(&hash, &other_hash, json!({"type": "tarball", "url": OTHER}));
    let serve = |url: &str| match url {
        OTHER => other.clone(),
        _ => github_tarball(FLAKE),
    };
    for (bad, expected) in [(&hash, [OTHER, URL]), (&other_hash, [URL, OTHER])] {
        let cache = Watched::new(true).with(bad, b"damaged");
        let mut urls = Vec::new();
        fetch(&cache, &lock, |url| {
            urls.push(url.to_owned());
            Ok(serve(url))
        })
        .unwrap();
        assert_eq!(urls, expected);
    }
}

#[test]
fn a_replaced_entry_does_not_excuse_a_git_node_from_its_checks() {
    const GIT: &str = "https://example.com/lib.git";
    let nar = expected_nar();
    let hash = sri(&nar);
    let git = json!({"type": "git", "url": GIT, "rev": REV, "ref": "main",
        "lastModified": 1, "revCount": 1});
    let lock = two(&hash, &hash, git);
    let requests = |contents: &[u8]| {
        let cache = Watched::new(true).with(&hash, contents);
        let mut urls = Vec::new();
        let result = fetch(&cache, &lock, |url| {
            urls.push(url.to_owned());
            match url.starts_with(GIT) {
                true => Err(io::Error::other("asked Git")),
                false => Ok(github_tarball(FLAKE)),
            }
        });
        (result.err().map(|err| err.to_string()), urls)
    };
    // An intact entry stands in for both.
    assert_eq!(requests(&nar), (None, vec![]));
    let (err, urls) = requests(b"damaged");
    assert!(err.unwrap().contains("asked Git"));
    assert!(urls.iter().any(|url| url.starts_with(GIT)), "{urls:?}");
}

#[test]
fn a_damaged_store_path_needs_a_substituter() {
    let nar = expected_nar();
    let hash = sri(&nar);
    let path = LargeSource::verify(&nar, &hash)
        .unwrap()
        .source_path()
        .unwrap();
    let lock = json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"nixpkgs": "nixpkgs"}},
        "nixpkgs": {
            "locked": {"type": "path", "path": path, "narHash": hash, "lastModified": 0},
            "original": {"type": "indirect", "id": "nixpkgs"},
        },
    }})
    .to_string();
    let cache = Watched::new(true).with(&hash, b"damaged");
    let err = fetch(&cache, &lock, |_| panic!("unexpected network"));
    let err = err.err().unwrap().to_string();
    let path = cache.files.path(&hash).display().to_string();
    assert!(err.contains(&path) && err.contains("is damaged"), "{err}");
    let reports = cache.reports.take();
    assert_eq!((reports.len(), reports[0].substituted), (1, true));
    assert_eq!(cache.contents(&hash), b"damaged");
}

// The entry can be intact: another version, or a lock with fewer inputs, may
// allow more.
#[test]
fn an_entry_over_a_limit_is_not_damaged_unless_its_hash_differs() {
    let nar = expected_nar();
    let hash = sri(&nar);
    let lock = lock(&hash);
    let requests = RefCell::new(0);
    let fetch = |cache: &Watched, accept| {
        FetchedSources::fetch_inner(&lock, digest(&lock), cache, accept, 64, |_| {
            *requests.borrow_mut() += 1;
            Err(io::Error::other("offline")) as io::Result<io::Empty>
        })
    };
    let small = Accept {
        nar_bytes: nar.len(),
        ..Accept::AVAILABLE
    };
    let few = Accept {
        // One for each label.
        entries: 3,
        ..Accept::AVAILABLE
    };
    for reopen in [false, true] {
        let mut wrong = nar.clone();
        let run = wrong.windows(RUN.len()).position(|w| w == RUN).unwrap();
        wrong[run] ^= 1;
        for (accept, contents, damaged) in [
            // Too large to read, so its hash is not known.
            (small, &nar, false),
            (small, &wrong, false),
            // Too many entries, but all of it was read.
            (few, &nar, false),
            (few, &wrong, true),
        ] {
            let cache = Watched::new(reopen).with(&hash, contents);
            let result = fetch(&cache, accept);
            assert_eq!(
                result.is_err(),
                damaged,
                "{reopen} {:?}",
                result.map(|found| found.unavailable().clone())
            );
            assert_eq!(cache.reports.borrow().len(), usize::from(damaged));
            assert_eq!(requests.take() > 0, damaged);
            if let Ok(inputs) = result {
                assert!(inputs.unavailable()["lib"].contains("cached source node"));
            }
            assert_eq!(cache.contents(&hash), *contents);
        }
    }
}
