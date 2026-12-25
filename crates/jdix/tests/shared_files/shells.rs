//! Development shells refer to the same copies of signed objects as local builds.
use super::{
    Shared, build, check, check_clean, gc, inode, names, prefix, share, text, write_sealed,
};
use crate::support::{Fixture, KEY_NAME, Node, assert_success, publish_with, stderr, stdout};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// `dev` has only signed inputs, and `own` has `one` too. The fixture has no Bash.
/// What stands in for it prints the records of a capture.
fn fixture() -> Option<Shared> {
    let fx = super::fixture()?;
    let path = fx.flake.join("flake.nix");
    let packages = r#"      bash = mk "bash-1" { inherit sh; };
      bashenv = mk "bashenv-1" { shell = "${bash}/bin/bash"; };
      shellOf = name: extra: derivation ({
        inherit name system tool;
        stdenv = bashenv;
        builder = "${bash}/bin/bash";
        edit = "first";
      } // extra);
      dev = shellOf "dev-1" { };
      own = shellOf "own-1" { inherit one; };
      one = local"#;
    let nix = text(&path)
        .replacen("      one = local", packages, 1)
        .replacen(
            "inherit hello fail ",
            "inherit hello fail bash bashenv dev own ",
            1,
        );
    fs::write(&path, nix).unwrap();
    let (sh, bash) = (fx.out_path("sh"), fx.out_path("bash"));
    let script = format!(
        "#!{sh}/bin/sh\nprintf 'mise-dev-env-v1\\0x\\0TOOL\\0%s\\0x\\0ONE\\0%s\\0x\\0EDIT\\0%s\\0x\\0NIX_STORE\\0/nix/store\\0end\\0' \"$tool/tool\" \"$one\" \"$edit\"\n"
    );
    let bin = Node::Dir(vec![("bash", Node::File(script.into_bytes(), true))]);
    let tree = Node::Dir(vec![("bin", bin)]);
    publish_with(&fx.cache, &bash, &[&sh], &tree, &fx.trusted, KEY_NAME);
    fx.publish("bashenv", &Node::Dir(vec![]), &fx.trusted);
    Some(fx)
}

const SIGNED: [&str; 5] = ["bash-1", "bashenv-1", "lib-1", "sh-1", "tool-1"];

fn edit(fx: &Fixture, to: &str) {
    let path = fx.flake.join("flake.nix");
    let nix = text(&path);
    let line = nix.lines().find(|line| line.contains("edit = ")).unwrap();
    let nix = nix.replacen(line, &format!("        edit = \"{to}\";"), 1);
    fs::write(&path, nix).unwrap();
}

fn env_command(fx: &Fixture, shell: &str) -> Command {
    let mut command = fx.jdix();
    command.args(["env", "--json", &format!(".#{shell}")]);
    command
}

struct Env {
    tool: PathBuf,
    one: String,
    edit: String,
}

fn env_of(out: &Output) -> Env {
    assert_success(out);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let value = |name: &str| match &json["variables"][name]["value"] {
        serde_json::Value::String(value) => value.clone(),
        _ => panic!("no {name} in {json}"),
    };
    Env {
        tool: value("TOOL").into(),
        one: value("ONE"),
        edit: value("EDIT"),
    }
}

fn env(fx: &Fixture, shell: &str) -> Env {
    env_of(&env_command(fx, shell).output().unwrap())
}

/// Its tool is the shared one and leads to its library.
fn check_tool(fx: &Fixture, tool: &Path) {
    assert!(tool.starts_with(fx.canonical_root().join("jdixs")));
    let line = text(tool);
    let (own, lib) = line.trim().split_once(' ').unwrap();
    assert_eq!(Path::new(own).join("tool"), tool);
    assert!(text(lib).starts_with(lib.strip_suffix("/lib").unwrap()));
}

fn only_prefix(fx: &Fixture) -> PathBuf {
    let prefixes = fx.prefixes();
    assert_eq!(prefixes.len(), 1, "{prefixes:?}");
    fx.canonical_root().join(prefixes[0].file_name().unwrap())
}

/// The helper that holds an open shell's prefix ends soon after the shell.
fn collect_all(fx: &Fixture) {
    for _ in 0..200 {
        gc(fx, &[]);
        if names(fx).is_empty() && fx.prefixes().is_empty() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("{:?} {:?}", names(fx), fx.prefixes());
}

#[test]
fn a_shell_shares_its_signed_inputs() {
    let Some(fx) = fixture() else { return };
    let first = env(&fx, "dev");
    check_tool(&fx, &first.tool);
    assert_eq!((&*first.edit, &*first.one), ("first", ""));
    assert_eq!(names(&fx), SIGNED);
    let kept = only_prefix(&fx);
    assert_eq!(fs::read_dir(kept.join("r")).unwrap().count(), 0);
    let before = inode(&fx, "lib-1");

    // Opened again, not captured again.
    assert_eq!(env(&fx, "dev").tool, first.tool);
    let mut develop = fx.shim();
    develop.args(["develop", ".#dev", "-c", "/bin/sh", "-c", "cat \"$TOOL\""]);
    let out = develop.output().unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), text(&first.tool));
    assert_eq!(only_prefix(&fx), kept);

    // An edit needs nothing new, and a build finds the same objects.
    edit(&fx, "second");
    let second = env(&fx, "dev");
    assert_eq!((second.edit, &second.tool), ("second".into(), &first.tool));
    assert_eq!(fx.prefixes().len(), 2);
    check(&fx, &build(&fx, "one"));
    assert_eq!(names(&fx), SIGNED);
    assert_eq!(inode(&fx, "lib-1"), before);
    collect_all(&fx);
    check_tool(&fx, &env(&fx, "dev").tool);
    check_clean(&fx);
}

#[test]
fn a_shell_keeps_what_was_built_here_in_its_prefix() {
    let Some(fx) = fixture() else { return };
    let shell = env(&fx, "own");
    check_tool(&fx, &shell.tool);
    let one = Path::new(&shell.one);
    check(&fx, one);
    assert_eq!(prefix(one), only_prefix(&fx));
    assert_eq!(fs::read_dir(one.parent().unwrap()).unwrap().count(), 1);
    assert_eq!(names(&fx), SIGNED);
}

/// `print-dev-env --profile` names the prefix alone.
#[test]
fn a_profile_keeps_the_shared_inputs() {
    let Some(fx) = fixture() else { return };
    let tool = env(&fx, "dev").tool;
    let profile = fx.base.join("profile");
    let mut command = fx.shim();
    command.args(["print-dev-env", ".#dev", "--profile"]);
    assert_success(&command.arg(&profile).output().unwrap());
    edit(&fx, "second");
    env(&fx, "dev");
    gc(&fx, &[]);
    assert_eq!(fx.prefixes().len(), 1);
    assert_eq!(names(&fx), SIGNED);
    check_tool(&fx, &tool);
}

/// Libraries are found below jdix's root, which must not become the store of a
/// Nix that the shell starts. Every way in agrees on that, and also for the
/// kept capture of an earlier jdix, which has the logical directory.
#[test]
fn programs_of_a_shell_get_no_store_directory() {
    let Some(fx) = fixture() else { return };
    let root = fx.canonical_root().display().to_string();
    for _ in 0..2 {
        let out = env_command(&fx, "dev").output().unwrap();
        assert_success(&out);
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let expected = serde_json::json!({ "type": "var", "value": root });
        assert_eq!(json["variables"]["NIX_STORE"], expected);
    }
    let script = |args: &[&str]| {
        let out = fx.jdix().args(args).output().unwrap();
        assert_success(&out);
        stdout(&out)
    };
    let bash = script(&["env", "--bash", ".#dev"]);
    assert!(bash.contains(&format!("NIX_STORE='{root}'\nexport -n NIX_STORE\n")));
    for (shell, line) in [
        ("--zsh", "unset NIX_STORE"),
        ("--fish", "set -gx NIX_STORE"),
    ] {
        let text = script(&["env", shell, ".#dev"]);
        let lines: Vec<_> = text.lines().filter(|l| l.contains("NIX_STORE")).collect();
        assert_eq!(lines, [line]);
    }
    let mut command = fx.shim();
    command.args(["develop", ".#dev", "-c", "/bin/sh", "-c"]);
    command
        .arg("echo \"[$NIX_STORE]\"")
        .env("NIX_STORE", "/nix/store");
    let out = command.output().unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out).trim_end(), "[]");
}

/// An open shell after an edit, a collection and a repair.
#[test]
fn an_open_shell_keeps_its_inputs() {
    let Some(fx) = fixture() else { return };
    let tool = env(&fx, "dev").tool;
    let script = "echo open; while read line; do cat \"$TOOL\"; echo end; done";
    let mut open = fx.shim();
    open.args(["develop", ".#dev", "-c", "/bin/sh", "-c", script]);
    open.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut open = open.spawn().unwrap();
    let mut stdin = open.stdin.take().unwrap();
    let mut lines = BufReader::new(open.stdout.take().unwrap()).lines();
    assert_eq!(lines.next().unwrap().unwrap(), "open");
    let good = text(&tool);
    let mut works = |fx: &Fixture| {
        writeln!(stdin, "go").unwrap();
        assert_eq!(lines.next().unwrap().unwrap(), good.trim());
        assert_eq!(lines.next().unwrap().unwrap(), "end");
        check_tool(fx, &tool);
    };
    works(&fx);
    // Nothing else uses the tool any more.
    let path = fx.flake.join("flake.nix");
    let whole = text(&path);
    fs::write(
        &path,
        whole.replacen("system tool;", "system; tool = more;", 1),
    )
    .unwrap();
    let mut other = env_command(&fx, "dev");
    assert_success(&other.output().unwrap());
    let mut gone = SIGNED.to_vec();
    gone.insert(3, "more-1");
    assert_eq!(names(&fx), gone);
    gc(&fx, &[]);
    assert_eq!(fx.prefixes().len(), 1);
    assert_eq!(names(&fx), SIGNED);
    works(&fx);
    // Another project's build puts a damaged object right.
    write_sealed(&tool, "damaged");
    fs::write(&path, whole).unwrap();
    build(&fx, "one");
    works(&fx);
    gc(&fx, &[]);
    works(&fx);
    drop(works);
    drop(stdin);
    assert!(open.wait().unwrap().success());
    collect_all(&fx);
}

/// Each start looks whether the inputs are in their places.
#[test]
fn a_shell_with_a_missing_input_is_captured_again() {
    let Some(fx) = fixture() else { return };
    let tool = env(&fx, "dev").tool;
    let lib = share(&fx)["lib-1"].clone();
    type Change = fn(&Path);
    let changes: [(&str, Change); 5] = [
        ("all gone", |lib| {
            jdix_relocate::remove_tree(lib.parent().unwrap()).unwrap();
        }),
        ("gone", |lib| jdix_relocate::remove_tree(lib).unwrap()),
        ("a link", |lib| {
            jdix_relocate::remove_tree(lib).unwrap();
            symlink("/", lib).unwrap();
        }),
        ("a copy", |lib| {
            let data = fs::read(lib.join("lib")).unwrap();
            jdix_relocate::remove_tree(lib).unwrap();
            fs::create_dir(lib).unwrap();
            fs::write(lib.join("lib"), data).unwrap();
        }),
        ("one file more", |lib| {
            fs::set_permissions(lib, fs::Permissions::from_mode(0o755)).unwrap();
            fs::write(lib.join("extra"), "").unwrap();
            fs::set_permissions(lib, fs::Permissions::from_mode(0o555)).unwrap();
        }),
    ];
    for (what, change) in changes {
        gc(&fx, &["--dry-run"]);
        let count = fx.prefixes().len();
        change(&lib);
        let again = env(&fx, "dev");
        assert_eq!(again.tool, tool, "{what}");
        check_tool(&fx, &tool);
        assert!(!lib.join("extra").exists());
        assert_eq!(fx.prefixes().len(), count + 1, "{what}");
        env(&fx, "dev");
        assert_eq!(fx.prefixes().len(), count + 1, "{what}");
    }
    // Without its fingerprint, an object that is there will do.
    let count = fx.prefixes().len();
    let state = fx.canonical_root().join("jdixs/.jdix");
    fs::remove_file(state.join(lib.file_name().unwrap())).unwrap();
    env(&fx, "dev");
    assert_eq!(fx.prefixes().len(), count);
    // Without a list nobody knows.
    for dir in fx.prefixes() {
        let _ = fs::write(dir.join("shared.json"), "{");
    }
    env(&fx, "dev");
    assert_eq!(fx.prefixes().len(), count + 1);
}

/// It can't open with an input missing, so it says why.
#[test]
fn a_shell_that_cannot_be_completed_does_not_open() {
    let Some(fx) = fixture() else { return };
    env(&fx, "dev");
    jdix_relocate::remove_tree(&share(&fx)["lib-1"]).unwrap();
    jdix_relocate::remove_tree(&fx.root.join("runtime/store")).unwrap();
    fs::rename(&fx.cache, fx.cache.with_extension("away")).unwrap();
    let out = env_command(&fx, "dev").arg("--offline").output().unwrap();
    assert!(!out.status.success());
    assert!(stdout(&out).is_empty(), "{}", stdout(&out));
    assert!(stderr(&out).contains("error: "), "{}", stderr(&out));
}

#[cfg(debug_assertions)]
#[test]
fn a_killed_capture_leaves_nothing_wrong() {
    for step in ["listed", "staged", "published one", "published", "recorded"] {
        let Some(fx) = fixture() else { return };
        let mut killed = env_command(&fx, "dev");
        killed.env("JDIX_TEST_SHARE_KILL", step);
        assert_eq!(killed.output().unwrap().status.code(), None, "{step}");
        check_tool(&fx, &env(&fx, "dev").tool);
        assert_eq!(names(&fx), SIGNED);
        gc(&fx, &[]);
        assert!(names(&fx).is_empty(), "{step}");
        check_clean(&fx);
    }
}

/// A build finds a shared object damaged and ends before it is repaired.
#[cfg(debug_assertions)]
#[test]
fn a_killed_repair_leaves_no_damaged_input_to_a_kept_shell() {
    for step in ["staged", "published one", "published", "recorded"] {
        for lost in [false, true] {
            let Some(fx) = fixture() else { return };
            let tool = env(&fx, "dev").tool;
            let lib = share(&fx)["lib-1"].clone();
            fs::set_permissions(&lib, fs::Permissions::from_mode(0o755)).unwrap();
            fs::write(lib.join("extra"), "").unwrap();
            fs::set_permissions(&lib, fs::Permissions::from_mode(0o555)).unwrap();
            if lost {
                let state = fx.canonical_root().join("jdixs/.jdix");
                fs::remove_file(state.join(lib.file_name().unwrap())).unwrap();
            }
            let mut killed = super::command(&fx, "one", &[]);
            killed.env("JDIX_TEST_SHARE_KILL", step);
            assert_eq!(killed.output().unwrap().status.code(), None, "{step}");
            assert_eq!(env(&fx, "dev").tool, tool, "{step} {lost}");
            check_tool(&fx, &tool);
            assert!(!lib.join("extra").exists(), "{step} {lost}");
            // Set up again no more than once.
            let count = fx.prefixes().len();
            env(&fx, "dev");
            assert_eq!(fx.prefixes().len(), count, "{step} {lost}");
        }
    }
}

#[test]
fn shells_and_builds_and_collections_at_the_same_time() {
    let Some(fx) = fixture() else { return };
    let profile = fx.base.join("profile");
    let result = fx.base.join("result");
    for round in 0..4 {
        edit(&fx, &round.to_string());
        let mut shell = fx.shim();
        shell.args(["print-dev-env", "--json", ".#dev", "--profile"]);
        shell.arg(&profile);
        let build = super::command(&fx, "one", &["-o", result.to_str().unwrap()]);
        let mut collect = fx.shim();
        collect.args(["store", "gc"]);
        let running = [shell, build, collect].map(|mut command| {
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            command.spawn().unwrap()
        });
        for child in running {
            assert_success(&child.wait_with_output().unwrap());
        }
        let shell = env(&fx, "dev");
        assert_eq!(shell.edit, round.to_string());
        check_tool(&fx, &shell.tool);
        check(&fx, &fs::read_link(&result).unwrap());
    }
}

#[test]
fn a_shell_in_a_long_root_has_its_own_copy() {
    let Some(mut fx) = fixture() else { return };
    let parent = fx.root.parent().unwrap().canonicalize().unwrap();
    // A temporary directory can be that long already.
    let root = "r".repeat(28usize.saturating_sub(parent.as_os_str().len()).max(1));
    fx.root = fx.root.with_file_name(root);
    let shell = env(&fx, "dev");
    let kept = only_prefix(&fx);
    assert!(shell.tool.starts_with(kept.join("r")));
    assert!(!kept.join("shared.json").exists());
    assert_eq!(fs::read_dir(kept.join("r")).unwrap().count(), SIGNED.len());
    assert_eq!(env(&fx, "dev").tool, shell.tool);
    assert_eq!(only_prefix(&fx), kept);
}

/// A universal variable outlives the session. Neither the line nor leaving the
/// shell again may change it.
#[test]
fn env_leaves_a_universal_variable_of_fish_alone() {
    let Some(fx) = fixture() else { return };
    let run = |script: &str, inherited: Option<&str>| {
        let mut command = fx.command("fish");
        command.args(["-c", script]).env_remove("NIX_STORE");
        for name in ["CONFIG", "DATA", "CACHE"] {
            command.env(format!("XDG_{name}_HOME"), fx.base.join("fish"));
        }
        command.envs(inherited.map(|value| ("NIX_STORE", value)));
        command.output()
    };
    if run("true", None).is_err() {
        crate::support::skipped("no fish");
        return;
    }
    let shown = |script: &str, inherited: Option<&str>| {
        let out = run(script, inherited).unwrap();
        assert_success(&out);
        stdout(&out)
    };
    let jdix = env!("CARGO_BIN_EXE_jdix");
    let load = format!("{jdix} env --fish .#dev 2>/dev/null | source");
    let load = format!("{load}; or exit 1; env | grep '^NIX_STORE='");
    for scope in ["-U", "-Ux"] {
        shown(&format!("set {scope} NIX_STORE /mine"), None);
        for inherited in [None, Some("/outer")] {
            assert_eq!(shown(&load, inherited), "NIX_STORE=\n", "{scope}");
            assert_eq!(shown("echo $NIX_STORE", None), "/mine\n", "{scope}");
            let left = format!("{load} >/dev/null; set -e -g NIX_STORE; echo $NIX_STORE");
            assert_eq!(shown(&left, inherited), "/mine\n", "{scope}");
        }
    }
}
