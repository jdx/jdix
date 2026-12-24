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

/// The local names of `objects` in a prefix of `len` bytes, all different also
/// where the file system ignores case.
fn names(len: usize, objects: &[StoreObject]) -> Vec<String> {
    let prefix = Path::new("/").join("p".repeat(len - 1));
    let paths = Paths::new(&prefix, objects).unwrap();
    let names: Vec<_> = objects
        .iter()
        .map(|object| {
            let path = &paths.by_source[&object.store_path];
            assert_eq!(path.as_os_str().len(), object.store_path.len());
            path.file_name().unwrap().to_str().unwrap().to_owned()
        })
        .collect();
    let folded: BTreeSet<_> = names.iter().map(|name| name.to_ascii_lowercase()).collect();
    assert_eq!(folded.len(), objects.len());
    names
}

#[test]
fn one_byte_capacity_is_case_insensitive_and_independent_of_other_widths() {
    let mut objects: Vec<_> = (0..32).map(|i| object(i, "x")).collect();
    objects.extend((0..33).map(|i| object(i, "yz")));
    names(43, &objects);

    objects.push(object(32, "x"));
    assert_eq!(
        Paths::new(&prefix(), &objects).err().unwrap().kind(),
        ErrorKind::Unsupported
    );
}

/// The digits before the name: a digest, then a number in store path order.
#[test]
fn names_end_like_the_store_path_as_long_as_there_is_room() {
    let objects: Vec<_> = (0..40).map(|i| object(i, "Tool-1.0")).collect();
    for len in 2..=40 {
        for name in names(len, &objects) {
            assert_eq!(name.len(), 42 - len + "-Tool-1.0".len());
            assert!(name.ends_with("-Tool-1.0"), "{len}: {name}");
        }
    }
    assert_ne!(names(34, &objects)[1], "AAAAAAAB-Tool-1.0");
    assert_eq!(names(35, &objects)[1], "AAAAAAB-Tool-1.0");
    // 40 objects need two digits.
    assert_eq!(names(41, &objects)[33], "BBTool-1.0");
    assert_eq!(names(45, &objects)[33], "BB-1.0");
    assert_eq!(names(49, &objects)[33], "BB");
    assert_eq!(names(41, &objects[..32])[31], "7-Tool-1.0");
}

/// `foo` and `foo-lib` are often in one closure, and a file can name a path of
/// `foo` with `-lib` after it.
#[test]
fn no_name_continues_another_if_that_can_be_avoided() {
    let mut objects: Vec<_> = (0..33).map(|i| object(i, "foo")).collect();
    objects.extend((0..33).map(|i| object(i + 40, "foo-lib")));
    for len in 25..=44 {
        let names = names(len, &objects);
        let suffixed = |name: &String| names.contains(&format!("{name}-lib"));
        assert!(!names.iter().any(suffixed), "{len}: {names:?}");
    }
}

/// There are not enough digits for each of 47 objects to have its own, but the
/// names with only one byte can.
#[test]
fn short_names_get_digits_of_their_own() {
    let mut objects: Vec<_> = (0..20).map(|i| object(i, "p?q=1")).collect();
    objects.extend((20..40).map(|i| object(i, "php-8.5")));
    objects.extend((40..47).map(|i| object(i, "x")));
    let names = names(43, &objects);
    let (long, short) = names.split_at(40);
    for short in short {
        assert_eq!(short.len(), 1);
        assert!(
            !long.iter().any(|long| long.starts_with(short)),
            "{names:?}"
        );
    }
}

#[test]
fn names_are_independent_of_input_order() {
    let objects = jq();
    let mut reversed = objects.clone();
    reversed.reverse();
    for len in [25, 40, 45, 50] {
        let prefix = Path::new("/").join("p".repeat(len - 1));
        let [first, second] =
            [&objects, &reversed].map(|objects| Paths::new(&prefix, objects).unwrap().by_source);
        assert_eq!(first, second);
    }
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
fn names_from_digests_stay_the_same() {
    assert_eq!(names(25, &jq())[0], "XDGLYQZFUC63BXEFO-jq-1.8.2");
}
