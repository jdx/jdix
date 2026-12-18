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
fn xz_checks_the_signed_nar_size_not_the_transfer_size() {
    let nar = tree("bin", "bin");
    let mut cache = xz_cache(&nar, xz(&nar));
    cache.info = cache.info.replace(
        &format!("FileSize: {}\n", cache.file.len()),
        &format!("FileSize: {}\n", cache.file.len() + 1),
    );
    let tmp = tempfile::tempdir().unwrap();
    let installed = cache.install(&tmp.path().join("stale")).unwrap();
    assert_eq!(fs::read(installed[0].path.join("bin")).unwrap(), b"data");

    let store = tmp.path().join("store");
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

#[test]
fn truncated_large_nar_is_streamed_and_never_published() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let bytes = tree("bin", "bin");
    let mut cache = Cache::new(&bytes, &bytes);
    let hash = nix_hash(&Sha256::digest(&bytes).into());
    let size = crate::metadata::MAX_NAR_SIZE;
    let signature =
        SigningKey::from_bytes(&[7; 32]).sign(format!("1;{ROOT};{hash};{size};").as_bytes());
    let fields = cache.info.split_once("Sig:").unwrap().0.replace(
        &format!("NarSize: {}", bytes.len()),
        &format!("NarSize: {size}"),
    );
    cache.info = format!(
        "{fields}Sig: test:{}\n",
        BASE64_STANDARD.encode(signature.to_bytes())
    );
    // The tiny payload and both digests match. Only the signed length is wrong.
    let Error::Store { source, .. } = cache.install(&store).unwrap_err() else {
        panic!("expected a store error after verifying the metadata");
    };
    assert_eq!(source.to_string(), "size mismatch");
    assert_eq!(fs::read_dir(&store).unwrap().count(), 0);
}
