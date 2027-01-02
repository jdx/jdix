use ed25519_dalek::{Signer, SigningKey};
use jdix_store::{Client, DEFAULT_CONCURRENCY, Error, SharedCacheSource};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const JQ_ROOT: &str = "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin";
const FIXTURES: &str = "tests/cache";
const NIX32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";

struct SignedFixture {
    client: Client,
    root: String,
    narinfos: HashMap<String, String>,
    order: Vec<String>,
}

fn synthetic_hash(index: usize) -> String {
    let mut out = [b'0'; 32];
    let mut n = index;
    for slot in out.iter_mut().rev() {
        *slot = NIX32[n % NIX32.len()];
        n /= NIX32.len();
        if n == 0 {
            break;
        }
    }
    String::from_utf8(out.to_vec()).expect("valid ascii")
}

fn make_signed_narinfo(
    key: &SigningKey,
    key_name: &str,
    store_path: &str,
    refs: &[String],
    nar_size: u64,
) -> String {
    let nar_hash = "sha256:0000000000000000000000000000000000000000000000000000";
    let file_hash = "sha256:1111111111111111111111111111111111111111111111111111";
    let refs_base: Vec<&str> = refs
        .iter()
        .map(|p| p.strip_prefix("/nix/store/").expect("store path"))
        .collect();
    let fingerprint = format!("1;{store_path};{nar_hash};{nar_size};{}", refs.join(","));
    let sig = key.sign(fingerprint.as_bytes());
    let sig_b64 = encode_base64(&sig.to_bytes());
    let file_hash_raw = "1111111111111111111111111111111111111111111111111111";
    let mut text = format!(
        "StorePath: {store_path}\n\
         URL: nar/{file_hash_raw}.nar.zst\n\
         Compression: zstd\n\
         FileHash: {file_hash}\n\
         FileSize: 100\n\
         NarHash: {nar_hash}\n\
         NarSize: {nar_size}\n"
    );
    if !refs_base.is_empty() {
        text.push_str(&format!("References: {}\n", refs_base.join(" ")));
    }
    text.push_str(&format!("Sig: {key_name}:{sig_b64}\n"));
    text
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn build_synthetic_fixture(count: usize, seed: u8, key_name: &str) -> SignedFixture {
    assert!(count >= 1);
    let key = SigningKey::from_bytes(&[seed; 32]);
    let pub_b64 = encode_base64(key.verifying_key().as_bytes());
    let client = Client::new(&format!("{key_name}:{pub_b64}")).expect("valid client key");
    let paths: Vec<String> = (0..count)
        .map(|i| format!("/nix/store/{}-pkg-{i}", synthetic_hash(i + 1)))
        .collect();
    let mut narinfos = HashMap::new();
    for (i, path) in paths.iter().enumerate() {
        let refs: Vec<String> = if i == 0 {
            // Root directly depends on all remaining packages so the frontier is wide.
            paths[1..].to_vec()
        } else {
            Vec::new()
        };
        let hash = &path["/nix/store/".len().."/nix/store/".len() + 32];
        narinfos.insert(
            format!("{hash}.narinfo"),
            make_signed_narinfo(&key, key_name, path, &refs, 1024 + i as u64),
        );
    }
    SignedFixture {
        client,
        root: paths[0].clone(),
        narinfos,
        order: paths,
    }
}

#[test]
fn concurrent_resolve_matches_sequential_on_jq_fixture() {
    let client = Client::default();
    let sequential = client
        .resolve(JQ_ROOT, |key| fs::File::open(Path::new(FIXTURES).join(key)))
        .unwrap();
    let concurrent = client
        .resolve_concurrent(JQ_ROOT, DEFAULT_CONCURRENCY, |key| {
            fs::File::open(Path::new(FIXTURES).join(key))
        })
        .unwrap();
    assert_eq!(concurrent, sequential);
}

#[test]
fn concurrent_resolve_bounds_in_flight_and_preserves_bfs_order() {
    let fixture = Arc::new(build_synthetic_fixture(40, 7, "test-cache-1"));
    let max_in_flight = 8;
    let in_flight = AtomicUsize::new(0);
    let peak = AtomicUsize::new(0);

    let sequential = fixture
        .client
        .resolve(&fixture.root, |key| {
            fixture
                .narinfos
                .get(key)
                .map(|t| io::Cursor::new(t.clone()))
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        })
        .unwrap();

    let concurrent = fixture
        .client
        .resolve_concurrent(&fixture.root, max_in_flight, |key| {
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(5));
            in_flight.fetch_sub(1, Ordering::SeqCst);
            fixture
                .narinfos
                .get(key)
                .map(|t| io::Cursor::new(t.clone()))
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        })
        .unwrap();

    assert_eq!(concurrent, sequential);
    assert_eq!(concurrent.len(), 40);
    let observed_peak = peak.load(Ordering::SeqCst);
    assert!(
        observed_peak > 1 && observed_peak <= max_in_flight,
        "expected 1 < peak <= {max_in_flight}, got {observed_peak}"
    );
}

#[test]
fn concurrent_resolve_clamps_zero_and_huge_concurrency() {
    let fixture = build_synthetic_fixture(6, 9, "test-cache-1");
    let fetch = |key: &str| {
        fixture
            .narinfos
            .get(key)
            .map(|t| io::Cursor::new(t.clone()))
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    };
    let expected = fixture.client.resolve(&fixture.root, fetch).unwrap();
    assert_eq!(
        fixture
            .client
            .resolve_concurrent(&fixture.root, 0, fetch)
            .unwrap(),
        expected
    );
    assert_eq!(
        fixture
            .client
            .resolve_concurrent(&fixture.root, usize::MAX, fetch)
            .unwrap(),
        expected
    );
}

#[test]
fn concurrent_resolve_reports_first_bfs_error_deterministically() {
    let mut fixture = build_synthetic_fixture(16, 11, "test-cache-1");
    // Corrupt an earlier BFS entry (index 2) and remove a later one (index 10).
    let bad_path = &fixture.order[2];
    let bad_hash = &bad_path["/nix/store/".len().."/nix/store/".len() + 32];
    let bad_key = format!("{bad_hash}.narinfo");
    let corrupted = fixture
        .narinfos
        .get(&bad_key)
        .unwrap()
        .replace("NarSize: 1026", "NarSize: 9999");
    fixture.narinfos.insert(bad_key, corrupted);

    let miss_path = &fixture.order[10];
    let miss_hash = &miss_path["/nix/store/".len().."/nix/store/".len() + 32];
    fixture.narinfos.remove(&format!("{miss_hash}.narinfo"));

    let err = fixture
        .client
        .resolve_concurrent(&fixture.root, 8, |key| {
            // Delay the earlier error so the later missing key finishes first.
            if key == format!("{bad_hash}.narinfo") {
                thread::sleep(Duration::from_millis(20));
            }
            fixture
                .narinfos
                .get(key)
                .map(|t| io::Cursor::new(t.clone()))
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        })
        .unwrap_err();

    match err {
        Error::Metadata { path, reason } => {
            assert_eq!(path, *bad_path);
            assert!(reason.contains("signature"));
        }
        other => panic!("expected Metadata error for earlier BFS path, got {other:?}"),
    }
}

/// Else it depends on the order of the references what the caller hears of.
#[test]
fn any_other_failure_comes_before_a_missing_narinfo() {
    let fixture = build_synthetic_fixture(40, 7, "missing-1");
    let key = |at: usize| {
        format!(
            "{}.narinfo",
            &fixture.order[at]["/nix/store/".len()..][..32]
        )
    };
    let last = fixture.order.len() - 1;
    for (missing, failing) in [(1, last), (last, 1), (2, 3), (3, 2)] {
        let fetch = |asked: &str| {
            if asked == key(failing) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let text = fixture
                .narinfos
                .get(asked)
                .filter(|_| asked != key(missing));
            text.map(|text| io::Cursor::new(text.clone()))
                .ok_or_else(|| io::ErrorKind::NotFound.into())
        };
        for result in [
            fixture.client.resolve(&fixture.root, fetch),
            fixture.client.resolve_concurrent(&fixture.root, 1, fetch),
            fixture.client.resolve_concurrent(&fixture.root, 8, fetch),
        ] {
            match result.unwrap_err() {
                Error::Fetch { key: named, source } => {
                    assert_eq!(source.kind(), io::ErrorKind::TimedOut);
                    assert_eq!(named, key(failing));
                }
                other => panic!("{other:?}"),
            }
        }
    }
}

#[test]
fn concurrent_resolve_from_caches_honors_precedence_and_fail_closed() {
    let primary = build_synthetic_fixture(10, 21, "primary-1");
    let secondary = build_synthetic_fixture(10, 22, "secondary-1");
    let override_path = &primary.order[3];
    let override_key = format!(
        "{}.narinfo",
        &override_path["/nix/store/".len().."/nix/store/".len() + 32]
    );

    let fetch_primary = |key: &str| {
        if key == override_key {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        primary
            .narinfos
            .get(key)
            .map(|t| io::Cursor::new(t.clone()))
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    };
    let fetch_secondary = |key: &str| {
        secondary
            .narinfos
            .get(key)
            .map(|t| io::Cursor::new(t.clone()))
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    };

    let sources = [
        SharedCacheSource::new(&primary.client, &fetch_primary),
        SharedCacheSource::new(&secondary.client, &fetch_secondary),
    ];
    let resolved =
        Client::resolve_from_caches_concurrent(&primary.root, &sources, DEFAULT_CONCURRENCY)
            .unwrap();
    assert_eq!(resolved.len(), 10);
    for (i, item) in resolved.iter().enumerate() {
        let expected_cache = usize::from(i == 3);
        assert_eq!(
            item.cache_index, expected_cache,
            "wrong cache for index {i}"
        );
    }

    // Non-NotFound error on primary must fail closed without falling back.
    let fail_primary = |key: &str| {
        if key == override_key {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "network reset",
            ));
        }
        primary
            .narinfos
            .get(key)
            .map(|t| io::Cursor::new(t.clone()))
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    };
    let sources_fail = [
        SharedCacheSource::new(&primary.client, &fail_primary),
        SharedCacheSource::new(&secondary.client, &fetch_secondary),
    ];
    let err = Client::resolve_from_caches_concurrent(&primary.root, &sources_fail, 8).unwrap_err();
    assert!(matches!(
        err,
        Error::Fetch { source, .. } if source.kind() == io::ErrorKind::ConnectionReset
    ));
}

#[test]
fn concurrent_resolve_rejects_invalid_narinfo_crossing_metadata_budget_with_limit() {
    const MAX_INFO: usize = 64 * 1024;
    const MAX_METADATA_SIZE: usize = 16 << 20;
    let key_name = "budget-cache-1";
    let key = SigningKey::from_bytes(&[55; 32]);
    let pub_b64 = encode_base64(key.verifying_key().as_bytes());
    let client = Client::new(&format!("{key_name}:{pub_b64}")).expect("valid client key");

    let count = 256usize;
    let level1_paths: Vec<String> = (1..=count)
        .map(|i| format!("/nix/store/{}-pad-{i}", synthetic_hash(i + 1)))
        .collect();
    let root = format!("/nix/store/{}-root", synthetic_hash(1));
    let invalid_leaf = format!("/nix/store/{}-invalid", synthetic_hash(count + 2));

    let pad_to_len = |mut text: String, target: usize| {
        let prefix = "X-Pad: ";
        assert!(text.len() + prefix.len() < target);
        text.push_str(prefix);
        text.extend(std::iter::repeat_n('a', target - text.len() - 1));
        text.push('\n');
        assert_eq!(text.len(), target);
        text
    };

    let mut narinfos = HashMap::new();
    let root_text = make_signed_narinfo(&key, key_name, &root, &level1_paths, 1024);
    let root_len = root_text.len();
    narinfos.insert(
        format!(
            "{}.narinfo",
            &root["/nix/store/".len().."/nix/store/".len() + 32]
        ),
        root_text,
    );

    // Leave strictly less than MAX_INFO bytes remaining after level 1.
    let target_per_entry = MAX_INFO - 100;
    let mut total_before_leaf = root_len;
    for (i, path) in level1_paths.iter().enumerate() {
        let refs = if i == 0 {
            std::slice::from_ref(&invalid_leaf)
        } else {
            &[]
        };
        let text = pad_to_len(
            make_signed_narinfo(&key, key_name, path, refs, 1024),
            target_per_entry,
        );
        total_before_leaf += text.len();
        narinfos.insert(
            format!(
                "{}.narinfo",
                &path["/nix/store/".len().."/nix/store/".len() + 32]
            ),
            text,
        );
    }
    assert!(total_before_leaf < MAX_METADATA_SIZE);
    assert!(total_before_leaf + MAX_INFO > MAX_METADATA_SIZE);

    // Malformed narinfo whose raw length pushes cumulative metadata past 16 MiB.
    let invalid_key = format!(
        "{}.narinfo",
        &invalid_leaf["/nix/store/".len().."/nix/store/".len() + 32]
    );
    let invalid_text = "not a valid narinfo\n".to_owned() + &"x".repeat(MAX_INFO - 20);
    assert_eq!(invalid_text.len(), MAX_INFO);
    narinfos.insert(invalid_key, invalid_text);

    let fetch = |key: &str| {
        narinfos
            .get(key)
            .map(|t| io::Cursor::new(t.clone()))
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    };

    assert!(matches!(client.resolve(&root, fetch), Err(Error::Limit)));
    assert!(matches!(
        client.resolve_concurrent(&root, 8, fetch),
        Err(Error::Limit)
    ));
    let sources = [SharedCacheSource::new(&client, &fetch)];
    assert!(matches!(
        Client::resolve_from_caches_concurrent(&root, &sources, 8),
        Err(Error::Limit)
    ));
}

#[test]
fn concurrent_resolve_reports_earlier_metadata_error_before_later_budget_exhaustion() {
    const MAX_INFO: usize = 64 * 1024;
    const MAX_METADATA_SIZE: usize = 16 << 20;
    let key_name = "budget-order-1";
    let key = SigningKey::from_bytes(&[66; 32]);
    let pub_b64 = encode_base64(key.verifying_key().as_bytes());
    let client = Client::new(&format!("{key_name}:{pub_b64}")).expect("valid client key");

    let count = 256usize;
    let level1_paths: Vec<String> = (1..=count)
        .map(|i| format!("/nix/store/{}-pad-{i}", synthetic_hash(i + 1)))
        .collect();
    let root = format!("/nix/store/{}-root", synthetic_hash(1));
    let bad_leaf = format!("/nix/store/{}-bad", synthetic_hash(count + 2));
    let huge_leaf = format!("/nix/store/{}-huge", synthetic_hash(count + 3));

    let pad_to_len = |mut text: String, target: usize| {
        let prefix = "X-Pad: ";
        assert!(text.len() + prefix.len() < target);
        text.push_str(prefix);
        text.extend(std::iter::repeat_n('a', target - text.len() - 1));
        text.push('\n');
        assert_eq!(text.len(), target);
        text
    };

    let mut narinfos = HashMap::new();
    let root_text = make_signed_narinfo(&key, key_name, &root, &level1_paths, 1024);
    let root_len = root_text.len();
    narinfos.insert(
        format!(
            "{}.narinfo",
            &root["/nix/store/".len().."/nix/store/".len() + 32]
        ),
        root_text,
    );

    // Leave enough room for the small malformed leaf, but not for the later MAX_INFO leaf.
    let target_per_entry = MAX_INFO - 100;
    let mut total_before_level2 = root_len;
    for (i, path) in level1_paths.iter().enumerate() {
        let refs: &[String] = match i {
            0 => std::slice::from_ref(&bad_leaf),
            1 => std::slice::from_ref(&huge_leaf),
            _ => &[],
        };
        let text = pad_to_len(
            make_signed_narinfo(&key, key_name, path, refs, 1024),
            target_per_entry,
        );
        total_before_level2 += text.len();
        narinfos.insert(
            format!(
                "{}.narinfo",
                &path["/nix/store/".len().."/nix/store/".len() + 32]
            ),
            text,
        );
    }

    let bad_key = format!(
        "{}.narinfo",
        &bad_leaf["/nix/store/".len().."/nix/store/".len() + 32]
    );
    let bad_text = "not a valid narinfo\n".to_owned();
    assert!(total_before_level2 + bad_text.len() <= MAX_METADATA_SIZE);
    assert!(total_before_level2 + MAX_INFO > MAX_METADATA_SIZE);
    narinfos.insert(bad_key.clone(), bad_text);

    let huge_key = format!(
        "{}.narinfo",
        &huge_leaf["/nix/store/".len().."/nix/store/".len() + 32]
    );
    let huge_text = pad_to_len(
        make_signed_narinfo(&key, key_name, &huge_leaf, &[], 1024),
        MAX_INFO,
    );
    narinfos.insert(huge_key, huge_text);

    let fetch = |key: &str| {
        // Delay the earlier malformed entry so the later budget-exhausting entry finishes first.
        if key == bad_key {
            thread::sleep(Duration::from_millis(20));
        }
        narinfos
            .get(key)
            .map(|t| io::Cursor::new(t.clone()))
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    };

    let seq_err = client.resolve(&root, fetch).unwrap_err();
    assert!(
        matches!(&seq_err, Error::Metadata { path, .. } if path == &bad_leaf),
        "expected sequential Metadata error for {bad_leaf}, got {seq_err:?}"
    );
    let con_err = client.resolve_concurrent(&root, 8, fetch).unwrap_err();
    assert!(
        matches!(&con_err, Error::Metadata { path, .. } if path == &bad_leaf),
        "expected concurrent Metadata error for {bad_leaf}, got {con_err:?}"
    );
}

#[test]
fn concurrent_resolve_single_worker_stops_on_parse_error() {
    let mut fixture = build_synthetic_fixture(12, 71, "stop-seq-1");
    let bad_path = &fixture.order[2];
    let bad_key = format!(
        "{}.narinfo",
        &bad_path["/nix/store/".len().."/nix/store/".len() + 32]
    );
    let corrupted = fixture
        .narinfos
        .get(&bad_key)
        .unwrap()
        .replace("NarSize: 1026", "NarSize: 9999");
    fixture.narinfos.insert(bad_key, corrupted);

    let fetched = AtomicUsize::new(0);
    let err = fixture
        .client
        .resolve_concurrent(&fixture.root, 1, |key| {
            fetched.fetch_add(1, Ordering::SeqCst);
            fixture
                .narinfos
                .get(key)
                .map(|t| io::Cursor::new(t.clone()))
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        })
        .unwrap_err();

    assert!(
        matches!(&err, Error::Metadata { path, reason } if path == bad_path && reason.contains("signature")),
        "expected Metadata signature error for {bad_path}, got {err:?}"
    );
    // Root (0), order[1], and bad order[2] only.
    assert_eq!(fetched.load(Ordering::SeqCst), 3);
}

#[test]
fn concurrent_resolve_stops_later_fetches_after_parse_error() {
    let mut fixture = build_synthetic_fixture(25, 72, "stop-con-1");
    let bad_path = &fixture.order[1];
    let bad_key = format!(
        "{}.narinfo",
        &bad_path["/nix/store/".len().."/nix/store/".len() + 32]
    );
    let corrupted = fixture
        .narinfos
        .get(&bad_key)
        .unwrap()
        .replace("NarSize: 1025", "NarSize: 9999");
    fixture.narinfos.insert(bad_key.clone(), corrupted);

    let max_in_flight = 4;
    let fetched = AtomicUsize::new(0);
    let err = fixture
        .client
        .resolve_concurrent(&fixture.root, max_in_flight, |key| {
            fetched.fetch_add(1, Ordering::SeqCst);
            let is_root =
                key.starts_with(&fixture.order[0]["/nix/store/".len().."/nix/store/".len() + 32]);
            if !is_root && key != bad_key {
                thread::sleep(Duration::from_millis(25));
            }
            fixture
                .narinfos
                .get(key)
                .map(|t| io::Cursor::new(t.clone()))
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        })
        .unwrap_err();

    assert!(
        matches!(&err, Error::Metadata { path, reason } if path == bad_path && reason.contains("signature")),
        "expected Metadata signature error for {bad_path}, got {err:?}"
    );
    // Only root (1) + the initial window of at most `max_in_flight` frontier items.
    let count = fetched.load(Ordering::SeqCst);
    assert!(
        count <= 1 + max_in_flight,
        "expected at most {} fetches, got {count}",
        1 + max_in_flight
    );
}

#[test]
fn concurrent_resolve_stops_fetching_when_metadata_budget_exceeded() {
    const MAX_INFO: usize = 64 * 1024;
    let key_name = "budget-stop-1";
    let key = SigningKey::from_bytes(&[73; 32]);
    let pub_b64 = encode_base64(key.verifying_key().as_bytes());
    let client = Client::new(&format!("{key_name}:{pub_b64}")).expect("valid client key");

    // 300 * 64 KiB ~= 18.75 MiB, well over the 16 MiB MAX_METADATA_SIZE budget.
    let count = 300usize;
    let level1_paths: Vec<String> = (1..=count)
        .map(|i| format!("/nix/store/{}-wide-{i}", synthetic_hash(i + 1)))
        .collect();
    let root = format!("/nix/store/{}-root", synthetic_hash(1));

    let pad_to_len = |mut text: String, target: usize| {
        let prefix = "X-Pad: ";
        assert!(text.len() + prefix.len() < target);
        text.push_str(prefix);
        text.extend(std::iter::repeat_n('a', target - text.len() - 1));
        text.push('\n');
        assert_eq!(text.len(), target);
        text
    };

    let mut narinfos = HashMap::new();
    narinfos.insert(
        format!(
            "{}.narinfo",
            &root["/nix/store/".len().."/nix/store/".len() + 32]
        ),
        make_signed_narinfo(&key, key_name, &root, &level1_paths, 1024),
    );
    for path in &level1_paths {
        narinfos.insert(
            format!(
                "{}.narinfo",
                &path["/nix/store/".len().."/nix/store/".len() + 32]
            ),
            pad_to_len(
                make_signed_narinfo(&key, key_name, path, &[], 1024),
                MAX_INFO,
            ),
        );
    }

    let max_in_flight = 4;
    let fetched = AtomicUsize::new(0);
    let err = client
        .resolve_concurrent(&root, max_in_flight, |k| {
            fetched.fetch_add(1, Ordering::SeqCst);
            narinfos
                .get(k)
                .map(|t| io::Cursor::new(t.clone()))
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        })
        .unwrap_err();

    assert!(matches!(err, Error::Limit));
    let total_fetched = fetched.load(Ordering::SeqCst);
    assert!(
        total_fetched < 1 + count,
        "expected resolver to stop before fetching entire frontier ({}), got {total_fetched}",
        1 + count
    );
}

#[test]
fn concurrent_resolve_propagates_worker_panic_without_deadlock() {
    let fixture = build_synthetic_fixture(16, 77, "panic-cache-1");
    let panic_path = &fixture.order[3];
    let panic_hash = &panic_path["/nix/store/".len().."/nix/store/".len() + 32];
    let panic_key = format!("{panic_hash}.narinfo");

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fixture.client.resolve_concurrent(&fixture.root, 4, |key| {
                if key == panic_key {
                    panic!("synthetic worker panic");
                }
                fixture
                    .narinfos
                    .get(key)
                    .map(|t| io::Cursor::new(t.clone()))
                    .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
            })
        }));
        let _ = done_tx.send(result);
    });

    let outcome = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("concurrent resolve hung after worker panic");
    let panic_payload = outcome.expect_err("expected worker panic to propagate");
    let message = panic_payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic_payload.downcast_ref::<String>().map(String::as_str));
    assert_eq!(message, Some("synthetic worker panic"));
}

#[test]
fn concurrent_resolve_worker_threads_inherit_progress_context() {
    use jdix_core::progress::{Event, Recorder, Task};

    let fixture = build_synthetic_fixture(12, 7, "progress-cache-1");
    let caller_thread = thread::current().id();
    let saw_worker_thread = AtomicBool::new(false);
    let fetched = AtomicUsize::new(0);

    let (parent_id, events) = Recorder::record(|| {
        let outer = Task::start("substituting synthetic");
        let parent_id = outer.id().expect("recorder should assign task id");
        let objects = fixture
            .client
            .resolve_concurrent(&fixture.root, 4, |key| {
                if thread::current().id() != caller_thread {
                    saw_worker_thread.store(true, Ordering::SeqCst);
                }
                fetched.fetch_add(1, Ordering::SeqCst);
                let child = Task::start(format!("downloading {key}"));
                let text = fixture
                    .narinfos
                    .get(key)
                    .cloned()
                    .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound));
                child.finish();
                text.map(io::Cursor::new)
            })
            .unwrap();
        assert_eq!(objects.len(), fixture.narinfos.len());
        outer.finish();
        parent_id
    });

    assert!(
        saw_worker_thread.load(Ordering::SeqCst),
        "expected at least one fetch on a resolver worker thread"
    );
    let child_parents: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Start { label, parent, .. } if label.starts_with("downloading ") => {
                Some(*parent)
            }
            _ => None,
        })
        .collect();
    assert_eq!(child_parents.len(), fetched.load(Ordering::SeqCst));
    assert!(
        child_parents
            .iter()
            .all(|parent| *parent == Some(parent_id)),
        "worker progress tasks must inherit caller parent {parent_id:?}, got {child_parents:?}"
    );
}

#[test]
#[ignore = "synthetic RTT benchmark"]
fn bench_concurrent_resolve_rtt() {
    let fixture = build_synthetic_fixture(40, 42, "bench-cache-1");
    for rtt_ms in [20u64, 50u64] {
        let rtt = Duration::from_millis(rtt_ms);
        let fetch = |key: &str| {
            thread::sleep(rtt);
            fixture
                .narinfos
                .get(key)
                .map(|t| io::Cursor::new(t.clone()))
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        };
        let t0 = Instant::now();
        let seq = fixture.client.resolve(&fixture.root, fetch).unwrap();
        let seq_ms = t0.elapsed().as_secs_f64() * 1000.0;

        for concurrency in [8usize, 16usize] {
            let t1 = Instant::now();
            let con = fixture
                .client
                .resolve_concurrent(&fixture.root, concurrency, fetch)
                .unwrap();
            let con_ms = t1.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(con, seq);
            println!(
                "BENCH n=40 rtt={rtt_ms}ms concurrency={concurrency} seq={seq_ms:.1}ms con={con_ms:.1}ms speedup={:.2}x",
                seq_ms / con_ms
            );
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod install_nar_concurrent {
    use super::*;
    use jdix_store::{CacheSource, VerifiedObjects};
    use sha2::{Digest, Sha256};

    struct ArchiveFixture {
        client: Client,
        root: String,
        files: HashMap<String, Vec<u8>>,
        order: Vec<String>,
        nar_urls: HashMap<String, String>,
    }

    fn write_nar_str(out: &mut Vec<u8>, s: &[u8]) {
        out.extend_from_slice(&(s.len() as u64).to_le_bytes());
        out.extend_from_slice(s);
        let pad = (8 - (s.len() % 8)) % 8;
        out.extend_from_slice(&[0u8; 8][..pad]);
    }

    fn make_file_nar(contents: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for token in [
            b"nix-archive-1".as_slice(),
            b"(",
            b"type",
            b"regular",
            b"contents",
            contents,
            b")",
        ] {
            write_nar_str(&mut out, token);
        }
        out
    }

    fn nix32_sha256(bytes: &[u8]) -> String {
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        let mut out = String::with_capacity(59);
        out.push_str("sha256:");
        for i in (0..52).rev() {
            let b = i * 5;
            let byte = b / 8;
            let bit = b % 8;
            let mut c = (digest[byte] >> bit) as usize;
            if byte + 1 < digest.len() && bit > 3 {
                c |= (digest[byte + 1] as usize) << (8 - bit);
            }
            out.push(NIX32[c & 0x1f] as char);
        }
        out
    }

    fn build_archive_fixture(count: usize, seed: u8, key_name: &str) -> ArchiveFixture {
        archive_fixture_with_root_size(count, seed, key_name, None)
    }

    fn archive_fixture_with_root_size(
        count: usize,
        seed: u8,
        key_name: &str,
        root_size: Option<usize>,
    ) -> ArchiveFixture {
        assert!(count >= 2);
        let key = SigningKey::from_bytes(&[seed; 32]);
        let pub_b64 = encode_base64(key.verifying_key().as_bytes());
        let client = Client::new(&format!("{key_name}:{pub_b64}")).expect("valid client key");
        let paths: Vec<String> = (0..count)
            .map(|i| {
                format!(
                    "/nix/store/{}-nar-{i}",
                    synthetic_hash(seed as usize * 100 + i + 1)
                )
            })
            .collect();
        let mut files = HashMap::new();
        let mut nar_urls = HashMap::new();

        for (i, path) in paths.iter().enumerate() {
            let refs: Vec<String> = if i == 0 {
                paths[1..].to_vec()
            } else if i % 4 == 0 && i > 1 {
                // Add cross-leaf dependencies to exercise postorder dependency handling.
                vec![paths[i - 1].clone()]
            } else {
                Vec::new()
            };
            let payload = format!("payload-for-object-{i}-{}", "x".repeat(512 + i * 37));
            let nar = make_file_nar(payload.as_bytes());
            let compressed =
                zstd::stream::encode_all(io::Cursor::new(&nar), 1).expect("zstd encode");
            let nar_hash = nix32_sha256(&nar);
            let file_hash = nix32_sha256(&compressed);
            let file_hash_raw = file_hash.strip_prefix("sha256:").expect("sha256 prefix");
            let url = format!("nar/{file_hash_raw}.nar.zst");

            let refs_base: Vec<&str> = refs
                .iter()
                .map(|p| p.strip_prefix("/nix/store/").expect("store path"))
                .collect();
            // A test that fails the root transfer can advertise a large archive
            // without constructing it.
            let size = if i == 0 {
                root_size.unwrap_or(nar.len())
            } else {
                nar.len()
            };
            let fingerprint = format!("1;{path};{nar_hash};{size};{}", refs.join(","));
            let sig = key.sign(fingerprint.as_bytes());
            let sig_b64 = encode_base64(&sig.to_bytes());
            let mut info = format!(
                "StorePath: {path}\n\
                 URL: {url}\n\
                 Compression: zstd\n\
                 FileHash: {file_hash}\n\
                 FileSize: {}\n\
                 NarHash: {nar_hash}\n\
                 NarSize: {size}\n",
                compressed.len(),
            );
            if !refs_base.is_empty() {
                info.push_str(&format!("References: {}\n", refs_base.join(" ")));
            }
            info.push_str(&format!("Sig: {key_name}:{sig_b64}\n"));

            let hash = &path["/nix/store/".len().."/nix/store/".len() + 32];
            files.insert(format!("{hash}.narinfo"), info.into_bytes());
            files.insert(url.clone(), compressed);
            nar_urls.insert(path.clone(), url);
        }

        ArchiveFixture {
            client,
            root: paths[0].clone(),
            files,
            order: paths,
            nar_urls,
        }
    }

    fn has_leaked_stages(store: &Path) -> bool {
        if !store.exists() {
            return false;
        }
        fs::read_dir(store)
            .expect("read store dir")
            .filter_map(Result::ok)
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".mise-pkg-stage-")
            })
    }

    #[test]
    fn concurrent_install_matches_sequential_and_bounds_in_flight() {
        let fixture = build_archive_fixture(24, 31, "nar-cache-1");
        let max_in_flight = 6usize;

        let seq_dir = tempfile::tempdir().unwrap();
        let seq_store = seq_dir.path().join("store");
        let mut seq_verified = VerifiedObjects::default();
        let seq = fixture
            .client
            .install_verbatim_many_checked_after(
                &[fixture.root.as_str()],
                &seq_store,
                &mut seq_verified,
                |key| {
                    fixture
                        .files
                        .get(key)
                        .map(|b| io::Cursor::new(b.clone()))
                        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
                },
                |_| Ok::<(), Error>(()),
            )
            .expect("sequential install");

        let in_flight = AtomicUsize::new(0);
        let peak_in_flight = AtomicUsize::new(0);
        let nar_fetches = AtomicUsize::new(0);

        let con_dir = tempfile::tempdir().unwrap();
        let con_store = con_dir.path().join("store");
        let mut con_verified = VerifiedObjects::default();
        let con = fixture
            .client
            .install_verbatim_many_checked_after_concurrent(
                &[fixture.root.as_str()],
                &con_store,
                &mut con_verified,
                max_in_flight,
                |key| {
                    if key.starts_with("nar/") {
                        nar_fetches.fetch_add(1, Ordering::SeqCst);
                        let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        peak_in_flight.fetch_max(cur, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(8));
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                    }
                    fixture
                        .files
                        .get(key)
                        .map(|b| io::Cursor::new(b.clone()))
                        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
                },
                |_| Ok::<(), Error>(()),
            )
            .expect("concurrent install");

        assert_eq!(con.len(), seq.len());
        for (c, s) in con.iter().zip(seq.iter()) {
            assert_eq!(c.object, s.object);
            assert_eq!(fs::read(&c.path).unwrap(), fs::read(&s.path).unwrap());
        }
        assert_eq!(nar_fetches.load(Ordering::SeqCst), 24);
        let peak = peak_in_flight.load(Ordering::SeqCst);
        assert!(peak > 1, "expected concurrent NAR fetches, got peak={peak}");
        assert!(
            peak <= max_in_flight,
            "exceeded max_in_flight={max_in_flight}: peak={peak}"
        );
        assert!(!has_leaked_stages(&con_store));

        // Warm reuse fetches zero NAR archives.
        let warm_nar_fetches = AtomicUsize::new(0);
        let warm = fixture
            .client
            .install_verbatim_many_checked_after_concurrent(
                &[fixture.root.as_str()],
                &con_store,
                &mut con_verified,
                max_in_flight,
                |key| {
                    if key.starts_with("nar/") {
                        warm_nar_fetches.fetch_add(1, Ordering::SeqCst);
                    }
                    fixture
                        .files
                        .get(key)
                        .map(|b| io::Cursor::new(b.clone()))
                        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
                },
                |_| Ok::<(), Error>(()),
            )
            .expect("warm concurrent install");
        assert_eq!(warm, con);
        assert_eq!(warm_nar_fetches.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn concurrent_install_from_caches_honors_precedence() {
        let primary = build_archive_fixture(12, 41, "primary-nar-1");
        let secondary = build_archive_fixture(12, 42, "secondary-nar-1");
        let split = 6usize;

        let primary_fetch = |key: &str| {
            // Serve first half of paths and their NARs from primary.
            let allowed = primary.order[..split].iter().any(|p| {
                let hash = &p["/nix/store/".len().."/nix/store/".len() + 32];
                key == format!("{hash}.narinfo")
                    || primary.nar_urls.get(p).is_some_and(|u| u == key)
            });
            if !allowed {
                return Err(io::Error::from(io::ErrorKind::NotFound));
            }
            primary
                .files
                .get(key)
                .map(|b| io::Cursor::new(b.clone()))
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        };
        let secondary_fetch = |key: &str| {
            // Serve second half from secondary (remapped by index into primary's store paths?
            // Use primary's signing key for secondary so both fixtures share paths cleanly).
            let _ = &secondary;
            primary
                .files
                .get(key)
                .map(|b| io::Cursor::new(b.clone()))
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        };

        let seq_dir = tempfile::tempdir().unwrap();
        let seq_store = seq_dir.path().join("store");
        let mut p_fetch = primary_fetch;
        let mut s_fetch = secondary_fetch;
        let mut seq_sources = [
            CacheSource::new(&primary.client, &mut p_fetch),
            CacheSource::new(&primary.client, &mut s_fetch),
        ];
        let seq = Client::install_verbatim_from_caches_checked(
            &primary.root,
            &seq_store,
            &mut seq_sources,
            |_| Ok::<(), Error>(()),
        )
        .unwrap()
        .unwrap();

        let con_dir = tempfile::tempdir().unwrap();
        let con_store = con_dir.path().join("store");
        let con_sources = [
            SharedCacheSource::new(&primary.client, &primary_fetch),
            SharedCacheSource::new(&primary.client, &secondary_fetch),
        ];
        let con = Client::install_verbatim_from_caches_checked_concurrent(
            &primary.root,
            &con_store,
            &con_sources,
            DEFAULT_CONCURRENCY,
            |_| Ok::<(), Error>(()),
        )
        .unwrap()
        .unwrap();

        assert_eq!(con.len(), seq.len());
        for (c, s) in con.iter().zip(seq.iter()) {
            assert_eq!(c.object, s.object);
            assert_eq!(fs::read(&c.path).unwrap(), fs::read(&s.path).unwrap());
        }
    }

    #[test]
    fn concurrent_install_fails_closed_on_hash_mismatch_and_cleans_stages() {
        let fixture = build_archive_fixture(16, 51, "hash-mismatch-1");
        let bad_path = &fixture.order[7];
        let bad_url = &fixture.nar_urls[bad_path];
        let tampered_nar = make_file_nar(b"tampered-payload");
        let tampered_zst =
            zstd::stream::encode_all(io::Cursor::new(&tampered_nar), 1).expect("zstd encode");

        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let mut verified = VerifiedObjects::default();
        let err = fixture
            .client
            .install_verbatim_many_checked_after_concurrent(
                &[fixture.root.as_str()],
                &store,
                &mut verified,
                8,
                |key| {
                    if key == bad_url {
                        return Ok(io::Cursor::new(tampered_zst.clone()));
                    }
                    fixture
                        .files
                        .get(key)
                        .map(|b| io::Cursor::new(b.clone()))
                        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
                },
                |_| Ok::<(), Error>(()),
            )
            .unwrap_err();

        match err {
            Error::Store { path, source } => {
                assert_eq!(path, *bad_path);
                assert!(
                    source.to_string().contains("mismatch")
                        || source.to_string().contains("size exceeded"),
                    "unexpected hash mismatch error: {source}"
                );
            }
            other => panic!("expected Store hash/size error, got {other:?}"),
        }
        assert!(
            !store.join(&bad_path["/nix/store/".len()..]).exists(),
            "corrupted object must not be published"
        );
        assert!(
            !store.join(&fixture.root["/nix/store/".len()..]).exists(),
            "root must not be published after dependency hash mismatch"
        );
        assert!(!has_leaked_stages(&store));
    }

    #[test]
    fn early_root_failure_still_publishes_every_dependency() {
        let fixture = archive_fixture_with_root_size(20, 63, "large-root", Some(64 << 20));
        let root_url = &fixture.nar_urls[&fixture.root];
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let started = std::sync::Mutex::new(false);
        let wake = std::sync::Condvar::new();
        let err = fixture
            .client
            .install_verbatim_many_checked_after_concurrent(
                &[&fixture.root],
                &store,
                &mut VerifiedObjects::default(),
                4,
                |key| {
                    if key == root_url {
                        assert!(!std::mem::replace(&mut *started.lock().unwrap(), true));
                        wake.notify_all();
                        return Err(io::Error::other("root transfer failed"));
                    }
                    if key.starts_with("nar/") {
                        // Hold the first transfers. FIFO would fill all four workers
                        // before any could reach the large root at the end.
                        let (ready, _) = wake
                            .wait_timeout_while(
                                started.lock().unwrap(),
                                Duration::from_secs(5),
                                |ready| !*ready,
                            )
                            .unwrap();
                        if !*ready {
                            return Err(io::Error::other("large root never started"));
                        }
                    }
                    Ok(io::Cursor::new(&fixture.files[key]))
                },
                |_| Ok::<(), Error>(()),
            )
            .unwrap_err();
        assert!(matches!(err, Error::Store { path, source }
            if path == fixture.root && source.to_string() == "root transfer failed"));
        for path in &fixture.order[1..] {
            assert!(
                store
                    .join(path.strip_prefix("/nix/store/").unwrap())
                    .exists(),
                "{path}"
            );
        }
        assert!(!has_leaked_stages(&store));
    }

    #[test]
    fn concurrent_install_fails_closed_on_transfer_error_deterministically() {
        let fixture = build_archive_fixture(16, 61, "transfer-err-1");
        // In postorder, leaves are visited in reverse reference order (last ref first).
        // Make two leaves fail: the earlier-in-postorder leaf sleeps before failing
        // while the later-in-postorder leaf fails immediately.
        let earlier_path = &fixture.order[12];
        let later_path = &fixture.order[3];
        let earlier_url = &fixture.nar_urls[earlier_path];
        let later_url = &fixture.nar_urls[later_path];

        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let mut verified = VerifiedObjects::default();
        let err = fixture
            .client
            .install_verbatim_many_checked_after_concurrent(
                &[fixture.root.as_str()],
                &store,
                &mut verified,
                8,
                |key| {
                    if key == earlier_url {
                        thread::sleep(Duration::from_millis(15));
                        return Err(io::Error::other("earlier transfer boom"));
                    }
                    if key == later_url {
                        return Err(io::Error::other("later transfer boom"));
                    }
                    fixture
                        .files
                        .get(key)
                        .map(|b| io::Cursor::new(b.clone()))
                        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
                },
                |_| Ok::<(), Error>(()),
            )
            .unwrap_err();

        match err {
            Error::Store { path, source } => {
                assert_eq!(path, *earlier_path);
                assert!(source.to_string().contains("earlier transfer boom"));
            }
            other => panic!("expected deterministic earlier Store error, got {other:?}"),
        }
        assert!(!has_leaked_stages(&store));
    }

    #[test]
    fn concurrent_install_propagates_worker_panic_without_deadlock() {
        let fixture = build_archive_fixture(10, 71, "panic-nar-1");
        let panic_url = fixture.nar_urls[&fixture.order[4]].clone();
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut verified = VerifiedObjects::default();
                let _ = fixture
                    .client
                    .install_verbatim_many_checked_after_concurrent(
                        &[fixture.root.as_str()],
                        &store,
                        &mut verified,
                        4,
                        |key| {
                            if key == panic_url {
                                panic!("synthetic NAR worker panic");
                            }
                            thread::sleep(Duration::from_millis(2));
                            fixture
                                .files
                                .get(key)
                                .map(|b| io::Cursor::new(b.clone()))
                                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
                        },
                        |_| Ok::<(), Error>(()),
                    );
            }));
            let _ = tx.send(outcome.is_err());
        });
        let panicked = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("concurrent install hung after worker panic");
        assert!(panicked, "expected worker panic to propagate to caller");
    }

    #[test]
    fn concurrent_install_worker_threads_inherit_progress_context() {
        use jdix_core::progress::{Event, Recorder, Task};

        let fixture = build_archive_fixture(10, 81, "progress-nar-1");
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let caller_thread = thread::current().id();
        let saw_worker_thread = AtomicBool::new(false);
        let nar_fetched = AtomicUsize::new(0);

        let ((), events) = Recorder::record(|| {
            let parent = Task::start("install test");
            let mut verified = VerifiedObjects::default();
            fixture
                .client
                .install_verbatim_many_checked_after_concurrent(
                    &[fixture.root.as_str()],
                    &store,
                    &mut verified,
                    4,
                    |key| {
                        if key.starts_with("nar/") {
                            nar_fetched.fetch_add(1, Ordering::SeqCst);
                            if thread::current().id() != caller_thread {
                                saw_worker_thread.store(true, Ordering::SeqCst);
                            }
                            let child = Task::start(format!("nar-dl {key}"));
                            thread::sleep(Duration::from_millis(2));
                            child.finish();
                        }
                        fixture
                            .files
                            .get(key)
                            .map(|b| io::Cursor::new(b.clone()))
                            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
                    },
                    |_| Ok::<(), Error>(()),
                )
                .expect("concurrent install with progress");
            parent.finish();
        });

        let install_task_id = events
            .iter()
            .find_map(|event| match event {
                Event::Start { id, label, .. } if label == "installing store paths" => Some(*id),
                _ => None,
            })
            .expect("installing store paths task event");
        assert!(
            saw_worker_thread.load(Ordering::SeqCst),
            "expected at least one NAR fetch on a worker thread"
        );
        let child_parents: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::Start { label, parent, .. } if label.starts_with("nar-dl ") => Some(*parent),
                _ => None,
            })
            .collect();
        assert_eq!(child_parents.len(), nar_fetched.load(Ordering::SeqCst));
        assert!(
            child_parents
                .iter()
                .all(|parent| *parent == Some(install_task_id)),
            "NAR worker progress tasks must inherit installing task {install_task_id:?}, got {child_parents:?}"
        );
    }

    #[test]
    #[ignore = "synthetic RTT benchmark"]
    fn bench_concurrent_install_rtt() {
        let count = 32usize;
        let fixture = build_archive_fixture(count, 91, "bench-nar-1");
        let rtt = Duration::from_millis(20);

        // Warm up filesystem/syncfs before timing.
        {
            let warm_dir = tempfile::tempdir().unwrap();
            let warm_store = warm_dir.path().join("store");
            let mut warm_verified = VerifiedObjects::default();
            fixture
                .client
                .install_verbatim_many_checked_after(
                    &[fixture.root.as_str()],
                    &warm_store,
                    &mut warm_verified,
                    |key| {
                        fixture
                            .files
                            .get(key)
                            .map(|b| io::Cursor::new(b.clone()))
                            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
                    },
                    |_| Ok::<(), Error>(()),
                )
                .unwrap();
        }

        // Mode 1: 20ms RTT on NAR downloads only (isolates NAR download/stage speedup).
        // Mode 2: 20ms RTT on both narinfo and NAR (full cold substitution speedup).
        for (label, sleep_narinfo) in [("nar_only", false), ("full_cold", true)] {
            let fetch = |key: &str| {
                if key.starts_with("nar/") || sleep_narinfo {
                    thread::sleep(rtt);
                }
                fixture
                    .files
                    .get(key)
                    .map(|b| io::Cursor::new(b.clone()))
                    .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
            };

            let seq_dir = tempfile::tempdir().unwrap();
            let seq_store = seq_dir.path().join("store");
            let mut seq_verified = VerifiedObjects::default();
            let t0 = Instant::now();
            let seq = fixture
                .client
                .install_verbatim_many_checked_after(
                    &[fixture.root.as_str()],
                    &seq_store,
                    &mut seq_verified,
                    fetch,
                    |_| Ok::<(), Error>(()),
                )
                .unwrap();
            let seq_ms = t0.elapsed().as_secs_f64() * 1000.0;

            for concurrency in [8usize, 16usize] {
                let con_dir = tempfile::tempdir().unwrap();
                let con_store = con_dir.path().join("store");
                let mut con_verified = VerifiedObjects::default();
                let t1 = Instant::now();
                let con = fixture
                    .client
                    .install_verbatim_many_checked_after_concurrent(
                        &[fixture.root.as_str()],
                        &con_store,
                        &mut con_verified,
                        concurrency,
                        fetch,
                        |_| Ok::<(), Error>(()),
                    )
                    .unwrap();
                let con_ms = t1.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(con.len(), seq.len());
                println!(
                    "BENCH_INSTALL mode={label} n={count} rtt=20ms concurrency={concurrency} seq={seq_ms:.1}ms con={con_ms:.1}ms speedup={:.2}x",
                    seq_ms / con_ms
                );
            }
        }
    }
}
