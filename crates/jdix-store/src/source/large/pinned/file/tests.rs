use super::*;
use crate::nar;
use crate::source::{Entry, nar_from_directory, nar_hash};
use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::{PermissionsExt, symlink};

// A tree whose bodies straddle block and chunk boundaries, with links.
fn tree() -> (tempfile::TempDir, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("src");
    fs::create_dir_all(root.join("lib/deep")).unwrap();
    fs::write(root.join("flake.nix"), b"{ outputs = _: { }; }").unwrap();
    fs::write(root.join("empty"), b"").unwrap();
    let big: Vec<u8> = (0..CHUNK + 3 * BLOCK + 17)
        .map(|i| (i * 7 % 251) as u8)
        .collect();
    fs::write(root.join("lib/big"), &big).unwrap();
    fs::write(root.join("lib/deep/default.nix"), b"\0\x80\xff").unwrap();
    for i in 0..40 {
        fs::write(
            root.join(format!("lib/f{i:02}")),
            vec![b'a' + (i % 26) as u8; 997 * i],
        )
        .unwrap();
    }
    fs::write(root.join("run"), b"#!/bin/sh\n").unwrap();
    fs::set_permissions(root.join("run"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("lib/deep", root.join("alias")).unwrap();
    symlink("../flake.nix", root.join("lib/up")).unwrap();
    let nar = nar_from_directory(&root, |_| true).unwrap();
    (dir, nar)
}

fn write(dir: &tempfile::TempDir, nar: &[u8]) -> File {
    let path = dir.path().join("input.nar");
    fs::write(&path, nar).unwrap();
    File::open(path).unwrap()
}

fn limits() -> TarballLimits {
    TarballLimits::default()
}

#[test]
fn file_backed_archives_index_and_read_like_resident_ones() {
    let (dir, nar) = tree();
    let pin = nar_hash(&nar);
    let memory = limits().verify_nar(nar.clone(), &pin).unwrap();
    for parallel in [true, false] {
        let archive = limits()
            .read_nar_file_with(write(&dir, &nar), Some(&pin), parallel)
            .unwrap();
        assert!(!archive.is_resident());
        assert_eq!(archive.nar_size(), nar.len());
        assert_eq!(archive.entries(), memory.entries());
        assert_eq!(archive.nar_hash(), pin);
        assert_eq!(archive.nar().unwrap(), nar);
        let (lazy, resident) = (archive.index().unwrap(), memory.index().unwrap());
        assert_eq!(
            lazy.entries().collect::<Vec<_>>(),
            resident.entries().collect::<Vec<_>>()
        );
        for (path, entry) in resident.entries() {
            let path = std::str::from_utf8(path).unwrap();
            if let Entry::Regular { .. } = entry {
                assert_eq!(lazy.file(path).unwrap(), resident.file(path).unwrap());
            }
            if !matches!(entry, Entry::Symlink { .. }) {
                assert_eq!(
                    lazy.copied_nar_metered(path, |_| Ok(())).unwrap(),
                    resident.copied_nar_metered(path, |_| Ok(())).unwrap(),
                    "{path}"
                );
            }
            assert_eq!(
                lazy.copied_path(path).unwrap(),
                resident.copied_path(path).unwrap()
            );
        }
        assert_eq!(lazy.file("alias/default.nix").unwrap(), b"\0\x80\xff");
        let keep = |child: &[u8], _: &Entry<'_>, _| Ok(!child.ends_with(b"big"));
        assert_eq!(
            lazy.filtered_path("lib", "lib", keep).unwrap(),
            resident.filtered_path("lib", "lib", keep).unwrap()
        );
        assert_eq!(
            lazy.filtered_digest("", "source", keep).unwrap(),
            resident.filtered_digest("", "source", keep).unwrap()
        );
        // A body is loaded once and then borrowed.
        let first = lazy.file("lib/big").unwrap();
        assert!(std::ptr::eq(first, lazy.file("lib/big").unwrap()));
    }
}

#[test]
fn archives_ending_on_a_chunk_boundary_keep_their_size() {
    let nar_of = |len: usize| {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("src");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("f"), vec![b'x'; len]).unwrap();
        (dir, nar_from_directory(&root, |_| true).unwrap())
    };
    let overhead = nar_of(0).1.len();
    for size in [CHUNK - 8, CHUNK, CHUNK + 8, 2 * CHUNK] {
        let (dir, nar) = nar_of(size - overhead);
        assert_eq!(nar.len(), size);
        let pin = nar_hash(&nar);
        let memory = limits().verify_nar(nar.clone(), &pin).unwrap();
        for parallel in [true, false] {
            let archive = limits()
                .read_nar_file_with(write(&dir, &nar), Some(&pin), parallel)
                .unwrap();
            assert_eq!(archive.nar_size(), size, "{size}");
            assert_eq!(archive.nar().unwrap(), nar);
            let (lazy, resident) = (archive.index().unwrap(), memory.index().unwrap());
            assert_eq!(
                lazy.copied_nar_metered("", |_| Ok(())).unwrap(),
                resident.copied_nar_metered("", |_| Ok(())).unwrap()
            );
            assert_eq!(lazy.file("f").unwrap(), resident.file("f").unwrap());
        }
    }
}

#[test]
fn a_changed_or_truncated_file_fails_closed_after_verification() {
    let (dir, nar) = tree();
    let pin = nar_hash(&nar);
    let archive = limits().read_nar_file(write(&dir, &nar), &pin).unwrap();
    let source = archive.index().unwrap();
    let loaded = source.file("flake.nix").unwrap();
    let deep = source.copied_path("lib/deep").unwrap();
    // Flip one byte inside the large file, in its last block.
    let big = source.resolve("lib/big").unwrap().1;
    let Entry::Regular { contents, .. } = big else {
        panic!("expected a file")
    };
    let at = nar
        .windows(contents.len())
        .position(|w| w == fs::read(dir.path().join("src/lib/big")).unwrap())
        .unwrap()
        + contents.len()
        - 1;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join("input.nar"))
        .unwrap();
    file.seek(SeekFrom::Start(at as u64)).unwrap();
    file.write_all(&[!nar[at]]).unwrap();
    let err = source.file("lib/big").unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(source.copied_nar_metered("lib", |_| Ok(())).is_err());
    assert!(source.copied_path("lib").is_err());
    let all = |_: &[u8], _: &Entry<'_>, _| Ok(true);
    assert!(source.filtered_path("", "source", all).is_err());
    assert!(source.filtered_digest("lib", "lib", all).is_err());
    assert!(archive.nar().is_err());
    // Bodies and digests computed before the change stay as verified.
    assert_eq!(source.file("flake.nix").unwrap(), loaded);
    assert_eq!(source.copied_path("lib/deep").unwrap(), deep);
    // Untouched blocks still read.
    assert_eq!(source.file("run").unwrap(), b"#!/bin/sh\n");
    file.set_len(at as u64 / 2).unwrap();
    let err = source.file("lib/f39").unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn file_backed_reads_apply_the_pin_and_every_limit() {
    let (dir, nar) = tree();
    let pin = nar_hash(&nar);
    let wrong = nar_hash(b"other");
    assert!(matches!(
        limits().read_nar_file(write(&dir, &nar), &wrong),
        Err(ReadNarError::Invalid(_))
    ));
    let mut trailing = nar.clone();
    trailing.push(0);
    assert!(matches!(
        limits().read_nar_file(write(&dir, &trailing), &nar_hash(&trailing)),
        Err(ReadNarError::Invalid(_))
    ));
    let truncated = &nar[..nar.len() - 8];
    assert!(matches!(
        limits().read_nar_file(write(&dir, truncated), &nar_hash(truncated)),
        Err(ReadNarError::Invalid(_))
    ));
    let entries = limits().verify_nar(nar.clone(), &pin).unwrap().entries();
    for parallel in [true, false] {
        for (nar_bytes, entries, ok) in [
            (nar.len(), entries, true),
            (nar.len() - 1, entries, false),
            (nar.len(), entries - 1, false),
        ] {
            let result = TarballLimits { nar_bytes, entries }.read_nar_file_with(
                write(&dir, &nar),
                Some(&pin),
                parallel,
            );
            assert_eq!(result.is_ok(), ok, "{nar_bytes} {entries}");
            if let Err(err) = result {
                assert!(matches!(err, ReadNarError::Invalid(_)));
            }
        }
    }
    // Only directory archives are read lazily.
    let single = limits()
        .pin_file(b"x", "sha256-LKC4zplvhl2zdhm/6RAjVZMFqtgVgEL8bdsO8dQ8W2c=")
        .unwrap()
        .nar()
        .unwrap()
        .into_owned();
    assert!(matches!(
        limits().read_nar_file(write(&dir, &single), &nar_hash(&single)),
        Err(ReadNarError::Invalid(_))
    ));
}

#[test]
fn a_reader_returns_the_checked_bytes_in_order() {
    let (dir, nar) = tree();
    let pin = nar_hash(&nar);
    let memory = limits().verify_nar(nar.clone(), &pin).unwrap();
    let lazy = limits().read_nar_file(write(&dir, &nar), &pin).unwrap();
    for archive in [&memory, &lazy] {
        for step in [7, BLOCK + 1, 3 * CHUNK] {
            let (mut reader, mut read) = (archive.reader(), Vec::new());
            let mut buf = vec![0; step];
            loop {
                match reader.read(&mut buf).unwrap() {
                    0 => break,
                    n => read.extend_from_slice(&buf[..n]),
                }
            }
            assert!(read == nar, "{step}");
        }
    }
    // Changed bytes are never returned.
    let at = CHUNK + 5;
    let file = File::options()
        .write(true)
        .open(dir.path().join("input.nar"))
        .unwrap();
    file.write_all_at(&[!nar[at]], at as u64).unwrap();
    let mut read = Vec::new();
    let err = lazy.reader().read_to_end(&mut read).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(read.len() <= at && nar.starts_with(&read));
    file.set_len(at as u64).unwrap();
    assert!(lazy.reader().read_to_end(&mut Vec::new()).is_err());
}

#[test]
fn an_archive_over_the_memory_limit_is_only_read_from_its_file() {
    if LargeSource::MAX_FILE_NAR == LargeSource::MAX_NAR {
        return;
    }
    // One file of zeros, which takes no disk space.
    let zeros = LargeSource::MAX_NAR as u64;
    let mut start = Vec::new();
    for part in [
        nar::MAGIC,
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        b"zeros",
        b"node",
        b"(",
        b"type",
        b"regular",
        b"contents",
    ] {
        nar::write_string(&mut start, part).unwrap();
    }
    start.extend_from_slice(&zeros.to_le_bytes());
    let mut end = Vec::new();
    for _ in 0..3 {
        nar::write_string(&mut end, b")").unwrap();
    }
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&start).unwrap();
    file.seek(SeekFrom::Current(zeros as i64)).unwrap();
    file.write_all(&end).unwrap();
    let open = || file.try_clone().unwrap();

    let most = TarballLimits {
        nar_bytes: usize::MAX,
        entries: usize::MAX,
    };
    let archive = most.read_spooled(open(), None).unwrap();
    assert!(archive.nar_size() > LargeSource::MAX_NAR);
    let pin = archive.nar_hash();
    let archive = most.read_large_nar_file(open(), &pin).unwrap();
    assert!(!archive.is_resident());
    assert_eq!(archive.entries(), 2);
    // Neither the default limits nor the older function allow it.
    for result in [
        most.read_nar_file(open(), &pin),
        TarballLimits::default().read_large_nar_file(open(), &pin),
    ] {
        let Err(ReadNarError::Invalid(err)) = result else {
            panic!("expected a limit")
        };
        assert!(LimitExceeded::is_in(&err), "{err}");
    }
}
