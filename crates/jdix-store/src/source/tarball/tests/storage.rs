use super::*;

#[test]
fn offsets_survive_growth_and_out_of_order_hard_links() {
    let payload = vec![42; 96 * 1024];
    let archive = gzip(|t| {
        raw(t, "top/z", EntryType::Regular, 0o755, b"executable");
        raw(t, "top/empty", EntryType::Regular, 0o644, b"");
        raw_link(t, "top/m", EntryType::Link, 0o644, b"", "top/z");
        raw(t, "top/b", EntryType::Regular, 0o644, &payload);
        raw_link(t, "top/a", EntryType::Link, 0o644, b"", "top/m");
    });
    let unpacked = nar_from_files([
        ("a", b"executable".as_slice(), true),
        ("b", payload.as_slice(), false),
        ("empty", b"", false),
        ("m", b"executable", true),
        ("z", b"executable", true),
    ])
    .unwrap();
    let limits = TarballLimits {
        nar_bytes: unpacked.len(),
        entries: 6,
    };
    let result = nar_from_tarball(&archive, &sri(&unpacked), limits).unwrap();
    assert_eq!(result.archive.entries(), 6);
    assert_eq!(result.archive.nar().unwrap(), unpacked);
    let short = TarballLimits {
        nar_bytes: limits.nar_bytes - 1,
        ..limits
    };
    assert!(nar_from_tarball(&archive, &sri(&unpacked), short).is_err());
}

#[test]
fn truncated_payload_is_not_padded_to_the_header_size() {
    let mut tar = tar::Builder::new(Vec::new());
    raw(&mut tar, "top/file", EntryType::Regular, 0o644, b"abc\0");
    let tar = tar.into_inner().unwrap();
    let expected = nar_from_files([("file", b"abc\0".as_slice(), false)]).unwrap();
    let err =
        nar_from_tarball(&tar[..512 + 3], &sri(&expected), TarballLimits::default()).unwrap_err();
    assert!(
        err.to_string().contains("truncated source archive file"),
        "{err}"
    );
}

#[test]
fn file_storage_checks_overflow_and_budget_before_growing() {
    let mut data = vec![9; 8];
    assert!(reserve_file(&mut data, usize::MAX, 9).is_err());
    assert!(reserve_file(&mut data, 2, 9).is_err());
    assert_eq!(data, [9; 8]);
    assert_eq!(reserve_file(&mut data, 1, 9).unwrap(), 8..9);
    assert_eq!(data.len(), 8);
    assert!(data.capacity() >= 9);
}

#[test]
fn implied_directories_count_toward_the_nar_entry_limit() {
    let suffix = "d/".repeat(MAX_DEPTH - 2);
    let paths: Vec<_> = (0..=nar::MAX_NODES / MAX_DEPTH)
        .map(|prefix| format!("{prefix}/{suffix}file"))
        .collect();
    let err = nar_from_files(
        paths
            .iter()
            .map(|path| (path.as_str(), b"".as_slice(), false)),
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "source files exceed the archive entry limit"
    );
}

#[test]
fn accepts_more_than_100k_entries_under_raised_limits() {
    const OLD_MAX_NODES: usize = 100_000;
    let limits = TarballLimits::default();
    assert_eq!(limits.nar_bytes, crate::source::LargeSource::MAX_NAR);
    assert_eq!(limits.entries, nar::MAX_NODES);
    assert!(limits.entries > OLD_MAX_NODES);

    // 1,600 paths * 63 implied/leaf nodes + root > 100,000 entries.
    let suffix = "d/".repeat(MAX_DEPTH - 2);
    let paths: Vec<_> = (0..1_600)
        .map(|prefix| format!("{prefix}/{suffix}f"))
        .collect();
    let nar = nar_from_files(
        paths
            .iter()
            .map(|path| (path.as_str(), b"".as_slice(), false)),
    )
    .unwrap();
    let archive = limits.verify_nar(nar.clone(), &sri(&nar)).unwrap();
    assert!(archive.entries() > OLD_MAX_NODES);
    assert!(archive.entries() <= limits.entries);

    // Exceeding the configured entry limit still fails closed.
    let tight = TarballLimits {
        entries: archive.entries() - 1,
        ..limits
    };
    let err = tight.verify_nar(nar.clone(), &sri(&nar)).unwrap_err();
    assert_eq!(err.to_string(), "source archive exceeds entry limit");
}
