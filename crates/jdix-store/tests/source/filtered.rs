use super::{Entry, ErrorKind, LargeSource, entry, pack, pin};
use jdix_store::source::{SourceTrace, nar_from_files};
use sha2::{Digest, Sha256};
use std::io;

// Siblings around `/`, which sorts after ` `, `-` and `.` but before `0`.
// Whole paths in byte order would separate `foo` from `foo/sub`.
const NAMES: [&str; 7] = [
    "proj/fo",
    "proj/foo/sub",
    "proj/foo bar",
    "proj/foo-bar",
    "proj/foo.z",
    "proj/foo0",
    "proj-x",
];

fn siblings() -> Vec<u8> {
    nar_from_files(NAMES.map(|name| (name, b"".as_slice(), false))).unwrap()
}

fn names(source: &LargeSource<'_>, dir: &str) -> Vec<String> {
    source
        .read_dir(dir)
        .unwrap()
        .map(|(name, _)| String::from_utf8_lossy(name).into_owned())
        .collect()
}

#[test]
fn listings_follow_name_order_around_the_separator() {
    let nar = siblings();
    let source = LargeSource::verify(&nar, &pin(&nar)).unwrap();
    assert_eq!(names(&source, ""), ["proj", "proj-x"]);
    assert_eq!(
        names(&source, "proj"),
        ["fo", "foo", "foo bar", "foo-bar", "foo.z", "foo0"]
    );
    assert_eq!(names(&source, "proj/foo"), ["sub"]);
}

#[test]
fn listings_skip_runs_of_descendants_of_any_length() {
    for count in 0..40 {
        let below: Vec<_> = (0..count).map(|i| format!("b/{i:02}/x/y")).collect();
        let mut files: Vec<_> = below.iter().map(String::as_str).collect();
        files.extend(["a", "b-/x", "b/only", "c/z", "d"]);
        let nar = nar_from_files(files.iter().map(|name| (*name, b"1".as_slice(), false))).unwrap();
        let source = LargeSource::verify(&nar, &pin(&nar)).unwrap();
        assert_eq!(names(&source, ""), ["a", "b", "b-", "c", "d"], "{count}");
        assert_eq!(names(&source, "b").len(), count + 1);
        assert_eq!(names(&source, "c"), ["z"]);
    }
}

#[test]
fn listings_are_traced_without_the_descendants_they_skip() {
    let nar = siblings();
    let trace = SourceTrace::new();
    let source = LargeSource::verify(&nar, &pin(&nar))
        .unwrap()
        .traced(&trace);
    source.read_dir("proj").unwrap().for_each(drop);
    let reads = trace.reads();
    assert_eq!(reads.listings, [b"proj".to_vec()].into());
    assert_eq!(reads.entries, [b"proj".to_vec()].into());
    assert!(reads.subtrees.is_empty() && !reads.identity);
}

#[test]
fn filters_visit_accepted_directories_before_their_next_sibling() {
    let nar = siblings();
    let source = LargeSource::verify(&nar, &pin(&nar)).unwrap();
    let mut calls = Vec::new();
    let (path, bytes) = source
        .filtered_path("proj", "proj", |child, entry, size| {
            calls.push((
                String::from_utf8(child.to_vec()).unwrap(),
                matches!(entry, Entry::Directory),
                size,
            ));
            Ok(true)
        })
        .unwrap();
    // "(", "type", "regular", "contents", an empty body and ")".
    let leaf = 5 * 16 + 8;
    assert_eq!(
        calls,
        [
            ("proj/fo", false, leaf),
            ("proj/foo", true, 0),
            ("proj/foo/sub", false, leaf),
            ("proj/foo bar", false, leaf),
            ("proj/foo-bar", false, leaf),
            ("proj/foo.z", false, leaf),
            ("proj/foo0", false, leaf),
        ]
        .map(|(name, directory, size)| (name.to_owned(), directory, size))
    );
    // Observed with Nix 2.36.0.
    assert_eq!(path, "/nix/store/cr8bmfy0bs6ajwhzn6g831cbcy1bvxzr-proj");
    // A filter that keeps everything repeats the archive of a plain copy.
    assert_eq!(
        Some(bytes),
        source.copied_nar_metered("proj", |_| Ok(())).unwrap()
    );
}

fn nested() -> Vec<u8> {
    nar_from_files([
        ("a/drop/deep/x", b"1".as_slice(), false),
        ("a/drop/y", b"2", false),
        ("a/drop-not", b"3", false),
        ("a/run", b"4", true),
        ("a/sub/drop", b"5", false),
        ("a/sub/keep", b"6", false),
        ("z", b"7", false),
    ])
    .unwrap()
}

#[test]
fn rejected_directories_hide_and_never_offer_their_entries() {
    let nar = nested();
    let trace = SourceTrace::new();
    let source = LargeSource::verify(&nar, &pin(&nar))
        .unwrap()
        .traced(&trace);
    let mut offered = Vec::new();
    let keep = |child: &[u8]| !child.ends_with(b"/drop");
    let (path, digest, size) = source
        .filtered_digest("a", "copy", |child, _, _| {
            offered.push(String::from_utf8(child.to_vec()).unwrap());
            Ok(keep(child))
        })
        .unwrap();
    assert_eq!(
        offered,
        [
            "a/drop",
            "a/drop-not",
            "a/run",
            "a/sub",
            "a/sub/drop",
            "a/sub/keep"
        ]
    );
    // Neither a rejected directory nor a rejected file was read.
    let reads = trace.reads();
    let paths = |names: &[&str]| names.iter().map(|name| name.as_bytes().to_vec()).collect();
    assert_eq!(reads.listings, paths(&["a", "a/sub"]));
    assert_eq!(
        reads.entries,
        paths(&["a", "a/drop-not", "a/run", "a/sub/keep"])
    );
    assert!(reads.subtrees.is_empty() && !reads.identity);

    let expected = nar_from_files([
        ("drop-not", b"3".as_slice(), false),
        ("run", b"4", true),
        ("sub/keep", b"6", false),
    ])
    .unwrap();
    assert_eq!(digest, <[u8; 32]>::from(Sha256::digest(&expected)));
    assert_eq!(size, expected.len());
    assert_eq!(
        source
            .filtered_path("a", "copy", |child, _, _| Ok(keep(child)))
            .unwrap(),
        (path, expected)
    );
}

#[test]
fn emptied_directories_and_links_stay_in_the_archive() {
    let mut nar = pack(&[b"nix-archive-1", b"(", b"type", b"directory"]);
    nar.extend(entry(b"dir", b"directory"));
    nar.extend(entry(b"file", b"regular"));
    nar.extend(pack(&[b"contents", b"1", b")", b")", b")", b")"]));
    nar.extend(entry(b"link", b"symlink"));
    nar.extend(pack(&[b"target", b"dir/file", b")", b")", b")"]));
    let source = LargeSource::verify(&nar, &pin(&nar)).unwrap();
    let mut expected = pack(&[b"nix-archive-1", b"(", b"type", b"directory"]);
    expected.extend(entry(b"dir", b"directory"));
    expected.extend(pack(&[b")", b")"]));
    expected.extend(entry(b"link", b"symlink"));
    expected.extend(pack(&[b"target", b"dir/file", b")", b")", b")"]));
    let filtered = |keep: fn(&[u8]) -> bool| {
        source
            .filtered_path("", "x", |child, _, _| Ok(keep(child)))
            .unwrap()
            .1
    };
    assert_eq!(filtered(|child| child != b"dir/file"), expected);
    assert_eq!(
        filtered(|_| false),
        pack(&[b"nix-archive-1", b"(", b"type", b"directory", b")"])
    );
}

#[test]
fn roots_are_included_without_asking_the_filter() {
    let mut nar = pack(&[b"nix-archive-1", b"(", b"type", b"directory"]);
    nar.extend(entry(b"file", b"regular"));
    nar.extend(pack(&[b"executable", b"", b"contents", b"1", b")", b")"]));
    nar.extend(entry(b"link", b"symlink"));
    nar.extend(pack(&[b"target", b"file", b")", b")"]));
    nar.extend(entry(b"loop", b"symlink"));
    nar.extend(pack(&[b"target", b"loop", b")", b")", b")"]));
    let source = LargeSource::verify(&nar, &pin(&nar)).unwrap();
    let never = |_: &[u8], _: &Entry<'_>, _| -> io::Result<bool> { panic!("called for a root") };
    let expected = pack(&[
        b"nix-archive-1",
        b"(",
        b"type",
        b"regular",
        b"executable",
        b"",
        b"contents",
        b"1",
        b")",
    ]);
    for path in ["file", "link"] {
        let (_, bytes) = source.filtered_path(path, "copy", never).unwrap();
        assert_eq!(bytes, expected, "{path}");
    }
    let missing = source.filtered_digest("missing", "copy", never);
    assert_eq!(missing.unwrap_err().kind(), ErrorKind::NotFound);
    assert!(source.filtered_digest("loop", "copy", never).is_err());
}

#[test]
fn filter_errors_stop_the_walk_before_the_name_is_checked() {
    let nar = nested();
    let source = LargeSource::verify(&nar, &pin(&nar)).unwrap();
    let mut calls = 0;
    let err = source
        .filtered_digest("a", "bad name", |_, _, _| {
            calls += 1;
            if calls == 2 {
                return Err(io::Error::other("stop"));
            }
            Ok(false)
        })
        .unwrap_err();
    assert_eq!((calls, err.to_string().as_str()), (2, "stop"));
    let err = source
        .filtered_path("a", "bad name", |_, _, _| Ok(true))
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
}
