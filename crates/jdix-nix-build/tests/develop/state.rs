//! What setup hands to the hook and the command, which run in another sandbox.
use super::*;
use std::io::Write;
use std::os::unix::process::ExitStatusExt;

/// Prints the state of the shell that runs it.
const SHOW: &str = r#"
trap - DEBUG
LC_ALL=C
echo "$PWD $(builtin umask) $IFS"
set +o
shopt -p
trap -p
alias -p
ulimit -Sn
ulimit -Hn
declare -f
declare -F
for name in "${!STATE_@}" OLDPWD HOME PATH; do declare -p "$name"; done
echo "$DEBUGGED"
"#;

const COMMAND: &str = r#"
printf '%q\n' "$STATE_TEXT" "$STATE_LINES" "$STATE_BYTES" "$STATE_EXPORTED_NUMBER"
echo "${STATE_EMPTY-unset} ${STATE_HIDDEN-hidden} ${MESSAGE-unset} $PWD $(builtin umask)"
greet command
exit 37
"#;

const SETUP: &str = r#"
[[ $MESSAGE == 'literal $(exit 77)' ]] || return 9
unset MESSAGE
export PATH="$nativeBuildInputs/bin"
export STATE_TEXT="two  words" STATE_LINES=$'a\n\tb \'c\' "d" $HOME `id` \\ é' STATE_EMPTY=
export STATE_BYTES=$'\xff\x01\xfe'
STATE_HIDDEN=1
declare -x STATE_DECLARED
STATE_LIST=("two words" "" $'c\nd' '$(exit 8)')
STATE_SPARSE=([3]=c [7]=d)
STATE_NONE=()
declare -A STATE_MAP=([k 1]="v'1" [']']=z ['$x']=y)
declare -A STATE_NO_MAP=()
declare -i STATE_NUMBER=7
declare -ix STATE_EXPORTED_NUMBER=8
declare -r STATE_CONSTANT=c
declare -l STATE_LOWER=ABC
declare -n STATE_REFERENCE=STATE_TEXT
greet() {
    local line
    read -r line <<EOF
hi $1
EOF
    echo "$line"
}
shopt -s extglob
globbed() { case $1 in +(a|b)) : ;; esac; }
shopt -u extglob
odd-name() { :; }
umask() { echo replaced; }
printf() { echo replaced; }
export -f greet
readonly -f globbed
alias ll='ls -l "x"'
builtin umask 027
ulimit -Sn 200
ulimit -Hn 300
shopt -s nullglob dotglob
set -u -o pipefail
set +e
trap 'echo "usr $x"' USR1
trap '' HUP
trap 'DEBUGGED=1' DEBUG
cd /
IFS=:
mise_dev_name=changed
"#;

/// What [terminal::rerun] showed between two lines.
fn between<'a>(shown: &'a str, start: &str, end: &str) -> &'a str {
    let (_, rest) = shown.split_once(start).expect(shown);
    rest.split_once(end).expect(shown).0
}

#[test]
fn the_hook_and_the_command_get_the_state_that_setup_left() {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    if !stage_bash_with_cc(temp.path(), &objects[1]) {
        return;
    }
    let Some(shown) = terminal::rerun() else {
        fs::write(objects[0].path.join("setup"), SETUP).unwrap();
        let drv = closure.derivations.get_mut(&closure.drv_path).unwrap();
        drv.json["env"]["shellHook"] = json!(SHOW);
        let plan = DevShellPlan::new(&closure, &objects).unwrap();
        // One shell runs everything here.
        let one = plan
            .run_trusted_with_hook(&["/bin/sh", "-c", COMMAND])
            .unwrap();
        // Not with a macro, whose output the test's harness would keep.
        let mut shown = std::io::stdout();
        let text = String::from_utf8_lossy(&one.stdout);
        writeln!(shown, "== one\n{text}== two").unwrap();
        let two = plan
            .status_trusted_with_hook(&["/bin/sh", "-c", COMMAND])
            .unwrap();
        writeln!(shown, "== end").unwrap();
        assert_eq!((one.status.code(), two.code()), (Some(37), Some(37)));
        return;
    };
    let one = between(&shown, "== one\n", "== two\n");
    assert_eq!(one, between(&shown, "== two\n", "== end\n"));
    for text in [
        "/build 0027 ",
        "declare -r STATE_CONSTANT=\"c\"\n",
        "declare -n STATE_REFERENCE=\"STATE_TEXT\"\n",
        "trap -- '' SIGHUP\n",
        "alias ll=",
        "\n200\n300\n",
        "hidden unset /build 0027\nhi command\n",
    ] {
        assert!(one.contains(text), "{text}: {one}");
    }
}

#[test]
fn only_the_hook_and_the_command_get_the_terminal() {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    if !stage_bash_with_cc(temp.path(), &objects[1])
        || !terminal::compile_probe(&objects[2].path.join("bin/probe"))
    {
        return;
    }
    let Some(shown) = terminal::rerun() else {
        let setup = r#""$nativeBuildInputs/bin/probe" /build/probed && export kept=1"#;
        fs::write(objects[0].path.join("setup"), setup).unwrap();
        let drv = closure.derivations.get_mut(&closure.drv_path).unwrap();
        drv.json["env"]["shellHook"] =
            json!("test -t 0 && test -t 1 && test -t 2 && export HOOK=1");
        let plan = DevShellPlan::new(&closure, &objects).unwrap();
        let root = temp.path().join("checkout");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), "").unwrap();
        let nar = nar_from_files([("file", b"".as_slice(), false)]).unwrap();
        let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
        let command = |hook: &str| {
            let test = format!(
                "test -t 0 && test -t 1 && test -t 2 && test $kept = 1 && test \"$HOOK\" = \"{hook}\" && exit 37"
            );
            ["/bin/sh".to_owned(), "-c".to_owned(), test]
        };
        let (plain, hook, here) = (command(""), command("1"), Path::new("."));
        for status in [
            plan.status_trusted(&plain),
            plan.status_trusted_with_hook(&hook),
            plan.status_trusted_in(&plain, &root, here),
            plan.status_trusted_in_with_hook(&hook, &root, here),
            plan.status_trusted_in_snapshot(&plain, &source, here),
            plan.status_trusted_in_snapshot_with_hook(&hook, &source, here),
        ] {
            assert_eq!(status.unwrap().code(), Some(37));
        }
        return;
    };
    terminal::check(&shown, 6);
}

#[test]
fn a_command_runs_only_after_a_complete_setup() {
    let temp = tempfile::tempdir().unwrap();
    let (closure, objects) = fixture(temp.path());
    if !stage_bash_with_cc(temp.path(), &objects[1]) {
        return;
    }
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let root = temp.path().join("checkout");
    fs::create_dir(&root).unwrap();
    let run = |setup: &str, script: &str| {
        fs::write(objects[0].path.join("setup"), setup).unwrap();
        plan.status_trusted_in(&["/bin/sh", "-c", script], &root, Path::new("."))
    };
    for (setup, code) in [
        ("return 3", 3),
        ("exit 7", 7),
        ("exit 0", 125),
        ("set -e; (exit 5)", 5),
        // What it starts ends with it.
        ("while :; do :; done & true", 37),
        ("test ! -e /workspace", 37),
        ("trap 'exit 6' EXIT", 37),
    ] {
        let status = run(setup, "exit 37").unwrap();
        assert_eq!(status.code(), Some(code), "{setup}");
    }
    assert_eq!(run("true", "kill -9 $$").unwrap().code(), Some(137));
    assert_eq!(run("true", "exit 126").unwrap().signal(), None);
    // Nothing recorded what this left, so nothing may run in it.
    let error = run("exec /bin/sh -c 'exit 0'", "exit 37").unwrap_err();
    assert!(matches!(error, BuildError::Invalid(_)), "{error}");
    assert!(!error.may_have_launched());
    fs::write(objects[0].path.join("setup"), "true").unwrap();
    let status = plan.status_trusted(&["no-such-command"]).unwrap();
    assert_eq!(status.code(), Some(127));
}
