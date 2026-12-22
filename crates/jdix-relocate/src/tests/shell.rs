//! Shell scripts that name the store directory alone, in a renamed store.

use super::store::{LIB, TOOL, sources, store_dir};
use super::{checked_pyc, fs};
use crate::{relocate_store, restore_store};
use std::io::ErrorKind;
use std::path::Path;

const HEAD: &str = "#! /bin/sh -e\n";

/// Relocate each script alone in a file, and return their new contents with
/// the new store directory's own spelling turned into `@`.
fn relocated(scripts: &[String]) -> Vec<String> {
    let store = store_dir();
    let source = tempfile::tempdir().unwrap();
    let trees = sources(source.path());
    let bin = trees[0].1.join("bin");
    for (n, script) in scripts.iter().enumerate() {
        fs::write(bin.join(format!("script{n}")), script).unwrap();
    }
    let dir = store.path();
    let copied = relocate_store(&trees, dir).unwrap().objects[0]
        .path
        .join("bin");
    // An output that carries a script gets the original back.
    let target = source.path().join("restored");
    restore_store(&copied, &target, dir, &[]).unwrap();
    scripts
        .iter()
        .enumerate()
        .map(|(n, script)| {
            let name = format!("script{n}");
            assert_eq!(&fs::read_to_string(target.join(&name)).unwrap(), script);
            fs::read_to_string(copied.join(name))
                .unwrap()
                .replace(dir.to_str().unwrap(), "@")
        })
        .collect()
}

/// Check that every line, as a script of its own, is changed as expected:
/// `@` stands for the words that are renamed.
fn check(head: &str, lines: &[&str]) {
    let scripts = |store: &str| -> Vec<String> {
        lines
            .iter()
            .map(|line| format!("{head}{}\n", line.replace('@', store)))
            .collect()
    };
    let expected: Vec<_> = lines.iter().map(|line| format!("{head}{line}\n")).collect();
    assert_eq!(relocated(&scripts("/nix/store")), expected);
}

#[test]
fn whole_words_name_the_renamed_store() {
    check(
        HEAD,
        &[
            "ls @",
            "ls '@' \"@\" \"\"@",
            "ls @;ls @&&ls @|cat>@",
            "case $1 in @) ;; a|@) ;; esac",
            "for d in @ /usr; do test \"$1\" = \"@\"; done",
            "paths=(@ \"@\")",
            "n=$(ls @ | wc -l)$(ls \"@\")",
            "cat <(ls @) <<<@",
            "f() { ls @; }",
            "echo it\\'s @ # don't",
            "x=$((1 + (2 * $y))) && ls @",
            "ls \\\n @",
            "printf '%s\\n' '\"' @",
        ],
    );
    // A file can end with the word.
    let script = format!("{HEAD}ls /nix/store");
    assert_eq!(relocated(&[script]), [format!("{HEAD}ls @")]);
}

/// The default is the word if nothing else is in it.
#[test]
fn whole_defaults_name_the_renamed_store() {
    check(
        HEAD,
        &[
            "ls ${store:-@} \"${store:-@}\" ${store:+@}",
            "ls ${a:-${b:-@}}",
            "ls $out${store:-/nix/store} ${store:-/nix/store}/x",
            "ls ${store:-/nix/store-backup} ${store:-x /nix/store}",
            "ls ${store:-}/nix/store ${#store}/nix/store",
            "echo ${1#/nix/store} \"${1%/nix/store}\"",
        ],
    );
}

/// `sed` and Perl patterns anchored to the start of a line, as in nixpkgs'
/// `remove-references-to`.
#[test]
fn anchored_patterns_name_the_renamed_store() {
    check(
        HEAD,
        &[
            "id=$(printf %s \"$1\" | sed -n \"s|^@/\\\\([a-z0-9]*\\\\)-.*|\\1|p\")",
            "sed 's,^@/x,,' \"s#^@/$x##\"",
            "perl -ne 'm|^@/| && print'",
            // Not anchored.
            "sed 's|/nix/store/x||' 's|(/nix/store/x)||'",
            // Something comes before the path.
            "sed 's|^x/nix/store/||' 's|^./nix/store/||' \"s|^$x/nix/store/||\"",
            "sed \"s|^\\/nix/store/||\" 's|^'/nix/store/",
            // The shell drops an escaped newline, but the file has it.
            "sed \"s|^/n\\\nix/store/||\" \"s|^/nix/store\\\n/||\"",
            "sed \"s|^/nix/stor\\\ne/||\" \"s|\\\n^/nix/store/||\"",
            // It can come after the string, and the word ends there or not.
            "sed \"s|^@/||\"\\\n x 's|^@/||'\\\n",
            "sed 's|^/nix/store/||'\\\nx",
            // Another delimiter or command.
            "sed 's/^/nix/store/' 's:^/nix/store/::' 'y|^/nix/store/||'",
            // Not just the directory.
            "sed 's|^/nix/store|x|' 's|^/nix/store-x/||'",
            // Not a quoted string, or not all of the word.
            "sed s,^/nix/store/x,, x's|^/nix/store/||' 's|^/nix/store/||'x",
            "sed 's|^/nix/store/|'\"$x|\" ''\"s|^/nix/store/||\"",
            "# sed 's|^/nix/store/||'",
        ],
    );
}

/// The same string can be data, such as an operand of a test, that something
/// outside the script has to match.
#[test]
fn patterns_that_no_program_runs_stay() {
    check(
        HEAD,
        &[
            "[ \"$1\" = 's|^/nix/store/||' ] && [[ 's|^/nix/store/||' == $1 ]]",
            "case $1 in 's|^/nix/store/||') ;; esac",
            "echo 's|^/nix/store/||' | sed 's|^@/||'",
            "x=('s|^/nix/store/||')",
            // Another command, or a program with another name.
            "sed p; echo 's|^/nix/store/||'",
            "sed p\necho 's|^/nix/store/||'",
            "sed p | tee 's|^/nix/store/||'",
            "echo $(sed p) 's|^/nix/store/||'",
            "used 's|^/nix/store/||' sed/x 's|^/nix/store/||'",
            "se$d 's|^/nix/store/||'",
            // Wherever the program comes from.
            "/bin/sed -e 's|^@/||' -e 's,^@/,,' <x >y",
            "$out/bin/gsed 's|^@/||'",
            "find . -exec perl -pi -e 's|^@/||' {} +",
            "if ! LC_ALL=C 'sed' \\\n 's|^@/||'; then :; fi",
            "sed $(echo x) 's|^@/||'",
        ],
    );
}

/// Other paths, some of which a neighbouring character alone does not tell
/// from the store directory.
#[test]
fn parts_of_other_words_stay() {
    check(
        HEAD,
        &[
            "ls $out/nix/store ${root}/nix/store $(pwd)/nix/store ./nix/store",
            "ls /nix/store-backup /nix/store.old /nix/stores /nix/store/x",
            "ls \"$out\"/nix/store '/mnt'/nix/store \"${out}\"/nix/store",
            // An opening quote does not begin a word.
            "ls $out\"/nix/store\" /mnt'/nix/store'",
            // An escape does not end one.
            "ls foo\\/nix/store foo\\ /nix/store \\/nix/store",
            "ls $out\\\n/nix/store",
            // A quote in another string opens none.
            "printf '%s\\n' '\"' \"$out\"/nix/store",
            "printf \"it's\" '/mnt'/nix/store",
            // The word goes on after a closing quote.
            "ls \"/nix/store\"-backup '/nix/store'\"$x\" /nix/store$x",
            "ls $out{/bin,/nix/store} {/nix/store,/bin} /nix/store*",
            "ls $out//nix/store ~/nix/store file:///nix/store",
            "echo \"in /nix/store\" '\"/nix/store\"' NIX_STORE=/nix/store",
            "# ls /nix/store",
        ],
    );
}

/// The scan gives up on the whole script, also on the words before the part
/// it cannot follow.
#[test]
fn scripts_the_scan_cannot_follow_stay() {
    let both = |line: &str| format!("ls /nix/store\n{line}\nls /nix/store");
    let pattern = "sed 's|^/nix/store/||'";
    check(
        HEAD,
        &[
            &both("cat <<EOF\nEOF"),
            &both(&format!("sh <<EOF\n{pattern}\nEOF")),
            &both("echo \"$(id)\""),
            &both("echo `id`"),
            &both("echo 'x"),
            &both("echo \"x"),
            &both("echo $(id"),
            &format!("{pattern}\necho $(id"),
            &both("echo ${x"),
            &both("echo ${x:-\"y\"}"),
            &both("echo $'x'"),
            &both("ls x@(/nix/store|y)").replace('@', "+"),
            &both("[[ $x =~ (/nix/store)x ]]"),
            &both("x=$(case $y in z) id;; esac)"),
            &both(&"$(".repeat(40)),
        ],
    );
}

#[test]
fn only_shell_scripts_are_scanned() {
    let line = "ls @\nsed 's|^@/||'";
    let shells = [
        "#!/bin/sh\n",
        "#!/usr/bin/env bash\n",
        "#! /usr/local/bin/bash -eu\n",
        "#!/bin/dash\n",
    ];
    for head in shells {
        check(head, &[line]);
    }
    let line = line.replace('@', "/nix/store");
    let others = [
        "",
        "# /bin/sh\n",
        "#!/usr/bin/python3\n",
        "#!/usr/bin/env python3\n",
        "#!/usr/bin/perl\n",
        "#!/bin/zsh\n",
        "#!/bin/csh\n",
        "#!/bin/sh.py\n",
        "#!\n",
    ];
    for head in others {
        check(head, &[&line]);
    }
    let long = format!("#!/bin/sh {}\n", "x".repeat(1024));
    check(&long, &[&line]);

    let source = tempfile::tempdir().unwrap();
    let trees = sources(source.path());
    let script = format!("{HEAD}{line}\n");
    let files = [
        ("binary", [script.as_bytes(), b"\0"].concat()),
        ("latin1", [script.as_bytes(), b"# \xe9\n"].concat()),
    ];
    for (name, bytes) in &files {
        fs::write(trees[0].1.join(name), bytes).unwrap();
    }
    let store = store_dir();
    let report = relocate_store(&trees, store.path()).unwrap();
    for (name, bytes) in &files {
        assert_eq!(&fs::read(report.objects[0].path.join(name)).unwrap(), bytes);
    }
}

/// The new directory must mean the same as the old one inside a word and a
/// pattern, so it can hold neither a delimiter nor what a shell or a regular
/// expression reads as more than itself.
#[test]
fn special_store_directories_rename_no_words() {
    let script = |store: &str| {
        format!("{HEAD}ls {store}\nsed 's|^{store}/||' 's,^{store}/,,' 's#^{store}/##'\n")
    };
    for store in ["/tmp/a.bcd", "/tmp/a-b_c"] {
        let mut bytes = script("/nix/store").into_bytes();
        assert!(crate::shell::rename(&mut bytes, store.as_bytes()));
        assert_eq!(String::from_utf8(bytes).unwrap(), script(store));
    }
    for character in "|,#^$*+?()[]{}\\\"'`&;<>~!=%@: \n".chars() {
        let store = format!("/tmp/a{character}bcd");
        assert_eq!(store.len(), "/nix/store".len());
        let mut bytes = script("/nix/store").into_bytes();
        assert!(
            !crate::shell::rename(&mut bytes, store.as_bytes()),
            "{store}"
        );
        assert_eq!(String::from_utf8(bytes).unwrap(), script("/nix/store"));
    }
}

/// Reading the line again for every word took minutes for this script.
#[test]
fn long_lines_are_read_once() {
    let words = " r\"/nix/store\"".repeat(200_000);
    let script = format!("{HEAD}ls{words} /nix/store\n");
    assert!(relocated(&[script]) == [format!("{HEAD}ls{words} @\n")]);
}

/// The rename of a word changes a constant of a Python file that is also a
/// shell script, but not of its checked cache, whose strings tell nothing of
/// words. The cache must stay stale, or CPython would load the old constant.
#[test]
fn renamed_words_leave_a_checked_cache_stale() {
    let source = tempfile::tempdir().unwrap();
    let trees = sources(source.path());
    let py = trees[1].1.join("lib/py");
    fs::create_dir_all(py.join("__pycache__")).unwrap();
    let head = "#!/bin/sh\n\"\"\":\"\nexec python3 \"$0\" \"$@\"\n\":\"\"\"\n";
    let sources = [
        ("word", format!("{head}X = '/nix/store'\n"), false),
        (
            "both",
            format!("{head}X = '/nix/store'\nY = '{TOOL}'\n"),
            false,
        ),
        ("path", format!("{head}Y = '{TOOL}'\n"), true),
        ("none", format!("{head}X = '/nix/store/'\n"), true),
    ];
    let cache = |name| format!("__pycache__/{name}.cpython-312.pyc");
    for (name, text, _) in &sources {
        fs::write(py.join(format!("{name}.py")), text).unwrap();
        fs::write(py.join(cache(name)), checked_pyc(text.as_bytes())).unwrap();
    }
    let store = store_dir();
    let dir = store.path();
    let report = relocate_store(&trees, dir).unwrap();
    assert_eq!(report.python_source_hashes_changed, 1);
    let copied = report.objects[1].path.join("lib/py");
    for (name, text, valid) in &sources {
        let relocated = fs::read(copied.join(format!("{name}.py"))).unwrap();
        let word = format!("X = '{}'", dir.display());
        let renamed = String::from_utf8_lossy(&relocated).contains(&word);
        assert_eq!(renamed, !valid, "{name}");
        let pyc = fs::read(copied.join(cache(name))).unwrap();
        assert_eq!(pyc == checked_pyc(&relocated), *valid, "{name}");
        // A stale cache keeps the hash that an output needs back.
        assert!(*valid || pyc == checked_pyc(text.as_bytes()), "{name}");
    }
}

/// CPython loads an unchecked cache whatever its source holds, so one that
/// would keep the old constant of a renamed source is refused.
#[test]
fn renamed_words_refuse_an_unchecked_cache_with_the_directory() {
    let head = "#!/bin/sh\n\"\"\":\"\nexec python3 \"$0\" \"$@\"\n\":\"\"\"\n";
    let word = format!("{head}X = '/nix/store'\n");
    let path = format!("{head}Y = '/nix/store/'\n");
    let relocate = |text: &str, constant: &str, flags: u8| {
        let source = tempfile::tempdir().unwrap();
        let trees = sources(source.path());
        let py = trees[1].1.join("lib/py");
        fs::create_dir_all(py.join("__pycache__")).unwrap();
        let file = py.join("x.py");
        fs::write(&file, text).unwrap();
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
        let opened = fs::File::options().write(true).open(&file).unwrap();
        opened.set_modified(old).unwrap();
        let mut pyc = checked_pyc(text.as_bytes());
        pyc[4] = flags;
        // The first constant, `n`.
        let at = pyc.windows(3).position(|w| w == b"z\x01n").unwrap();
        let string = [&[b'z', constant.len() as u8], constant.as_bytes()].concat();
        pyc.splice(at..at + 3, string);
        fs::write(py.join("__pycache__/x.cpython-312.pyc"), &pyc).unwrap();
        let store = store_dir();
        let report = relocate_store(&trees, store.path())?;
        let copied = report.objects[1].path.join("lib/py");
        let cache = fs::read(copied.join("__pycache__/x.cpython-312.pyc")).unwrap();
        assert_eq!(cache, pyc);
        // A cache that records its source's time is stale once the source
        // is written anew.
        if text == word {
            let time = copied.join("x.py").metadata().unwrap().modified().unwrap();
            assert!(time.duration_since(old).unwrap().as_secs() > 1 << 20);
        }
        std::io::Result::Ok(())
    };
    let error = relocate(&word, "/nix/store", 1).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
    assert!(error.to_string().contains("x.cpython-312.pyc"), "{error}");
    for (text, constant, flags) in [
        (&word, "n", 1),
        (&path, "/nix/store/", 1),
        (&word, "/nix/store", 0),
        (&word, "/nix/store", 3),
    ] {
        relocate(text, constant, flags).unwrap();
    }
}

/// A script too large to read whole is refused if a word would be renamed,
/// also one that two chunks share, and copied otherwise.
#[test]
fn large_scripts_with_words_to_rename_are_refused() {
    const LIMIT: u64 = 2 << 20;
    const CHUNK: usize = 1 << 20;
    crate::tree::with_input_limit(LIMIT, || {
        let source = tempfile::tempdir().unwrap();
        let trees = sources(source.path());
        let file = trees[1].1.join("lib/large");
        let relocate = |line: &str, start: usize| {
            let mut script = format!("{HEAD}{TOOL}/bin/x\n");
            let comment = start - script.len() - 1;
            script.extend(["#", &"x".repeat(comment - 1), "\n", line, "\n#"]);
            script.push_str(&"x".repeat(LIMIT as usize + 1));
            fs::write(&file, &script).unwrap();
            let store = store_dir();
            let dir = store.path();
            relocate_store(&trees, dir).map(|_| {
                let copy = dir.join(Path::new(LIB).file_name().unwrap());
                let copied = fs::read_to_string(copy.join("lib/large")).unwrap();
                let tool = TOOL.replace("/nix/store", dir.to_str().unwrap());
                assert!(copied == script.replace(TOOL, &tool), "{line}");
            })
        };
        for start in (CHUNK - 70..CHUNK + 4).step_by(3) {
            for line in ["ls /nix/store", "sed 's|^/nix/store/||'"] {
                let error = relocate(line, start).unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
                assert!(
                    error
                        .to_string()
                        .contains("shell script that names the store directory exceeds the 2 MiB"),
                    "{error}"
                );
            }
        }
        for line in ["ls $out/nix/store /nix/store-backup", "ls /nix/store `id`"] {
            for start in [100, CHUNK - 10, CHUNK - 60] {
                relocate(line, start).unwrap();
            }
        }
    });
}
