use super::{ErrorKind, LargeSource, entry, pack, pin};

fn source() -> Vec<u8> {
    let mut nar = pack(&[b"nix-archive-1", b"(", b"type", b"directory"]);
    nar.extend(entry(b"alias", b"symlink"));
    nar.extend(pack(&[b"target", b"dev", b")", b")"]));
    nar.extend(entry(b"dev", b"directory"));
    for (key, target) in [
        ("escape", "../secret"),
        ("internal", "value"),
        ("return", "../dev/value"),
    ] {
        nar.extend(entry(key.as_bytes(), b"symlink"));
        nar.extend(pack(&[b"target", target.as_bytes(), b")", b")"]));
    }
    nar.extend(entry(b"value", b"regular"));
    nar.extend(pack(&[
        b"executable",
        b"",
        b"contents",
        b"ok",
        b")",
        b")",
        b")",
        b")",
    ]));
    nar.extend(entry(b"secret", b"regular"));
    nar.extend(pack(&[b"contents", b"restricted", b")", b")", b")"]));
    nar
}

#[test]
fn links_must_stay_inside_the_copy_at_every_hop() {
    let nar = source();
    let original = LargeSource::verify(&nar, &pin(&nar)).unwrap();
    assert_eq!(original.file("dev/escape").unwrap(), b"restricted");
    let mut remaining = 4096;
    let directory = original
        .copied_directory_metered("dev", &mut remaining, |_| Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(directory.file("internal").unwrap(), b"ok");
    assert_eq!(
        directory.file("value").unwrap().as_ptr(),
        original.file("dev/value").unwrap().as_ptr()
    );
    assert_eq!(
        directory.named_path_metered("", "dev", |_| Ok(())).unwrap(),
        original.copied_path("dev").unwrap()
    );
    assert_eq!(
        directory.copied_path("value").unwrap(),
        original.copied_path("dev/value").unwrap()
    );
    for path in ["escape", "return", "../secret", "secret", "/etc/passwd"] {
        assert!(directory.file(path).is_err(), "{path}");
    }
    for path in ["", "alias", "secret"] {
        assert!(
            original
                .copied_directory_metered(path, &mut remaining, |_| Ok(()))
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn directory_copies_share_the_index_allowance_and_charge_for_rehashing() {
    let nar = source();
    let original = LargeSource::verify(&nar, &pin(&nar)).unwrap();
    let mut remaining = 4096;
    let mut charged = 0;
    let directory = original
        .copied_directory_metered("dev", &mut remaining, |n| {
            charged += n;
            Ok(())
        })
        .unwrap()
        .unwrap();
    assert!(charged >= directory.nar_size() + 4096 - remaining);
    let mut budget = 2 * (4096 - remaining) - 1;
    original
        .copied_directory_metered("dev", &mut budget, |_| Ok(()))
        .unwrap()
        .unwrap();
    let err = original
        .copied_directory_metered("dev", &mut budget, |_| Ok(()))
        .err()
        .unwrap();
    assert_eq!(err.kind(), ErrorKind::QuotaExceeded);
    let err = original
        .copied_directory_metered(
            "dev",
            &mut remaining,
            |_| Err(ErrorKind::Interrupted.into()),
        )
        .err()
        .unwrap();
    assert_eq!(err.kind(), ErrorKind::Interrupted);
}

#[test]
fn filtered_views_match_the_filtered_copy_and_refuse_directory_copies() {
    let nar = source();
    let original = LargeSource::verify(&nar, &pin(&nar)).unwrap();
    let keep = |path: &[u8]| !path.ends_with(b"secret") && !path.ends_with(b"escape");
    let (copied, filtered) = original
        .filtered_path("", "filtered", |path, _, _| Ok(keep(path)))
        .unwrap();
    let digest: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(&filtered).into();
    let mut remaining = 4096;
    let view = original
        .filtered_directory_metered("", digest, filtered.len(), keep, &mut remaining, |_| Ok(()))
        .unwrap()
        .unwrap();
    // The root has the copy's identity; files keep their own bytes.
    assert_eq!(view.nar_hash(), pin(&filtered));
    assert_eq!(
        view.named_path_metered("", "filtered", |_| Ok(())).unwrap(),
        copied
    );
    assert_eq!(view.file("dev/return").unwrap(), b"ok");
    assert_eq!(
        view.copied_path("dev/value").unwrap(),
        original.copied_path("dev/value").unwrap()
    );
    for path in ["secret", "dev/escape"] {
        assert_eq!(view.file(path).unwrap_err().kind(), ErrorKind::NotFound);
    }
    // The original subdirectory node still lists dev/escape.
    assert!(view.copied_path("dev").is_err());
    assert!(
        view.copied_nar_metered("dev", |_| Ok(()))
            .unwrap_err()
            .kind()
            != ErrorKind::NotFound
    );
    assert!(view.copied_nar_metered("", |_| Ok(())).is_err());
    let mut remaining = 4096;
    assert!(
        view.copied_directory_metered("dev", &mut remaining, |_| Ok(()))
            .is_err()
    );
    // Not a directory.
    let mut remaining = 4096;
    assert!(
        original
            .filtered_directory_metered(
                "dev/value",
                digest,
                1,
                |_| true,
                &mut remaining,
                |_| Ok(())
            )
            .unwrap()
            .is_none()
    );
}

#[test]
fn filtered_views_charge_for_entries_they_skip() {
    let nar = mise_pkg_store::source::nar_from_files([
        ("keep", b"1".as_slice(), false),
        ("skip/a", b"2".as_slice(), false),
        ("skip/bb", b"3".as_slice(), false),
    ])
    .unwrap();
    let original = LargeSource::verify(&nar, &pin(&nar)).unwrap();
    let keep = |path: &[u8]| path == b"keep";
    let (_, filtered) = original
        .filtered_path("", "filtered", |path, _, _| Ok(keep(path)))
        .unwrap();
    let digest: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(&filtered).into();
    let mut charges = Vec::new();
    let mut remaining = 4096;
    original
        .filtered_directory_metered("", digest, filtered.len(), keep, &mut remaining, |bytes| {
            charges.push(bytes);
            Ok(())
        })
        .unwrap()
        .unwrap();
    // The pruned directory and both of its entries are still scanned.
    assert_eq!(
        charges[charges.len() - 3..],
        [32 + "skip".len(), 32 + "skip/a".len(), 32 + "skip/bb".len()]
    );
}
