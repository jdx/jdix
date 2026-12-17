use ed25519_dalek::{Signer, SigningKey};
use mise_pkg_index::feed::{Checkpoint, Error, Snapshot, encode_snapshot};

const MANIFEST: &[u8] = br#"{"format":"mise-pkg-index-v2","shards":[]}"#;

#[test]
fn channel_binds_both_locator_fields_and_the_manifest_key() {
    let key = SigningKey::from_bytes(&[1; 32]);
    let public = key.verifying_key().to_bytes();
    let bytes = encode_snapshot(2, 100, 200, MANIFEST).unwrap();
    let signature = key.sign(&bytes).to_bytes();
    let staged = Snapshot::verify(&bytes, &signature, &public, 100, None).unwrap();
    assert_eq!(staged.expires(), 200);
    let pointer = serde_json::to_vec(staged.checkpoint()).unwrap();
    let locator = Checkpoint::from_pointer(&pointer).unwrap();
    let verified = locator
        .verify_snapshot(&bytes, &signature, &public, 199, None)
        .unwrap();
    let saved: Checkpoint = verified.checkpoint().to_string().parse().unwrap();
    assert_eq!(saved, locator);
    assert_eq!(saved.sequence(), 2);
    let sig = key.sign(MANIFEST).to_bytes();
    verified.open_manifest(MANIFEST, &sig).unwrap();
    let other = SigningKey::from_bytes(&[2; 32]);
    assert!(
        verified
            .open_manifest(MANIFEST, &other.sign(MANIFEST).to_bytes())
            .is_err()
    );
    let changed = [MANIFEST, b" "].concat();
    assert!(
        verified
            .open_manifest(&changed, &key.sign(&changed).to_bytes())
            .is_err()
    );

    for (sequence, hash) in [(3, saved.snapshot_sha256().to_owned()), (2, "0".repeat(64))] {
        let pointer = serde_json::json!({"sequence": sequence, "snapshot_sha256": hash});
        let wrong = Checkpoint::from_pointer(&serde_json::to_vec(&pointer).unwrap()).unwrap();
        assert!(matches!(
            wrong.verify_snapshot(&bytes, &signature, &public, 100, Some(&saved)),
            Err(Error::Checkpoint)
        ));
    }
    assert!(
        locator
            .verify_snapshot(
                &bytes,
                &signature,
                &other.verifying_key().to_bytes(),
                100,
                None
            )
            .is_err()
    );
}

#[test]
fn reject_rewinds_and_equivocation_even_with_valid_signatures() {
    let key = SigningKey::from_bytes(&[1; 32]);
    let verify = |sequence, issued, now, previous: Option<&Checkpoint>| {
        let bytes = encode_snapshot(sequence, issued, 200, MANIFEST).unwrap();
        Snapshot::verify(
            &bytes,
            &key.sign(&bytes).to_bytes(),
            &key.verifying_key().to_bytes(),
            now,
            previous,
        )
    };
    let first = verify(2, 100, 100, None).unwrap();
    let old = Some(first.checkpoint());
    verify(2, 100, 199, old).unwrap();
    verify(3, 110, 110, old).unwrap();
    assert!(matches!(verify(1, 100, 100, old), Err(Error::Rollback)));
    assert!(matches!(verify(2, 101, 150, old), Err(Error::Rollback)));
    assert!(matches!(verify(3, 110, 109, old), Err(Error::Expired)));
    assert!(matches!(verify(3, 110, 200, old), Err(Error::Expired)));
}

#[test]
fn locators_are_bounded_canonical_path_components() {
    for hash in ["../".into(), "a".repeat(63), "A".repeat(64), "g".repeat(64)] {
        let pointer = serde_json::json!({"sequence": 1, "snapshot_sha256": hash});
        assert!(Checkpoint::from_pointer(&serde_json::to_vec(&pointer).unwrap()).is_err());
        assert!(format!("1:{hash}").parse::<Checkpoint>().is_err());
    }
    let hash = "a".repeat(64);
    for number in ["0", "+1", "01", "18446744073709551616"] {
        assert!(format!("{number}:{hash}").parse::<Checkpoint>().is_err());
    }
    let pointer = serde_json::json!({"sequence": 1, "snapshot_sha256": hash});
    let mut bytes = serde_json::to_vec(&pointer).unwrap();
    bytes.resize(257, b' ');
    assert!(Checkpoint::from_pointer(&bytes).is_err());
}
