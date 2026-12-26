//! Remote flakes whose source an earlier run downloaded.
use super::*;
use crate::sources::{KeptSource, ReferenceCache, RemoteFlake, fetch_flake_with};
use jdix_store::source::PinnedArchive;
use std::collections::BTreeMap;
use std::fs::File;
use std::time::SystemTime;

const FLAKE: &[u8] = b"{ outputs = _: { v = 1; }; }";

struct Kept {
    dir: tempfile::TempDir,
    records: RefCell<BTreeMap<String, String>>,
    full: bool,
}

impl Kept {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            records: RefCell::default(),
            full: false,
        }
    }

    fn path(&self, nar_hash: &str) -> PathBuf {
        self.dir.path().join(nar_hash.replace('/', "_"))
    }

    fn edit(&self, change: impl Fn(&str) -> String) {
        for record in self.records.borrow_mut().values_mut() {
            *record = change(record);
        }
    }
}

impl ReferenceCache for Kept {
    fn record(&self, key: &str) -> Option<String> {
        self.records.borrow().get(key).cloned()
    }

    fn source(&self, nar_hash: &str) -> Option<File> {
        File::open(self.path(nar_hash)).ok()
    }

    fn store(
        &self,
        key: &str,
        record: &str,
        nar_hash: &str,
        source: &PinnedArchive,
    ) -> io::Result<()> {
        if self.full {
            return Err(io::ErrorKind::StorageFull.into());
        }
        std::fs::write(self.path(nar_hash), source.nar()?)?;
        self.records.borrow_mut().insert(key.into(), record.into());
        Ok(())
    }

    fn renew(&self, key: &str, old: &str, new: &str, nar_hash: &str) -> io::Result<()> {
        assert!(self.path(nar_hash).exists());
        let replaced = self.records.borrow_mut().insert(key.into(), new.into());
        assert_eq!(replaced.as_deref(), Some(old));
        Ok(())
    }

    fn dir(&self) -> Option<&Path> {
        Some(self.dir.path())
    }
}

fn refused(_: &Request<'_>) -> io::Result<io::Empty> {
    Err(io::Error::other("no network"))
}

/// Every result has to be what a fresh download gives.
fn same(found: &RemoteFlake, fresh: &FetchedFlake) {
    let found = &found.fetched;
    assert_eq!(found.locked, fresh.locked);
    assert_eq!(found.locked.to_string(), fresh.locked.to_string());
    assert_eq!(found.original, fresh.original);
    assert_eq!(found.nar_hash, fresh.nar_hash);
    assert_eq!(found.store_path, fresh.store_path);
    assert_eq!(metadata(&found.flake), metadata(&fresh.flake));
}

/// What the flake sees of itself.
fn metadata(flake: &crate::LocalFlake) -> String {
    use jdix_nix_eval::verified::{Attribute, AttributeRequest};
    let inputs = flake.fetch::<io::Empty>(|_| unreachable!()).unwrap();
    let mut request = AttributeRequest::new(Attribute::Fragment("info"));
    request.output = jdix_nix_eval::Output::Json;
    match flake.evaluate_attribute(&inputs, "x86_64-linux", request, None) {
        Ok(found) => found.value.to_json().unwrap(),
        // Only the flakes for this test have it.
        Err(_) => "none".into(),
    }
}

const INFO: &[u8] = br#"{ outputs = { self }: { info = {
    inherit (self) lastModified narHash; rev = self.rev or null;
    count = self.revCount or null; path = self.outPath; }; }; }"#;

fn github() -> Fake {
    let mut fake = Fake::default();
    fake.github("o", "x", REV_A, &[("flake.nix", INFO)]);
    fake.github("o", "x", REV_B, &[("flake.nix", FLAKE)]);
    fake.head("o", "x", REV_A);
    fake
}

fn archives(fake: &Fake) -> usize {
    let log = fake.take_log();
    log.iter().filter(|url| url.contains("/archive/")).count()
}

#[test]
fn an_unchanged_commit_is_not_downloaded_again() {
    let mut fake = github();
    let cache = Kept::new();
    let fixed = format!("github:o/x/{REV_A}");
    for (reference, lookups) in [("github:o/x", 2), ("github:o/x/main", 2), (&*fixed, 0)] {
        let fetch = |offline| {
            fetch_flake_with(reference, &cache, offline, |request| fake.send(request)).unwrap()
        };
        let fresh = fetch_flake(reference, |request| fake.send(request)).unwrap();
        fake.take_log();
        let first = fetch(false);
        assert_eq!(first.kept, None);
        assert!(first.not_kept.is_none());
        same(&first, &fresh);
        // As many requests as without the cache.
        assert_eq!(fake.take_log().len(), lookups + 1);
        let again = fetch(false);
        assert_eq!(fake.take_log().len(), lookups);
        assert_eq!(again.kept.as_ref().unwrap().fixed, lookups == 0);
        same(&again, &fresh);
        let offline = fetch(true);
        assert!(fake.take_log().is_empty());
        same(&offline, &fresh);
        assert_ne!(metadata(&offline.fetched.flake), "none");
    }

    fake.head("o", "x", REV_B);
    let fetch = |offline| {
        fetch_flake_with("github:o/x", &cache, offline, |request| fake.send(request)).unwrap()
    };
    // Offline can't know that.
    assert_eq!(fetch(true).fetched.locked["rev"], REV_A);
    let moved = fetch(false);
    assert_eq!(moved.kept, None);
    assert_eq!(moved.fetched.locked["rev"], REV_B);
    assert_eq!(archives(&fake), 1);
    assert_eq!(fetch(true).fetched.locked["rev"], REV_B);
    assert_eq!(fetch(false).fetched.locked["rev"], REV_B);
    assert_eq!(archives(&fake), 0);
}

#[test]
fn each_reference_has_its_own_source() {
    let mut fake = github();
    fake.github("o", "y", REV_A, &[("flake.nix", FLAKE)]);
    fake.head("o", "y", REV_A);
    let cache = Kept::new();
    fetch_flake_with("github:o/x", &cache, false, |request| fake.send(request)).unwrap();
    // The same commit of another repository, branch or host.
    for other in [
        "github:o/y",
        "github:o/x/main",
        "github:o/x?host=git.example.com",
        "git+https://github.com/o/x",
    ] {
        assert!(fetch_flake_with(other, &cache, true, refused).is_err());
    }
    let other = fetch_flake_with("github:o/y", &cache, false, |r| fake.send(r)).unwrap();
    assert_eq!(other.kept, None);
    assert_eq!(archives(&fake), 2);
    // The directory in a source is no other source.
    let err = match fetch_flake_with("github:o/x?dir=sub", &cache, true, refused) {
        Ok(_) => panic!("there is no such directory"),
        Err(err) => err.to_string(),
    };
    assert!(err.contains("does not contain a 'sub/flake.nix'"), "{err}");
}

#[test]
fn a_hash_in_the_reference_must_match_the_kept_source() {
    let fake = github();
    let cache = Kept::new();
    let first = fetch_flake_with("github:o/x", &cache, false, |r| fake.send(r)).unwrap();
    let pinned = |hash: &str| {
        let hash = hash.replace('+', "%2B").replace('/', "%2F");
        format!("github:o/x?narHash={hash}")
    };
    let right = pinned(&first.fetched.nar_hash);
    assert!(fetch_flake_with(&right, &cache, true, refused).is_ok());
    let wrong = pinned(&sri(b"other"));
    assert!(fetch_flake_with(&wrong, &cache, true, refused).is_err());
    fake.take_log();
    // As without the cache.
    let err = fetch_flake_with(&wrong, &cache, false, |r| fake.send(r));
    let err = err.err().unwrap().to_string();
    assert!(err.contains("SHA-256 mismatch"), "{err}");
    assert_eq!(archives(&fake), 1);
}

#[test]
fn what_is_damaged_or_foreign_is_not_used() {
    let fake = github();
    let digest = |body: &str| {
        let digest = hex::encode(sha2::Sha256::digest(body.as_bytes()));
        format!("{digest}\n{body}")
    };
    use sha2::Digest;
    let body = |record: &str| record.split_once('\n').unwrap().1.to_owned();
    let time = TIME.to_string();
    type Change<'a> = Box<dyn Fn(&str) -> String + 'a>;
    let changes: Vec<Change> = vec![
        Box::new(|_| String::new()),
        Box::new(|_| "{}".into()),
        Box::new(|_| digest("[1]")),
        Box::new(|record| record[..record.len() / 2].to_owned()),
        // The source does not show this one.
        Box::new(|record| record.replace(&time, "17")),
        Box::new(|record| digest(&body(record).replace("\"version\":1", "\"version\":2"))),
        Box::new(|record| digest(&body(record).replace(REV_A, "main"))),
        Box::new(|record| {
            digest(&body(record).replace("\"locked\":{", "\"locked\":{\"owner\":\"evil\","))
        }),
        Box::new(|record| {
            let mut value: Value = serde_json::from_str(&body(record)).unwrap();
            value["reference"] = "0".repeat(64).into();
            digest(&value.to_string())
        }),
    ];
    for (index, change) in changes.iter().enumerate() {
        let cache = Kept::new();
        fetch_flake_with("github:o/x", &cache, false, |r| fake.send(r)).unwrap();
        cache.edit(change);
        let offline = fetch_flake_with("github:o/x", &cache, true, refused);
        assert!(offline.is_err(), "{index}");
        fake.take_log();
        let found = fetch_flake_with("github:o/x", &cache, false, |r| fake.send(r)).unwrap();
        assert_eq!((found.kept, archives(&fake)), (None, 1), "{index}");
        assert!(fetch_flake_with("github:o/x", &cache, true, refused).is_ok());
    }

    let cache = Kept::new();
    let first = fetch_flake_with("github:o/x", &cache, false, |r| fake.send(r)).unwrap();
    let path = cache.path(&first.fetched.nar_hash);
    let good = std::fs::read(&path).unwrap();
    let mut flipped = good.clone();
    *flipped.last_mut().unwrap() ^= 1;
    for contents in [flipped, good[..good.len() - 8].to_vec(), Vec::new()] {
        std::fs::write(&path, contents).unwrap();
        assert!(fetch_flake_with("github:o/x", &cache, true, refused).is_err());
        let found = fetch_flake_with("github:o/x", &cache, false, |r| fake.send(r)).unwrap();
        assert_eq!(found.kept, None);
        assert_eq!(std::fs::read(&path).unwrap(), good);
    }
}

/// The source stays in its file, and nothing is used that changed there.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_kept_source_that_changes_while_it_is_in_use_is_an_error() {
    let fake = github();
    let cache = Kept::new();
    let first = fetch_flake_with("github:o/x", &cache, false, |r| fake.send(r)).unwrap();
    let path = cache.path(&first.fetched.nar_hash);
    let good = std::fs::read(&path).unwrap();
    let open = || {
        let found = fetch_flake_with("github:o/x", &cache, true, refused).unwrap();
        found.fetched.flake
    };
    let loaded = open();
    assert_eq!(loaded.try_nar().unwrap(), good);
    assert_eq!(loaded.nar_digest().unwrap()[..], sha2_digest(&good));

    let unread = open();
    let mut flipped = good.clone();
    *flipped.last_mut().unwrap() ^= 1;
    std::fs::write(&path, flipped).unwrap();
    let err = unread.try_nar().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(unread.clone().try_nar().is_err());
    // This one has it all in memory.
    assert_eq!(loaded.clone().try_nar().unwrap(), good);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn sha2_digest(bytes: &[u8]) -> Vec<u8> {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).to_vec()
}

#[test]
fn a_commit_with_other_contents_than_before_is_an_error() {
    let fixed = format!("github:o/x/{REV_A}");
    for reference in ["github:o/x", &fixed] {
        let mut fake = github();
        let cache = Kept::new();
        let first = fetch_flake_with(reference, &cache, false, |r| fake.send(r)).unwrap();
        let old = first.fetched.nar_hash;
        let records = cache.records.borrow().clone();
        // The server has something else for it now.
        fake.github("o", "x", REV_A, &[("flake.nix", FLAKE)]);
        // The source that is there is still right.
        let found = fetch_flake_with(reference, &cache, false, |r| fake.send(r)).unwrap();
        assert_eq!(found.fetched.nar_hash, old);

        let new = fetch_flake(reference, |r| fake.send(r)).unwrap().nar_hash;
        for damage in [true, false] {
            match damage {
                true => std::fs::write(cache.path(&old), "damaged").unwrap(),
                false => std::fs::remove_file(cache.path(&old)).unwrap(),
            }
            cache.records.replace(records.clone());
            let err = fetch_flake_with(reference, &cache, false, |r| fake.send(r));
            let err = err.err().unwrap().to_string();
            let dir = cache.dir.path().display().to_string();
            for part in [&old, &new, &dir] {
                assert!(err.contains(part), "{err}");
            }
            assert_eq!(*cache.records.borrow(), records);
            assert!(!cache.path(&new).exists());
        }
        // The user can name the new contents, but no others.
        let pinned = |hash: &str| {
            let hash = hash.replace('+', "%2B").replace('/', "%2F");
            let pinned = format!("{reference}?narHash={hash}");
            fetch_flake_with(&pinned, &cache, false, |r| fake.send(r))
        };
        for wrong in [&old, &sri(b"other")] {
            let err = pinned(wrong).err().unwrap().to_string();
            assert!(err.contains("SHA-256 mismatch"), "{err}");
            assert_eq!(*cache.records.borrow(), records);
        }
        let found = pinned(&new).unwrap();
        assert_eq!((found.kept, found.fetched.nar_hash), (None, new.clone()));
        assert!(
            cache
                .records
                .borrow()
                .values()
                .all(|now| now.contains(&new))
        );
        let found = fetch_flake_with(reference, &cache, true, refused).unwrap();
        assert_eq!(found.fetched.nar_hash, new);
        cache.records.replace(records);
        // A damaged record says nothing, so this is a first download.
        cache.edit(|record| record.replace("sha256-", "sha256-x"));
        let found = fetch_flake_with(reference, &cache, false, |r| fake.send(r)).unwrap();
        assert_eq!((found.kept, found.fetched.nar_hash), (None, new));
    }
}

#[test]
fn a_cache_that_cannot_store_stops_nothing() {
    let fake = github();
    let mut cache = Kept::new();
    cache.full = true;
    let found = fetch_flake_with("github:o/x", &cache, false, |r| fake.send(r)).unwrap();
    assert!(found.not_kept.is_some());
    let fresh = fetch_flake("github:o/x", |r| fake.send(r)).unwrap();
    same(&found, &fresh);
}

#[test]
fn a_server_that_refuses_is_an_error_online() {
    let fake = github();
    let cache = Kept::new();
    fetch_flake_with("github:o/x", &cache, false, |r| fake.send(r)).unwrap();
    assert!(fetch_flake_with("github:o/x", &cache, false, refused).is_err());
    let before = SystemTime::now();
    let found = fetch_flake_with("github:o/x", &cache, true, refused).unwrap();
    let KeptSource { checked, fixed, .. } = found.kept.unwrap();
    assert!(checked <= before && !fixed);
}

#[test]
fn an_archive_is_only_used_again_offline() {
    let url = "https://example.com/x.tar.gz";
    let mut fake = Fake::default();
    let files: &[(&str, &[u8])] = &[("flake.nix", INFO)];
    fake.bodies
        .insert(url.into(), github_tarball(REV_A, files, TIME));
    let link = "https://example.com/x-1.tar.gz";
    for links in [
        None,
        Some(format!("<{link}?rev={REV_B}>; rel=\"immutable\"")),
    ] {
        fake.links = links;
        let cache = Kept::new();
        let fresh = fetch_flake(url, |r| fake.send(r)).unwrap();
        fake.take_log();
        for _ in 0..2 {
            let found = fetch_flake_with(url, &cache, false, |r| fake.send(r)).unwrap();
            assert_eq!((found.kept, fake.take_log().len()), (None, 1));
        }
        let found = fetch_flake_with(url, &cache, true, refused).unwrap();
        assert!(!found.kept.as_ref().unwrap().fixed);
        same(&found, &fresh);
    }
}

#[test]
fn an_archive_of_the_same_commit_can_have_other_contents() {
    // It is downloaded each time, and a server can build it again.
    let url = "https://example.com/x.tar.gz";
    let mut fake = Fake::default();
    let link = format!("https://example.com/x-1.tar.gz?rev={REV_A}");
    fake.links = Some(format!("<{link}>; rel=\"immutable\""));
    let cache = Kept::new();
    let mut hashes = Vec::new();
    for contents in [INFO, FLAKE] {
        let archive = github_tarball(REV_A, &[("flake.nix", contents)], TIME);
        fake.bodies.insert(url.into(), archive);
        let fresh = fetch_flake(url, |r| fake.send(r)).unwrap();
        assert_eq!(fresh.locked["rev"], REV_A);
        let found = fetch_flake_with(url, &cache, false, |r| fake.send(r)).unwrap();
        assert_eq!(found.kept, None);
        same(&found, &fresh);
        let offline = fetch_flake_with(url, &cache, true, refused).unwrap();
        same(&offline, &fresh);
        hashes.push(fresh.nar_hash);
    }
    assert_ne!(hashes[0], hashes[1]);
}

#[test]
fn references_with_a_secret_are_not_kept() {
    let mut fake = Fake::default();
    let files: &[(&str, &[u8])] = &[("flake.nix", FLAKE)];
    for url in [
        "https://user:hunter2@example.com/x.tar.gz",
        "https://example.com/x.tar.gz?key=hunter2",
        // Messages show these, but nothing says what they are for this server.
        "https://example.com/x.tar.gz?service=hunter2",
        "https://example.com/x.tar.gz?host=hunter2&ref=main",
        "https://example.com/x.tar.gz?ref=main&ref=main;service=hunter2",
        "http://example.com/x.tar.gz",
    ] {
        fake.bodies
            .insert(url.into(), github_tarball(REV_A, files, TIME));
        let cache = Kept::new();
        fetch_flake_with(url, &cache, false, |r| fake.send(r)).unwrap();
        assert!(cache.records.borrow().is_empty(), "{url}");
        assert_eq!(std::fs::read_dir(cache.dir.path()).unwrap().count(), 0);
        assert!(fetch_flake_with(url, &cache, true, refused).is_err());
    }
}

#[test]
fn an_archive_with_known_parameters_is_kept() {
    let url = "https://example.com/x.tar.gz?ref=main&sha=1";
    let mut fake = Fake::default();
    let files: &[(&str, &[u8])] = &[("flake.nix", FLAKE)];
    fake.bodies
        .insert(url.into(), github_tarball(REV_A, files, TIME));
    let cache = Kept::new();
    let first = fetch_flake_with(url, &cache, false, |r| fake.send(r)).unwrap();
    let found = fetch_flake_with(url, &cache, true, refused).unwrap();
    same(&found, &first.fetched);
    // Neither the URL nor what the server's link adds to it is in the record.
    let link = format!("https://example.com/x-1.tar.gz?rev={REV_B}&service=hunter2");
    fake.links = Some(format!("<{link}>; rel=\"immutable\""));
    let cache = Kept::new();
    fetch_flake_with(url, &cache, false, |r| fake.send(r)).unwrap();
    for record in cache.records.borrow().values() {
        assert!(!record.contains("hunter2") && !record.contains("example.com"));
    }
}

#[test]
fn an_unchanged_git_commit_is_not_downloaded_again() {
    use super::super::super::git::tests::{Server, fixture};
    let fixture = fixture();
    let rev = hex::encode(fixture.rev);
    let server = Server::new(fixture.repo);
    let url = "https://git.example.com/team/lib.git";
    let refs = |default: Option<&str>| {
        let mut refs = Fake::default();
        let mut all = vec![("HEAD".into(), rev.clone(), default.map(str::to_owned))];
        for name in ["refs/heads/main", "refs/heads/next"] {
            all.push((name.into(), rev.clone(), None));
        }
        refs.refs.insert(url.to_owned(), all);
        refs
    };
    let main = refs(Some("refs/heads/main"));
    // Then another branch is the default one, and then none.
    let others = [refs(Some("refs/heads/next")), refs(None)];
    let packs = RefCell::new(0);
    let send = |refs: &Fake, request: &Request<'_>| {
        let is = |text: &[u8]| {
            let body = request.body.unwrap_or_default();
            body.windows(text.len()).any(|part| part == text)
        };
        if is(b"command=ls-refs") {
            return refs.send(request);
        }
        *packs.borrow_mut() += usize::from(is(b"command=fetch"));
        server.respond(request)
    };
    for reference in [
        format!("git+{url}"),
        format!("git+{url}?ref=main"),
        format!("git+{url}?rev={rev}"),
        format!("git+{url}?shallow=1"),
    ] {
        let cache = Kept::new();
        let fresh = fetch_flake(&reference, |r| send(&main, r)).unwrap();
        let first = fetch_flake_with(&reference, &cache, false, |r| send(&main, r)).unwrap();
        same(&first, &fresh);
        assert_ne!(packs.take(), 0);
        let again = fetch_flake_with(&reference, &cache, false, |r| send(&main, r)).unwrap();
        assert_eq!(packs.take(), 0, "{reference}");
        same(&again, &fresh);
        let offline = fetch_flake_with(&reference, &cache, true, refused).unwrap();
        same(&offline, &fresh);
        // A bad directory has the same error as without the source.
        let and = if reference.contains('?') { '&' } else { '?' };
        let outside = format!("{reference}{and}dir=../a");
        let error = |result: Result<_, BuildError>| result.err().unwrap().to_string();
        let expected = error(fetch_flake(&outside, refused).map(drop));
        assert!(expected.contains("invalid 'dir'"), "{expected}");
        for no_network in [false, true] {
            let found = fetch_flake_with(&outside, &cache, no_network, refused).map(drop);
            assert_eq!(error(found), expected);
        }
        // The lock names the default branch.
        for refs in &others {
            let fresh = fetch_flake(&reference, |r| send(refs, r)).unwrap();
            packs.take();
            let found = fetch_flake_with(&reference, &cache, false, |r| send(refs, r)).unwrap();
            assert_eq!(packs.take(), 0);
            same(&found, &fresh);
            let offline = fetch_flake_with(&reference, &cache, true, refused).unwrap();
            same(&offline, &fresh);
        }
    }
}

#[test]
fn an_unsupported_reference_is_refused_without_a_request() {
    let cache = Kept::new();
    for (parameters, part) in [
        ("lfs=1", "'lfs'"),
        ("exportIgnore=1", "'exportIgnore'"),
        ("allRefs=1", "'allRefs'"),
        ("lastModified=1", "'lastModified'"),
        ("revCount=1", "'revCount'"),
        ("submodules=1", "submodules"),
        ("dir=../a", "'dir'"),
    ] {
        let reference = format!("git+https://git.example.com/lib.git?{parameters}");
        let error = |result: Result<_, BuildError>| result.err().unwrap().to_string();
        let expected = error(fetch_flake(&reference, offline).map(drop));
        assert!(expected.contains(part), "{expected}");
        for no_network in [false, true] {
            let found = fetch_flake_with(&reference, &cache, no_network, offline).map(drop);
            assert_eq!(error(found), expected);
        }
    }
}
