//! Create an offline index in a fresh Bats test directory.
use ed25519_dalek::{Signer, SigningKey};
use mise_pkg_index::{Resolution, generate};
use std::fs;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let row: Resolution = serde_json::from_str(include_str!(
        "../../../tests/fixtures/jq-1.8.2/resolution.json"
    ))?;
    let bundle = generate(vec![row])?;
    let signing = SigningKey::from_bytes(&[7; 32]);
    let dir =
        std::path::PathBuf::from(std::env::var_os("BATS_TEST_TMPDIR").ok_or("run under Bats")?)
            .join("lookup fixtures");
    fs::create_dir(&dir)?;
    std::env::set_current_dir(dir)?;
    fs::create_dir("local index")?;
    fs::create_dir("local index/shards")?;
    fs::write("trusted key", signing.verifying_key().to_bytes())?;
    fs::write(
        "other key",
        SigningKey::from_bytes(&[8; 32]).verifying_key().to_bytes(),
    )?;
    for (digest, shard) in bundle.shards {
        fs::write(format!("local index/shards/{digest}"), shard)?;
    }
    fs::write("local index/manifest.json", &bundle.manifest)?;
    fs::write(
        "local index/manifest.sig",
        signing.sign(&bundle.manifest).to_bytes(),
    )?;
    // Sign malformed JSON too, so the CLI reaches the parser after verification.
    fs::write("malformed.json", b"{")?;
    fs::write("malformed.sig", signing.sign(b"{").to_bytes())?;
    Ok(())
}
