//! What setup hands to the hook and the command, which run in another sandbox.
use super::*;
use std::io::Write;
use std::os::unix::process::ExitStatusExt;

/// Prints the state of the shell that runs it.
const SHOW: &str = r#"
builtin trap - DEBUG
LC_ALL=C
echo "$PWD $(builtin umask) $IFS"
builtin set +o
builtin shopt -p
builtin trap -p
builtin alias -p
builtin ulimit -Sn
builtin ulimit -Hn
builtin declare -f
builtin declare -F
for name in "${!STATE_@}" OLDPWD HOME PATH; do builtin declare -p "$name"; done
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
alias ll='ls -l "x"' long=$'a\n\'b\' \\\\ "\ntrap -- \'c' a_quote="'" zeros=$'x\ny'
builtin umask 027
ulimit -Sn 200
ulimit -Hn 300
shopt -s nullglob dotglob
set -u -o pipefail
set +e
trap 'echo "usr $x"' USR1
trap $'echo \'a\nalias b\'\n\\\\\'\'' USR2
trap "'" URG
trap $'echo 1\necho 2' WINCH
trap '' HUP
trap 'DEBUGGED=1' DEBUG
cd /
IFS=:
mise_dev_name=changed
"#;

/// Functions of these names must not get what the state holds.
const REPLACE: &str = r#"
for STATE_NAME in alias declare export set shopt trap typeset ulimit unset; do
    eval "$STATE_NAME() { echo 'replaced $STATE_NAME'; }"
done
builtin export -f declare
"#;

/// What [terminal::rerun] showed between two lines.
fn between<'a>(shown: &'a str, start: &str, end: &str) -> &'a str {
    let (_, rest) = shown.split_once(start).expect(shown);
    rest.split_once(end).expect(shown).0
}

#[test]
fn the_hook_and_the_command_get_the_state_that_setup_left() {
    check_state(SETUP);
}

#[test]
fn functions_of_setup_that_replace_builtins_leave_the_state_alone() {
    let setup = format!("{SETUP}{REPLACE}");
    check_state(&setup);
}

fn check_state(setup: &str) {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    if !stage_bash_with_cc(temp.path(), &objects[1]) {
        return;
    }
    let Some(shown) = terminal::rerun() else {
        fs::write(objects[0].path.join("setup"), setup).unwrap();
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
        ("alias builtin=:", 37),
        // What it starts ends with it.
        ("while :; do :; done & true", 37),
        ("test ! -e /workspace", 37),
        ("trap 'exit 6' EXIT", 37),
    ] {
        let status = run(setup, "exit 37").unwrap();
        assert_eq!(status.code(), Some(code), "{setup}");
    }
    // Nothing could be recorded with these. The status depends on the Bash.
    for setup in [
        "builtin() { :; }",
        "builtin() { command builtin \"$@\"; }; export() { :; }; set -eu",
        "shopt -s expand_aliases; alias builtin=: export=:",
    ] {
        let code = run(setup, "exit 37").unwrap().code();
        assert!(matches!(code, Some(1 | 127)), "{setup}: {code:?}");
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

/// Set in the process that runs [shows_what_setup_left]'s body.
const FILES: &str = "JDIX_TEST_SETUP_FILES";
/// How many files that process has in a snapshot, if any.
const SNAPSHOT: &str = "JDIX_TEST_SNAPSHOT_FILES";

/// Run `script` after `setup`, and return the status and what that printed.
fn after(setup: &str, script: &str) -> (Option<i32>, String) {
    after_with(0, setup, script)
}

/// The same with `files` in a snapshot, and with the usual limit of open files.
fn after_with(files: usize, setup: &str, script: &str) -> (Option<i32>, String) {
    let output = Command::new("/usr/bin/prlimit")
        .args(["--nofile=1024:1024", "--"])
        .arg(std::env::current_exe().unwrap())
        .env(SNAPSHOT, files.to_string())
        .args(["--exact", "--include-ignored", "--nocapture"])
        .arg("state::shows_what_setup_left")
        .env(FILES, format!("{setup}\0{script}").replace('\0', "\u{1}"))
        .output()
        .unwrap();
    let text = [output.stdout, output.stderr].concat();
    (output.status.code(), String::from_utf8(text).unwrap())
}

#[test]
#[ignore = "a helper process of the tests below"]
fn shows_what_setup_left() {
    let Ok(both) = std::env::var(FILES) else {
        return;
    };
    let (setup, script) = both.split_once('\u{1}').unwrap();
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    assert!(stage_bash_with_cc(temp.path(), &objects[1]));
    let busybox = std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap();
    for name in [
        "busybox", "ls", "stat", "cat", "mkdir", "ln", "chmod", "mkfifo", "sleep", "cp", "wc",
    ] {
        let path = objects[2].path.join("bin").join(name);
        fs::copy(&busybox, &path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
    }
    let setup = format!("export PATH=$nativeBuildInputs/bin\n{setup}");
    fs::write(objects[0].path.join("setup"), setup).unwrap();
    let drv = closure.derivations.get_mut(&closure.drv_path).unwrap();
    drv.json["env"]["passAsFile"] = json!("MESSAGE");
    drv.json["env"]["shellHook"] = json!("if declare -F state > /dev/null; then state; fi");
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let command = ["/bin/sh", "-c", script];
    let names: Vec<_> = (0..std::env::var(SNAPSHOT).unwrap().parse().unwrap())
        .map(|name: usize| name.to_string())
        .collect();
    let status = if names.is_empty() {
        plan.status_trusted_with_hook(&command)
    } else {
        let files = names.iter().map(|name| (&**name, &b"x"[..], false));
        let nar = nar_from_files(files).unwrap();
        let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
        plan.status_trusted_in_snapshot_with_hook(&command, &source, Path::new("."))
    };
    assert_eq!(status.unwrap().code(), Some(0));
}

#[test]
#[ignore = "requires Linux Bubblewrap, a C compiler and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn the_command_gets_the_files_that_setup_left() {
    let setup = r#"
umask 022
cd /build
echo variables > env-vars
mkdir -p empty deep/er closed
echo config > deep/er/conf
export CONF=/build/deep/er/conf
echo inner > closed/inner
echo secret > secret
echo changed > "$MESSAGEPath"
cp $nativeBuildInputs/bin/busybox busybox-copy
./busybox-copy true
printf 'a\nb' > $'odd\n\xff name'
ln -s "$stdenv/setup" store
ln -s ../../etc/passwd outside
ln -s /no/such/place nowhere
ln -s deep/er way
mkfifo pipe
(trap '' HUP TERM; while :; do echo more; sleep 0.001; done >> grows) &
chmod 0 secret closed
chmod 6750 busybox-copy
chmod 555 deep/er
mkdir -m 1777 shared
mkdir -m 2755 group
chmod 0 .
"#;
    let script = r#"
set -e
cd /build
[[ $(<$CONF) == config && $(<env-vars) == variables && $(<"$MESSAGEPath") == changed ]]
[[ $(<way/conf) == config && -d empty && ! -e pipe ]]
[[ $(<$'odd\n\xff name') == $'a\nb' ]]
[[ $(stat -c %a busybox-copy secret closed deep/er empty deep) == $'750\n0\n0\n555\n755\n755' ]]
[[ $(stat -c %a shared group) == $'1777\n755' ]]
[[ $(stat -c %N store outside nowhere) == *"-> '$stdenv/setup'"*"'../../etc/passwd'"*"'/no/such/place'"* ]]
chmod 700 secret closed
[[ $(<secret) == secret && $(<closed/inner) == inner ]]
./busybox-copy true
size=$(stat -c %s grows)
sleep 0.1
[[ $size == $(stat -c %s grows) ]]
echo new > deep/new
echo complete
"#;
    let (code, shown) = after(setup, script);
    assert_eq!(code, Some(0), "{shown}");
    assert!(shown.contains("complete\n"), "{shown}");
    assert!(!shown.contains("warning"), "{shown}");
}

#[test]
#[ignore = "requires Linux Bubblewrap, a C compiler and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn what_setup_removed_stays_removed() {
    let setup = r#"
[[ -f $MESSAGEPath ]]
shopt -s nullglob dotglob
for file in /build/*; do busybox rm -r "$file"; done
shopt -u nullglob dotglob
unset IFS HOSTTYPE MACHTYPE OSTYPE HOSTNAME OPTERR PS4 TERM
"#;
    let script = r#"
[[ -z $(ls -A /build) ]] && echo complete
"#;
    let hook = "echo \"left:${IFS+IFS}${HOSTTYPE+HOSTTYPE}${MACHTYPE+MACHTYPE}${OSTYPE+OSTYPE}\
${HOSTNAME+HOSTNAME}${OPTERR+OPTERR}${PS4+PS4}${TERM+TERM}.\"";
    let (code, shown) = after(&format!("{setup}\nstate() {{ {hook}; }}"), script);
    assert_eq!(code, Some(0), "{shown}");
    assert!(shown.contains("complete\n"), "{shown}");
    assert!(shown.contains("left:.\n"), "{shown}");
    assert!(!shown.contains("warning"), "{shown}");
}

#[test]
#[ignore = "requires Linux Bubblewrap, a C compiler and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn too_many_files_of_setup_are_all_left_out_with_a_warning() {
    let script = r#"
[[ $(ls -A /build) == .attr-* && $(<"$MESSAGEPath") == literal* ]] && echo complete
"#;
    for (setup, reason) in [
        (
            "for ((i = 0; i < 260; i++)); do : > /build/$i; done",
            "more than 256 entries",
        ),
        (
            "for i in {1..65}; do printf '%1048576s' ''; done > /build/large",
            "64 MiB",
        ),
        // Neither shows in the number of files.
        (
            "echo changed > \"$MESSAGEPath\"; for i in {1..65}; do printf '%1048576s' ''; done > /build/env-vars",
            "64 MiB",
        ),
        (
            "mkdir /build/env-vars; for ((i = 0; i < 260; i++)); do : > /build/env-vars/$i; done",
            "more than 256 entries",
        ),
    ] {
        let (code, shown) = after(setup, script);
        assert_eq!(code, Some(0), "{shown}");
        assert!(shown.contains("complete\n"), "{shown}");
        assert_eq!(shown.matches("warning: ").count(), 1, "{shown}");
        assert!(shown.contains(reason), "{shown}");
    }
    // Nothing is missing that the command could look for.
    let setup = "for i in {1..65}; do printf '%1048576s' ''; done > /build/env-vars";
    let (code, shown) = after(setup, script);
    assert_eq!(code, Some(0), "{shown}");
    assert!(!shown.contains("warning"), "{shown}");
}

#[test]
#[ignore = "requires Linux Bubblewrap, a C compiler and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn files_of_setup_leave_room_for_those_of_the_project() {
    let setup = "for ((i = 0; i < 200; i++)); do echo $i > /build/$i; done";
    let script = "test $(ls /workspace | wc -l) = $FILES && ls /build";
    for (files, kept) in [(100, true), (400, false)] {
        let setup = format!("{setup}; export FILES={files}");
        let (code, shown) = after_with(files, &setup, script);
        assert_eq!(code, Some(0), "{shown}");
        assert_eq!(shown.contains("\n199\n"), kept, "{shown}");
        let warning = "open files than the limit of 1024";
        assert_eq!(shown.contains(warning), !kept, "{shown}");
    }
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn a_shell_that_never_got_ready_is_an_error() {
    let temp = tempfile::tempdir().unwrap();
    let (closure, objects) = fixture(temp.path());
    stage_bash(&objects[1]);
    let sh = objects[1].path.join("bin/sh");
    let text = format!(
        "#!{}/bin/ash\nprintf 'unset -v mise_dev_state\\n# 0\\nmise_dev_state=done\\n'\n",
        objects[1].store_path
    );
    fs::set_permissions(&sh, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(&sh, text).unwrap();
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let error = plan
        .status_trusted(&["/bin/sh", "-c", "exit 37"])
        .unwrap_err();
    assert!(matches!(error, BuildError::Invalid(_)), "{error}");
    assert!(!error.may_have_launched());
}
