//! A saved object that fails verification counts as missing. The files that
//! hold the rollback floor never do.
use super::*;
use jdix_index::feed::{ClientError, DamagedFile, Error};
use std::cell::RefCell;

type Damage = fn(&mut Vec<u8>);

const DAMAGE: [(&str, Damage); 4] = [
    ("cut", |bytes| bytes.truncate(bytes.len() / 2)),
    ("empty", Vec::clear),
    ("changed", |bytes| bytes[0] ^= 1),
    ("over the limit", |bytes| bytes.resize(5 << 20, b' ')),
];

fn feed(sequence: u64, version: &str) -> Feed {
    Feed::new(&SigningKey::from_bytes(&KEY), sequence, 200, version)
}

/// A client that has demo from `feed`, whose floor is an older index.
fn prepared(feed: &Feed) -> (TempDir, Client, PathBuf) {
    let dir = TempDir::new();
    let public = SigningKey::from_bytes(&KEY).verifying_key().to_bytes();
    let client = Client::new(&dir.0, public, self::feed(1, "old").checkpoint);
    client.initialize().unwrap();
    client
        .refresh("demo", SYSTEM, NOW, |path| feed.fetch(path))
        .unwrap();
    let state = dir.0.join(sha(&public));
    (dir, client, state)
}

/// The saved files that a download can replace, with their paths in the feed.
fn objects(feed: &Feed, state: &std::path::Path) -> Vec<(PathBuf, String)> {
    let saved = |path: &String| {
        let name = path.strip_prefix(&feed.prefix)?.strip_prefix('/')?;
        let file = state.join(name.replace('/', "-"));
        file.exists().then(|| (file, path.clone()))
    };
    let found: Vec<_> = feed.paths.keys().filter_map(saved).collect();
    assert_eq!(found.len(), 5, "{found:?}");
    found
}

fn files(state: &std::path::Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let entries = fs::read_dir(state).unwrap().map(|e| e.unwrap().path());
    entries
        .map(|path| (path.clone(), fs::read(path).unwrap()))
        .collect()
}

#[test]
fn a_damaged_object_is_fetched_once_and_replaced() {
    let feed = feed(2, "edge");
    let (_dir, client, state) = prepared(&feed);
    let stable = format!("{}/stable.json", feed.prefix);
    let good = files(&state);
    let asked = RefCell::new(vec![]);
    let fetch = |path: &str| {
        asked.borrow_mut().push(path.to_owned());
        feed.fetch(path)
    };
    // Without damage, only the channel pointer is asked for.
    client.refresh("demo", SYSTEM, NOW, fetch).unwrap();
    assert_eq!(asked.take(), std::slice::from_ref(&stable));
    client.current("demo", SYSTEM, NOW, fetch).unwrap();
    assert!(asked.take().is_empty());

    for (file, path) in objects(&feed, &state) {
        for (kind, damage) in DAMAGE {
            let mut bytes = good[&file].clone();
            damage(&mut bytes);
            fs::write(&file, &bytes).unwrap();

            // Offline, the error names the file, which stays as it is.
            let error = client.cached("demo", SYSTEM, NOW).err().unwrap();
            let ClientError::Io(error) = error else {
                panic!("{kind} {path}: {error:?}");
            };
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            let source = error.get_ref().unwrap().downcast_ref::<DamagedFile>();
            assert_eq!(source.unwrap().path(), file, "{kind}");
            assert!(error.to_string().contains(file.to_str().unwrap()));
            assert_eq!(fs::read(&file).unwrap(), bytes);

            let shard = client.refresh("demo", SYSTEM, NOW, fetch).unwrap();
            assert_demo(&shard, "edge");
            assert_eq!(asked.take(), [stable.clone(), path.clone()], "{kind}");
            assert_eq!(files(&state), good, "{kind} {path}");
            assert_demo(&client.cached("demo", SYSTEM, NOW).unwrap(), "edge");

            fs::write(&file, &bytes).unwrap();
            client.current("demo", SYSTEM, NOW, fetch).unwrap();
            assert_eq!(asked.take(), std::slice::from_ref(&path), "{kind}");
            assert_eq!(files(&state), good, "{kind} {path}");
        }
    }
}

#[test]
fn all_objects_can_be_damaged_at_once() {
    let feed = feed(2, "edge");
    let (_dir, client, state) = prepared(&feed);
    let good = files(&state);
    for (file, _) in objects(&feed, &state) {
        fs::write(file, b"damaged").unwrap();
    }
    let mut asked = 0;
    let shard = client.refresh("demo", SYSTEM, NOW, |path| {
        asked += 1;
        feed.fetch(path)
    });
    assert_demo(&shard.unwrap(), "edge");
    assert_eq!(asked, 6);
    assert_eq!(files(&state), good);
}

#[test]
fn a_bad_download_fails_at_once_and_is_not_saved() {
    let feed = feed(2, "edge");
    let (_dir, client, state) = prepared(&feed);
    for (file, path) in objects(&feed, &state) {
        let good = fs::read(&file).unwrap();
        fs::write(&file, b"damaged").unwrap();
        let before = files(&state);
        for (kind, damage) in DAMAGE {
            let mut bad = good.clone();
            damage(&mut bad);
            let mut asked = 0;
            let result = client.refresh("demo", SYSTEM, NOW, |wanted| {
                if wanted == path {
                    asked += 1;
                    return Ok(Cursor::new(bad.as_slice()));
                }
                feed.fetch(wanted)
            });
            assert!(result.is_err(), "{kind} {path}");
            assert_eq!(asked, 1, "{kind} {path}");
            assert_eq!(files(&state), before, "{kind} {path}");
        }
        // Nor does a failed transfer change anything.
        let result = client.current("demo", SYSTEM, NOW, |_| {
            Err::<io::Empty, _>(io::ErrorKind::TimedOut.into())
        });
        assert!(matches!(result, Err(ClientError::Io(e)) if e.kind() == io::ErrorKind::TimedOut));
        assert_eq!(files(&state), before);
        fs::write(&file, good).unwrap();
    }
}

#[test]
fn a_repair_keeps_the_rollback_floor() {
    let (old, new) = (feed(2, "edge"), feed(3, "newer"));
    let (_dir, client, state) = prepared(&old);
    client
        .refresh("demo", SYSTEM, NOW, |path| new.fetch(path))
        .unwrap();
    // The older snapshot, with its valid signature, is damage under the newer name.
    let name = |feed: &Feed, end: &str| {
        let hash = feed.checkpoint.snapshot_sha256();
        state.join(format!("snapshots-{hash}-snapshot.{end}"))
    };
    for end in ["json", "sig"] {
        fs::copy(name(&old, end), name(&new, end)).unwrap();
    }
    assert!(client.cached("demo", SYSTEM, NOW).is_err());
    let shard = client.current("demo", SYSTEM, NOW, |path| new.fetch(path));
    assert_demo(&shard.unwrap(), "newer");

    fs::write(name(&new, "json"), b"damaged").unwrap();
    for _ in 0..2 {
        let result = client.refresh("demo", SYSTEM, NOW, |path| old.fetch(path));
        assert!(matches!(result, Err(ClientError::Feed(Error::Rollback))));
        assert_eq!(client.checkpoint().unwrap(), new.checkpoint);
        client
            .refresh("demo", SYSTEM, NOW, |path| new.fetch(path))
            .unwrap();
    }
}

#[test]
fn the_checkpoint_and_its_history_are_never_repaired() {
    let feed = feed(2, "edge");
    let (_dir, client, state) = prepared(&feed);
    for name in ["checkpoint", "history"] {
        let file = state.join(name);
        let good = fs::read(&file).unwrap();
        for (kind, damage) in DAMAGE {
            let mut bytes = good.clone();
            damage(&mut bytes);
            fs::write(&file, &bytes).unwrap();
            let before = files(&state);
            // It fails before it asks for anything.
            let ask = |_: &str| -> io::Result<io::Empty> { panic!("{kind} {name}") };
            assert!(client.refresh("demo", SYSTEM, NOW, ask).is_err());
            assert!(client.current("demo", SYSTEM, NOW, ask).is_err());
            assert!(client.cached("demo", SYSTEM, NOW).is_err());
            assert!(client.initialize().is_err());
            assert_eq!(files(&state), before);
        }
        fs::write(&file, good).unwrap();
    }
    assert_demo(&client.cached("demo", SYSTEM, NOW).unwrap(), "edge");
}

#[test]
fn clients_can_repair_the_same_file_at_the_same_time() {
    let feed = feed(2, "edge");
    let (dir, client, state) = prepared(&feed);
    let good = files(&state);
    let public = SigningKey::from_bytes(&KEY).verifying_key().to_bytes();
    // Another one repairs all of it while this one waits for its download.
    for (file, _) in objects(&feed, &state) {
        fs::write(file, b"damaged").unwrap();
    }
    let other = Client::new(&dir.0, public, feed.checkpoint.clone());
    let shard = client.refresh("demo", SYSTEM, NOW, |path| {
        other
            .refresh("demo", SYSTEM, NOW, |path| feed.fetch(path))
            .map_err(io::Error::other)?;
        feed.fetch(path)
    });
    assert_demo(&shard.unwrap(), "edge");
    assert_eq!(files(&state), good);

    for _ in 0..20 {
        for (file, _) in objects(&feed, &state) {
            fs::write(file, b"damaged").unwrap();
        }
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let client = Client::new(&dir.0, public, feed.checkpoint.clone());
                    let shard = client.refresh("demo", SYSTEM, NOW, |path| feed.fetch(path));
                    assert_demo(&shard.unwrap(), "edge");
                });
            }
        });
        assert_eq!(files(&state), good);
    }
}

#[test]
fn an_index_that_can_only_be_read_works_until_it_has_to_change() {
    use std::os::unix::fs::PermissionsExt;

    // TempDir needs write access to unlink the files even if an assertion panics.
    struct Restore<'a>(&'a std::path::Path);
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o700));
        }
    }

    let feed = feed(2, "edge");
    let (_dir, client, state) = prepared(&feed);
    let _restore = Restore(&state);
    let (file, _) = objects(&feed, &state).remove(0);
    let paths: Vec<_> = files(&state).into_keys().chain([state.clone()]).collect();
    let writable = |yes: bool| {
        for path in &paths {
            let mut mode = fs::metadata(path).unwrap().permissions();
            mode.set_mode(if yes { 0o700 } else { 0o500 });
            fs::set_permissions(path, mode).unwrap();
        }
    };
    writable(false);
    // Root can write anyway.
    if fs::write(state.join("probe"), "").is_ok() {
        return;
    }
    let refresh = || client.refresh("demo", SYSTEM, NOW, |path| feed.fetch(path));
    assert_demo(&client.cached("demo", SYSTEM, NOW).unwrap(), "edge");
    assert_demo(&refresh().unwrap(), "edge");

    writable(true);
    fs::write(&file, b"damaged").unwrap();
    writable(false);
    let error = refresh().err().unwrap();
    writable(true);
    assert!(matches!(&error, ClientError::Io(e) if e.kind() == io::ErrorKind::PermissionDenied));
    assert!(
        error.to_string().contains(file.to_str().unwrap()),
        "{error}"
    );

    // An interrupted write has to be finished first.
    let history = state.join("history");
    fs::rename(&history, state.join("history.next")).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o500)).unwrap();
    let error = client.cached("demo", SYSTEM, NOW).err().unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let named = format!("{}: ", history.display());
    assert!(error.to_string().contains(&named), "{error}");
}
