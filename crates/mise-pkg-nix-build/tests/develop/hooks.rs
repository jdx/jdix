use super::*;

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
    closure.derivations.get_mut(&closure.drv_path).unwrap().json["env"]["passAsFile"] =
        json!("MESSAGE");
    let root = temp.path().join("checkout");
    fs::create_dir_all(root.join("sub dir")).unwrap();
    fs::write(root.join("sub dir/message"), "test").unwrap();
    closure.derivations.get_mut(&closure.drv_path).unwrap().json["env"]["shellHook"] = json!(
        r#"
[[ $PWD == '/workspace/sub dir' && $(<message) == test && ! -w . && ! -w message ]] || exit 91
[[ ! -e /sys/class/net/eth0 && ! -e /etc/shadow && ! -e /proc/self/fd/3 && ! -e /proc/self/fd/4 ]] || exit 92
[[ ! -e /proc/self/fd/5 && $(<"$MESSAGEPath") == 'literal $(exit 77)' ]] || exit 94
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

#[test]
#[ignore = "requires Linux Bubblewrap, glibc Bash and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn capture_keeps_setup_exports_as_data_and_never_runs_the_hook() {
    let temp = tempfile::tempdir().unwrap();
    let (closure, objects) = fixture(temp.path());
    stage_bash(&objects[1]);
    fs::write(
        objects[0].path.join("setup"),
        r#"
export PATH="$nativeBuildInputs/bin"
export FROM_SETUP="two words
and a line"
export NIX_CFLAGS_COMPILE="-isystem $nativeBuildInputs/include"
export LEAKED="-L$NIX_BUILD_TOP/lib"
export SSL_CERT_FILE=/no-cert-file.crt
declare -a NOT_EXPORTED=(a b)
LOCAL_ONLY=1
phaseFunction() { echo "phase $1"; }
set -eu -o pipefail
echo setup-diagnostic
"#,
    )
    .unwrap();
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let tool = closure
        .derivations
        .values()
        .find(|drv| drv.json["name"] == "tool")
        .unwrap()
        .outputs["out"]
        .clone();
    let env = plan.capture_env().unwrap();
    assert_eq!(env.variables["PATH"], format!("{tool}/bin"));
    assert_eq!(env.variables["FROM_SETUP"], "two words\nand a line");
    assert_eq!(
        env.variables["NIX_CFLAGS_COMPILE"],
        format!("-isystem {tool}/include")
    );
    assert_eq!(env.variables["MESSAGE"], "literal $(exit 77)");
    // The shell's own output only exists in the sandbox.
    for name in ["INSTALL_PREFIX", "BIN_DIR", "LEAKED"] {
        assert!(env.dropped.iter().any(|dropped| dropped == name), "{name}");
    }
    for name in [
        "LEAKED",
        "SSL_CERT_FILE",
        "HOME",
        "out",
        "IN_NIX_SHELL",
        "PWD",
    ] {
        assert!(!env.variables.contains_key(name), "{name}");
    }
    for name in ["NOT_EXPORTED", "LOCAL_ONLY", "shellHook", "mise_dev_dir"] {
        assert!(!env.variables.contains_key(name), "{name}");
    }
    assert!(
        env.functions.contains("phaseFunction ()"),
        "{}",
        env.functions
    );
    assert_eq!(env.hook.as_deref(), Some(HOOK));
    assert_eq!(plan.capture_env().unwrap(), env);
}

#[test]
#[ignore = "requires Linux Bubblewrap, glibc Bash and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn reused_capture_names_relocated_inputs_that_stay_on_the_host() {
    use std::os::unix::fs::DirBuilderExt;

    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    stage_bash(&objects[1]);
    fs::write(
        objects[0].path.join("setup"),
        r#"
[[ $NIX_STORE != /nix/store && $stdenv == "$NIX_STORE"/* ]] || exit 81
[[ ! -e /nix/store ]] || exit 82
export PATH="$nativeBuildInputs/bin"
export FROM_FILE="$(<"$MESSAGEPath")"
phaseFunction() { :; }
"#,
    )
    .unwrap();
    closure.derivations.get_mut(&closure.drv_path).unwrap().json["env"]["passAsFile"] =
        json!("MESSAGE");
    let tool = closure
        .derivations
        .values()
        .find(|drv| drv.json["name"] == "tool")
        .unwrap()
        .outputs["out"]
        .clone();
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    // Relocation needs a private chain of directories.
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let inputs = temp.path().canonicalize().unwrap().join("i");
    fs::DirBuilder::new().mode(0o700).create(&inputs).unwrap();
    let env = plan.capture_env_reused(&inputs).unwrap();
    let prefix = inputs.to_str().unwrap();
    let path = &env.variables["PATH"];
    assert!(
        path.starts_with(prefix) && path.ends_with("/bin"),
        "{env:?}"
    );
    // Relocation keeps every path the same length.
    assert_eq!(path.len(), format!("{tool}/bin").len());
    assert!(Path::new(path).is_dir(), "{path}");
    assert_eq!(env.variables["NIX_STORE"], prefix);
    assert_eq!(env.variables["FROM_FILE"], "literal $(exit 77)");
    assert!(env.functions.contains("phaseFunction"));
    // A second capture verifies the same inputs and leaves them alone.
    let before: Vec<_> = walk(&inputs);
    assert_eq!(plan.capture_env_reused(&inputs).unwrap(), env);
    assert_eq!(walk(&inputs), before);
    // The inputs cannot overlap a shell input.
    assert!(matches!(
        plan.capture_env_reused(&objects[0].path),
        Err(BuildError::Invalid(_))
    ));
}

fn walk(dir: &Path) -> Vec<(std::path::PathBuf, u64)> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let meta = entry.path().symlink_metadata().unwrap();
        entries.push((entry.path(), meta.len()));
        if meta.is_dir() {
            entries.extend(walk(&entry.path()));
        }
    }
    entries.sort();
    entries
}
