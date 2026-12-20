use super::{Paths, input, jq, private, private_prefix, relocate};
use crate::StoreObject;
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

fn object(index: usize, name: &str) -> StoreObject {
    let alphabet = b"0123456789abcdfghijklmnpqrsvwxyz";
    let hash = format!(
        "{}{}{}",
        "0".repeat(30),
        alphabet[index / alphabet.len()] as char,
        alphabet[index % alphabet.len()] as char
    );
    StoreObject {
        store_path: format!("/nix/store/{hash}-{name}"),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    }
}

// A single-character output name leaves one alias byte at this prefix.
fn prefix() -> PathBuf {
    Path::new("/").join("p".repeat(42))
}

#[test]
fn one_byte_capacity_is_case_insensitive_and_independent_of_other_widths() {
    let mut objects: Vec<_> = (0..32).map(|i| object(i, "x")).collect();
    objects.extend((0..33).map(|i| object(i, "yz")));
    let prefix = prefix();
    let paths = Paths::new(&prefix, &objects).unwrap();
    let folded: BTreeSet<_> = paths
        .by_source
        .values()
        .map(|path| {
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .to_ascii_lowercase()
        })
        .collect();
    assert_eq!(folded.len(), objects.len());
    for (index, name) in [(0, "A"), (31, "7"), (32, "AA"), (64, "BA")] {
        assert_eq!(
            paths.by_source[&objects[index].store_path],
            prefix.join(name)
        );
    }

    objects.push(object(32, "x"));
    assert_eq!(
        Paths::new(&prefix, &objects).err().unwrap().kind(),
        ErrorKind::Unsupported
    );
}

#[test]
fn mixed_hash_and_compact_aliases_are_independent_of_input_order() {
    let objects = jq();
    let mut reversed = objects.clone();
    reversed.reverse();
    let prefix = Path::new("/").join("p".repeat(25));
    let first = Paths::new(&prefix, &objects).unwrap();
    assert_eq!(
        first.by_source[&objects[0].store_path],
        prefix.join("A".repeat(25))
    );
    assert_eq!(
        first.by_source[&objects[1].store_path]
            .file_name()
            .unwrap()
            .len(),
        37
    );
    let second = Paths::new(&prefix, &reversed).unwrap();
    assert_eq!(first.by_source, second.by_source);
}

#[test]
fn duplicate_full_paths_with_different_nar_hashes_are_invalid() {
    let first = object(0, "x");
    let mut second = first.clone();
    second.nar_hash = format!("sha256:{}", "1".repeat(52));
    assert_eq!(
        Paths::new(&prefix(), &[first, second])
            .err()
            .unwrap()
            .kind(),
        ErrorKind::InvalidData
    );
}

#[test]
fn one_byte_names_are_local_to_a_single_empty_prefix() {
    let source = private();
    let first = private_prefix(43);
    let second = private_prefix(43);
    let a = object(0, "x");
    let b = object(1, "x");
    fs::write(input(source.path(), &a), "first").unwrap();
    fs::write(input(source.path(), &b), "second").unwrap();
    let install = |prefix: &Path, object: &StoreObject| {
        relocate(source.path(), prefix, prefix, std::slice::from_ref(object))
    };
    let left = install(first.path(), &a).unwrap().objects.remove(0);
    assert_eq!(
        install(first.path(), &b).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    let right = install(second.path(), &b).unwrap().objects.remove(0);
    assert_eq!(left.path, first.path().join("A"));
    assert_eq!(right.path, second.path().join("A"));
    assert_eq!(left.source, a);
    assert_eq!(right.source, b);
    assert_ne!(left.tree_sha256, right.tree_sha256);
    assert_eq!(fs::read_to_string(left.path).unwrap(), "first");
}

#[test]
fn hash_aliases_keep_their_version_one_names_at_the_threshold() {
    let objects = jq();
    let prefix = Path::new("/").join("p".repeat(24));
    let paths = Paths::new(&prefix, &objects).unwrap();
    assert_eq!(
        paths.by_source[&objects[0].store_path],
        prefix.join("ZW3MUGB3FHZGQODJSSIIFZZ6FD")
    );
}
