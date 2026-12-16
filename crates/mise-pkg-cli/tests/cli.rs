use ed25519_dalek::{Signer, SigningKey};
use mise_pkg_index::{Resolution, generate};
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
    let bundle = generate(vec![row.clone()]).unwrap();
    let signing = SigningKey::from_bytes(&[7; 32]);
    let mut signature = signing.sign(&bundle.manifest).to_bytes();
    fs::write(&key, signing.verifying_key().to_bytes()).unwrap();
    fs::create_dir_all(index.join("shards")).unwrap();
    fs::write(index.join("manifest.json"), bundle.manifest).unwrap();
    fs::write(index.join("manifest.sig"), signature).unwrap();
    let (digest, bytes) = bundle.shards.into_iter().next().unwrap();
    let shard = index.join("shards").join(digest);
    fs::write(&shard, bytes).unwrap();

    let lookup = |version: &str| {
        cli()
            .args([
                "lookup",
                "jq",
                version,
                "--system",
                "x86_64-linux",
                "--output",
                "bin",
                "--index",
            ])
            .arg(&index)
            .arg("--key")
            .arg(&key)
            .output()
            .unwrap()
    };
    let out = lookup("1.8.2");
    assert!(out.status.success(), "{:?}", out);
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        row.store_path
    );
    assert!(!lookup("latest").status.success());
    fs::write(&shard, b"[]").unwrap();
    let bad_shard = lookup("1.8.2");
    assert!(!bad_shard.status.success() && bad_shard.stdout.is_empty());
    assert!(String::from_utf8_lossy(&bad_shard.stderr).contains("SHA-256 mismatch"));
    signature[0] ^= 1;
    fs::write(index.join("manifest.sig"), signature).unwrap();
    let bad_signature = lookup("1.8.2");
    assert!(!bad_signature.status.success() && bad_signature.stdout.is_empty());
    assert!(String::from_utf8_lossy(&bad_signature.stderr).contains("signature"));
}
