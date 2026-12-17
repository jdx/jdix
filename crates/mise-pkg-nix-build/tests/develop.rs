#![cfg(target_os = "linux")]

use mise_pkg_nix_build::{BuildError, DevShellPlan, LocalObject};
use mise_pkg_nix_eval::verified::{FlakeClosure, Installable, installable_closure};
use mise_pkg_store::source::{LargeSource, nar_from_files, nar_hash};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const HOOK: &str = "echo should-not-run; exit 42";

fn fixture(dir: &Path) -> (FlakeClosure, Vec<LocalObject>) {
    let system = format!("{}-linux", std::env::consts::ARCH);
    let flake = r#"{
      outputs = { self }:
        let
          system = "SYSTEM";
          boot = derivation { name = "boot"; inherit system; builder = "/never"; };
          shell = "${boot}/bin/sh";
          stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
          tool = derivation { name = "tool"; inherit system; builder = shell; };
        in {
          devShells.SYSTEM.default = derivation {
            name = "dev"; inherit system stdenv;
            builder = shell;
            args = [ "-c" "exit 99" ];
            nativeBuildInputs = [ tool ];
            shellHook = "echo should-not-run; exit 42";
            INSTALL_PREFIX = builtins.placeholder "out";
            BIN_DIR = "${builtins.placeholder "out"}/bin";
            MESSAGE = "literal $(exit 77)";
            mise_dev_hook = "from derivation";
          };
        };
    }"#
    .replace("SYSTEM", &system);
    let nar = nar_from_files([("flake.nix", flake.as_bytes(), false)]).unwrap();
    let root = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let closure = installable_closure(
        r#"{"nodes":{"root":{}},"root":"root","version":7}"#,
        &root,
        &BTreeMap::new(),
        &system,
        Installable::DevShell(None),
    )
    .unwrap();
    let objects: Vec<_> = ["stdenv", "boot", "tool"]
        .into_iter()
        .map(|name| {
            let drv = closure
                .derivations
                .values()
                .find(|drv| drv.json["name"] == name)
                .unwrap();
            let path = dir.join(name);
            fs::create_dir_all(path.join("bin")).unwrap();
            LocalObject {
                store_path: drv.outputs["out"].clone(),
                nar_hash: format!("sha256:{}", "0".repeat(52)),
                path,
                references: Default::default(),
            }
        })
        .collect();
    fs::write(objects[1].path.join("bin/sh"), "").unwrap();
    (closure, objects)
}

#[test]
fn planning_needs_no_shell_execution_and_rejects_missing_inputs() {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    assert_eq!(plan.shell_hook(), Some(HOOK));
    assert!(matches!(
        plan.run_trusted(&[""]),
        Err(BuildError::Invalid(_))
    ));
    assert!(matches!(
        DevShellPlan::new(&closure, &objects[..2]),
        Err(BuildError::Invalid(_))
    ));
    assert!(matches!(
        plan.run_trusted_with_hook(&["-c"]),
        Err(BuildError::Invalid(_))
    ));
    assert!(matches!(
        plan.status_trusted_with_hook(&[""]),
        Err(BuildError::Invalid(_))
    ));
    closure.derivations.get_mut(&closure.drv_path).unwrap().json["env"]["BASH_ENV"] =
        json!("startup");
    assert!(matches!(
        DevShellPlan::new(&closure, &objects),
        Err(BuildError::Unsupported(_))
    ));
    closure.derivations.remove(&closure.drv_path);
    assert!(matches!(
        DevShellPlan::new(&closure, &objects),
        Err(BuildError::Invalid(_))
    ));
}

#[test]
fn development_commands_reject_pass_as_file() {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    closure.derivations.get_mut(&closure.drv_path).unwrap().json["env"]["passAsFile"] =
        json!("MESSAGE");
    assert!(matches!(
        DevShellPlan::new(&closure, &objects),
        Err(BuildError::Unsupported(key)) if key == "passAsFile"
    ));
}

#[test]
fn structured_shells_cannot_bypass_hook_and_startup_checks() {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    let stdenv = closure
        .derivations
        .values_mut()
        .find(|drv| drv.json["name"] == "stdenv")
        .unwrap();
    stdenv.json["structuredAttrs"] = stdenv.json["env"].take();
    stdenv.json["env"] = json!({"out": stdenv.outputs["out"]});
    assert_eq!(
        DevShellPlan::new(&closure, &objects).unwrap().shell_hook(),
        Some(HOOK)
    );

    let root = closure.derivations.get_mut(&closure.drv_path).unwrap();
    root.json["structuredAttrs"] = root.json["env"].take();
    root.json["env"] = json!({"out": root.outputs["out"]});
    root.json["structuredAttrs"]["BASH_ENV"] = json!("/build/untrusted");
    assert!(
        matches!(DevShellPlan::new(&closure, &objects), Err(BuildError::Unsupported(msg)) if msg.contains("structured development shell"))
    );
}

// Run the host Bash as a synthetic store object. A static shell starts
// its loader inside the sandbox, with just Bash's libraries in the object.
// No host library directory is mounted or searched by the sandbox.
fn stage_bash(object: &LocalObject) {
    let root = &object.path;
    let store = &object.store_path;
    fs::copy(
        std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap(),
        root.join("bin/ash"),
    )
    .unwrap();
    fs::copy("/bin/bash", root.join("bash")).unwrap();
    let ldd = Command::new("/usr/bin/ldd")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .arg("/bin/bash")
        .output()
        .unwrap();
    assert!(ldd.status.success());
    let mut loader = None;
    for path in std::str::from_utf8(&ldd.stdout)
        .unwrap()
        .split_whitespace()
        .filter(|path| path.starts_with('/'))
    {
        let name = Path::new(path).file_name().unwrap();
        fs::copy(path, root.join(name)).unwrap();
        if name.as_encoded_bytes().starts_with(b"ld-") {
            loader = name.to_str();
        }
    }
    let loader = loader.unwrap();
    let sh = root.join("bin/sh");
    fs::write(
        &sh,
        format!(
            "#!{store}/bin/ash\nexec {store}/{loader} --library-path {store} {store}/bash \"$@\"\n"
        ),
    )
    .unwrap();
    fs::set_permissions(sh, fs::Permissions::from_mode(0o555)).unwrap();
}

#[test]
#[ignore = "requires Linux Bubblewrap, glibc Bash and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn runs_only_setup_and_the_explicit_command_in_a_fresh_sandbox() {
    let temp = tempfile::tempdir().unwrap();
    let (closure, objects) = fixture(temp.path());
    stage_bash(&objects[1]);
    let setup = objects[0].path.join("setup");
    fs::write(
        &setup,
        r#"
test -z "${shellHook+x}"
test "$mise_dev_hook" = "from derivation"
mise_dev_hook=changed
test "$INSTALL_PREFIX" = "$out"
test "$BIN_DIR" = "$out/bin"
test -z "${MISE_PKG_TEST_STATIC_SH+x}"
test ! -e "$HOME"
test ! -e /usr/bin
test ! -e /etc/shadow
[[ $(</etc/passwd) == *nixbld:x:1000:100:* ]]
[[ $(</etc/group) == *nixbld:!:100:* ]]
[[ $(</etc/hosts) == *"127.0.0.1 localhost"* ]]
test ! -e /build/marker
: > /build/marker
echo setup-diagnostic
export PATH="$nativeBuildInputs/bin"
declare -x FROM_SETUP="$MESSAGE"
set -- ignored
"#,
    )
    .unwrap();
    let tool = objects[2].path.join("bin/greet");
    fs::write(
        &tool,
        r#"#!/bin/sh
printf '%s\n' "$IN_NIX_SHELL" "$FROM_SETUP" "$HOME" "$PWD" "$out" "$#" "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o555)).unwrap();
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    for _ in 0..2 {
        let output = plan
            .run_trusted(&["greet", "two words", "$(exit 88)", ""])
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stderr, b"setup-diagnostic\n");
        assert_eq!(
            output.stdout,
            b"pure\nliteral $(exit 77)\n/build\n/build\n/build/out\n3\ntwo words\n$(exit 88)\n\n"
        );
    }
    assert_eq!(
        plan.run_trusted(&["/bin/sh", "-c", "exit 23"])
            .unwrap()
            .status
            .code(),
        Some(23)
    );
    drop(plan);
    fs::write(&setup, "set +e; return 31\n").unwrap();
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    assert_eq!(
        plan.run_trusted(&["/bin/sh", "-c", "exit 0"])
            .unwrap()
            .status
            .code(),
        Some(31)
    );
    drop(plan);
    fs::write(setup, "exit 0\n").unwrap();
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let output = plan
        .run_trusted(&["/bin/sh", "-c", "echo unexpected"])
        .unwrap();
    assert_eq!(output.status.code(), Some(125));
    assert!(output.stdout.is_empty());
    let opted_in = plan
        .run_trusted_with_hook(&["/bin/sh", "-c", "echo unexpected"])
        .unwrap();
    assert_eq!(opted_in.status.code(), Some(125));
    assert!(opted_in.stdout.is_empty());
}

#[test]
fn rejects_ambiguous_or_escaping_checkout_paths_before_launch() {
    let temp = tempfile::tempdir().unwrap();
    let (closure, objects) = fixture(temp.path());
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), "not a directory").unwrap();
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&root, &link).unwrap();
    std::os::unix::fs::symlink("..", root.join("outside")).unwrap();
    for (checkout, cwd) in [
        (Path::new("/"), "."),
        (Path::new("relative"), "."),
        (Path::new("/proc/self"), "."),
        (&link, "."),
        (&root, "outside"),
        (&root, "../project"),
        (&root, "/build"),
        (&root, "missing"),
        (&root, "file"),
    ] {
        assert!(
            matches!(
                plan.status_trusted_in(&["/bin/sh"], checkout, Path::new(cwd)),
                Err(BuildError::Invalid(_))
            ),
            "{checkout:?} {cwd}"
        );
    }
    assert!(matches!(
        plan.status_trusted(&["-c"]),
        Err(BuildError::Invalid(_))
    ));
}

#[test]
#[ignore = "requires Linux Bubblewrap, glibc Bash and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn streams_checkout_command() {
    use command_fds::{CommandFdExt, FdMapping};
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    // Run this test in a separate process so the parent controls all three
    // descriptors. Require a line of stdout before sending any input.
    if std::env::var_os("MISE_TEST_STREAM_CHILD").is_none() {
        let descriptor = tempfile::tempfile().unwrap();
        let mut command = Command::new("/usr/bin/timeout");
        command
            .fd_mappings(vec![
                FdMapping {
                    parent_fd: descriptor.try_clone().unwrap().into(),
                    child_fd: 9,
                },
                FdMapping {
                    parent_fd: descriptor.into(),
                    child_fd: 117,
                },
            ])
            .unwrap();
        let mut child = command
            .arg("30")
            .arg(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "streams_checkout_command",
                "--nocapture",
            ])
            .env_clear()
            .env("MISE_TEST_STREAM_CHILD", "1")
            .env(
                "MISE_PKG_TEST_STATIC_SH",
                std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap(),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while !line.ends_with("ready\n") {
            line.clear();
            if stdout.read_line(&mut line).unwrap() == 0 {
                panic!(
                    "child exited before streaming: {:?}",
                    child.wait_with_output().unwrap()
                );
            }
        }
        writeln!(child.stdin.take().unwrap(), "input value").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            output.stderr,
            b"input value:two words:$(exit 88):checkout data\ndevelopment checkout or working directory is inaccessible in the sandbox\n"
        );
        return;
    }

    assert!(Path::new("/proc/self/fd/9").is_file());
    assert!(Path::new("/proc/self/fd/117").is_file());
    let temp = tempfile::tempdir().unwrap();
    let (closure, objects) = fixture(temp.path());
    stage_bash(&objects[1]);
    let root = temp.path().join("checkout");
    let cwd = Path::new("sub dir/$(exit 99)");
    fs::create_dir_all(root.join(cwd)).unwrap();
    fs::write(root.join(cwd).join("message"), "checkout data").unwrap();
    fs::write(root.join(".bashrc"), "exit 98").unwrap();
    fs::write(
        objects[0].path.join("setup"),
        r#"
[[ $PWD = /build ]]
if read -r line; then exit 97; fi
cd /
set -- ignored
"#,
    )
    .unwrap();
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let status = plan
        .status_trusted(&[
            "/bin/sh",
            "-ec",
            "test ! -e /workspace; test \"$PWD\" = /build",
        ])
        .unwrap();
    assert!(status.success());
    let status = plan
        .status_trusted_in(
            &[
                "/bin/sh",
                "-ec",
                r#"
[[ $PWD = '/workspace/sub dir/$(exit 99)' ]]
[[ $HOME = /build && ! -v shellHook && ! -v MISE_TEST_STREAM_CHILD ]]
[[ ! -e /proc/self/fd/3 && ! -e /proc/self/fd/9 && ! -e /proc/self/fd/117 ]]
[[ ! -w . && ! -w /workspace && ! -w message ]]
[[ $# = 3 && -z $3 ]]
echo ready
read -r line
printf '%s:%s:%s:%s\n' "$line" "$1" "$2" "$(<message)" >&2
exit 37
"#,
                "test",
                "two words",
                "$(exit 88)",
                "",
            ],
            &root,
            cwd,
        )
        .unwrap();
    assert_eq!(status.code(), Some(37));

    // O_PATH can open this directory, but the command must not run with
    // an unreadable checkout. Test effective permissions inside Bubblewrap.
    fs::set_permissions(root.join(cwd), fs::Permissions::from_mode(0o100)).unwrap();
    let status = plan
        .status_trusted_in(&["/bin/sh", "-c", "exit 0"], &root, cwd)
        .unwrap();
    fs::set_permissions(root.join(cwd), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(status.code(), Some(125));
}

#[test]
#[ignore = "requires Linux Bubblewrap, glibc Bash and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn hooks_are_explicit_and_scoped_to_one_command() {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    stage_bash(&objects[1]);
    fs::write(
        objects[0].path.join("setup"),
        r#"
[[ ! -v shellHook && ! -v TEST && $mise_dev_hook == "from derivation" ]]
mise_dev_hook=changed
export FROM_SETUP=ready
set -eu -o pipefail
shopt -s inherit_errexit nullglob
set -- ignored
"#,
    )
    .unwrap();
    let argv = [
        "/bin/sh",
        "-c",
        r#"printf 'command:%s:%s:%s:%s\n' "$TEST" "$1" "$2" "${shellHook+x}"; exit 37"#,
        "bash",
        "two words",
        "$(exit 88)",
    ];
    let placeholder = closure.derivations[&closure.drv_path].json["env"]["INSTALL_PREFIX"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut with_hook = |hook: Option<&str>| {
        let env = &mut closure.derivations.get_mut(&closure.drv_path).unwrap().json["env"];
        if let Some(text) = hook {
            env["shellHook"] = json!(text);
        } else {
            env.as_object_mut().unwrap().remove("shellHook");
        }
        DevShellPlan::new(&closure, &objects).unwrap()
    };
    let plan = with_hook(Some(
        r#"
[[ $FROM_SETUP == ready && $PWD == /build && ! -e /build/hooked ]] || exit 90
[[ ! -e /proc/self/fd/4 ]] || exit 91
for cmdline in /proc/[0-9]*/cmdline; do
    while IFS= read -r -d '' arg; do
        [[ $arg != *private-hook-marker* ]] || exit 92
    done < "$cmdline"
done
: > /build/hooked
echo hook
echo diagnostic >&2
export TEST="a value"
set -- replaced
"#,
    ));
    for _ in 0..2 {
        let out = plan.run_trusted_with_hook(&argv).unwrap();
        assert_eq!(out.status.code(), Some(37), "{out:?}");
        assert_eq!(
            out.stdout,
            b"hook\ncommand:a value:two words:$(exit 88):x\n"
        );
        assert_eq!(out.stderr, b"diagnostic\n");
        let plain = plan.run_trusted(&argv).unwrap();
        assert_eq!(plain.stdout, b"command::two words:$(exit 88):\n");
    }
    for (hook, code, stdout) in [
        (
            "echo hook; false",
            37,
            "hook\ncommand::two words:$(exit 88):x\n",
        ),
        ("echo hook; exit 42", 42, "hook\n"),
        ("echo hook; exit 0", 0, "hook\n"),
        (
            "false; echo survived",
            37,
            "survived\ncommand::two words:$(exit 88):x\n",
        ),
        ("set -e; false; echo bad", 1, ""),
        (
            r#"set -e
[[ $# == 0 ]]
value=$(false; echo ok)
printf '%s:%s\n' "$value" /build/no-match-*
"#,
            37,
            "ok:/build/no-match-*\ncommand::two words:$(exit 88):x\n",
        ),
    ] {
        let out = with_hook(Some(hook)).run_trusted_with_hook(&argv).unwrap();
        assert_eq!(out.status.code(), Some(code), "{hook}: {out:?}");
        assert_eq!(out.stdout, stdout.as_bytes(), "{hook}");
    }
    let original = format!("echo {placeholder}");
    let plan = with_hook(Some(&original));
    assert_eq!(plan.shell_hook(), Some(original.as_str()));
    let out = plan
        .run_trusted_with_hook(&["/bin/sh", "-c", "exit 0"])
        .unwrap();
    assert_eq!(out.stdout, b"/build/out\n");
    let hook = "printf '%s' \"$shellHook\"; exit 0\n\n";
    let out = with_hook(Some(hook)).run_trusted_with_hook(&argv).unwrap();
    assert_eq!(out.stdout, hook.as_bytes());
    let plan = with_hook(None);
    assert_eq!(
        plan.run_trusted_with_hook(&argv).unwrap().stdout,
        b"command::two words:$(exit 88):\n"
    );
    let plan = with_hook(Some("exit 43"));
    assert_eq!(
        plan.status_trusted_with_hook(&argv).unwrap().code(),
        Some(43)
    );
}

#[test]
#[ignore = "requires Linux Bubblewrap, glibc Bash and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn checkout_hook_has_only_the_sandbox_view() {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    stage_bash(&objects[1]);
    fs::write(
        objects[0].path.join("setup"),
        "[[ $PWD == /build && ! -v shellHook ]]",
    )
    .unwrap();
    let root = temp.path().join("checkout");
    fs::create_dir_all(root.join("sub dir")).unwrap();
    fs::write(root.join("sub dir/message"), "test").unwrap();
    closure.derivations.get_mut(&closure.drv_path).unwrap().json["env"]["shellHook"] = json!(
        r#"
[[ $PWD == '/workspace/sub dir' && $(<message) == test && ! -w . && ! -w message ]] || exit 91
[[ ! -e /sys/class/net/eth0 && ! -e /etc/shadow && ! -e /proc/self/fd/3 && ! -e /proc/self/fd/4 ]] || exit 92
[[ -r /proc/net/dev ]] || exit 93
while read -r interface rest; do
    [[ $interface != *: || $interface == lo: ]] || exit 93
done < /proc/net/dev
export VALUE="$(<message)"
"#
    );
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let status = plan
        .status_trusted_in_with_hook(
            &[
                "/bin/sh",
                "-ec",
                r#"[[ $VALUE == test && $1 == '$(exit 88)' ]]"#,
                "bash",
                "$(exit 88)",
            ],
            &root,
            Path::new("sub dir"),
        )
        .unwrap();
    assert!(status.success(), "{status}");
    assert!(
        plan.status_trusted_in_with_hook(&["/bin/sh"], &root, Path::new(".."))
            .is_err()
    );
}

#[test]
fn oversized_export_is_rejected_before_launch_only_when_requested() {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    let hook = "x".repeat(128 * 1024 - "shellHook=".len());
    closure.derivations.get_mut(&closure.drv_path).unwrap().json["env"]["shellHook"] = json!(hook);
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    assert_eq!(plan.shell_hook(), Some(hook.as_str()));
    assert!(
        matches!(plan.run_trusted_with_hook(&["/bin/sh"]),Err(BuildError::Unsupported(m)) if m.contains("128 KiB"))
    );
}
