//! Which patches are applied, and that all others leave the source as it is.
use super::super::patches::{Patched, apply_texts};
use super::*;

const TEXT: &str = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";

fn source() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("cmd/sub")).unwrap();
    for name in ["a", "cmd/a"] {
        fs::write(dir.path().join(name), TEXT).unwrap();
    }
    std::os::unix::fs::symlink("a", dir.path().join("link")).unwrap();
    std::os::unix::fs::symlink("cmd", dir.path().join("folder")).unwrap();
    dir
}

fn apply(dir: &str, texts: &[&str]) -> Patched {
    let source = source();
    let texts: Vec<_> = texts.iter().map(|text| text.as_bytes().to_vec()).collect();
    apply_texts(source.path(), dir, &texts).ok().unwrap()
}

fn patch(name: &str, hunk: &str) -> String {
    format!("--- old/{name}\t2024-01-01 00:00:00\n+++ new/{name}\t2024-01-01 00:00:00\n{hunk}")
}

#[track_caller]
fn assert_changed(patched: &Patched, name: &str, text: &str) {
    let changed = patched.get(name).flatten().map(String::from_utf8_lossy);
    assert_eq!(changed.as_deref(), Some(text));
    assert!(!patched.partial);
}

#[test]
fn applies_patches_in_their_order_in_the_source_root() {
    let first = patch("a", "@@ -2,3 +2,3 @@\n 2\n-3\n+x\n 4\n");
    let second = patch("a", "@@ -2,3 +2,4 @@\n 2\n-x\n+y\n+z\n 4\n");
    let both = apply("cmd", &[&first, &second]);
    assert_changed(&both, "cmd/a", "1\n2\ny\nz\n4\n5\n6\n7\n8\n9\n");
    assert!(both.get("a").is_none());
    // The second one needs the first.
    let wrong = apply("cmd", &[&second, &first]);
    assert!(wrong.partial && wrong.is_empty());
}

#[test]
fn finds_a_hunk_at_another_line() {
    for at in [1, 3, 5, 6] {
        let hunk = format!("@@ -{at},3 +{at},3 @@\n 4\n-5\n+x\n 6\n");
        let patched = apply("", &[&patch("a", &hunk)]);
        assert_changed(&patched, "a", "1\n2\n3\n4\nx\n6\n7\n8\n9\n");
    }
    // The next hunk moves with the first.
    let hunks = "@@ -1,3 +1,3 @@\n 2\n-3\n+x\n 4\n@@ -5,3 +5,2 @@\n 6\n-7\n 8\n";
    let patched = apply("", &[&patch("a", hunks)]);
    assert_changed(&patched, "a", "1\n2\nx\n4\n5\n6\n8\n9\n");
}

#[test]
fn makes_and_removes_files() {
    let new =
        "--- /dev/null\n+++ b/sub/new\n@@ -0,0 +1,2 @@\n+a\n+b\n\\ No newline at end of file\n";
    assert_changed(&apply("cmd", &[new]), "cmd/sub/new", "a\nb");
    let old: String = TEXT.lines().map(|line| format!("-{line}\n")).collect();
    let gone = format!("--- a/a\n+++ /dev/null\n@@ -1,9 +0,0 @@\n{old}");
    let patched = apply("", &[&gone]);
    assert_eq!(patched.get("a"), Some(None));
    assert!(!patched.partial);

    let source = source();
    let to = tempfile::tempdir().unwrap();
    let to = to.path().join("copy");
    let texts = [gone.into_bytes(), new.as_bytes().to_vec()];
    let patched = apply_texts(source.path(), "", &texts).ok().unwrap();
    patched.write(source.path(), &to).unwrap();
    assert!(!to.join("a").exists());
    assert_eq!(fs::read(to.join("sub/new")).unwrap(), b"a\nb");
    assert_eq!(fs::read_to_string(to.join("cmd/a")).unwrap(), TEXT);
    assert_eq!(fs::read_link(to.join("link")).unwrap(), Path::new("a"));
    assert!(!source.path().join("sub").exists());
}

#[test]
fn leaves_out_what_does_not_fit_or_is_unknown() {
    let good = "@@ -2,3 +2,3 @@\n 2\n-3\n+x\n 4\n";
    let wrong = "@@ -2,3 +2,3 @@\n 2\n-0\n+x\n 4\n";
    let long = format!("@@ -1,3 +1,3 @@\n 1\n-2\n+x\n 3\n{wrong}");
    for text in [
        patch("a", wrong),
        // One hunk fits, but not the next.
        patch("a", &long),
        patch("none", good),
        patch("../a", good),
        patch("cmd/../a", good),
        patch("cmd//a", good),
        patch("link", good),
        patch("folder/a", good),
        patch("cmd", good),
        format!("--- a/a\n+++ /etc/a\n{good}"),
        // Which of the two is it?
        format!("--- a/a\n+++ b/cmd/a\n{good}"),
        // A line without an end, but not at the end of the file.
        patch(
            "a",
            "@@ -2,3 +2,3 @@\n 2\n 3\n-4\n+x\n\\ No newline at end of file\n",
        ),
        // More context after the change than before it: only at the start.
        patch("a", "@@ -1,3 +1,4 @@\n+x\n 4\n 5\n 6\n"),
        format!(
            "diff --git a/a b/b\nrename from a\nrename to b\n{}",
            patch("a", good)
        ),
        "no patch".to_owned(),
        String::new(),
    ] {
        let patched = apply("", &[&text]);
        assert!(patched.partial && patched.is_empty(), "{text}: {patched:?}");
    }
    // Of a patch for two files, one can fit.
    let two = patch("a", wrong) + &patch("cmd/a", good);
    let patched = apply("", &[&two]);
    assert!(patched.partial && patched.get("a").is_none());
    assert!(patched.get("cmd/a").is_some());
}

/// Which patches `buildGoModule` has are read.
#[test]
fn takes_patches_that_stdenv_applies_with_its_defaults() {
    const NAMES: [&str; 2] = [
        "44444444444444444444444444444444-one.patch",
        "55555555555555555555555555555555-two.patch",
    ];
    let parse = |changes: &[(&str, &str)], names: [&str; 2]| {
        let paths = names.map(|name| format!("/nix/store/{name}")).join(" ");
        let changes = [&[("patches", paths.as_str())], changes].concat();
        parse_with(&changes).unwrap()
    };
    let read = |modules: &GoModules| -> Vec<String> {
        modules
            .patches
            .iter()
            .map(|patch| patch.name.clone())
            .collect()
    };
    let modules = parse(&[("sourceRoot", "source/x"), ("modRoot", "y")], NAMES);
    assert_eq!(read(&modules), NAMES);
    assert_eq!((&*modules.patch_dir, &*modules.dir), ("x", "x/y"));
    assert_eq!(modules.sources().len(), 3);
    assert_eq!(modules.ignored(), None);
    let modules = parse(&[("patchFlags", "-p1"), ("postPatch", "true")], NAMES);
    assert_eq!(read(&modules), NAMES);
    let ignored = modules.ignored().unwrap();
    assert!(ignored.contains("postPatch") && !ignored.contains("patches"));

    let compressed = [NAMES[0], "55555555555555555555555555555555-two.patch.gz"];
    for (changes, names) in [
        (&[("patchFlags", "-p0")][..], NAMES),
        (&[("patchPhase", "true")], NAMES),
        (&[("dontPatch", "1")], NAMES),
        (&[("setSourceRoot", "sourceRoot=x")], NAMES),
        (&[], compressed),
    ] {
        let modules = parse(changes, names);
        assert!(read(&modules).is_empty(), "{changes:?}");
        assert!(modules.ignored().unwrap().contains("patches"));
    }
}
