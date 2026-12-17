use super::*;

#[test]
fn installs_a_signed_xz_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let nar = tree("bin", "bin");
    let cache = xz_cache(&nar, xz(&nar));
    let installed = cache.install(&store).unwrap();
    assert_eq!(installed[0].object.compression, Compression::Xz);
    assert_eq!(fs::read(installed[0].path.join("bin")).unwrap(), b"data");
}

fn xz(bytes: &[u8]) -> Vec<u8> {
    use lzma_rust2::{XzOptions, XzWriter};
    let mut writer = XzWriter::new(Vec::new(), XzOptions::with_preset(0)).unwrap();
    writer.write_all(bytes).unwrap();
    writer.finish().unwrap()
}

fn xz_cache(signed: &[u8], archive: Vec<u8>) -> Cache {
    let mut cache = Cache::new(signed, signed);
    let old_hash = nix_hash(&Sha256::digest(&cache.file).into());
    let new_hash = nix_hash(&Sha256::digest(&archive).into());
    cache.info = cache
        .info
        .replace("Compression: zstd", "Compression: xz")
        .replace(".nar.zst", ".nar.xz")
        .replace(
            &format!("FileSize: {}\n", cache.file.len()),
            &format!("FileSize: {}\n", archive.len()),
        )
        .replace(
            &format!("FileHash: {old_hash}"),
            &format!("FileHash: {new_hash}"),
        );
    cache.file = archive;
    cache
}

#[test]
fn truncated_xz_is_rejected_even_when_transfer_fields_match() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let nar = tree("bin", "bin");
    let mut compressed = xz(&nar);
    compressed.truncate(compressed.len() - 3);
    let cache = xz_cache(&nar, compressed);
    assert!(matches!(cache.install(&store), Err(Error::Store { .. })));
    assert!(!store.join(NAME).exists());
}

#[test]
fn xz_checks_transfer_size_and_signed_nar_size() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let nar = tree("bin", "bin");
    let mut cache = xz_cache(&nar, xz(&nar));
    cache.info = cache.info.replace(
        &format!("FileSize: {}\n", cache.file.len()),
        &format!("FileSize: {}\n", cache.file.len() + 1),
    );
    assert!(
        cache
            .install(&store)
            .unwrap_err()
            .to_string()
            .contains("size mismatch")
    );

    let mut expanded = nar.clone();
    expanded.push(0);
    let cache = xz_cache(&nar, xz(&expanded));
    assert!(
        cache
            .install(&store)
            .unwrap_err()
            .to_string()
            .contains("size exceeded")
    );
    assert!(!store.join(NAME).exists());
}

#[test]
fn xz_does_not_request_the_body_before_verifying_the_signature() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let nar = tree("bin", "bin");
    let mut cache = xz_cache(&nar, xz(&nar));
    cache.info = cache.info.replace(
        &format!("NarSize: {}\n", nar.len()),
        &format!("NarSize: {}\n", nar.len() + 1),
    );
    let result = cache.client.install(ROOT, &store, |key| {
        assert!(key.ends_with(".narinfo"), "unexpected request for {key}");
        Ok(cache.fetch(key))
    });
    assert!(matches!(
        result,
        Err(Error::Metadata {
            reason: "no valid trusted signature",
            ..
        })
    ));
    assert!(!store.exists());
}
