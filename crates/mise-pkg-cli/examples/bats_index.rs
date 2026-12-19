//! Create an offline signed catalog in a fresh Bats test directory.
use ed25519_dalek::{Signer, SigningKey};
use mise_pkg_index::{InstallRecord, Resolution, feed::encode_snapshot, generate_install};
use std::fs;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let resolution: Resolution = serde_json::from_str(include_str!(
        "../../../tests/fixtures/jq-1.8.2/resolution.json"
    ))?;
    let bundle = generate_install(vec![InstallRecord {
        resolution,
        narinfo_sha256: "a5eb58bdb04e11ea5282252fa870c658e968b069d8ba739f8f12af201499f292".into(),
        max_prefix_bytes: 50,
    }])?;
    let snapshot = encode_snapshot(1, 100, 200, &bundle.root)?;
    let signing = SigningKey::from_bytes(&[7; 32]);
    let dir =
        std::path::PathBuf::from(std::env::var_os("BATS_TEST_TMPDIR").ok_or("run under Bats")?)
            .join("lookup fixtures");
    fs::create_dir(&dir)?;
    std::env::set_current_dir(dir)?;
    fs::create_dir("local index")?;
    fs::write("trusted key", signing.verifying_key().to_bytes())?;
    fs::write(
        "other key",
        SigningKey::from_bytes(&[8; 32]).verifying_key().to_bytes(),
    )?;
    for (kind, objects) in [("buckets", bundle.buckets), ("shards", bundle.shards)] {
        fs::create_dir(format!("local index/{kind}"))?;
        for (digest, bytes) in objects {
            fs::write(format!("local index/{kind}/{digest}"), bytes)?;
        }
    }
    fs::write("local index/root.json", &bundle.root)?;
    fs::write(
        "local index/snapshot.sig",
        signing.sign(&snapshot).to_bytes(),
    )?;
    fs::write("local index/snapshot.json", &snapshot)?;
    // Sign malformed JSON too, so the CLI reaches the parser after verification.
    fs::write("malformed.json", b"{")?;
    fs::write("malformed.sig", signing.sign(b"{").to_bytes())?;
    Ok(())
}
