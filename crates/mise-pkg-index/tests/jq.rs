use mise_pkg_index::{Index, InstallRecord, Resolution, generate_install};

const JQ: &str = include_str!("../../../tests/fixtures/jq-1.8.2/resolution.json");

#[test]
fn generated_jq_resolution_roundtrips_through_the_tree() {
    let resolution: Resolution = serde_json::from_str(JQ).expect("fixture parses");
    assert_eq!(resolution.tool, "jq");
    assert_eq!(resolution.version, "1.8.2");
    assert_eq!(resolution.system, "x86_64-linux");
    assert_eq!(resolution.attr, "jq");
    assert_eq!(resolution.output, "bin");

    let record = InstallRecord {
        resolution: resolution.clone(),
        narinfo_sha256: "ab".repeat(32),
        max_prefix_bytes: 50,
    };
    let bundle = generate_install(vec![record]).expect("index generates");
    let index = Index::open(&bundle.root, &bundle.root_sha256()).expect("root opens");
    let hash = index.bucket_sha256("jq");
    let bucket = index
        .open_bucket("jq", &bundle.buckets[hash])
        .expect("bucket digest verifies");
    let digest = bucket
        .digest("jq", "x86_64-linux")
        .unwrap()
        .expect("jq shard is listed");
    let shard_bytes = bundle.shards.get(digest).expect("jq shard is present");
    let shard = bucket
        .open("jq", "x86_64-linux", shard_bytes)
        .expect("shard digest verifies");
    assert_eq!(shard.lookup("jq", "1.8.2", "bin"), Some(&resolution));

    assert_eq!(bucket.digest("jq", "aarch64-linux").unwrap(), None);
    assert!(shard.lookup("jq", "1.8.3", "bin").is_none());
    assert!(shard.lookup("jq", "1.8.2", "out").is_none());
    assert!(shard.lookup("jq-wasm", "1.8.2", "bin").is_none());
}
