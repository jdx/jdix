use ed25519_dalek::{Signer, SigningKey};
use mise_pkg_index::{Manifest, Resolution, generate};

const JQ: &str = include_str!("../../../tests/fixtures/jq-1.8.2/resolution.json");

#[test]
fn generated_jq_resolution_roundtrips_and_is_signed() {
    let resolution: Resolution = serde_json::from_str(JQ).expect("fixture parses");
    assert_eq!(resolution.tool, "jq");
    assert_eq!(resolution.version, "1.8.2");
    assert_eq!(resolution.system, "x86_64-linux");
    assert_eq!(resolution.attr, "jq");
    assert_eq!(resolution.output, "bin");

    let bundle = generate(vec![resolution.clone()]).expect("index generates");
    let signing_key = SigningKey::from_bytes(&[7; 32]);
    let signature = signing_key.sign(&bundle.manifest).to_bytes();
    let manifest = Manifest::verify(
        &bundle.manifest,
        &signature,
        &signing_key.verifying_key().to_bytes(),
    )
    .expect("manifest signature verifies");

    let digest = manifest
        .digest("jq", "x86_64-linux")
        .expect("jq shard is listed");
    assert_eq!(
        digest,
        "9869ed7de3f273fa5417ecbee95e47fcdff789ed70b2dcfdce1e1c0a33ce38d1"
    );
    let shard_bytes = bundle.shards.get(digest).expect("jq shard is present");
    let shard = manifest
        .open("jq", "x86_64-linux", shard_bytes)
        .expect("shard digest verifies");
    assert_eq!(shard.lookup("jq", "1.8.2", "bin"), Some(&resolution));

    assert_eq!(manifest.digest("jq", "aarch64-linux"), None);
    assert!(shard.lookup("jq", "1.8.3", "bin").is_none());
    assert!(shard.lookup("jq", "1.8.2", "out").is_none());
    assert!(shard.lookup("jq-wasm", "1.8.2", "bin").is_none());
}
