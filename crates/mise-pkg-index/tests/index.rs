use mise_pkg_index::{
    Bundle, Error, Flake, Index, InstallRecord, Resolution, SHARD_LIMIT, check_resolutions,
    generate_install, generate_install_with_preference,
    tree::{self, BUCKET_LIMIT, BUCKETS, ROOT_LIMIT},
};
use sha2::{Digest, Sha256};

const SYSTEM: &str = "aarch64-linux";

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn row(version: &str, output: &str) -> Resolution {
    Resolution {
        tool: "demo".into(),
        system: SYSTEM.into(),
        attr: "pkgs.demo".into(),
        version: version.into(),
        output: output.into(),
        flake: Flake::Github {
            owner: "example".into(),
            repo: "packages".into(),
            rev: "a".repeat(40),
        },
        store_path: format!("/nix/store/{}-demo-{output}", "0".repeat(32)),
    }
}

fn record(resolution: Resolution) -> InstallRecord {
    InstallRecord {
        resolution,
        narinfo_sha256: "ab".repeat(32),
        max_prefix_bytes: 48,
    }
}

fn root(version: &str) -> InstallRecord {
    record(row(version, "bin"))
}

fn tool(name: &str, version: &str) -> InstallRecord {
    let mut record = root(version);
    record.resolution.tool = name.into();
    record.resolution.attr = format!("pkgs.{name}");
    record
}

fn index(bundle: &Bundle) -> Index {
    Index::open(&bundle.root, &bundle.root_sha256()).unwrap()
}

// Encode a canonical root by hand so tests can sign arbitrary bucket digests.
fn root_bytes(buckets: &[String]) -> Vec<u8> {
    format!(
        r#"{{"format":"mise-pkg-index-v3","buckets":{}}}"#,
        serde_json::to_string(buckets).unwrap()
    )
    .into_bytes()
}

#[test]
fn generation_is_independent_of_input_and_provider_order() {
    let mut other = root("edge");
    other.resolution.system = "x86_64-linux".into();
    let mut rows = vec![
        other,
        root("edge"),
        root("2024.01"),
        record(row("edge", "dev")),
    ];
    let bundle = generate_install(rows.clone()).unwrap();
    rows.reverse();
    assert_eq!(generate_install(rows).unwrap(), bundle);
    assert_eq!(bundle.shards.len(), 2);
    // Every root lists all buckets. Empty buckets share one object.
    assert_eq!(index(&bundle).buckets().len(), BUCKETS);
    assert_eq!(bundle.buckets.len(), 2);
    assert!(bundle.root.len() < ROOT_LIMIT);

    let shard = bundle.shard("demo", SYSTEM).unwrap();
    let attr = "pkgs.demo";
    assert_eq!(shard.versions(attr).count(), 2);
    for order in [["edge", "2024.01"], ["2024.01", "edge"]] {
        assert_eq!(
            shard.select(attr, order, &["bin"]).unwrap()[0].version,
            order[0]
        );
        let both = shard.select(attr, order, &["dev", "bin"]).unwrap();
        assert_eq!(both, [&row("edge", "dev"), &row("edge", "bin")]);
    }
    assert!(shard.select(attr, ["2024.01"], &["dev"]).is_none());
    assert!(shard.select(attr, ["edge"], &[]).is_none());
}

#[test]
fn unchanged_buckets_keep_their_digest() {
    let before = generate_install(vec![tool("demo", "1"), tool("other", "1")]).unwrap();
    let after = generate_install(vec![tool("demo", "2"), tool("other", "1")]).unwrap();
    let (before, after) = (index(&before), index(&after));
    let changed: Vec<_> = (0..BUCKETS)
        .filter(|&i| before.buckets()[i] != after.buckets()[i])
        .collect();
    assert_eq!(changed, [tree::bucket("demo")]);
    assert_eq!(before.bucket_sha256("other"), after.bucket_sha256("other"));
}

#[test]
fn reject_ambiguous_or_unpinned_rows() {
    let bin = row("edge", "bin");
    let mut dev = row("edge", "dev");
    let Flake::Github { rev, .. } = &mut dev.flake;
    *rev = "b".repeat(40);
    assert!(check_resolutions([&bin, &dev]).is_err());
    assert!(generate_install(vec![record(bin.clone()), record(dev)]).is_err());
    assert!(check_resolutions([&bin, &bin]).is_err());
    let mut nested = bin.clone();
    nested.store_path.push_str("/bin");
    assert!(check_resolutions([&nested]).is_err());
    let mut unpinned = bin.clone();
    let Flake::Github { rev, .. } = &mut unpinned.flake;
    *rev = "main".into();
    assert!(check_resolutions([&unpinned]).is_err());
    check_resolutions([&bin, &row("edge", "dev")]).unwrap();
}

#[test]
fn roots_are_digest_checked_bounded_and_canonical_before_use() {
    let bundle = generate_install(vec![root("edge")]).unwrap();
    let hash = bundle.root_sha256();
    assert!(matches!(
        Index::open(&bundle.root, &"0".repeat(64)),
        Err(Error::Digest)
    ));
    // A stale root from another publication fails against the signed digest.
    let stale = generate_install(vec![root("older")]).unwrap();
    assert!(matches!(
        Index::open(&stale.root, &hash),
        Err(Error::Digest)
    ));
    let mut oversized = bundle.root.clone();
    oversized.resize(ROOT_LIMIT + 1, b' ');
    assert!(matches!(
        Index::open(&oversized, &sha(&oversized)),
        Err(Error::TooLarge)
    ));
    let buckets = index(&bundle).buckets().to_vec();
    let mut spaced = bundle.root.clone();
    spaced.push(b'\n');
    let short = root_bytes(&buckets[1..]);
    let future = String::from_utf8(bundle.root.clone())
        .unwrap()
        .replace("index-v3", "index-v9")
        .into_bytes();
    let mut upper = buckets.clone();
    upper[0] = upper[0].to_uppercase();
    for bytes in [spaced, short, future, root_bytes(&upper), b"{".to_vec()] {
        assert!(matches!(
            Index::open(&bytes, &sha(&bytes)),
            Err(Error::Root)
        ));
    }
    assert_eq!(root_bytes(&buckets), bundle.root);
}

#[test]
fn buckets_prove_membership_only_for_their_own_tools() {
    let bundle = generate_install(vec![tool("demo", "1"), tool("other", "1")]).unwrap();
    let index = index(&bundle);
    let demo = &bundle.buckets[index.bucket_sha256("demo")];
    let other = &bundle.buckets[index.bucket_sha256("other")];
    assert_ne!(tree::bucket("demo"), tree::bucket("other"));

    // A swapped bucket fails its digest.
    assert!(matches!(
        index.open_bucket("demo", other),
        Err(Error::Digest)
    ));
    let bucket = index.open_bucket("demo", demo).unwrap();
    assert!(bucket.digest("demo", SYSTEM).unwrap().is_some());
    // A verified bucket proves absence for its tools only.
    assert_eq!(bucket.digest("demo", "x86_64-linux").unwrap(), None);
    assert!(matches!(bucket.digest("other", SYSTEM), Err(Error::Bucket)));
    let absent = (0..)
        .map(|i| format!("absent-{i}"))
        .find(|name| tree::bucket(name) == tree::bucket("demo"))
        .unwrap();
    assert_eq!(bucket.digest(&absent, SYSTEM).unwrap(), None);
    assert!(matches!(
        bucket.open(&absent, SYSTEM, b"[]"),
        Err(Error::Missing)
    ));

    // A signed root that swaps two buckets, or a bucket that lists a tool from
    // another bucket, cannot open even though every digest matches.
    let mut swapped = index.buckets().to_vec();
    swapped.swap(tree::bucket("demo"), tree::bucket("other"));
    let forged = root_bytes(&swapped);
    let forged = Index::open(&forged, &sha(&forged)).unwrap();
    assert!(matches!(
        forged.open_bucket("demo", other),
        Err(Error::Bucket)
    ));
    assert!(matches!(
        forged.open_bucket("other", demo),
        Err(Error::Bucket)
    ));

    let mut entries: Vec<serde_json::Value> = serde_json::from_slice(demo).unwrap();
    let foreign: Vec<serde_json::Value> = serde_json::from_slice(other).unwrap();
    entries.extend(foreign);
    for list in [
        entries.clone(),
        vec![entries[0].clone(), entries[0].clone()],
    ] {
        let bytes = serde_json::to_vec(&list).unwrap();
        let mut buckets = index.buckets().to_vec();
        buckets[tree::bucket("demo")] = sha(&bytes);
        let forged = root_bytes(&buckets);
        let forged = Index::open(&forged, &sha(&forged)).unwrap();
        assert!(matches!(
            forged.open_bucket("demo", &bytes),
            Err(Error::Bucket)
        ));
    }

    let mut oversized = demo.clone();
    oversized.resize(BUCKET_LIMIT + 1, b' ');
    let mut buckets = index.buckets().to_vec();
    buckets[tree::bucket("demo")] = sha(&oversized);
    let forged = root_bytes(&buckets);
    let forged = Index::open(&forged, &sha(&forged)).unwrap();
    assert!(matches!(
        forged.open_bucket("demo", &oversized),
        Err(Error::TooLarge)
    ));
}

#[test]
fn shards_are_digest_checked_and_bounded_before_parsing() {
    let bundle = generate_install(vec![root("edge")]).unwrap();
    let index = index(&bundle);
    let bucket = index
        .open_bucket("demo", &bundle.buckets[index.bucket_sha256("demo")])
        .unwrap();
    assert!(matches!(
        bucket.open("demo", SYSTEM, b"invalid"),
        Err(Error::Digest)
    ));
    assert!(matches!(
        bucket.open("demo", "x86_64-linux", b"[]"),
        Err(Error::Missing)
    ));

    let oversized = vec![b' '; SHARD_LIMIT + 1];
    let entry = serde_json::json!([{"tool": "demo", "system": SYSTEM, "sha256": sha(&oversized)}]);
    let bytes = serde_json::to_vec(&entry).unwrap();
    let mut buckets = index.buckets().to_vec();
    buckets[tree::bucket("demo")] = sha(&bytes);
    let forged = root_bytes(&buckets);
    let forged = Index::open(&forged, &sha(&forged)).unwrap();
    let bucket = forged.open_bucket("demo", &bytes).unwrap();
    assert!(matches!(
        bucket.open("demo", SYSTEM, &oversized),
        Err(Error::TooLarge)
    ));
}

#[test]
fn installer_requires_pins_and_uses_provider_order() {
    let bundle = generate_install(vec![root("edge"), root("2024.01")]).unwrap();
    assert_eq!(
        generate_install(vec![root("2024.01"), root("edge")]).unwrap(),
        bundle
    );
    let shard = bundle.shard("demo", SYSTEM).unwrap();
    assert_eq!(shard.preferred_install(), None);
    let singleton = generate_install(vec![root("edge")]).unwrap();
    let singleton = singleton.shard("demo", SYSTEM).unwrap();
    assert_eq!(singleton.preferred_install(), Some(&root("edge")));
    for order in [["edge", "2024.01"], ["2024.01", "edge"]] {
        assert_eq!(
            shard.select_install("pkgs.demo", order, "bin"),
            Some(&root(order[0]))
        );
    }
    assert!(shard.select_install("pkgs.demo", ["edge"], "dev").is_none());

    let mut invalid = root("edge");
    invalid.max_prefix_bytes = invalid.resolution.store_path.len() - 1;
    assert!(generate_install(vec![invalid]).is_err());
    let mut invalid = root("edge");
    invalid.narinfo_sha256 = "ab".repeat(31);
    assert!(generate_install(vec![invalid]).is_err());
}

#[test]
fn a_signed_preference_selects_one_opaque_record() {
    let preferred = root("lts/edge");
    let historical = root("2024.01");
    let mut other_system = root("lts/edge");
    other_system.resolution.system = "x86_64-linux".into();
    let records = vec![preferred.clone(), other_system, historical.clone()];
    let mark_preferred = |record: &InstallRecord| record == &preferred;
    let plain = generate_install(records.clone()).unwrap();
    let signed_preference =
        generate_install_with_preference(records.clone(), mark_preferred).unwrap();
    assert_eq!(
        signed_preference,
        generate_install_with_preference(records.into_iter().rev().collect(), mark_preferred)
            .unwrap()
    );

    let digest = |bundle: &Bundle, system: &str| {
        let index = index(bundle);
        let bucket = index
            .open_bucket("demo", &bundle.buckets[index.bucket_sha256("demo")])
            .unwrap();
        bucket.digest("demo", system).unwrap().unwrap().to_owned()
    };
    assert_eq!(
        digest(&plain, "x86_64-linux"),
        digest(&signed_preference, "x86_64-linux")
    );
    assert_ne!(digest(&plain, SYSTEM), digest(&signed_preference, SYSTEM));
    let shard = signed_preference.shard("demo", SYSTEM).unwrap();
    assert_eq!(shard.preferred_install(), Some(&preferred));
    assert_eq!(
        shard.select_install("pkgs.demo", ["2024.01", "lts/edge"], "bin"),
        Some(&historical)
    );
}

#[test]
fn reject_invalid_signed_preferences() {
    let records = vec![root("2024.01"), root("lts/edge")];
    assert!(matches!(
        generate_install_with_preference(records.clone(), |_| true),
        Err(Error::InvalidShard { .. })
    ));

    let open = |rows: serde_json::Value| {
        let bytes = serde_json::to_vec(&rows).unwrap();
        let entry = serde_json::json!([{"tool": "demo", "system": SYSTEM, "sha256": sha(&bytes)}]);
        let bucket = serde_json::to_vec(&entry).unwrap();
        let empty = sha(b"[]");
        let mut buckets = vec![empty; BUCKETS];
        buckets[tree::bucket("demo")] = sha(&bucket);
        let root = root_bytes(&buckets);
        Index::open(&root, &sha(&root))
            .unwrap()
            .open_bucket("demo", &bucket)
            .unwrap()
            .open("demo", SYSTEM, &bytes)
    };
    assert!(open(serde_json::json!([{"preferred": records[0]}])).is_ok());
    assert!(matches!(
        open(serde_json::json!([
            {"preferred": records[0]},
            {"preferred": records[1]}
        ])),
        Err(Error::InvalidShard { .. })
    ));
    assert!(matches!(
        open(serde_json::json!([
            {"preferred": records[0], "unexpected": true}
        ])),
        Err(Error::Json(_))
    ));
    assert!(matches!(
        open(serde_json::json!([records[0].resolution])),
        Err(Error::Json(_))
    ));
}
