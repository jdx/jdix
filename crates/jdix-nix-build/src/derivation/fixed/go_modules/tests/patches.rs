//! Which patches are applied, and that all others leave the source as it is.
use super::super::patches::{MAX_LINES, Patched, apply_texts};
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
        // The patch ends in the middle of a line.
        patch("a", "@@ -9 +9 @@\n-9\n+x"),
        patch("a", "@@ -8,2 +8 @@\n 8\n-9"),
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

#[test]
fn a_file_that_is_skipped_keeps_nothing_of_an_earlier_patch() {
    let first = patch("a", "@@ -1 +1 @@\n-1\n+x\n");
    let hunk = "@@ -9 +9 @@\n-9\n+y\n";
    // Which of the two is it?
    let second = format!("--- a/a\n+++ b/cmd/a\n{hunk}");
    let third = patch("cmd/a", hunk);
    let patched = apply("", &[&first, &second, &third]);
    assert!(patched.partial && patched.is_empty(), "{patched:?}");
}

/// Each line takes more memory than the two bytes that it has at least.
#[test]
fn leaves_out_texts_with_too_many_lines() {
    let new = |count: usize| {
        let lines = "+\n".repeat(count);
        format!("--- /dev/null\n+++ b/new\n@@ -0,0 +1,{count} @@\n{lines}")
    };
    // With the three lines before them.
    let most = MAX_LINES - 3;
    assert_changed(&apply("", &[&new(most)]), "new", &"\n".repeat(most));
    let good = patch("a", "@@ -1 +1 @@\n-1\n+x\n");
    let patched = apply("", &[&new(most + 1), &good]);
    assert!(patched.partial && patched.get("new").is_none());
    assert!(patched.get("a").is_some());

    // The same for the file.
    let source = source();
    let first = [patch("a", "@@ -1 +1 @@\n-1\n+x\n").into_bytes()];
    for (count, partial) in [(MAX_LINES, false), (MAX_LINES + 1, true)] {
        let text = format!("1\n{}", "\n".repeat(count - 1));
        fs::write(source.path().join("a"), text).unwrap();
        let patched = apply_texts(source.path(), "", &first).ok().unwrap();
        assert_eq!((patched.partial, patched.is_empty()), (partial, partial));
    }
}

/// A header can name any line. Only the file's own lines are looked at.
#[test]
fn a_line_number_costs_nothing() {
    for number in [
        "10",
        "3000000000",
        "9223372036854775807",
        "9223372036854775808",
        "18446744073709551615",
    ] {
        let good = format!("@@ -{number},3 +1,3 @@\n 4\n-5\n+x\n 6\n");
        let two = format!("{good}@@ -{number},3 +{number},2 @@\n 7\n-8\n 9\n");
        let patched = apply("", &[&patch("a", &good)]);
        assert_changed(&patched, "a", "1\n2\n3\n4\nx\n6\n7\n8\n9\n");
        let patched = apply("", &[&patch("a", &two)]);
        assert_changed(&patched, "a", "1\n2\n3\n4\nx\n6\n7\n9\n");
        for hunk in [
            format!("@@ -{number},3 +1,3 @@\n 4\n-0\n+x\n 6\n"),
            format!("@@ -{number},0 +1 @@\n+x\n"),
            format!("@@ -1,{number} +1,3 @@\n 1\n-2\n+x\n 3\n"),
            format!("@@ -1,3 +1,{number} @@\n 1\n-2\n+x\n 3\n"),
        ] {
            let patched = apply("", &[&patch("a", &hunk)]);
            assert!(patched.partial && patched.is_empty(), "{hunk}");
        }
    }
    let over = "@@ -18446744073709551616,3 +1,3 @@\n 4\n-5\n+x\n 6\n";
    assert!(apply("", &[&patch("a", over)]).partial);
}

/// `diff -N` writes the start of 1970 for a file that is not there.
#[test]
fn a_time_can_say_that_a_file_is_gone() {
    let old: String = TEXT.lines().map(|line| format!("-{line}\n")).collect();
    let gone = |time: &str| {
        let text = format!("--- a/a\t2024-01-01\n+++ b/a{time}\n@@ -1,9 +0,0 @@\n{old}");
        apply("", &[&text])
    };
    for time in [
        "\t1970-01-01 00:00:00.000000000 +0000",
        "\t1969-12-31 19:00:00.000000000 -0500",
        "\t1970-01-01 05:30:00 +0530",
    ] {
        let patched = gone(time);
        assert_eq!(patched.get("a"), Some(None), "{time}");
        assert!(!patched.partial);
    }
    for time in ["", "\t2024-01-01 00:00:00.000000000 +0000"] {
        assert_changed(&gone(time), "a", "");
    }
    // GNU patch removes the file for some of these.
    for time in [
        "\t1970-01-01 00:00:01.000000000 +0000",
        "\t1970-01-01 00:00:00",
        "\t1970-01-01 00:00:00 +0200",
        "\t1970-06-01 00:00:00 +0000",
        "\tThu Jan  1 00:00:00 1970",
    ] {
        let patched = gone(time);
        assert!(patched.partial && patched.is_empty(), "{time}");
    }
    let time = "1970-01-01 00:00:00.000000000 +0000";
    // Not all of it is gone.
    let some = format!("--- a/a\n+++ b/a\t{time}\n@@ -1,3 +1,2 @@\n 1\n-2\n 3\n");
    assert!(apply("", &[&some]).partial);
    // A file in the store can have that time too.
    let some = format!("--- a/a\t{time}\n+++ b/a\n@@ -1,3 +1,2 @@\n 1\n-2\n 3\n");
    assert_changed(&apply("", &[&some]), "a", "1\n3\n4\n5\n6\n7\n8\n9\n");
    let new = |name| format!("--- a/{name}\t{time}\n+++ b/{name}\n@@ -0,0 +1 @@\n+x\n");
    assert_changed(&apply("", &[&new("new")]), "new", "x\n");
    assert!(apply("", &[&new("a")]).partial);
}

/// Each of these changes something for GNU patch that is not done here.
#[test]
fn notes_changes_in_other_formats() {
    const HUNK: &str = "@@ -2,3 +2,3 @@\n 2\n-3\n+x\n 4\n";
    const NAMES: &str = "--- a/cmd/a\n+++ b/cmd/a\n";
    let good = patch("a", HUNK);
    let indented: String = format!("{NAMES}{HUNK}")
        .lines()
        .map(|line| format!("    {line}\n"))
        .collect();
    let new = "diff --git a/new b/new\nnew file mode";
    for (what, other) in [
        (
            "context",
            "*** a/cmd/a\n--- b/cmd/a\n***************\n*** 2,4 ****\n  2\n! 3\n  4\n--- 2,4 ----\n  2\n! x\n  4\n".to_owned(),
        ),
        ("normal", "Index: a/cmd/a\n3c3\n< 3\n---\n> x\n".to_owned()),
        ("ed", "Index: a/cmd/a\n3c\nx\n.\n".to_owned()),
        ("ed, removed", "Index: a/cmd/a\n3,4d\n".to_owned()),
        ("only Index", format!("Index: a/cmd/a\n{HUNK}")),
        ("only Git's command", format!("diff --git a/cmd/a b/cmd/a\n{HUNK}")),
        ("indented", indented),
        ("names in the other order", format!("+++ b/cmd/a\n--- a/cmd/a\n{HUNK}")),
        ("a line after the names", format!("{NAMES}text\n{HUNK}")),
        ("a damaged header", format!("{NAMES}{}", HUNK.replace("@@ -", "@@-"))),
        ("no end of a header", format!("{NAMES}{}", HUNK.replace(" @@", ""))),
        ("a link", format!("{new} 120000\n--- /dev/null\n+++ b/new\n@@ -0,0 +1 @@\n+a\n\\ No newline at end of file\n")),
        ("an empty file", format!("{new} 100644\nindex 0000000..e69de29\n")),
        ("an empty file is gone", "diff --git a/e b/e\ndeleted file mode 100644\nindex e69de29..0000000\n".to_owned()),
        ("the command names another file", format!("diff --git a/a b/a\nold mode 100644\nnew mode 100755\n{NAMES}{HUNK}")),
        ("a carriage return", format!("{NAMES}{HUNK}").replace("cmd/a\n", "cmd/a\r\n")),
        ("a carriage return after a time", format!("{NAMES}{HUNK}").replace("cmd/a\n", "cmd/a\t2024-01-01\r\n")),
        ("Git's binary format", "diff --git a/cmd/a b/cmd/a\nGIT binary patch\nliteral 0\n".to_owned()),
    ] {
        for text in [format!("{good}{other}"), format!("{other}{good}")] {
            assert!(apply("", &[&text]).partial, "{what}");
        }
    }
    // Removed and made again.
    let old: String = TEXT.lines().map(|line| format!("-{line}\n")).collect();
    let gone = format!("--- a/a\n+++ /dev/null\n@@ -1,9 +0,0 @@\n{old}");
    let again = "--- /dev/null\n+++ b/a\n@@ -0,0 +1 @@\n+x\n";
    let patched = apply("", &[&format!("{gone}{again}")]);
    assert!(patched.partial && patched.is_empty());
    assert_changed(&apply("", &[&gone, again]), "a", "x\n");
}

#[test]
fn ignores_the_text_of_a_commit() {
    let hunk = "@@ -2,3 +2,3 @@\n 2\n-3\n+x\n 4\n";
    let message = "From 0123 Mon Sep 17 00:00:00 2001\nSubject: [PATCH] Change 3d\n\n\
        rename from the old name, copy from there\nBinary files are not read\n\
        new file mode 100644 is what it needs\n- a point\n+ one more\n* and 1a\n\
        *** Note ***\n1a\n3d\n--- old text\nIndex of names\n> quoted\n---\n \
        a | 2 +-\n 1 file changed, 1 insertion(+), 1 deletion(-)\n\n";
    let git = "diff --git a/a b/a\nold mode 100644\nnew mode 100755\nindex 123..456\n";
    for start in [message.to_owned(), format!("{message}{git}")] {
        let text = format!("{start}{}-- \n2.40.1\n\n", patch("a", hunk));
        assert_changed(&apply("", &[&text]), "a", "1\n2\nx\n4\n5\n6\n7\n8\n9\n");
    }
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
