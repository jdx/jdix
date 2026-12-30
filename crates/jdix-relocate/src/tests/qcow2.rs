//! Disk images in QCOW2 format, made as its specification describes them.

use super::jq;
use crate::binary::qcow2::check;

/// The smallest cluster.
const CLUSTER: usize = 512;
const ONCE: u64 = 1 << 63;

// Where the parts are, in clusters.
const L1: usize = 1;
const REFCOUNTS: usize = 2;
const BLOCK: usize = 3;
const L2: usize = 4;
const DATA: usize = 6;

fn is_plain(image: &[u8]) -> bool {
    check(image).is_ok()
}

fn put(image: &mut [u8], at: usize, bytes: &[u8]) {
    image[at..at + bytes.len()].copy_from_slice(bytes);
}

fn long(image: &mut [u8], at: usize, value: u64) {
    put(image, at, &value.to_be_bytes());
}

fn word(image: &mut [u8], at: usize, value: u32) {
    put(image, at, &value.to_be_bytes());
}

fn offset(cluster: usize) -> u64 {
    (cluster * CLUSTER) as u64
}

/// The header, the tables of the first level and the reference counts for
/// `used` clusters of `len`.
fn base(version: u32, used: usize, len: usize) -> Vec<u8> {
    let mut image = vec![0; len * CLUSTER];
    put(&mut image, 0, b"QFI\xfb");
    word(&mut image, 4, version);
    word(&mut image, 20, 9);
    // Two tables of the second level, with 64 clusters each.
    long(&mut image, 24, offset(100));
    word(&mut image, 36, 2);
    long(&mut image, 40, offset(L1));
    long(&mut image, 48, offset(REFCOUNTS));
    word(&mut image, 56, 1);
    if version == 3 {
        word(&mut image, 96, 4);
        word(&mut image, 100, 104);
    }
    long(&mut image, REFCOUNTS * CLUSTER, offset(BLOCK));
    count(&mut image, used);
    image
}

/// Record that the first `used` clusters have one use.
fn count(image: &mut [u8], used: usize) {
    for n in 0..used {
        image[BLOCK * CLUSTER + 2 * n + 1] = 1;
    }
}

/// A disk without data.
pub(super) fn empty() -> Vec<u8> {
    base(2, L2, L2)
}

/// A disk with four clusters of data: the last of the first table, the first
/// two of the second one, which are in the file the other way round, and one
/// further on.
fn full(version: u32, data: [&[u8]; 4]) -> Vec<u8> {
    let mut image = base(version, DATA + 4, DATA + 4);
    for n in 0..2 {
        long(&mut image, L1 * CLUSTER + 8 * n, offset(L2 + n) | ONCE);
    }
    for (at, cluster) in [(63, 0), (64, 2), (65, 1), (70, 3)] {
        let entry = L2 * CLUSTER + 8 * at;
        long(&mut image, entry, offset(DATA + cluster) | ONCE);
    }
    for (data, cluster) in data.into_iter().zip([0, 2, 1, 3]) {
        put(&mut image, (DATA + cluster) * CLUSTER, data);
    }
    image
}

/// A disk with `data`.
pub(super) fn with(data: &[u8]) -> Vec<u8> {
    full(2, [data, b"", b"", b""])
}

/// A cluster that ends with `text`.
fn ending(text: &[u8]) -> Vec<u8> {
    let mut cluster = vec![b'.'; CLUSTER - text.len()];
    cluster.extend(text);
    cluster
}

#[test]
fn a_disk_image_that_hides_nothing_is_plain() {
    assert!(is_plain(&empty()));
    for version in [2, 3] {
        assert!(is_plain(&base(version, L2, L2)));
        // An unused cluster, and a last one that is cut.
        assert!(is_plain(&base(version, L2, L2 + 3)));
        assert!(is_plain(&base(version, L2, L2 + 3)[..L2 * CLUSTER + 7]));
        assert!(is_plain(&full(
            version,
            [b"one", b"two", b"three", b"four"]
        )));
    }
    // The empty image is one of those that look like LZMA.
    assert!(empty()[13] == 0);

    let mut image = full(3, [b"one", b"two", b"three", b"four"]);
    // Lazy reference counts, the type of compression that is the default, and
    // the names of features.
    long(&mut image, 80, 1);
    word(&mut image, 100, 112);
    word(&mut image, 112, 0x6803_f857);
    word(&mut image, 116, 48);
    put(&mut image, 122, b"dirty bit");
    // Clusters of zeros, one with a place in the file.
    let entry = L2 * CLUSTER;
    long(&mut image, entry, 1);
    long(&mut image, entry + 8 * 63, offset(DATA) | ONCE | 1);
    assert!(is_plain(&image));
}

#[test]
fn a_disk_image_with_a_store_path_is_refused() {
    let path = jq()[0].store_path.clone().into_bytes();
    let wide: Vec<u8> = path.iter().flat_map(|&byte| [byte, 0]).collect();
    for path in [&path, &wide] {
        assert!(!is_plain(&with(path)));
        let (start, end) = path.split_at(20);
        let start = ending(start);
        // From one cluster of the disk to the next one, which is before it or
        // further behind it in the file.
        assert!(!is_plain(&full(3, [&start, end, b"", b""])));
        assert!(!is_plain(&full(3, [b"", &start, end, b""])));
        // These clusters aren't beside each other in the disk.
        assert!(is_plain(&full(3, [b"", b"", &start, end])));
    }
    // In the name of a feature.
    let mut image = base(3, L2, L2);
    word(&mut image, 104, 0x6803_f857);
    word(&mut image, 108, 48 * 2);
    assert!(is_plain(&image));
    put(&mut image, 114, &path);
    assert!(!is_plain(&image));
}

#[test]
fn a_disk_image_with_a_compressed_file_is_refused() {
    for head in [
        &b"\x1f\x8b\x08"[..],
        b"\xfd7zXZ\0",
        b"\x28\xb5\x2f\xfd",
        b"hsqs",
    ] {
        assert!(!is_plain(&with(head)));
        assert!(!is_plain(&full(3, [b"", b"", b"", head])));
    }
}

/// Change one number in an image that is fine.
#[test]
fn a_disk_image_with_anything_unclear_is_refused() {
    type Change = fn(&mut Vec<u8>);
    let both: [(&str, Change); 33] = [
        ("magic number", |i| i[3] = 0),
        ("version 1", |i| word(i, 4, 1)),
        ("version 4", |i| word(i, 4, 4)),
        ("backing file", |i| long(i, 8, 400)),
        ("size of a backing file's name", |i| word(i, 16, 5)),
        ("small clusters", |i| word(i, 20, 8)),
        ("large clusters", |i| word(i, 20, 22)),
        ("impossible clusters", |i| word(i, 20, 64)),
        ("larger disk than its table", |i| long(i, 24, offset(129))),
        ("largest disk", |i| long(i, 24, u64::MAX)),
        ("data behind the disk", |i| long(i, 24, offset(70))),
        ("AES", |i| word(i, 32, 1)),
        ("LUKS", |i| word(i, 32, 2)),
        ("table in the header", |i| long(i, 40, 0)),
        ("table that isn't aligned", |i| long(i, 40, offset(1) + 8)),
        ("table outside", |i| long(i, 40, offset(DATA + 4))),
        ("table far outside", |i| long(i, 40, u64::MAX - 511)),
        ("long table", |i| word(i, 36, u32::MAX)),
        ("reference counts outside", |i| word(i, 56, u32::MAX)),
        ("no reference counts", |i| word(i, 56, 0)),
        ("reference counts in a table", |i| long(i, 48, offset(L1))),
        ("snapshot", |i| word(i, 60, 1)),
        ("place of snapshots", |i| long(i, 64, offset(DATA))),
        ("rest of a table", |i| i[L1 * CLUSTER + 16] = 1),
        ("rest of the header's cluster", |i| i[CLUSTER - 1] = 1),
        ("no block of reference counts", |i| {
            long(i, REFCOUNTS * CLUSTER, 0);
        }),
        ("reserved bit of reference counts", |i| {
            i[REFCOUNTS * CLUSTER + 7] = 1;
        }),
        ("cluster with two uses", |i| i[BLOCK * CLUSTER + 1] = 2),
        ("cluster without a use", |i| i[BLOCK * CLUSTER + 1] = 0),
        ("reference count behind the end", |i| {
            i[(BLOCK + 1) * CLUSTER - 1] = 1;
        }),
        ("data without a use", |i| {
            i.extend([0; CLUSTER]);
            i.extend([1; CLUSTER]);
        }),
        ("cut data", |i| i.truncate(i.len() - 1)),
        ("cut header", |i| i.truncate(60)),
    ];
    let third: [(&str, Change); 16] = [
        ("dirty", |i| long(i, 72, 1)),
        ("corrupt", |i| long(i, 72, 2)),
        ("external data file", |i| long(i, 72, 4)),
        ("type of compression", |i| long(i, 72, 8)),
        ("extended entries", |i| long(i, 72, 16)),
        ("unknown incompatible feature", |i| long(i, 72, 1 << 40)),
        ("unknown compatible feature", |i| long(i, 80, 2)),
        ("bitmaps", |i| long(i, 88, 1)),
        ("wide reference counts", |i| word(i, 96, 5)),
        ("short header", |i| word(i, 100, 96)),
        ("long header", |i| word(i, 100, 120)),
        ("zstd", |i| {
            word(i, 100, 112);
            i[104] = 1;
        }),
        ("format of a backing file", |i| word(i, 104, 0xe279_2aca)),
        ("extension of an unknown type", |i| word(i, 104, 5)),
        ("two tables with names", |i| {
            word(i, 104, 0x6803_f857);
            word(i, 112, 0x6803_f857);
        }),
        ("long extension", |i| {
            word(i, 104, 0x6803_f857);
            word(i, 108, 48 << 20);
        }),
    ];
    // Entries of both levels, instead of one that is fine.
    let entries = [
        ("compressed", offset(DATA) | 1 << 62),
        ("compressed and used once", offset(DATA) | 1 << 62 | ONCE),
        ("not used once", offset(DATA)),
        ("reserved low bit", offset(DATA) | ONCE | 2),
        ("reserved high bit", offset(DATA) | ONCE | 1 << 56),
        ("nowhere", ONCE),
        ("not aligned", offset(DATA) | ONCE | 256),
        ("in use", offset(DATA + 1) | ONCE),
        ("in the tables", offset(REFCOUNTS) | ONCE),
        ("outside", offset(DATA + 4) | ONCE),
        ("far outside", ((1 << 56) - 512) | ONCE),
    ];
    for version in [2, 3] {
        let fine = || full(version, [b"one", b"two", b"three", b"four"]);
        assert!(is_plain(&fine()));
        let more = if version == 3 { &third[..] } else { &[] };
        for (what, change) in both.iter().chain(more) {
            let mut image = fine();
            change(&mut image);
            assert!(!is_plain(&image), "version {version}: {what}");
        }
        for (what, entry) in entries {
            for at in [L1 * CLUSTER, L2 * CLUSTER + 8 * 63] {
                let mut image = fine();
                long(&mut image, at, entry);
                assert!(!is_plain(&image), "version {version}: {what} at {at}");
            }
        }
    }
    // Zeros have no mark in version 2.
    let mut image = with(b"");
    long(&mut image, L2 * CLUSTER, 1);
    assert!(!is_plain(&image));
    // Every beginning of an image, and nothing.
    let image = empty();
    for len in 0..image.len() {
        assert!(!is_plain(&image[..len]), "{len}");
    }
}

/// Anything could be in it otherwise.
#[test]
fn a_table_with_names_of_features_has_nothing_else() {
    let with = |entry: &[u8]| {
        let mut image = base(3, L2, L2);
        word(&mut image, 104, 0x6803_f857);
        word(&mut image, 108, 48 * 2);
        put(&mut image, 112, b"\0\x01corrupt bit");
        put(&mut image, 112 + 48, entry);
        check(&image)
    };
    let long = [&b"\x02\x3f"[..], &[b'~'; 46]].concat();
    for fine in [&b"\x01\0lazy refcounts"[..], &long, b""] {
        assert_eq!(with(fine), Ok(()));
    }
    for wrong in [
        &b"\x03\0type"[..],
        b"\0\x40bit",
        b"\0\0\x1f\x8b\x08",
        b"\0\0two\0names",
        b"\0\0line\n",
        "\0\0\u{e9}".as_bytes(),
    ] {
        let why = with(wrong).unwrap_err();
        assert!(why.contains("names of features"), "{why}");
    }
    let mut image = base(3, L2, L2);
    word(&mut image, 104, 0x6803_f857);
    word(&mut image, 108, 47);
    assert!(!is_plain(&image));
}

#[test]
fn the_error_says_what_is_in_a_disk_image() {
    type Change = fn(&mut Vec<u8>);
    let kinds: [(&str, Change); 9] = [
        ("a store path", |i| {
            put(i, DATA * CLUSTER, jq()[0].store_path.as_bytes());
        }),
        ("an unknown version", |i| word(i, 4, 4)),
        ("a backing file", |i| long(i, 8, 400)),
        ("encryption", |i| word(i, 32, 2)),
        ("snapshots", |i| word(i, 60, 1)),
        ("features that aren't supported", |i| long(i, 72, 4)),
        ("a compressed cluster", |i| {
            long(i, L2 * CLUSTER + 8 * 63, offset(DATA) | 1 << 62);
        }),
        ("a compressed file or an archive", |i| {
            put(i, DATA * CLUSTER, b"\x1f\x8b\x08");
        }),
        ("wrong reference counts", |i| i[BLOCK * CLUSTER + 1] = 2),
    ];
    for (why, change) in kinds {
        let mut image = full(3, [b"one", b"two", b"three", b"four"]);
        change(&mut image);
        assert_eq!(check(&image), Err(why));
    }
}
