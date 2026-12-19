use ed25519_dalek::{Signer, SigningKey};
use mise_pkg_index::{InstallRecord, Resolution, feed::encode_snapshot, generate_install};
use std::fs;
use std::process::Command;

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mise-pkg"))
}

#[test]
fn usage_matches_checked_in_spec() {
    let out = cli().arg("usage").output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        include_str!("../../../mise-pkg.usage.kdl"),
        "run mise run render"
    );
}

#[test]
fn completions_and_version() {
    let out = cli().args(["completion", "bash"]).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8(out.stdout).unwrap().contains("mise-pkg"));
    let version = cli().arg("--version").output().unwrap();
    assert!(version.status.success());
    assert!(
        String::from_utf8(version.stdout)
            .unwrap()
            .contains(env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn lookup_requires_an_authentic_exact_match() {
    let tmp = tempfile::tempdir().unwrap();
    let index = tmp.path().join("index");
    let key = tmp.path().join("trusted.pub");
    let row: Resolution = serde_json::from_str(include_str!(
        "../../../tests/fixtures/jq-1.8.2/resolution.json"
    ))
    .unwrap();
    let bundle = generate_install(vec![InstallRecord {
        resolution: row.clone(),
        narinfo_sha256: "ab".repeat(32),
        max_prefix_bytes: 50,
    }])
    .unwrap();
    let snapshot = encode_snapshot(1, 100, 200, &bundle.root).unwrap();
    let signing = SigningKey::from_bytes(&[7; 32]);
    let mut signature = signing.sign(&snapshot).to_bytes();
    fs::write(&key, signing.verifying_key().to_bytes()).unwrap();
    for (kind, objects) in [("buckets", &bundle.buckets), ("shards", &bundle.shards)] {
        fs::create_dir_all(index.join(kind)).unwrap();
        for (digest, bytes) in objects {
            fs::write(index.join(kind).join(digest), bytes).unwrap();
        }
    }
    fs::write(index.join("root.json"), &bundle.root).unwrap();
    fs::write(index.join("snapshot.json"), &snapshot).unwrap();
    fs::write(index.join("snapshot.sig"), signature).unwrap();
    let shard = index
        .join("shards")
        .join(bundle.shards.keys().next().unwrap());

    let lookup = |version: &str, now: &str| {
        cli()
            .args([
                "lookup",
                "jq",
                version,
                "--system",
                "x86_64-linux",
                "--output",
                "bin",
                "--now",
                now,
                "--index",
            ])
            .arg(&index)
            .arg("--key")
            .arg(&key)
            .output()
            .unwrap()
    };
    let out = lookup("1.8.2", "150");
    assert!(out.status.success(), "{:?}", out);
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        row.store_path
    );
    assert!(!lookup("latest", "150").status.success());
    let expired = lookup("1.8.2", "200");
    assert!(!expired.status.success() && expired.stdout.is_empty());
    assert!(String::from_utf8_lossy(&expired.stderr).contains("validity window"));
    fs::write(&shard, b"[]").unwrap();
    let bad_shard = lookup("1.8.2", "150");
    assert!(!bad_shard.status.success() && bad_shard.stdout.is_empty());
    assert!(String::from_utf8_lossy(&bad_shard.stderr).contains("SHA-256 mismatch"));
    signature[0] ^= 1;
    fs::write(index.join("snapshot.sig"), signature).unwrap();
    let bad_signature = lookup("1.8.2", "150");
    assert!(!bad_signature.status.success() && bad_signature.stdout.is_empty());
    assert!(String::from_utf8_lossy(&bad_signature.stderr).contains("signature"));
}
