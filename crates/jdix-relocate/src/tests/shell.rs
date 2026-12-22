//! Shell scripts that name the store directory alone, in a renamed store.

use super::store::{LIB, TOOL, sources, store_dir};
use super::{checked_pyc, fs};
use crate::{relocate_store, restore_store};
use std::io::ErrorKind;
use std::os::unix::fs::symlink;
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
            // The name of a program as text, or in an assignment.
            "printf '%s\\n' sed 's|^/nix/store/||'",
            "printf '%s\\n' sed &>out 's|^/nix/store/||'",
            "echo perl 's|^/nix/store/||' && print sed 's|^/nix/store/||'",
            "SED=/bin/sed used 's|^/nix/store/||'",
            // Wherever the program comes from.
            "/bin/sed -e 's|^@/||' -e 's,^@/,,' <x >y",
            "$out/bin/gsed 's|^@/||'",
            "find . -exec perl -pi -e 's|^@/||' {} +",
            "find . -name echo -execdir sed -i 's|^@/||' {} +",
            "gfind . -exec echo {} \\; -exec sed -i 's|^@/||' {} +",
            // Unless something prints that command.
            "echo find . -exec sed -i 's|^/nix/store/||' {} +",
            "printf '%s\\n' -execdir perl 's|^/nix/store/||'",
            // However it is run, and whatever its other words are.
            "env x=1 sed 's|^@/||'; xargs sed -i 's|^@/||'",
            "sed -n -f echo -e 's|^@/||'",
            "echo $(sed 's|^@/||')",
            "if ! LC_ALL=C 'sed' \\\n 's|^@/||'; then :; fi",
            "sed $(echo x) 's|^@/||'",
        ],
    );
}

/// Only the command's own program, or the one right after a known wrapper,
/// reads patterns. After any other word, its name is data.
#[test]
fn a_program_among_the_operands_of_another_is_text() {
    check(
        HEAD,
        &[
            "grep -F -e sed -e 's|^/nix/store/||' input",
            "ls | xargs -n 1 grep -F -e sed -e 's|^/nix/store/||'",
            "env LC_ALL=C egrep -e perl -e 's|^/nix/store/||'",
            "find . -exec fgrep -e sed -e 's|^/nix/store/||' {} +",
            "find . -name sed -name 's|^/nix/store/||'",
            "awk -f sed 's|^/nix/store/||'",
            "test sed = 's|^/nix/store/||' || [ sed = 's|^/nix/store/||' ]",
            "for x in sed 's|^/nix/store/||'; do :; done",
            "case sed in 's|^/nix/store/||') ;; esac",
            "a-longer-name sed 's|^/nix/store/||'",
            // The programs that they are piped to or run are not theirs.
            "grep sed x | xargs sed 's|^@/||'",
            "grep -l x * | xargs env LC_ALL=C sed -i 's|^@/||'",
            "nice sed 's|^@/||'; exec perl -pe 's|^@/||'",
            "command sed 's|^@/||'; sudo sed 's|^@/||'",
            // Which word after an option is the program is not known.
            "xargs -I sed used 's|^/nix/store/||'",
            "exec -a perl used 's|^/nix/store/||'",
            "env -u sed used 's|^/nix/store/||'",
            "env used sed 's|^/nix/store/||'",
            "timeout 9 sed 's|^/nix/store/||'",
            // Words of the shell come before a program.
            "if sed 's|^@/||'; then sed 's|^@/||'; else sed 's|^@/||'; fi",
            "while ! sed 's|^@/||'; do sed 's|^@/||'; done",
            "f() { sed 's|^@/||'; }; { time sed 's|^@/||'; }",
            "case $1 in x) sed 's|^@/||' ;; esac",
            // An expansion can be any program.
            "$run sed 's|^/nix/store/||'; ${run} \\\n sed 's|^/nix/store/||'",
            // Assignments and redirections come before one.
            "x=$y z=\"a b\" sed 's|^@/||'",
        ],
    );
}

/// The shell reads its own words only where a command starts, and only
/// without quotes. Anywhere else they name programs.
#[test]
fn quoted_words_of_the_shell_are_programs() {
    check(
        HEAD,
        &[
            "'if' sed 's|^/nix/store/||'; \"{\" sed 's|^/nix/store/||'",
            "\\if sed 's|^/nix/store/||'; i'f' sed 's|^/nix/store/||'",
            "/bin/if sed 's|^/nix/store/||'; ./{ sed 's|^/nix/store/||'",
            "$x!; ${x}if sed 's|^/nix/store/||'",
            "x=1 if sed 's|^/nix/store/||'; >x ! sed 's|^/nix/store/||'",
            "exec if sed 's|^/nix/store/||'; env ! sed 's|^/nix/store/||'",
            "'time' sed 's|^@/||'; /bin/time sed 's|^@/||'",
            "if ! { x=1 sed 's|^@/||'; }; then :; fi",
            "time ! sed 's|^@/||'; ! x=1 >y z=2 sed 's|^@/||'",
        ],
    );
}

/// An assignment starts with the name of a variable. Other words with an
/// equals sign name programs, and so does one after a program that takes no
/// variables.
#[test]
fn only_assignments_come_before_a_program() {
    check(
        HEAD,
        &[
            "x.y=1 sed 's|^/nix/store/||'; 1x=1 sed 's|^/nix/store/||'",
            "=1 sed 's|^/nix/store/||'; ./x=1 sed 's|^/nix/store/||'",
            "'x'=1 sed 's|^/nix/store/||'; x\"=\"1 sed 's|^/nix/store/||'",
            "x\\=1 sed 's|^/nix/store/||'; $x=1 sed 's|^/nix/store/||'",
            "x$y=1 sed 's|^/nix/store/||'; ${x}y=1 sed 's|^/nix/store/||'",
            "exec x=1 sed 's|^/nix/store/||'; xargs x=1 sed 's|^/nix/store/||'",
            "find . -exec x=1 sed 's|^/nix/store/||' {} +",
            // Not every shell reads these as assignments.
            "x+=1 sed 's|^/nix/store/||'; x[1]=1 sed 's|^/nix/store/||'",
            "x= sed 's|^@/||'; _x1=a=b sed 's|^@/||'; x\\\ny=1 sed 's|^@/||'",
            "x='a b' y=$(id) z=${y:-1} sed 's|^@/||'",
            "sudo x=1 sed 's|^@/||'; env x=1 y=2 sed 's|^@/||'",
        ],
    );
}

/// Operators and parentheses in `[[ … ]]` separate no commands.
#[test]
fn operands_of_a_test_are_text() {
    check(
        HEAD,
        &[
            "[[ $x && sed != 's|^/nix/store/||' ]]",
            "[[ $x == y || perl == 's|^/nix/store/||' ]]",
            "if ! [[ $x &&\nsed != 's|^/nix/store/||' ]]; then :; fi",
            "[[ ( sed != 's|^/nix/store/||' ) && ( $x ) ]]",
            "[[ ( $x ) && sed != 's|^/nix/store/||' ]]",
            "[[ $x && sed < 's|^/nix/store/||' ]]",
            "[[ $x && ']]' && sed != 's|^/nix/store/||' ]]",
            // The words of the shell that end it, and other uses of the name.
            "[[ $x && @ ]] && sed 's|^@/||'",
            "[[ $(sed 's|^@/||') && $x ]]; sed 's|^@/||'",
            "( [[ $x ]] ); sed 's|^@/||'; ( [[ $x ]]; sed 's|^@/||' )",
            "echo [[; sed 's|^@/||'; '[[' x; sed 's|^@/||'",
        ],
    );
}

/// `find` ends the command that it runs before its own words go on.
#[test]
fn a_command_of_find_ends() {
    check(
        HEAD,
        &[
            "find . -exec sed p {} \\; -name 's|^/nix/store/||'",
            "find . -exec sed p {} ';' -name 's|^/nix/store/||'",
            "find . -exec sed p {} \";\" -name 's|^/nix/store/||'",
            "find . -exec sed p {} + -name 's|^/nix/store/||'",
            "find . -exec grep -exec sed 's|^/nix/store/||' {} +",
            "find . -name a/-exec sed 's|^/nix/store/||'",
            // Neither of these ends it.
            "find . -exec sed -e + -e 's|^@/||' {} \\;",
            "find . -exec sed -e 'p;' -e \"\\;\" -e 's|^@/||' {} +",
            "find . -exec sed 's|^@/||' {} \\; -exec perl -pe 's|^@/||' {} +",
        ],
    );
}

/// Arithmetic keeps the words in it, and a default there is a number.
#[test]
fn arithmetic_is_not_a_command() {
    check(
        HEAD,
        &[
            "x=$((sed + ${y:-/nix/store})); ls @",
            "( (ls @); sed 's|^@/||' ); ( ls @ )",
            "(sed 's|^@/||'); (\nls @\n)",
        ],
    );
}

/// The elements of an array are text, whatever their first word is.
#[test]
fn array_elements_are_text() {
    check(
        HEAD,
        &[
            "x=(sed 's|^/nix/store/||')",
            "x+=(perl -pe 's|^/nix/store/||' @)",
            "x=(a # sed\nsed 's|^/nix/store/||'\n)",
            "x=(case @); y=() z=(sed 's|^/nix/store/||')",
            "x=($(sed) 's|^/nix/store/||')",
            // The command around it goes on.
            "declare -a x=(a b) sed 's|^/nix/store/||'",
            "x=(a)/nix/store",
            "x=(sed); sed 's|^@/||'",
            "x=(sed)\nsed 's|^@/||'",
            "x=($(sed 's|^@/||') 's|^/nix/store/||')",
            "f() { x=(sed 's|^/nix/store/||'); sed 's|^@/||'; }",
        ],
    );
}

/// The `&` and `|` of a redirection end no command, and its target is no
/// program.
#[test]
fn redirections_keep_the_program() {
    check(
        HEAD,
        &[
            // Too long for a descriptor, or none at all.
            "123456789x>y sed 's|^/nix/store/||'",
            "sed 2>&1 's|^@/||'",
            "sed >&2 's|^@/||' <&3 's|^@/||'",
            "sed 2>&- 's|^@/||' <&- 's|^@/||'",
            "sed >|x 's|^@/||' >| x 's|^@/||'",
            "sed <>x 's|^@/||' >>x 's|^@/||' <<<x 's|^@/||'",
            "sed >&$fd 's|^@/||'",
            "2>&1 sed 's|^@/||'",
            "2 >&1 sed 's|^/nix/store/||'",
            // In quotes, the digits are a word of the command.
            "\"2\">x sed 's|^/nix/store/||'; '2'>&1 sed 's|^/nix/store/||'",
            "2\"\">x sed 's|^/nix/store/||'; \\2>x sed 's|^/nix/store/||'",
            "sed \"2\">x 's|^@/||'",
            ">x sed 's|^@/||'",
            "sed > >(cat) 's|^@/||' < <(ls) 's|^@/||'",
            "echo $(sed 2>&1 's|^@/||')",
        ],
    );
    check(
        HEAD,
        &[
            "sed p |& tee 's|^/nix/store/||'",
            "sed p 2>&1 | tee 's|^/nix/store/||'",
            "sed p 2>&1; tee 's|^/nix/store/||'",
            "sed p 2>&1 & tee 's|^/nix/store/||'",
            "sed p 2>&1 && tee 's|^/nix/store/||'",
            "sed p & tee 's|^/nix/store/||'",
            "sed p &\\\n tee 's|^/nix/store/||'",
            "sed p && >x tee 's|^/nix/store/||'",
            "sed p & >x tee 's|^/nix/store/||'",
            // A target of a redirection.
            "echo >sed 's|^/nix/store/||' > sed 's|^/nix/store/||'",
            "echo >&sed 's|^/nix/store/||' >| x/sed 's|^/nix/store/||'",
            "cat <sed 's|^/nix/store/||' <<<sed 's|^/nix/store/||'",
            "sed >'s|^/nix/store/||' p",
            "ls @ &",
        ],
    );
    // Only bash reads `&>` as one operator.
    let line = |store| format!("sed p &>x 's|^{store}/||'");
    let more = |store| format!("sed p &>>x 's|^{store}/||' 2>&1 's|^{store}/||'");
    check("#!/bin/bash\n", &[&line("@"), &more("@")]);
    for head in ["#!/bin/dash\n", "#!/bin/sh\n"] {
        check(head, &[&line("/nix/store"), &more("/nix/store")]);
    }
    check("#!/bin/bash\n", &["echo &>sed 's|^/nix/store/||'"]);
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
            &both("x=(id"),
            &both("x=(a; b)"),
            &both("x=(a (b))"),
            &format!("{pattern}\necho $(id"),
            &both("echo ${x"),
            &both("echo ${x:-\"y\"}"),
            &both("echo $'x'"),
            &both("ls x@(/nix/store|y)").replace('@', "+"),
            &both("[[ $x =~ (/nix/store)x ]]"),
            &both("x=$(case $y in z) id;; esac)"),
            // Arithmetic or two subshells.
            &both("((x = ${y:-/nix/store}))"),
            &both("((ls /nix/store); id)"),
            &both("if ((sed)); then :; fi"),
            &both(&"$(".repeat(40)),
            // Nothing ends the test.
            &both("[[ $x"),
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

/// The start of a Python file that is also a shell script.
const POLYGLOT: &str = "#!/bin/sh\n\"\"\":\"\nexec python3 \"$0\" \"$@\"\n\":\"\"\"\n";
const CACHE: &str = "__pycache__/x.cpython-312.pyc";

/// A cache of `source` with the constant `constant` and this header.
fn cache_with(source: &str, constant: &str, flags: u32, mtime: u32) -> Vec<u8> {
    let mut pyc = checked_pyc(source.as_bytes());
    pyc[4..8].copy_from_slice(&flags.to_le_bytes());
    if flags & 1 == 0 {
        pyc[8..12].copy_from_slice(&mtime.to_le_bytes());
        pyc[12..16].copy_from_slice(&(source.len() as u32).to_le_bytes());
    }
    // The first constant, `n`.
    let at = pyc.windows(3).position(|w| w == b"z\x01n").unwrap();
    let string = [&[b'z', constant.len() as u8], constant.as_bytes()].concat();
    pyc.splice(at..at + 3, string);
    pyc
}

fn set_mtime(file: &Path, seconds: u64) {
    let file = fs::File::options().write(true).open(file).unwrap();
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
    file.set_modified(time).unwrap();
}

fn refused(result: std::io::Result<crate::Report>, name: &str) {
    let error = result.expect_err(name);
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{name}: {error}");
    assert!(
        error.to_string().contains("without noticing"),
        "{name}: {error}"
    );
}

/// CPython loads an unchecked cache whatever its source holds, and one that
/// records its source's time and size if they are the same. Neither may keep
/// the old constant of a renamed source, which has the same size.
#[test]
fn renamed_words_leave_no_valid_cache_with_the_directory() {
    let word = format!("{POLYGLOT}X = '/nix/store'\n");
    let path = format!("{POLYGLOT}Y = '/nix/store/'\n");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // The source's time is the one its cache records, as in any store.
    let relocate = |text: &str, pyc: &[u8], mtime: u64| {
        let source = tempfile::tempdir().unwrap();
        let trees = sources(source.path());
        let py = trees[1].1.join("lib/py");
        fs::create_dir_all(py.join("__pycache__")).unwrap();
        fs::write(py.join("x.py"), text).unwrap();
        set_mtime(&py.join("x.py"), mtime);
        fs::write(py.join(CACHE), pyc).unwrap();
        let store = store_dir();
        let report = relocate_store(&trees, store.path())?;
        let copied = report.objects[1].path.join("lib/py");
        assert_eq!(fs::read(copied.join(CACHE)).unwrap(), pyc);
        if text == word {
            let time = copied.join("x.py").metadata().unwrap().modified().unwrap();
            let time = time.duration_since(std::time::UNIX_EPOCH).unwrap();
            assert_eq!(time.as_secs(), 2);
        }
        Ok(report)
    };
    let store = "/nix/store";
    for (constant, flags, mtime) in [(store, 1, 1), (store, 0, 2)] {
        let pyc = cache_with(&word, constant, flags, mtime);
        refused(relocate(&word, &pyc, mtime.into()), "word");
    }
    // Python 3.8 and 3.6, whose caches are otherwise not read as such.
    let old = |magic: u16, header: &[u8]| {
        let mut pyc = cache_with(&word, store, 1, 1);
        pyc[..2].copy_from_slice(&magic.to_le_bytes());
        pyc[4..4 + header.len()].copy_from_slice(header);
        pyc
    };
    let size = (word.len() as u32).to_le_bytes();
    for pyc in [
        old(3413, &[1, 0, 0, 0]),
        old(3413, &[&[0, 0, 0, 0, 2, 0, 0, 0], &size[..]].concat()),
        old(3379, &[&[2, 0, 0, 0], &size[..]].concat()),
    ] {
        refused(relocate(&word, &pyc, 2), "old");
    }
    relocate(&word, &old(3379, &[1, 0, 0, 0]), 1).unwrap();
    for (text, constant, flags, mtime) in [
        (&word, "n", 1, 1),
        (&word, "n", 0, 2),
        (&path, "/nix/store/", 1, 1),
        (&path, "/nix/store/", 0, 2),
        (&word, store, 3, 1),
        // The time of every file in a store, and that of the copy.
        (&word, store, 0, 1),
        (&word, store, 0, now as u32),
        (&word, store, 0, now as u32 + 1),
    ] {
        let pyc = cache_with(text, constant, flags, mtime);
        relocate(text, &pyc, mtime.into()).unwrap();
    }
    // CPython compiles the source again if it has another size.
    let resize = |mut pyc: Vec<u8>, at: usize, by: usize| {
        let size = (word.len() + by) as u32;
        pyc[at..at + 4].copy_from_slice(&size.to_le_bytes());
        pyc
    };
    let timed = || cache_with(&word, store, 0, 2);
    let older = || old(3379, &[2, 0, 0, 0]);
    for (pyc, at) in [(timed(), 12), (older(), 8)] {
        refused(relocate(&word, &resize(pyc.clone(), at, 0), 2), "same size");
        relocate(&word, &resize(pyc, at, 1), 2).unwrap();
    }
    // Neither an unchecked cache nor Python 3.2 records a size.
    let unchecked = cache_with(&word, store, 1, 1);
    refused(relocate(&word, &resize(unchecked, 12, 1), 1), "unchecked");
    let without = old(3180, &[2, 0, 0, 0]);
    refused(relocate(&word, &resize(without, 8, 1), 2), "3.2");
}

/// The recorded size is also compared with a source behind a link.
#[test]
fn renamed_words_keep_linked_caches_of_another_size() {
    let word = format!("{POLYGLOT}X = '/nix/store'\n");
    let relocate = |by: usize, link: &str, target: &str| {
        let source = tempfile::tempdir().unwrap();
        let trees = sources(source.path());
        let object = &trees[1].1;
        for dir in ["src", "c", "py"] {
            fs::create_dir_all(object.join(dir)).unwrap();
        }
        let mut pyc = cache_with(&word, "/nix/store", 0, 2);
        pyc[12..16].copy_from_slice(&((word.len() + by) as u32).to_le_bytes());
        fs::write(object.join("src/x.py"), &word).unwrap();
        fs::write(object.join("c/x.cpython-312.pyc"), pyc).unwrap();
        symlink("../src/x.py", object.join("py/x.py")).unwrap();
        let link = object.join(link);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(target, link).unwrap();
        let store = store_dir();
        relocate_store(&trees, store.path())
    };
    for (link, target) in [
        (format!("py/{CACHE}"), "../../c/x.cpython-312.pyc"),
        ("py/__pycache__".into(), "../c"),
    ] {
        refused(relocate(0, &link, target), &link);
        relocate(1, &link, target).unwrap();
    }
}

/// CPython follows links to a cache, to its directory and to its source, and
/// so does the check for a cache that keeps the old constant.
#[test]
fn renamed_words_refuse_caches_behind_links() {
    let word = format!("{POLYGLOT}X = '/nix/store'\n");
    let path = format!("{POLYGLOT}Y = '/nix/store/'\n");
    // Links as (object, path, target).
    type Links<'a> = &'a [(usize, &'a str, &'a str)];
    // A name, the places of the source and the cache, and the links.
    type Case<'a> = (&'a str, (usize, &'a str), (usize, &'a str), Links<'a>);
    let relocate = |text: &str,
                    flags: u32,
                    source_at: (usize, &str),
                    cache_at: (usize, &str),
                    links: Links| {
        let source = tempfile::tempdir().unwrap();
        let trees = sources(source.path());
        let put = |(object, name): (usize, &str), bytes: &[u8]| {
            let file = trees[object].1.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, bytes).unwrap();
        };
        put(source_at, text.as_bytes());
        put(cache_at, &cache_with(text, "/nix/store", flags, 1));
        for (object, name, target) in links {
            let target = target.replace("LIB", LIB).replace("TOOL", TOOL);
            let link = trees[*object].1.join(name);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(target, link).unwrap();
        }
        let store = store_dir();
        relocate_store(&trees, store.path())
    };
    let cache = format!("py/{CACHE}");
    let cache = cache.as_str();
    let caches = "py/__pycache__";
    let cases: &[Case] = &[
        // The source is a link.
        (
            "source",
            (1, "src/x.py"),
            (1, cache),
            &[(1, "py/x.py", "../src/x.py")],
        ),
        (
            "source in another object",
            (0, "src/x.py"),
            (1, cache),
            &[(1, "py/x.py", "TOOL/src/x.py")],
        ),
        (
            "source in a linked directory",
            (0, "src/x.py"),
            (1, cache),
            &[(1, "py/x.py", "../dir/x.py"), (1, "dir", "TOOL/src")],
        ),
        (
            "source behind two links",
            (0, "src/x.py"),
            (1, cache),
            &[(1, "py/x.py", "y.py"), (1, "py/y.py", "TOOL/src/x.py")],
        ),
        // The cache is.
        (
            "cache",
            (1, "py/x.py"),
            (1, "c/a.pyc"),
            &[(1, cache, "../../c/a.pyc")],
        ),
        (
            "cache in another object",
            (1, "py/x.py"),
            (0, "c/a.pyc"),
            &[(1, cache, "TOOL/c/a.pyc")],
        ),
        // Its directory is.
        (
            "directory",
            (1, "py/x.py"),
            (1, "c/x.cpython-312.pyc"),
            &[(1, caches, "../c")],
        ),
        (
            "directory in another object",
            (1, "py/x.py"),
            (0, "c/x.cpython-312.pyc"),
            &[(1, caches, "TOOL/c")],
        ),
        // Everything is.
        (
            "all",
            (0, "src/x.py"),
            (0, "c/a.pyc"),
            &[
                (1, "py/x.py", "../dir/x.py"),
                (1, "dir", "TOOL/src"),
                (1, caches, "../c"),
                (1, "c/x.cpython-312.pyc", "TOOL/c/a.pyc"),
            ],
        ),
    ];
    for (name, source, cache, links) in cases {
        refused(relocate(&word, 1, *source, *cache, links), name);
        // A cache that notices the change, or a source that does not change.
        relocate(&word, 0, *source, *cache, links).expect(name);
        relocate(&word, 3, *source, *cache, links).expect(name);
        relocate(&path, 1, *source, *cache, links).expect(name);
    }
    // A link with a slash at its end leads to a directory only, so CPython
    // finds no cache there, also if another link is on the way.
    for links in [
        &[(1, cache, "../../c/a.pyc/")][..],
        &[(1, cache, "../../c/a.pyc/.")],
        &[(1, cache, "../../c/b/"), (1, "c/b", "a.pyc")],
        &[(1, cache, "b"), (1, "py/__pycache__/b", "../../c/a.pyc/")],
    ] {
        relocate(&word, 1, (1, "py/x.py"), (1, "c/a.pyc"), links).unwrap();
    }
    refused(
        relocate(
            &word,
            1,
            (1, "py/x.py"),
            (1, "c/x.cpython-312.pyc"),
            &[(1, caches, "../c/")],
        ),
        "directory with a slash",
    );
    // Links that end nowhere, as CPython then finds no source or no cache.
    let gone = "../gone/x.py";
    relocate(
        &word,
        1,
        (0, "src/x.py"),
        (1, cache),
        &[(1, "py/x.py", gone)],
    )
    .unwrap();
    relocate(
        &word,
        1,
        (1, "py/x.py"),
        (0, "c/a.pyc"),
        &[(1, caches, "../gone")],
    )
    .unwrap();
    // A source or a cache that cannot be followed might be such a one.
    for (source, cache, link) in [
        ((0, "src/x.py"), (1, cache), (1, "py/x.py", "/etc/x.py")),
        ((0, "src/x.py"), (1, cache), (1, "py/x.py", "x.py")),
        ((1, "py/x.py"), (0, "c/a.pyc"), (1, cache, "/etc/x.pyc")),
        ((1, "py/x.py"), (0, "c/a.pyc"), (1, caches, "/etc/caches")),
    ] {
        refused(relocate(&word, 1, source, cache, &[link]), link.2);
        // Unless nothing suggests it.
        let other = if source.0 == 0 { 0 } else { 1 };
        relocate(&path, other, source, cache, &[link]).expect(link.2);
    }
}

/// A cache too large to read whole is refused if CPython would load it with
/// the old constant, also one of a version whose strings are not read.
#[test]
fn large_caches_of_older_versions_are_refused() {
    const LIMIT: u64 = 2 << 20;
    crate::tree::with_input_limit(LIMIT, || {
        let relocate = |magic: u16, header: [u32; 2]| {
            let source = tempfile::tempdir().unwrap();
            let trees = sources(source.path());
            let py = trees[1].1.join("lib/py");
            fs::create_dir_all(py.join("__pycache__")).unwrap();
            fs::write(py.join("x.py"), format!("{POLYGLOT}X = '/nix/store'\n")).unwrap();
            let mut pyc = magic.to_le_bytes().to_vec();
            pyc.extend(b"\r\n");
            pyc.extend(header.iter().flat_map(|word| word.to_le_bytes()));
            pyc.resize(LIMIT as usize + 1, 0);
            fs::write(py.join("__pycache__/x.cpython-38.pyc"), pyc).unwrap();
            relocate_store(&trees, store_dir().path())
        };
        for (magic, header) in [(3413, [1, 0]), (3413, [0, 2]), (3379, [2, 0])] {
            let error = relocate(magic, header).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
            assert!(
                error.to_string().contains("CPython bytecode exceeds"),
                "{error}"
            );
        }
        // CPython notices that the source changed.
        for (magic, header) in [(3413, [3, 0]), (3413, [0, 1]), (3379, [1, 0])] {
            relocate(magic, header).unwrap();
        }
    });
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
