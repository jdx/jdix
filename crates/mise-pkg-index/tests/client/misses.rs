use super::*;
use mise_pkg_index::feed::{ClientError, Error};
use std::os::unix::fs::symlink;

fn missing<T>(result: Result<T, ClientError>) {
    assert!(matches!(
        result,
        Err(ClientError::Index(mise_pkg_index::Error::Missing))
    ));
}

fn hard<T>(result: Result<T, ClientError>) {
    assert!(matches!(
        result,
        Err(ClientError::Feed(_) | ClientError::Io(_))
    ));
}

fn fixture() -> (TempDir, Client, Feed) {
    let dir = TempDir::new();
    let key = SigningKey::from_bytes(&KEY);
    let first = Feed::new(&key, 1, 200, "old");
    let feed = Feed::new(&key, 2, 200, "edge");
    let client = Client::new(&dir.0, key.verifying_key().to_bytes(), first.checkpoint);
    client.initialize().unwrap();
    (dir, client, feed)
}

fn namespace(dir: &TempDir) -> PathBuf {
    dir.0
        .join(sha(SigningKey::from_bytes(&KEY).verifying_key().as_bytes()))
}

#[test]
fn signed_absence_advances_the_floor_and_survives_reopening() {
    let (dir, client, feed) = fixture();
    let old = client.checkpoint().unwrap();
    missing(client.refresh("absent", SYSTEM, NOW, |path| {
        assert!(!path.contains("/shards/"));
        feed.fetch(path)
    }));
    let public = SigningKey::from_bytes(&KEY).verifying_key().to_bytes();
    let reopened = Client::new(&dir.0, public, old.clone());
    assert_eq!(reopened.checkpoint().unwrap(), feed.checkpoint);
    missing(reopened.cached("absent", SYSTEM, NOW));
    assert!(matches!(
        reopened.cached("demo", SYSTEM, NOW),
        Err(ClientError::Unfetched)
    ));
    hard(reopened.refresh("absent", SYSTEM, NOW, |_| {
        Ok(Cursor::new(serde_json::to_vec(&old).unwrap()))
    }));
    // No transport error can manufacture a local miss.
    hard(reopened.current("demo", SYSTEM, NOW, |_| {
        Err::<io::Empty, _>(io::ErrorKind::NotFound.into())
    }));
}

#[test]
fn both_misses_recheck_freshness_and_the_live_floor() {
    for tool in ["absent", "demo"] {
        let (_dir, client, feed) = fixture();
        missing(client.refresh("absent", SYSTEM, NOW, |p| feed.fetch(p)));
        let mut ticks = [NOW, 200].into_iter();
        let result = client.with_cached(tool, SYSTEM, || Ok(ticks.next().unwrap()), |_| panic!());
        assert!(matches!(result, Err(ClientError::Feed(Error::Expired))));
        let newer = Feed::new(&SigningKey::from_bytes(&KEY), 3, 250, "new");
        let mut calls = 0;
        let result = client.with_cached(
            tool,
            SYSTEM,
            || {
                calls += 1;
                if calls == 2 {
                    missing(client.refresh("absent", SYSTEM, NOW, |p| newer.fetch(p)));
                }
                Ok(NOW)
            },
            |_| panic!(),
        );
        assert!(matches!(result, Err(ClientError::Feed(Error::Rollback))));
    }
}

#[test]
fn same_snapshot_fill_during_clock_check_invalidates_the_miss() {
    let (dir, client, feed) = fixture();
    missing(client.refresh("absent", SYSTEM, NOW, |p| feed.fetch(p)));
    let mut calls = 0;
    hard(client.with_cached(
        "demo",
        SYSTEM,
        || {
            calls += 1;
            if calls == 2 {
                client
                    .current("demo", SYSTEM, NOW, |p| feed.fetch(p))
                    .unwrap();
                fs::remove_file(demo_path(&dir, &feed)).unwrap();
            }
            Ok(NOW)
        },
        |_| panic!(),
    ));
    assert_eq!(calls, 2);
    hard(client.cached("demo", SYSTEM, NOW));
}

fn demo_path(dir: &TempDir, feed: &Feed) -> PathBuf {
    namespace(dir).join(format!(
        "shards-{}",
        feed.demo_shard.rsplit('/').next().unwrap()
    ))
}

#[test]
fn concurrent_fills_merge_and_deletions_stay_errors_across_renewals() {
    let (dir, client, feed) = fixture();
    missing(client.refresh("absent", SYSTEM, NOW, |p| feed.fetch(p)));
    client
        .current("demo", SYSTEM, NOW, |p| {
            client
                .current("other", SYSTEM, NOW, |p| feed.fetch(p))
                .unwrap();
            feed.fetch(p)
        })
        .unwrap();
    for entry in fs::read_dir(namespace(&dir)).unwrap() {
        let path = entry.unwrap().path();
        if path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("shards-")
        {
            fs::remove_file(path).unwrap();
        }
    }
    let renewed = Feed::new(&SigningKey::from_bytes(&KEY), 3, 250, "edge");
    missing(client.refresh("absent", SYSTEM, NOW, |p| renewed.fetch(p)));
    for tool in ["demo", "other"] {
        hard(client.cached(tool, SYSTEM, NOW));
    }
    let changed = Feed::new(&SigningKey::from_bytes(&KEY), 4, 300, "new");
    missing(client.refresh("absent", SYSTEM, NOW, |p| changed.fetch(p)));
    assert!(matches!(
        client.cached("demo", SYSTEM, NOW),
        Err(ClientError::Unfetched)
    ));
    hard(client.cached("other", SYSTEM, NOW));
}

#[test]
fn damage_and_stale_history_cannot_authorize_fallback() {
    let (dir, client, feed) = fixture();
    missing(client.refresh("absent", SYSTEM, NOW, |p| feed.fetch(p)));
    let state = namespace(&dir);
    let previous = ["history", "checkpoint"].map(|name| fs::read(state.join(name)).unwrap());
    let bucket = namespace(&dir).join(format!(
        "buckets-{}",
        feed.demo_bucket.rsplit('/').next().unwrap()
    ));
    symlink("missing", &bucket).unwrap();
    hard(client.cached("demo", SYSTEM, NOW));
    fs::remove_file(&bucket).unwrap();
    // Accept demo's bucket through an absent tool that shares it.
    let neighbor = (0..)
        .map(|i| format!("absent-{i}"))
        .find(|name| mise_pkg_index::tree::bucket(name) == mise_pkg_index::tree::bucket("demo"))
        .unwrap();
    missing(client.refresh(&neighbor, SYSTEM, NOW, |p| feed.fetch(p)));
    let path = demo_path(&dir, &feed);
    symlink("missing", &path).unwrap();
    hard(client.cached("demo", SYSTEM, NOW));
    fs::remove_file(&path).unwrap();
    client
        .current("demo", SYSTEM, NOW, |p| feed.fetch(p))
        .unwrap();
    fs::remove_file(path).unwrap();
    for (file, stale) in ["history", "checkpoint"].into_iter().zip(previous) {
        let path = state.join(file);
        let saved = fs::read(&path).unwrap();
        fs::write(&path, stale).unwrap();
        hard(client.cached("demo", SYSTEM, NOW));
        fs::remove_file(&path).unwrap();
        hard(client.cached("other", SYSTEM, NOW));
        fs::write(&path, saved).unwrap();
    }
    for entry in fs::read_dir(state).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        let original = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        // A deleted bucket fails the lookups that need it, never as a miss.
        let tools: &[&str] = match name.strip_prefix("buckets-") {
            Some(hash) if feed.demo_bucket.ends_with(hash) => &["demo"],
            Some(_) => &["absent"],
            None => &["absent", "other", "demo"],
        };
        for tool in tools {
            hard(client.cached(tool, SYSTEM, NOW));
        }
        fs::write(&path, original).unwrap();
    }
}

#[test]
fn interrupted_publication_uses_only_the_history_bound_to_the_durable_root() {
    let (dir, client, feed) = fixture();
    let state = namespace(&dir);
    let staged = state.join("history.next");
    let live = state.join("history");
    let old = fs::read(&live).unwrap();
    missing(client.refresh("absent", SYSTEM, NOW, |p| feed.fetch(p)));
    // After root replacement, before renaming the staged history.
    fs::rename(&live, &staged).unwrap();
    fs::write(&live, &old).unwrap();
    assert_eq!(client.checkpoint().unwrap(), feed.checkpoint);
    assert!(!staged.exists());
    missing(client.cached("absent", SYSTEM, NOW));
    // An uncommitted staging file cannot displace the current history.
    fs::write(&staged, old).unwrap();
    assert_eq!(client.checkpoint().unwrap(), feed.checkpoint);
    fs::remove_file(live).unwrap();
    hard(client.cached("demo", SYSTEM, NOW));
}

#[test]
fn recovered_saturation_allows_renewed_locked_shards_but_never_a_false_miss() {
    let (dir, client, feed) = fixture();
    let previous = client
        .refresh("demo", SYSTEM, NOW, |p| feed.fetch(p))
        .unwrap();
    assert_demo(&previous, "edge");
    let state = namespace(&dir);
    // Simulate interruption after publishing the saturated root. The
    // reduced-capacity unit test exercises the transition to these bytes.
    let mut staged = format!(
        "{}:{}\n",
        state.file_name().unwrap().to_str().unwrap(),
        feed.checkpoint
    )
    .into_bytes();
    staged.extend_from_slice(b"saturated");
    fs::write(state.join("history.next"), &staged).unwrap();
    fs::write(state.join("checkpoint"), sha(&staged)).unwrap();
    hard(client.cached("other", SYSTEM, NOW));
    assert!(!state.join("history.next").exists());
    assert_demo(&client.cached("demo", SYSTEM, NOW).unwrap(), "edge");

    let renewed = Feed::with_rows(
        &SigningKey::from_bytes(&KEY),
        3,
        300,
        vec![
            record("demo", "edge"),
            record("demo", "newer"),
            record("other", "fixed"),
        ],
    );
    assert_ne!(feed.demo_shard, renewed.demo_shard);
    // The original lock must still match after its old snapshot expires.
    let filled = client
        .refresh("demo", SYSTEM, 201, |p| renewed.fetch(p))
        .unwrap();
    assert_demo(&filled, "edge");
    assert_demo(&client.cached("demo", SYSTEM, 201).unwrap(), "edge");
    // Saturated history cannot confirm that absent's bucket was never fetched.
    hard(client.cached("absent", SYSTEM, 201));
    missing(client.current("absent", SYSTEM, 201, |p| renewed.fetch(p)));
    missing(client.cached("absent", SYSTEM, 201));
    hard(client.cached("other", SYSTEM, 201));
    client
        .current("other", SYSTEM, 201, |p| renewed.fetch(p))
        .unwrap();
    let path = demo_path(&dir, &renewed);
    fs::write(&path, b"tampered").unwrap();
    assert!(matches!(
        client.cached("demo", SYSTEM, 201),
        Err(ClientError::Index(mise_pkg_index::Error::Digest))
    ));
    fs::remove_file(path).unwrap();
    hard(client.cached("demo", SYSTEM, 201));
    fs::write(state.join("history"), b"damaged").unwrap();
    hard(client.cached("absent", SYSTEM, 201));
}

// A host may resolve natively when the catalog proves absence or cannot be
// reached at all. It must not when the catalog answers with bad signatures.
// These tests pin which error each case produces, and that none of them
// disturbs the verified state a later lookup or lock relies on.

#[test]
fn forged_signatures_are_hard_errors_that_keep_the_verified_floor() {
    {
        let (_dir, client, feed) = fixture();
        let first = client.checkpoint().unwrap();
        let forged = |path: &str| {
            if path.ends_with("/snapshot.sig") {
                // A valid signature by another key over the same bytes.
                let other = SigningKey::from_bytes(&[7; 32]);
                let body = feed.paths[&path.replace(".sig", ".json")].as_slice();
                return Ok(Cursor::new(other.sign(body).to_bytes().to_vec()));
            }
            feed.fetch(path)
                .map(|c| Cursor::new(c.into_inner().to_vec()))
        };
        for tool in ["demo", "absent"] {
            let result = client.refresh(tool, SYSTEM, NOW, forged);
            assert!(
                matches!(result, Err(ClientError::Feed(Error::Signature))),
                "{tool}: {:?}",
                result.err()
            );
        }
        assert_eq!(client.checkpoint().unwrap(), first);
        // The genuine feed still verifies afterwards.
        assert_demo(
            &client
                .refresh("demo", SYSTEM, NOW, |p| feed.fetch(p))
                .unwrap(),
            "edge",
        );
    }
}

#[test]
fn a_channel_outage_is_an_io_error_and_keeps_cached_shards() {
    let (_dir, client, feed) = fixture();
    client
        .refresh("demo", SYSTEM, NOW, |p| feed.fetch(p))
        .unwrap();
    // Offline absence needs the tool's own verified bucket.
    assert!(matches!(
        client.cached("absent", SYSTEM, NOW),
        Err(ClientError::Unfetched)
    ));
    missing(client.current("absent", SYSTEM, NOW, |p| feed.fetch(p)));
    let accepted = client.checkpoint().unwrap();
    for kind in [
        io::ErrorKind::TimedOut,
        io::ErrorKind::ConnectionRefused,
        io::ErrorKind::NotFound,
        io::ErrorKind::Other,
    ] {
        for tool in ["demo", "absent"] {
            let result = client.refresh(tool, SYSTEM, NOW, |_| Err::<io::Empty, _>(kind.into()));
            assert!(
                matches!(&result, Err(ClientError::Io(e)) if e.kind() == kind),
                "{kind:?} {tool}: {:?}",
                result.err()
            );
        }
    }
    assert_eq!(client.checkpoint().unwrap(), accepted);
    assert_demo(&client.cached("demo", SYSTEM, NOW).unwrap(), "edge");
    missing(client.cached("absent", SYSTEM, NOW));
}

#[test]
fn a_missing_version_is_a_verified_shard_without_that_row() {
    let (_dir, client, feed) = fixture();
    let shard = client
        .refresh("demo", SYSTEM, NOW, |p| feed.fetch(p))
        .unwrap();
    assert_eq!(shard.select_install("pkgs.demo", ["9.9.9"], "out"), None);
    assert_demo(&shard, "edge");
}
