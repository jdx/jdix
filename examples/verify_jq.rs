//! Offline installation probe for the pinned x86_64-linux test closure.
//! Run inside an isolated test environment with a private, short output prefix.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use jdix_lib::nix::{Client, install};
    use std::fs::{self, File};
    use std::os::unix::fs::DirBuilderExt;
    use std::path::PathBuf;

    let [cache, store, prefix]: [PathBuf; 3] = std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "usage: verify_jq CACHE STORE PREFIX")?;
    let record: serde_json::Value =
        serde_json::from_str(include_str!("../tests/fixtures/jq-1.8.2/resolution.json"))?;
    let root = record["store_path"].as_str().ok_or("missing jq output")?;
    let client = Client::default();
    // Reuse the same reservation on retry. install validates its identity,
    // permissions and emptiness before accessing the cache.
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&prefix)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    let report = install(&client, root, &store, &prefix, |key| {
        File::open(cache.join(key))
    })?;
    assert_eq!(report.objects.len(), 7);
    let cached = client.install(root, &store, |key| {
        assert!(key.ends_with(".narinfo"), "warm install fetched {key}");
        File::open(cache.join(key))
    })?;
    assert_eq!(cached.len(), report.objects.len());
    eprintln!(
        "{} verified objects, {} ELF files changed",
        report.objects.len(),
        report.elf_files_changed
    );
    let output = report
        .objects
        .iter()
        .find(|o| o.source.store_path == root)
        .ok_or("missing relocated jq")?;
    println!("{}", output.path.join("bin/jq").display());
    Ok(())
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("The jq fixture targets x86_64-linux");
}
