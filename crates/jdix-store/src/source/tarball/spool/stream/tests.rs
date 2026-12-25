use super::super::super::tests::sparse;
use super::super::tests::{BIG, Broken, archives, body, gzip, is_empty, tar};
use super::*;
use crate::source::{SpoolError, nar_hash};
use std::cell::Cell;

const MAX: usize = 1 << 30;

thread_local! {
    // As if the system allowed no further thread to a download of this test.
    pub(super) static NO_THREAD: Cell<bool> = const { Cell::new(false) };
}

// Run `test` with a second thread and without one.
fn both(test: impl Fn()) {
    for none in [false, true] {
        NO_THREAD.set(none);
        test();
    }
    NO_THREAD.set(false);
}

// Returns at most `most` bytes at a time.
struct Slow<R>(R, usize);

impl<R: Read> Read for Slow<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let most = buf.len().min(self.1);
        self.0.read(&mut buf[..most])
    }
}

// The outcome in a form that can be compared, and the counted work.
type Outcome = (Result<(String, usize, u64, usize), String>, TarballWork);

fn outcome(result: io::Result<TarballNar>, work: TarballWork) -> Outcome {
    let result = result
        .map(|got| {
            let hash = nar_hash(&got.archive.nar().unwrap());
            assert_eq!(hash, got.archive.nar_hash());
            let entries = got.archive.entries();
            (hash, got.top_level, got.last_modified, entries)
        })
        .map_err(|err| format!("{:?} {} {err}", err.kind(), SpoolError::is_in(&err)));
    (result, work)
}

fn after(
    archive: &[u8],
    spool: Option<&Spool>,
    pin: Option<&str>,
    limits: TarballLimits,
) -> Outcome {
    let mut work = TarballWork::default();
    let download = Download::read(archive, MAX, spool).unwrap();
    let result = download.unpack_large(pin, limits, &mut work);
    outcome(result, work)
}

fn meanwhile(
    archive: impl Read,
    spool: Option<&Spool>,
    pin: Option<&str>,
    limits: TarballLimits,
    waiting: usize,
) -> Outcome {
    let mut work = TarballWork::default();
    let unpacked = unpacking(archive, MAX, spool, limits, waiting, &mut work).unwrap();
    assert_eq!(work, TarballWork::default());
    assert_eq!(unpacked.is_spooled(), spool.is_some());
    let result = unpacked.finish(pin, &mut work);
    outcome(result, work)
}

#[test]
fn unpacking_meanwhile_gives_the_same_archive_as_afterwards() {
    both(|| {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path());
        let limits = TarballLimits::default();
        let wrong = nar_hash(b"other");
        for size in [10, BIG] {
            for archive in archives(size) {
                for spool in [None, Some(&spool)] {
                    let hash = after(&archive, spool, None, limits).0.unwrap().0;
                    for pin in [None, Some(hash.as_str()), Some(wrong.as_str())] {
                        let expected = after(&archive, spool, pin, limits);
                        assert_eq!(expected.0.is_ok(), pin != Some(wrong.as_str()));
                        // With one waiting piece, this only ends if both sides run at once.
                        for (most, waiting) in [(usize::MAX, WAITING), (1009, 1)] {
                            let slow = Slow(archive.as_slice(), most);
                            let got = meanwhile(slow, spool, pin, limits, waiting);
                            assert_eq!(got, expected);
                        }
                    }
                }
            }
        }
        assert!(is_empty(&dir));
    });
}

#[test]
fn a_cut_or_changed_archive_has_the_same_outcome() {
    both(|| {
        let limits = TarballLimits::default();
        for archive in archives(3000) {
            let step = archive.len() / 60 + 1;
            for at in (0..archive.len()).step_by(step) {
                let mut changed = archive.clone();
                changed[at] ^= 0x55;
                for archive in [&archive[..at], &changed] {
                    let expected = after(archive, None, None, limits);
                    assert_eq!(meanwhile(archive, None, None, limits, 1), expected);
                }
            }
        }
    });
}

#[test]
fn a_sparse_file_has_the_same_outcome() {
    let (archive, map) = sparse::archive();
    // The map is "3", then an offset and a length for each part.
    assert!(archive[map..].starts_with(b"3\n0\n8192\n"));
    both(|| {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path());
        let limits = TarballLimits::default();
        let same = |archive: &[u8]| {
            let expected = after(archive, Some(&spool), None, limits);
            for (most, waiting) in [(usize::MAX, WAITING), (7, 1)] {
                let slow = Slow(archive, most);
                let got = meanwhile(slow, Some(&spool), None, limits, waiting);
                assert_eq!(got, expected);
            }
            expected
        };
        let (whole, work) = same(&archive);
        assert_eq!(same(&gzip(&archive)).0, whole);
        whole.unwrap();
        assert!(work.bytes > 300 << 10, "{work:?}");
        // Cut in the map, at its end, in the data, after it and in the zeros at the end of
        // the archive.
        let end = 512 + (16 << 10);
        for at in [0, 1, 5, 30, 511, 512, 513, 9000, end - 1, end, 18000] {
            let (cut, _) = same(&archive[..map + at]);
            // As with any other file, nothing has to follow.
            assert_eq!(cut.is_ok(), at == end, "{at}");
            assert_eq!(same(&gzip(&archive[..map + at])).0, cut, "{at}");
        }
        for archive in sparse::refused() {
            same(&archive).0.unwrap_err();
        }
        assert!(is_empty(&dir));
    });
}

#[test]
fn without_a_second_thread_all_is_read_first() {
    let archive = gzip(&tar(10));
    NO_THREAD.set(true);
    let spool = tempfile::tempdir().unwrap();
    let spool = Spool::new(spool.path());
    let over = TarballLimits {
        nar_bytes: 5,
        entries: 5,
    };
    let read = Download::read_unpacking(
        archive.as_slice(),
        MAX,
        Some(&spool),
        over,
        &mut TarballWork::default(),
    )
    .unwrap();
    assert_eq!((read.len(), read.is_spooled()), (archive.len(), true));
    let err = read.finish(None, &mut TarballWork::default()).unwrap_err();
    assert!(crate::source::LimitExceeded::is_in(&err), "{err}");
    NO_THREAD.set(false);
}

#[test]
fn the_limits_are_the_same() {
    both(|| {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path());
        let archive = gzip(&tar(BIG));
        for nar_bytes in [BIG / 2, BIG - 1, BIG, 2 * BIG] {
            for entries in [1, 4, 5] {
                let limits = TarballLimits { nar_bytes, entries };
                let expected = after(&archive, Some(&spool), None, limits);
                let got = meanwhile(archive.as_slice(), Some(&spool), None, limits, 1);
                assert_eq!(got, expected);
            }
        }
        assert!(is_empty(&dir));
    });
}

#[test]
fn a_transfer_ends_as_if_nothing_was_unpacked() {
    both(|| {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path());
        let limits = TarballLimits::default();
        let valid = gzip(&tar(BIG));
        let long = [gzip(&tar(10)), body(2 * BIG)].concat();
        for archive in [&valid, &long, &body(2 * BIG), &tar(BIG)] {
            // An invalid archive is still read to its end.
            let mut rest = archive.as_slice();
            let mut work = TarballWork::default();
            let read = unpacking(&mut rest, MAX, Some(&spool), limits, 1, &mut work).unwrap();
            assert_eq!((read.len(), rest.len()), (archive.len(), 0));
            // An error of the connection comes before one of the archive.
            let broken = archive.chain(Broken);
            let err = unpacking(broken, MAX, Some(&spool), limits, 1, &mut work).unwrap_err();
            assert_eq!(err.to_string(), "connection lost");
            // What was unpacked until then counts: the whole pieces, or nothing without
            // a second thread.
            let pieces = &archive[..archive.len() / COPY * COPY];
            let expected = match NO_THREAD.get() {
                true => TarballWork::default(),
                false => after(pieces, Some(&spool), None, limits).1,
            };
            assert_eq!(work, expected);
            assert!(!SpoolError::is_in(&err));
        }
        // An endless one stops after one byte more.
        let mut endless = valid.as_slice().chain(io::repeat(1));
        let mut work = TarballWork::default();
        let max = valid.len() + 9;
        let read = unpacking(&mut endless, max, Some(&spool), limits, 1, &mut work).unwrap();
        assert_eq!(read.len(), valid.len() + 10);
        assert!(is_empty(&dir));
    });
}

#[test]
fn a_failure_of_the_disk_is_reported_after_the_transfer() {
    both(|| {
        let dir = tempfile::tempdir().unwrap();
        let gone = Spool::new(dir.path().join("gone"));
        let limits = TarballLimits::default();
        let archive = gzip(&tar(BIG));
        let mut rest = archive.as_slice();
        let mut work = TarballWork::default();
        let read = unpacking(&mut rest, MAX, Some(&gone), limits, 1, &mut work).unwrap();
        assert!(rest.is_empty());
        let err = read.finish(None, &mut work).unwrap_err();
        assert!(SpoolError::is_in(&err));
        assert!(work.bytes > 0);
        let expected = after(&archive, Some(&gone), None, limits);
        assert_eq!(outcome(Err(err), work), expected);
    });
}

#[test]
fn a_panic_of_the_reader_does_not_hang() {
    both(|| {
        struct Panics;
        impl Read for Panics {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("stopped")
            }
        }
        let archive = gzip(&tar(10));
        let read = panic::AssertUnwindSafe(|| {
            let mut work = TarballWork::default();
            let limits = TarballLimits::default();
            Download::read_unpacking(archive.chain(Panics), MAX, None, limits, &mut work)
        });
        assert!(panic::catch_unwind(read).is_err());
    });
}
