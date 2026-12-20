//! Adversarial transports and signed-but-inconsistent trees. Every case must
//! fail closed and keep the verified floor, except a verified absence.
use super::*;
use mise_pkg_index::{
    Error as IndexError, SHARD_LIMIT,
    feed::ClientError,
    tree::{self as index_tree, BUCKET_LIMIT, ROOT_LIMIT},
};
use std::io::Read;

fn key() -> SigningKey {
    SigningKey::from_bytes(&KEY)
}

fn client(dir: &TempDir, floor: &Feed) -> Client {
    let client = Client::new(
        &dir.0,
        key().verifying_key().to_bytes(),
        floor.checkpoint.clone(),
    );
    client.initialize().unwrap();
    client
}

fn rows(version: &str) -> Vec<InstallRecord> {
    vec![record("demo", version), record("other", "fixed")]
}

// Replace bucket slots in a generated bundle and re-encode a canonical root.
fn forge(mut bundle: Bundle, slots: &[(usize, Vec<u8>)]) -> Bundle {
    let doc: serde_json::Value = serde_json::from_slice(&bundle.root).unwrap();
    let mut buckets: Vec<String> = serde_json::from_value(doc["buckets"].clone()).unwrap();
    for (slot, bytes) in slots {
        buckets[*slot] = sha(bytes);
        bundle.buckets.insert(sha(bytes), bytes.clone());
    }
    bundle.root = format!(
        r#"{{"format":"mise-pkg-index-v3","buckets":{}}}"#,
        serde_json::to_string(&buckets).unwrap()
    )
    .into_bytes();
    bundle
}

fn index_error<T>(result: Result<T, ClientError>, expected: fn(&IndexError) -> bool) {
    match result {
        Err(ClientError::Feed(mise_pkg_index::feed::Error::Index(error))) => {
            assert!(expected(&error), "{error:?}")
        }
        Err(ClientError::Index(error)) => assert!(expected(&error), "{error:?}"),
        Err(other) => panic!("unexpected error {other:?}"),
        Ok(_) => panic!("expected an index error"),
    }
}

#[test]
fn unchanged_buckets_and_shards_stay_cached_across_snapshots() {
    let dir = TempDir::new();
    let first = Feed::with_rows(&key(), 1, 200, rows("edge"));
    let client = client(&dir, &first);
    let (refreshed, events) = mise_pkg_core::progress::Recorder::record(|| {
        client.refresh("demo", SYSTEM, NOW, |p| first.fetch(p))
    });
    refreshed.unwrap();
    assert_eq!(
        mise_pkg_core::progress::outcomes(&events),
        [(
            "refreshing the package index for demo".to_owned(),
            mise_pkg_core::progress::Outcome::Done
        )]
    );
    let requested = events
        .iter()
        .filter(|event| matches!(event, mise_pkg_core::progress::Event::Message { .. }))
        .count();
    assert!(requested >= 4, "{events:?}");

    // Only another tool changed, so the demo bucket and shard keep their digests.
    let mut changed = rows("edge");
    changed[1] = record("other", "newer");
    let next = Feed::with_rows(&key(), 2, 200, changed);
    assert_eq!(first.demo_bucket, next.demo_bucket);
    assert_ne!(first.root, next.root);
    let mut fetched = Vec::new();
    let shard = client
        .refresh("demo", SYSTEM, NOW, |p| {
            fetched.push(p.strip_prefix(&next.prefix).unwrap().to_owned());
            next.fetch(p)
        })
        .unwrap();
    assert_demo(&shard, "edge");
    let kinds: Vec<_> = fetched
        .iter()
        .map(|p| p.split('/').nth(1).unwrap())
        .collect();
    assert_eq!(kinds, ["stable.json", "snapshots", "snapshots", "roots"]);
    assert_eq!(client.checkpoint().unwrap(), next.checkpoint);
}

#[test]
fn a_swapped_bucket_fails_closed() {
    let dir = TempDir::new();
    let feed = Feed::with_rows(&key(), 1, 200, rows("edge"));
    let client = client(&dir, &feed);
    let other = {
        let root = &feed.paths[&feed.root];
        let index = Index::open(root, &sha(root)).unwrap();
        feed.paths[&format!("{}/buckets/{}", feed.prefix, index.bucket_sha256("other"))].clone()
    };
    for tool in ["demo", "absent"] {
        let result = client.refresh(tool, SYSTEM, NOW, |p| {
            if p.contains("/buckets/") {
                return Ok(Cursor::new(other.as_slice()));
            }
            feed.fetch(p)
        });
        index_error(result, |e| matches!(e, IndexError::Digest));
    }

    // A signed root that lists another tool's bucket in demo's slot.
    let bundle = generate_install(rows("edge")).unwrap();
    let other_bucket = {
        let index = Index::open(&bundle.root, &bundle.root_sha256()).unwrap();
        bundle.buckets[index.bucket_sha256("other")].clone()
    };
    let forged = forge(bundle, &[(index_tree::bucket("demo"), other_bucket)]);
    let forged = Feed::from_bundle(&key(), 2, 200, forged);
    let result = client.refresh("demo", SYSTEM, NOW, |p| forged.fetch(p));
    index_error(result, |e| matches!(e, IndexError::Bucket));
    assert_eq!(client.checkpoint().unwrap(), feed.checkpoint);
}

#[test]
fn a_stale_root_fails_closed() {
    let dir = TempDir::new();
    let old = Feed::with_rows(&key(), 1, 200, rows("old"));
    let new = Feed::with_rows(&key(), 2, 200, rows("new"));
    let client = client(&dir, &old);
    client
        .refresh("demo", SYSTEM, NOW, |p| old.fetch(p))
        .unwrap();
    let stale = old.paths[&old.root].clone();
    let result = client.refresh("demo", SYSTEM, NOW, |p| {
        if p == new.root {
            return Ok(Cursor::new(stale.as_slice()));
        }
        new.fetch(p)
    });
    index_error(result, |e| matches!(e, IndexError::Digest));
    assert_eq!(client.checkpoint().unwrap(), old.checkpoint);
    assert_demo(&client.cached("demo", SYSTEM, NOW).unwrap(), "old");
}

#[test]
fn oversized_levels_stop_reading_at_their_limit() {
    for (level, limit) in [
        ("roots", ROOT_LIMIT),
        ("buckets", BUCKET_LIMIT),
        ("shards", SHARD_LIMIT),
    ] {
        let dir = TempDir::new();
        let feed = Feed::with_rows(&key(), 1, 200, rows("edge"));
        let client = client(&dir, &feed);
        let mut reader = io::repeat(b' ').take(limit as u64 * 2);
        let mut once = Some(&mut reader);
        let result = client.refresh("demo", SYSTEM, NOW, |p| {
            if p.contains(&format!("/{level}/")) {
                let reader: Box<dyn Read + '_> = Box::new(once.take().unwrap());
                return Ok(reader);
            }
            Ok(Box::new(feed.fetch(p)?))
        });
        assert!(
            matches!(&result, Err(ClientError::Io(e)) if e.kind() == io::ErrorKind::InvalidData),
            "{level}: {:?}",
            result.err()
        );
        assert_eq!(reader.limit(), limit as u64 - 1, "{level}");
        assert_eq!(client.checkpoint().unwrap(), feed.checkpoint);
        assert!(matches!(
            client.cached("demo", SYSTEM, NOW),
            Err(ClientError::Io(_) | ClientError::Unfetched)
        ));
    }
}

#[test]
fn a_tool_in_the_wrong_bucket_fails_closed() {
    let dir = TempDir::new();
    let feed = Feed::with_rows(&key(), 1, 200, rows("edge"));
    let client = client(&dir, &feed);
    let bundle = generate_install(rows("edge")).unwrap();
    let index = Index::open(&bundle.root, &bundle.root_sha256()).unwrap();
    // Demo's bucket also claims to list "other", whose own bucket is intact.
    let mut entries: Vec<serde_json::Value> =
        serde_json::from_slice(&bundle.buckets[index.bucket_sha256("demo")]).unwrap();
    let foreign: Vec<serde_json::Value> =
        serde_json::from_slice(&bundle.buckets[index.bucket_sha256("other")]).unwrap();
    entries.extend(foreign);
    let bytes = serde_json::to_vec(&entries).unwrap();
    let forged = forge(bundle, &[(index_tree::bucket("demo"), bytes)]);
    let forged = Feed::from_bundle(&key(), 2, 200, forged);
    let result = client.refresh("demo", SYSTEM, NOW, |p| forged.fetch(p));
    index_error(result, |e| matches!(e, IndexError::Bucket));
    assert_eq!(client.checkpoint().unwrap(), feed.checkpoint);
}

#[test]
fn a_missing_tool_is_absent_only_from_its_verified_bucket() {
    let dir = TempDir::new();
    let feed = Feed::with_rows(&key(), 1, 200, rows("edge"));
    let client = client(&dir, &feed);
    client
        .refresh("demo", SYSTEM, NOW, |p| feed.fetch(p))
        .unwrap();

    // No transport failure for the bucket can stand in for absence.
    for kind in [io::ErrorKind::NotFound, io::ErrorKind::TimedOut] {
        let result = client.refresh("absent", SYSTEM, NOW, |p| {
            if p.contains("/buckets/") {
                return Err(kind.into());
            }
            feed.fetch(p)
        });
        assert!(matches!(&result, Err(ClientError::Io(e)) if e.kind() == kind));
    }
    assert!(matches!(
        client.cached("absent", SYSTEM, NOW),
        Err(ClientError::Unfetched)
    ));

    // A signed root whose bucket omits demo proves demo absent, and the
    // proof survives offline.
    let bundle = generate_install(rows("edge")).unwrap();
    let forged = forge(bundle, &[(index_tree::bucket("demo"), b"[]".to_vec())]);
    let forged = Feed::from_bundle(&key(), 2, 200, forged);
    let result = client.refresh("demo", SYSTEM, NOW, |p| forged.fetch(p));
    assert!(matches!(
        result,
        Err(ClientError::Index(IndexError::Missing))
    ));
    assert_eq!(client.checkpoint().unwrap(), forged.checkpoint);
    assert!(matches!(
        client.cached("demo", SYSTEM, NOW),
        Err(ClientError::Index(IndexError::Missing))
    ));
    client
        .current("other", SYSTEM, NOW, |p| forged.fetch(p))
        .unwrap();
}
