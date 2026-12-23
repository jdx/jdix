//! V8 startup snapshots, laid out as in V8's `snapshot.cc`.

use super::store::{LIB, OUT, TOOL, relocate_file, store_dir};
use super::{Paths, Report, binary, jq, support};
use crate::restore_store;
use std::fs;
use std::path::Path;

/// The versions of V8 in Node.js 18.20.8, 19.9.0 and 20.20.1.
const VERSIONS: [&str; 3] = [NODE, "10.8.168.25-node.16", "11.3.244.8-node.34"];
const NODE: &str = "10.2.154.26-node.39";
const MAGIC: u32 = 0xc0de_0563;

/// Adler-32 from `start`, one byte at a time.
fn adler32(start: u32, bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (start, 0);
    for &byte in bytes {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    b * 65536 + a
}

/// Record the checksum of a whole snapshot.
fn sum(mut snapshot: Vec<u8>) -> Vec<u8> {
    let sum = adler32(0, &snapshot[12..]);
    snapshot[8..12].copy_from_slice(&sum.to_le_bytes());
    snapshot
}

/// A snapshot with a startup part, a read-only part, a shared heap and a
/// context each for the rest of `parts`.
fn snapshot(version: &str, parts: &[Vec<u8>]) -> Vec<u8> {
    let contexts = parts.len() - 3;
    let mut bytes = Vec::new();
    for word in [contexts as u32, 1, 0] {
        bytes.extend(word.to_le_bytes());
    }
    bytes.extend(version.as_bytes());
    bytes.resize(76, 0);
    let mut at = (76 + 4 * (2 + contexts)).next_multiple_of(8);
    let start = at;
    for part in &parts[..parts.len() - 1] {
        at += 8 + part.len();
        bytes.extend((at as u32).to_le_bytes());
    }
    bytes.resize(start, 0);
    for part in parts {
        bytes.extend(MAGIC.to_le_bytes());
        bytes.extend((part.len() as u32).to_le_bytes());
        bytes.extend(part);
    }
    sum(bytes)
}

/// The two snapshots of a `node` program, the second with `process.config`.
fn node(version: &str, path: &str) -> [Vec<u8>; 2] {
    let part = |text: &str| [b"\x01\x02", text.as_bytes(), b"\0\x03"].concat();
    let config = part(&format!("{path}\0\0-L{path}/lib"));
    // Longer than the sums can go without a division.
    let heap = vec![0xff; 20_000];
    let plain = part("");
    [
        snapshot(version, &[plain.clone(), heap.clone(), vec![], plain]),
        snapshot(
            version,
            &[config, heap, vec![], vec![7; 5], vec![], part("a"), vec![9]],
        ),
    ]
}

/// The bytes around the snapshots, in a program that names `path` too.
fn program(mut image: Vec<u8>, path: &str, snapshots: &[Vec<u8>]) -> Vec<u8> {
    image.extend(b"10.2.154.26-node.39\0");
    for snapshot in snapshots {
        image.extend(snapshot);
        image.extend(format!("\0{path}/share\x0010.2.").as_bytes());
    }
    image
}

/// Rewrite `bytes` for a prefix. Returns them and what `source` became.
fn rewritten(mut bytes: Vec<u8>, source: &str) -> (Vec<u8>, String) {
    let paths = Paths::new(Path::new("/home/test/.p"), &jq()).unwrap();
    binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
    (bytes, paths.by_source[source].to_str().unwrap().to_owned())
}

#[test]
fn a_changed_snapshot_gets_a_new_checksum() {
    // The usual sum starts from 1.
    assert_eq!(adler32(1, b"Wikipedia"), 0x11e6_0398);
    let source = &jq()[0].store_path;
    let elf = |path: &str| support::elf(&format!("{path}/ld.so"), path);
    let macho = |path: &str| support::macho(&format!("{path}/lib/a.dylib"), path);
    for image in [&elf as &dyn Fn(&str) -> Vec<u8>, &macho] {
        // The versions together, the last one first.
        let file = |path: &str| {
            let snapshots = VERSIONS.iter().rev().flat_map(|v8| node(v8, path));
            program(image(path), path, &snapshots.collect::<Vec<_>>())
        };
        let (new, local) = rewritten(file(source), source);
        assert_ne!(&local, source);
        assert!(new == file(&local));
    }
}

#[test]
fn anything_but_a_valid_snapshot_keeps_its_bytes() {
    let source = &jq()[0].store_path;
    let valid = node(NODE, source)[1].clone();
    // With a right checksum over the change.
    let changed = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut bytes = valid.clone();
        change(&mut bytes);
        sum(bytes)
    };
    let word = |at: usize, value: u32| {
        changed(&|bytes| bytes[at..at + 4].copy_from_slice(&value.to_le_bytes()))
    };
    let mut wrong_sum = valid.clone();
    wrong_sum[8] ^= 1;
    let mut cases = vec![
        wrong_sum,
        // No contexts, another number of them, or too many.
        word(0, 0),
        word(0, 3),
        word(0, 5),
        word(0, u32::MAX),
        // Its strings' hashes are stored.
        word(4, 0),
        // The read-only part starts elsewhere, or the shared heap does.
        word(76, 0),
        word(80, u32::MAX),
        // The startup part's magic number and length.
        word(104, 0xc0dd_0563),
        word(104, 0xc0de_0564),
        word(108, 0),
        word(108, u32::MAX),
        // Text after the version.
        changed(&|bytes| bytes[75] = b'x'),
        // The last part goes on after the end of the file.
        valid[..valid.len() - 1].to_vec(),
    ];
    // V8 versions that do not compare the checksum, and no versions.
    for version in [
        "10.7.193.13-node.16",
        "11.8.172.17-node.20",
        "12.4.254.21-node.33",
        "10.2.154",
        "10.2..1",
        "10.2.x.1",
    ] {
        cases.push(node(version, source)[1].clone());
    }
    for (i, case) in cases.iter().enumerate() {
        let mut file = support::elf("/lib/ld.so", "");
        file.extend(case);
        let (new, local) = rewritten(file.clone(), source);
        // As in any other data, only the paths change.
        let mut expected = file;
        while let Some(at) = memchr::memmem::find(&expected, source.as_bytes()) {
            expected[at..at + local.len()].copy_from_slice(local.as_bytes());
        }
        assert!(new == expected, "case {i}");
    }
}

#[test]
fn a_renamed_store_directory_and_a_restored_output_keep_checksums_right() {
    let file = |path: &str| {
        let image = support::elf(&format!("{path}/ld.so"), path);
        program(image, path, &node(NODE, path))
    };
    let store = store_dir();
    let local = |path: &str| path.replace("/nix/store", store.path().to_str().unwrap());
    let (new, _) = relocate_file(&store, &file(TOOL)).unwrap();
    assert!(new == file(&local(TOOL)));

    let built = store.path().join(&OUT["/nix/store/".len()..]);
    fs::write(&built, file(&local(LIB))).unwrap();
    let target = tempfile::tempdir().unwrap();
    let target = target.path().join("restored");
    restore_store(&built, &target, store.path(), &[]).unwrap();
    assert!(fs::read(target).unwrap() == file(LIB));
}
