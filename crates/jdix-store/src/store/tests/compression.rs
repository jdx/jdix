use super::*;

#[test]
fn installs_a_signed_xz_archive() {
    let tmp = crate::temp::tempdir().unwrap();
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
    compressed_cache(signed, archive, "xz", "xz")
}

fn compressed_cache(signed: &[u8], archive: Vec<u8>, name: &str, extension: &str) -> Cache {
    let mut cache = Cache::new(signed, signed);
    let old_hash = nix_hash(&Sha256::digest(&cache.file).into());
    let new_hash = nix_hash(&Sha256::digest(&archive).into());
    cache.info = cache
        .info
        .replace("Compression: zstd", &format!("Compression: {name}"))
        .replace(".nar.zst", &format!(".nar.{extension}"))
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
    let tmp = crate::temp::tempdir().unwrap();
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
    let tmp = crate::temp::tempdir().unwrap();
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
    let tmp = crate::temp::tempdir().unwrap();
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

fn bzip2(bytes: &[u8]) -> Vec<u8> {
    let mut writer = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
    writer.write_all(bytes).unwrap();
    writer.finish().unwrap()
}

fn bzip2_cache(signed: &[u8], archive: Vec<u8>) -> Cache {
    compressed_cache(signed, archive, "bzip2", "bz2")
}

#[test]
fn installs_signed_bzip2_archives() {
    let tmp = crate::temp::tempdir().unwrap();
    let nar = tree("bin", "bin");
    let (head, tail) = nar.split_at(nar.len() / 2);
    // One stream, and several as from a parallel compressor.
    let streams = [bzip2(head), bzip2(b""), bzip2(tail)].concat();
    for (name, archive) in [("one", bzip2(&nar)), ("several", streams)] {
        let cache = bzip2_cache(&nar, archive);
        let installed = cache.install(&tmp.path().join(name)).unwrap();
        assert_eq!(installed[0].object.compression, Compression::Bzip2);
        assert_eq!(fs::read(installed[0].path.join("bin")).unwrap(), b"data");
    }
}

#[test]
fn damaged_or_extended_bzip2_is_rejected_even_when_transfer_fields_match() {
    let nar = tree("bin", "bin");
    let whole = bzip2(&nar);
    let flip = |at: usize| {
        let mut archive = whole.clone();
        archive[at] ^= 0x10;
        archive
    };
    let mut longer = nar.clone();
    longer.push(0);
    for (case, archive) in [
        ("cut", whole[..whole.len() - 1].to_vec()),
        ("half", whole[..whole.len() / 2].to_vec()),
        ("block checksum", flip(10)),
        ("stream checksum", flip(whole.len() - 3)),
        ("junk", [&whole[..], b"junk"].concat()),
        ("padding", [&whole[..], &[0; 512]].concat()),
        ("started stream", [&whole[..], b"BZ"].concat()),
        ("another stream", [&whole[..], &bzip2(b"x")].concat()),
        ("longer", bzip2(&longer)),
        ("shorter", bzip2(&nar[..nar.len() - 1])),
        ("other format", xz(&nar)),
    ] {
        let tmp = crate::temp::tempdir().unwrap();
        let store = tmp.path().join("store");
        let result = bzip2_cache(&nar, archive).install(&store);
        assert!(matches!(result, Err(Error::Store { .. })), "{case}");
        assert!(!store.join(NAME).exists(), "{case}");
    }
}

#[test]
fn compression_and_url_suffix_must_agree() {
    let nar = tree("bin", "bin");
    let mut cache = bzip2_cache(&nar, bzip2(&nar));
    cache.info = cache.info.replace(".nar.bz2", ".nar.xz");
    let tmp = crate::temp::tempdir().unwrap();
    assert!(matches!(
        cache.install(&tmp.path().join("store")),
        Err(Error::Metadata {
            reason: "invalid archive URL",
            ..
        })
    ));
}

#[test]
fn truncated_large_nar_is_streamed_and_never_published() {
    let tmp = crate::temp::tempdir().unwrap();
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
