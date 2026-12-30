use super::*;

/// A private directory with a path short enough for names in a shared directory.
fn short_temp_dir() -> TempDir {
    let temp = tempfile::Builder::new()
        .prefix("s")
        .rand_bytes(5)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    TempDir::from(temp)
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
    let hook = |tool: &str| format!("PATH={tool}/bin:$PATH # '{tool}'\ncat \"{tool}\"/x");
    closure.derivations.get_mut(&closure.drv_path).unwrap().json["env"]["shellHook"] =
        json!(hook(&tool));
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
    // The hook runs on the host too, so it names the same directory.
    assert_eq!(env.hook, Some(hook(path.strip_suffix("/bin").unwrap())));
    assert_eq!(env.variables["NIX_STORE"], prefix);
    assert_eq!(env.variables["FROM_FILE"], "literal $(exit 77)");
    assert!(env.functions.contains("phaseFunction"));
    // A second capture verifies the same inputs and leaves them alone.
    let before: Vec<_> = walk(&inputs);
    assert_eq!(plan.capture_env_reused(&inputs).unwrap(), env);
    assert_eq!(walk(&inputs), before);
    // Without a check for reuse, only an empty directory will do. It leaves no fingerprint.
    assert!(matches!(
        plan.capture_env_relocated(&inputs),
        Err(BuildError::Invalid(_))
    ));
    let fresh = inputs.with_file_name("f");
    fs::DirBuilder::new().mode(0o700).create(&fresh).unwrap();
    let other = plan.capture_env_relocated(&fresh).unwrap();
    assert_eq!(other.variables["NIX_STORE"], fresh.to_str().unwrap());
    assert_eq!(other.variables.len(), env.variables.len());
    let path = &other.variables["PATH"];
    assert_eq!(other.hook, Some(hook(path.strip_suffix("/bin").unwrap())));
    assert!(!fresh.with_file_name(".mise-pkg-fingerprint-f").exists());
    // The inputs cannot overlap a shell input.
    assert!(matches!(
        plan.capture_env_reused(&objects[0].path),
        Err(BuildError::Invalid(_))
    ));
}

#[test]
#[ignore = "requires Linux Bubblewrap, glibc Bash and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn a_capture_finds_its_inputs_in_two_directories() {
    use jdix_relocate::{SharedObject, SharedObjects, StoreObject};
    use std::os::unix::fs::DirBuilderExt;

    // Names in the shared directory need a short path.
    let temp = short_temp_dir();
    let root = temp.path().canonicalize().unwrap();
    let (closure, objects) = fixture(&root);
    stage_bash(&objects[1]);
    fs::write(
        objects[0].path.join("setup"),
        r#"
[[ $stdenv == "$NIX_STORE"/s/* && $nativeBuildInputs == "$NIX_STORE"/i/* ]] || exit 81
# Nothing else of either directory shows.
[[ ! -e $NIX_STORE/s/other && ! -e /nix/store ]] || exit 82
export PATH="$nativeBuildInputs/bin"
"#,
    )
    .unwrap();
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let private = |name: &str| {
        let dir = root.join(name);
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        dir
    };
    let (share, state, stage, inputs) = (private("s"), private("m"), private("t"), private("i"));
    fs::write(share.join("other"), "").unwrap();
    let signed = objects[..2].iter().map(|object| {
        let source = StoreObject {
            store_path: object.store_path.clone(),
            nar_hash: object.nar_hash.clone(),
        };
        SharedObject::new(source, object.path.clone(), object.references.clone())
    });
    let shared = SharedObjects::by_closure(&share, signed.collect()).unwrap();
    let wanted = shared
        .objects()
        .map(|(o, _)| o.store_path.clone())
        .collect();
    shared.relocate(&wanted, &stage).unwrap();
    for (_, path) in shared.objects() {
        let staged = stage.join(path.file_name().unwrap());
        jdix_core::sealed::rename_path_noreplace(&staged, path).unwrap();
    }
    assert!(shared.check(&state, false).unwrap().is_empty());

    let env = plan.capture_env_beside(&shared, &inputs, &root).unwrap();
    assert_eq!(env.variables["NIX_STORE"], root.to_str().unwrap());
    let path = env.variables["PATH"].strip_suffix("/bin").unwrap();
    assert!(Path::new(path).starts_with(&inputs) && Path::new(path).is_dir());
    assert_eq!(inputs.read_dir().unwrap().count(), 1);
    // A second capture verifies them and leaves them alone.
    let before: Vec<_> = walk(&inputs);
    assert_eq!(
        plan.capture_env_beside(&shared, &inputs, &root).unwrap(),
        env
    );
    assert_eq!(walk(&inputs), before);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        plan.capture_env_beside(&shared, &inputs, &root),
        Err(BuildError::Io(_))
    ));
    // Values that name the build directory of the sandbox are dropped.
    assert!(matches!(
        plan.capture_env_beside(&shared, &private("b"), Path::new("/build")),
        Err(BuildError::Invalid(message)) if message.contains("/build")
    ));
    // Both have to be below the directory that the environment names.
    assert!(matches!(
        plan.capture_env_beside(&shared, &private("n"), &share),
        Err(BuildError::Invalid(_))
    ));
}

#[test]
#[ignore = "requires Linux Bubblewrap, glibc Bash and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn a_capture_with_more_inputs_than_bubblewrap_takes_is_unsupported() {
    use jdix_relocate::{SharedObject, SharedObjects, StoreObject};
    use std::os::unix::fs::DirBuilderExt;

    let temp = short_temp_dir();
    let root = temp.path().canonicalize().unwrap();
    let (closure, mut objects) = fixture(&root);
    stage_bash(&objects[1]);
    fs::write(objects[0].path.join("setup"), "").unwrap();
    // The last number that fits is about 2,800.
    for (count, fits) in [(2780, true), (2990, false)] {
        objects.truncate(3);
        for n in 0..count {
            let store_path = format!("/nix/store/{n:0>32}-extra");
            let path = root.join("x").join(n.to_string());
            fs::create_dir_all(&path).unwrap();
            objects[2].references.insert(store_path.clone());
            objects.push(LocalObject {
                store_path,
                path,
                nar_hash: objects[0].nar_hash.clone(),
                references: Default::default(),
            });
        }
        let plan = DevShellPlan::new(&closure, &objects).unwrap();
        assert_eq!(plan.inputs().count(), count + 3);
        let private = |name: String| {
            let dir = root.join(name);
            fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            dir
        };
        let (share, stage) = (private(format!("s{count}")), private(format!("t{count}")));
        let inputs = private(format!("i{count}"));
        // Not the shell itself, which stays in `inputs`.
        let signed = objects[3..].iter().map(|object| {
            let source = StoreObject {
                store_path: object.store_path.clone(),
                nar_hash: object.nar_hash.clone(),
            };
            SharedObject::new(source, object.path.clone(), Default::default())
        });
        let shared = SharedObjects::by_closure(&share, signed.collect()).unwrap();
        if fits {
            let wanted = shared
                .objects()
                .map(|(o, _)| o.store_path.clone())
                .collect();
            shared.relocate(&wanted, &stage).unwrap();
            for (_, path) in shared.objects() {
                let staged = stage.join(path.file_name().unwrap());
                jdix_core::sealed::rename_path_noreplace(&staged, path).unwrap();
            }
            plan.capture_env_beside(&shared, &inputs, &root).unwrap();
            continue;
        }
        assert!(matches!(
            plan.capture_env_beside(&shared, &inputs, &root),
            Err(BuildError::Io(err)) if err.kind() == std::io::ErrorKind::Unsupported
        ));
        // Asking for the shared ones already says so.
        assert!(matches!(
            plan.shared_objects_by_closure(&share),
            Err(BuildError::Io(err)) if err.to_string().contains("9000")
        ));
        assert_eq!(inputs.read_dir().unwrap().count(), 0);
        plan.capture_env_reused(&inputs).unwrap();
    }
}

#[test]
#[ignore = "requires Linux Bubblewrap, glibc Bash and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn capture_cache_binds_linux_host_visible_inputs_to_slot_fill() {
    use jdix_nix_build::capture_cache::{CaptureCache, CaptureKey};

    let temp_a = tempfile::tempdir().unwrap();
    let (closure_a, objects_a) = fixture(temp_a.path());
    stage_bash(&objects_a[1]);
    fs::write(objects_a[0].path.join("setup"), "export SHELL_ID=alpha\n").unwrap();
    let plan_a = DevShellPlan::new(&closure_a, &objects_a).unwrap();

    let temp_b = tempfile::tempdir().unwrap();
    let (closure_b, mut objects_b) = fixture(temp_b.path());
    stage_bash(&objects_b[1]);
    fs::write(objects_b[0].path.join("setup"), "export SHELL_ID=beta\n").unwrap();
    // Give Shell B a distinct input identity so fingerprint verification treats
    // Shell A's slot contents as a mismatch and refills the slot.
    objects_b[0].nar_hash = format!("sha256:{}", "1".repeat(52));
    let plan_b = DevShellPlan::new(&closure_b, &objects_b).unwrap();

    let cache_root = tempfile::tempdir().unwrap();
    fs::set_permissions(cache_root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let cache = CaptureCache::open(&cache_root.path().join("c")).unwrap();

    let key_a = CaptureKey {
        flake_lock: b"lock-a",
        derivation: &closure_a.drv_path,
        trust: b"trust",
        salt: b"linux",
    };
    let key_b = CaptureKey {
        flake_lock: b"lock-b",
        derivation: &closure_b.drv_path,
        trust: b"trust",
        salt: b"linux",
    };

    let cap_a = cache.capture_or_load("00", key_a, &plan_a).unwrap();
    assert_eq!(cap_a.env.variables["SHELL_ID"], "alpha");
    let fill_a = cap_a.fill.clone();
    drop(cap_a);

    // Refilling the same slot with another shell invalidates Shell A's record.
    let cap_b = cache.capture_or_load("00", key_b, &plan_b).unwrap();
    assert_eq!(cap_b.env.variables["SHELL_ID"], "beta");
    assert_ne!(cap_b.fill, fill_a);
    drop(cap_b);

    assert!(cache.lookup(key_a).unwrap().is_none());
    let hit_b = cache.lookup(key_b).unwrap().expect("Shell B should hit");
    assert_eq!(hit_b.env.variables["SHELL_ID"], "beta");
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
