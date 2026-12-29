//! Exercise signed size boundaries without allocating large archives.
use base64::prelude::*;
use ed25519_dalek::{Signer, SigningKey};
use jdix_store::{Client, Error, Object, gc};

const GIB: u64 = 1 << 30;
const HASH: &str = "sha256:0000000000000000000000000000000000000000000000000000";

fn path(id: usize) -> String {
    format!("/nix/store/{id:032}-fixture")
}

fn resolve(sizes: &[&str], transfer: &str) -> Result<Vec<Object>, Error> {
    resolve_with(sizes, &format!("FileSize: {transfer}\n"))
}

fn resolve_with(sizes: &[&str], transfer: &str) -> Result<Vec<Object>, Error> {
    let key = SigningKey::from_bytes(&[19; 32]);
    let public = BASE64_STANDARD.encode(key.verifying_key().as_bytes());
    let client = Client::new(&format!("fixture:{public}"))?;
    let mut i = 0;
    client.resolve(&path(0), |name| {
        assert_eq!(name, format!("{i:032}.narinfo"));
        let root = path(i);
        let size = sizes[i];
        i += 1;
        let next = if i < sizes.len() { path(i) } else { String::new() };
        let fingerprint = format!("1;{root};{HASH};{size};{next}");
        let signature = BASE64_STANDARD.encode(key.sign(fingerprint.as_bytes()).to_bytes());
        let reference = next.trim_start_matches("/nix/store/");
        Ok(std::io::Cursor::new(format!(
            "StorePath: {root}\nNarSize: {size}\nNarHash: {HASH}\nReferences: {reference}\n\
             URL: nar/{}.nar.zst\nCompression: zstd\nFileHash: {HASH}\n{transfer}Sig: fixture:{signature}\n",
            &HASH[7..]
        )))
    })
}

#[test]
fn large_nars_count_in_full_for_resolution_and_gc() {
    let max = (4 * GIB).to_string();
    let objects = resolve(&[max.as_str(); 4], &GIB.to_string()).unwrap();
    assert_eq!(objects[0].nar_size, 4 * GIB);
    let entries: Vec<_> = objects
        .iter()
        .map(|object| gc::Entry {
            object,
            unreferenced_since: Some(0),
        })
        .collect();
    let inventory = gc::Inventory {
        complete: true,
        entries: &entries,
        roots: &[],
    };
    assert_eq!(
        gc::plan(&inventory, 1, 0).unwrap().candidate_nar_bytes,
        16 * GIB
    );
    assert!(matches!(
        resolve(&[&max, &max, &max, &max, "1"], "1"),
        Err(Error::Limit)
    ));
    assert!(matches!(
        resolve(&["1"; 17], &GIB.to_string()),
        Err(Error::Limit)
    ));
}

#[test]
fn transfers_without_a_size_are_not_estimated() {
    let max = (4 * GIB).to_string();
    let objects = resolve_with(&[max.as_str(); 4], "").unwrap();
    assert!(objects.iter().all(|object| object.file_size == 0));
    // The signed sizes still count.
    assert!(matches!(
        resolve_with(&[&max, &max, &max, &max, "1"], ""),
        Err(Error::Limit)
    ));
}

#[test]
fn size_fields_are_canonical_positive_and_independently_bounded() {
    for bad in ["0", "01", "+1", "-1", "18446744073709551616"] {
        assert!(matches!(resolve(&[bad], "1"), Err(Error::Metadata { .. })));
        assert!(matches!(resolve(&["1"], bad), Err(Error::Metadata { .. })));
    }
    assert!(matches!(
        resolve(&[&(4 * GIB + 1).to_string()], "1"),
        Err(Error::Metadata { .. })
    ));
    assert!(matches!(
        resolve(&["1"], &(GIB + 1).to_string()),
        Err(Error::Metadata { .. })
    ));
}

#[test]
fn the_signed_size_bounds_the_unsigned_transfer_size() {
    let transfer = |nar: u64, file: u64| resolve(&[&nar.to_string()], &file.to_string());
    // nixpkgs' rolldown and signal-desktop pnpm stores and its largest debug
    // output, as cache.nixos.org lists them. The stores hold compressed
    // files, so their archives hardly shrink.
    for (nar, file) in [
        (1_839_184_008, 1_832_990_951),
        (1_425_701_760, 1_419_793_317),
        (3_335_703_496, 3_213_970_213),
        // A NAR that doesn't compress at all transfers a little more.
        (4 * GIB, 4 * GIB + 200_000),
    ] {
        assert_eq!(transfer(nar, file).unwrap()[0].file_size, file);
    }
    // FileSize alone, which nothing signs, gets no more than 1 GiB.
    for (nar, file) in [
        (GIB / 2, GIB + 1),
        (2 * GIB, 2 * GIB + GIB / 32 + 1),
        (4 * GIB, 4 * GIB + GIB / 16 + 1),
    ] {
        assert!(matches!(
            transfer(nar, file),
            Err(Error::Metadata {
                reason: "invalid or excessive FileSize",
                ..
            })
        ));
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn registry_uses_the_same_signed_nar_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = gc::Registry::initialize(&tmp.path().join("store")).unwrap();
    let mut object = resolve(&[&(4 * GIB).to_string()], "1").unwrap().remove(0);
    drop(registry.lease(&object).unwrap());
    object.nar_size += 1;
    assert!(registry.lease(&object).is_err());
}
