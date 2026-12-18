//! Exercise signed size boundaries without allocating large archives.
use base64::prelude::*;
use ed25519_dalek::{Signer, SigningKey};
use mise_pkg_store::{Client, Error, Object, gc};

const GIB: u64 = 1 << 30;
const HASH: &str = "sha256:0000000000000000000000000000000000000000000000000000";

fn path(id: usize) -> String {
    format!("/nix/store/{id:032}-fixture")
}

fn resolve(sizes: &[&str], transfer: &str) -> Result<Vec<Object>, Error> {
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
             URL: nar/{}.nar.zst\nCompression: zstd\nFileHash: {HASH}\nFileSize: {transfer}\nSig: fixture:{signature}\n",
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
