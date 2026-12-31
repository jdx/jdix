use super::super::{nar_from_tarball, nar_from_unpinned_tarball};
use super::*;
use crate::source::{LimitExceeded, nar_hash};
use flate2::{Compression, write::GzEncoder};

// More than stays in memory after unpacking.
pub(super) const BIG: usize = 9 << 20;

pub(super) fn body(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i / 7 % 251) as u8).collect()
}

pub(super) fn tar(size: usize) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (path, len) in [("top/z", size), ("top/a/small", 3), ("top/a/empty", 0)] {
        let mut header = tar::Header::new_gnu();
        header.set_size(len as u64);
        header.set_mode(if len == 3 { 0o755 } else { 0o644 });
        header.set_mtime(1_700_000_000);
        header.set_path(path).unwrap();
        header.set_cksum();
        tar.append(&header, &body(len)[..]).unwrap();
    }
    tar.into_inner().unwrap()
}

pub(super) fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
    gz.write_all(bytes).unwrap();
    gz.finish().unwrap()
}

// The same tar archive in each format.
pub(super) fn archives(size: usize) -> [Vec<u8>; 5] {
    let plain = tar(size);
    let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
    bz.write_all(&plain).unwrap();
    let mut xz =
        lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(0)).unwrap();
    xz.write_all(&plain).unwrap();
    [
        gzip(&plain),
        bz.finish().unwrap(),
        xz.finish().unwrap(),
        zstd::encode_all(&plain[..], 1).unwrap(),
        plain,
    ]
}

fn unpack(
    archive: &[u8],
    spool: &Spool,
    memory: usize,
    pin: Option<&str>,
    limits: TarballLimits,
) -> io::Result<TarballNar> {
    let download = Download::read_with(archive, 1 << 30, Some(spool), memory).unwrap();
    assert_eq!(download.len(), archive.len());
    assert_eq!(
        matches!(download.data, Data::File { .. }),
        archive.len() >= memory
    );
    download.unpack(pin, limits, &mut TarballWork::default())
}

pub(super) fn is_empty(dir: &tempfile::TempDir) -> bool {
    std::fs::read_dir(dir.path()).unwrap().next().is_none()
}

/// The contents fit into memory, but not what the NAR makes of them.
#[test]
fn hard_links_that_make_a_large_archive_use_a_file() {
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(BIG as u64 / 2);
    header.set_mode(0o644);
    header.set_path("top/a").unwrap();
    header.set_cksum();
    tar.append(&header, &body(BIG / 2)[..]).unwrap();
    for name in ["top/b", "top/c"] {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Link);
        header.set_size(0);
        header.set_mode(0o644);
        tar.append_link(&mut header, name, "top/a").unwrap();
    }
    let tar = tar.into_inner().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let limits = TarballLimits::default();
    let (plain, hash) = nar_from_unpinned_tarball(&tar, limits).unwrap();
    assert!(plain.archive.is_resident());
    let found = unpack(&tar, &Spool::new(dir.path()), 1 << 30, Some(&hash), limits).unwrap();
    assert!(found.archive.nar_file().is_some());
    assert!(found.archive.nar().unwrap() == plain.archive.nar().unwrap());
    assert!(is_empty(&dir));
}

#[test]
fn temporary_files_give_the_same_archive_as_memory() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let limits = TarballLimits::default();
    for (size, spooled) in [(10, false), (BIG, true)] {
        let archives = archives(size);
        let (expected, hash) = nar_from_unpinned_tarball(&archives[0], limits).unwrap();
        for archive in &archives {
            for memory in [16, 1 << 30] {
                for pin in [None, Some(hash.as_str())] {
                    let got = unpack(archive, &spool, memory, pin, limits).unwrap();
                    assert_eq!(got.archive.nar_hash(), hash);
                    assert_eq!(got.top_level, expected.top_level);
                    assert_eq!(got.last_modified, expected.last_modified);
                    assert_eq!(got.archive.entries(), expected.archive.entries());
                    assert_eq!(got.archive.nar_file().is_some(), spooled);
                    let nar = got.archive.nar().unwrap();
                    assert!(nar == expected.archive.nar().unwrap());
                    let index = got.archive.index().unwrap();
                    assert!(index.file("z").unwrap() == body(size));
                    assert!(is_empty(&dir), "a temporary file has a name");
                }
            }
        }
    }
}

#[test]
fn a_wrong_hash_or_an_archive_over_a_limit_gives_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let archive = gzip(&tar(BIG));
    let limits = TarballLimits::default();
    let wrong = nar_hash(b"other");
    let err = unpack(&archive, &spool, 16, Some(&wrong), limits).unwrap_err();
    let expected = nar_from_tarball(&archive, &wrong, limits).unwrap_err();
    assert_eq!(err.to_string(), expected.to_string());
    assert!(!SpoolError::is_in(&err));

    let size = nar_from_unpinned_tarball(&archive, limits)
        .unwrap()
        .0
        .archive
        .nar_size();
    let over = |nar_bytes, entries| {
        let limits = TarballLimits { nar_bytes, entries };
        unpack(&archive, &spool, 16, None, limits)
    };
    assert!(over(size, 5).is_ok());
    // The contents fit into the first limit, but not the NAR.
    for (nar_bytes, entries) in [(size - 1, 5), (BIG - 1, 5), (size, 4)] {
        let err = over(nar_bytes, entries).unwrap_err();
        assert!(LimitExceeded::is_in(&err), "{err}");
    }
    assert!(is_empty(&dir));
}

#[test]
fn a_download_over_its_limit_stops_after_one_byte_more() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    for spool in [None, Some(&spool)] {
        for memory in [16, 1 << 20] {
            let mut endless = io::repeat(1).take(1 << 20);
            let read = Download::read_with(&mut endless, 1000, spool, memory).unwrap();
            assert_eq!(read.len(), 1001);
            assert_eq!(endless.limit(), (1 << 20) - 1001);
        }
    }
}

pub(super) struct Broken;

impl Read for Broken {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("connection lost"))
    }
}

#[test]
fn a_failure_of_the_disk_is_not_one_of_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let err = Download::read_with([1; 64].chain(Broken), 1 << 20, Some(&spool), 16).unwrap_err();
    assert!(!SpoolError::is_in(&err));

    let gone = Spool::new(dir.path().join("gone"));
    let err = Download::read_with([1; 64].as_slice(), 1 << 20, Some(&gone), 16).unwrap_err();
    assert!(SpoolError::is_in(&err));
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    // The contents need a file too.
    let err = unpack(
        &gzip(&tar(BIG)),
        &gone,
        1 << 30,
        None,
        TarballLimits::default(),
    );
    assert!(SpoolError::is_in(&err.unwrap_err()));
}

#[cfg(target_os = "linux")]
#[test]
fn a_full_disk_has_a_clear_error() {
    let mut full = SpoolFile {
        file: File::options()
            .read(true)
            .write(true)
            .open("/dev/full")
            .unwrap(),
        dir: "/data".into(),
        room: Room::default(),
    };
    let err = full.write_all(b"x").unwrap_err();
    assert!(SpoolError::is_in(&err));
    assert_eq!(err.kind(), io::ErrorKind::StorageFull);
    assert_eq!(
        err.to_string(),
        "not enough free disk space in /data to unpack a source"
    );
}

// A reserve that no disk has, instead of a disk that is nearly full.
#[test]
fn a_file_stops_before_the_disk_is_full() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let limits = TarballLimits::default;
    let (small, big) = (gzip(&tar(3)), gzip(&tar(BIG)));
    let none = spool.clone().keep_free(u64::MAX);
    // What stays in memory needs no disk.
    unpack(&small, &none, 1 << 30, None, limits()).unwrap();
    let err = unpack(&big, &none, 1 << 30, None, limits()).unwrap_err();
    assert!(SpoolError::is_in(&err));
    assert_eq!(err.kind(), io::ErrorKind::StorageFull);
    let text = err.to_string();
    assert!(text.contains("not enough free disk space in "), "{text}");
    assert!(text.contains(" MiB are kept free)"), "{text}");
    unpack(&big, &spool.clone().keep_free(1), 1 << 30, None, limits()).unwrap();

    // It looks again after 64 MiB, and before a write that is larger.
    let mut file = spool.keep_free(1).create().unwrap();
    file.write_all(b"x").unwrap();
    file.room.keep = u64::MAX;
    assert_eq!(file.room.unchecked, ROOM_STEP - 1);
    file.write_all(b"x").unwrap();
    file.room.unchecked = 1;
    file.write_all(b"x").unwrap();
    let err = file.write_all(b"x").unwrap_err();
    assert!(SpoolError::is_in(&err));
    assert_eq!(file.file.metadata().unwrap().len(), 3);
}

// The files of a project need no other try.
#[test]
fn a_source_goes_on_in_memory_to_keep_the_disk_free() {
    let dir = tempfile::tempdir().unwrap();
    let nar = crate::source::nar_from_files([("a", &body(BIG)[..], false)]).unwrap();
    for (keep, resident) in [(1, false), (u64::MAX, true)] {
        let mut out = Spooled::new(Some(&Spool::new(dir.path()).keep_free(keep)));
        out.write_all(&nar).unwrap();
        let archive = out.archive().unwrap();
        assert_eq!(archive.is_resident(), resident);
        assert_eq!(archive.nar_hash(), crate::source::nar_hash(&nar));
    }
}

#[test]
fn a_changed_temporary_file_is_noticed() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let limits = TarballLimits::default();
    let got = unpack(&gzip(&tar(BIG)), &spool, 16, None, limits).unwrap();
    let file = got.archive.nar_file().unwrap();
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    file.write_all_at(b"!", BIG as u64 / 2).unwrap();
    let index = got.archive.index().unwrap();
    assert_eq!(
        index.file("z").unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(got.archive.nar().is_err());
}

// As on a disk that gets full. A project without room for a copy worked before.
#[test]
fn a_source_goes_on_in_memory_if_its_file_cannot_grow() {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<_> = (0..60u8)
        .map(|i| (format!("{i:02}"), [i; 200_000]))
        .collect();
    let files = files
        .iter()
        .map(|(name, bytes)| (name.as_str(), &bytes[..], false));
    let nar = crate::source::nar_from_files(files).unwrap();
    let path = dir.path().join("nar");
    let spool = Spool::new(dir.path());
    for full in [
        SPOOL_THRESHOLD - 1,
        SPOOL_THRESHOLD + 1,
        nar.len() - 1,
        nar.len(),
    ] {
        let mut out = Spooled::new(Some(&spool));
        out.file = Some(SpoolFile {
            file: File::create_new(&path).unwrap(),
            dir: dir.path().to_owned(),
            room: Room::default(),
        });
        for bytes in nar[..full].chunks(10_007) {
            out.write_all(bytes).unwrap();
        }
        // This one can be read, but not written.
        out.file.as_mut().unwrap().file = File::open(&path).unwrap();
        for bytes in nar[full..].chunks(10_007) {
            out.write_all(bytes).unwrap();
        }
        let left = out.bytes.len();
        let archive = out.archive().unwrap();
        assert_eq!(archive.is_resident(), left > 0, "{full}");
        assert_eq!(archive.nar_hash(), crate::source::nar_hash(&nar));
        assert!(*archive.nar().unwrap() == nar);
        std::fs::remove_file(&path).unwrap();
    }
}

// The contents are small in all of these.
#[test]
fn a_nar_is_large_by_its_own_size() {
    let archive = |files: u32, executable| {
        let mut tar = tar::Builder::new(Vec::new());
        for i in 0..files {
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_mode(if executable { 0o755 } else { 0o644 });
            // A name of nine bytes has the most padding.
            header.set_path(format!("t/{i:09}")).unwrap();
            header.set_cksum();
            tar.append(&header, &[][..]).unwrap();
        }
        tar.into_inner().unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let mut resident = 0;
    for (files, executable) in [
        (1000, true),
        (36_000, true),
        (40_000, true),
        (100_000, false),
    ] {
        let tar = archive(files, executable);
        let (expected, hash) = nar_from_unpinned_tarball(&tar, Default::default()).unwrap();
        let expected = expected.archive;
        let nar = unpack(&tar, &spool, 1 << 30, Some(&hash), Default::default()).unwrap();
        let nar = nar.archive;
        assert_eq!(nar.nar_size(), expected.nar_size());
        if nar.is_resident() {
            resident += 1;
            assert!(nar.nar_size() <= SPOOL_THRESHOLD, "{files}");
        } else {
            assert!(nar.nar_size() > SPOOL_THRESHOLD * 9 / 10, "{files}");
        }
    }
    assert_eq!(resident, 2);
    // The name of a file without a directory counts too.
    let size = SPOOL_THRESHOLD - 2 * ENTRY_NAR;
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(size as u64);
    header.set_mode(0o755);
    tar.append_data(&mut header, "n".repeat(255), &body(size)[..])
        .unwrap();
    let tar = tar.into_inner().unwrap();
    let nar = unpack(&tar, &spool, 1 << 30, None, Default::default()).unwrap();
    assert!(nar.archive.nar_size() > SPOOL_THRESHOLD);
    assert!(!nar.archive.is_resident());
}

// Each file is written in full, and something else is in it when it is read back. Nothing
// is read back before a file of the source is used.
#[test]
fn a_file_that_changed_since_it_was_written_is_refused() {
    let nar = crate::source::nar_from_files([("a", &body(BIG)[..], false)]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nar");
    // Finish in the file, or go on in memory after the last write to it failed.
    for falls_back in [false, true] {
        let mut out = Spooled::new(Some(&Spool::new(dir.path())));
        out.seen = Some(threads());
        out.file = Some(SpoolFile {
            file: File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap(),
            dir: dir.path().to_owned(),
            room: Room::default(),
        });
        let (first, rest) = nar.split_at(nar.len() - COPY - 1);
        for bytes in first.chunks(10_007) {
            out.write_all(bytes).unwrap();
        }
        // In the contents of the file, so it is still a valid NAR.
        let file = &mut out.file.as_mut().unwrap().file;
        file.write_all_at(b"!", 5 << 20).unwrap();
        if falls_back {
            *file = File::open(&path).unwrap();
            let err = out.write_all(rest).unwrap_err().to_string();
            assert!(err.contains("SHA-256 mismatch"), "{err}");
        } else {
            out.write_all(rest).unwrap();
            let archive = out.archive().unwrap();
            // Of what was captured, and not of what is in the file.
            assert_eq!(archive.nar_hash(), crate::source::nar_hash(&nar));
            let source = archive.index().unwrap();
            for err in [
                source.file("a").unwrap_err(),
                archive.nar().unwrap_err(),
                archive.reader().read_to_end(&mut Vec::new()).unwrap_err(),
            ] {
                assert_eq!(err.kind(), io::ErrorKind::InvalidData);
                assert!(err.to_string().contains("changed"), "{err}");
            }
        }
        std::fs::remove_file(&path).unwrap();
    }
}

#[test]
fn a_file_that_lost_its_end_is_refused_at_once() {
    let nar = crate::source::nar_from_files([("a", &body(BIG)[..], false)]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut out = Spooled::new(Some(&Spool::new(dir.path())));
    out.seen = Some(threads());
    out.write_all(&nar).unwrap();
    out.file.as_ref().unwrap().file.set_len(5 << 20).unwrap();
    let err = out.archive().unwrap_err();
    assert!(SpoolError::is_in(&err));
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
}

// As on one CPU, or if the system starts no thread.
#[test]
fn a_source_needs_little_memory_without_threads() {
    let nar = crate::source::nar_from_files([("a", &body(BIG)[..], false)]).unwrap();
    for changed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut out = Spooled::new(Some(&Spool::new(dir.path())));
        out.seen = Some(Seen::Here(Sha256::new()));
        for part in nar.chunks(100_000) {
            out.write_all(part).unwrap();
        }
        assert!(out.held() <= SPOOL_THRESHOLD + 100_000);
        if changed {
            let file = &out.file.as_ref().unwrap().file;
            file.write_all_at(&[!nar[5 << 20]], 5 << 20).unwrap();
            let err = out.archive().unwrap_err().to_string();
            assert!(err.contains("SHA-256 mismatch"), "{err}");
        } else {
            let archive = out.archive().unwrap();
            assert!(archive.nar_file().is_some() && archive.unspooled.is_none());
            assert!(archive.nar().unwrap() == nar);
        }
    }
}

fn threads() -> Seen {
    Seen::Threads(Recorder::spawn(LIMITS, 2).unwrap())
}
