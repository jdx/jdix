use super::*;
use mise_pkg_store::source::SourceSnapshot;
use std::os::unix::fs::symlink;

fn capture(root: &Path) -> SourceSnapshot {
    SourceSnapshot::capture(
        root,
        |path| path != Path::new("hidden"),
        &Default::default(),
    )
    .unwrap()
}

#[test]
fn snapshot_cwd_must_be_a_real_directory_in_the_selected_tree() {
    let temp = tempfile::tempdir().unwrap();
    let (closure, objects) = fixture(temp.path());
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let root = temp.path().join("project");
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::create_dir(root.join("hidden")).unwrap();
    symlink("sub", root.join("link")).unwrap();
    fs::write(root.join("file"), "").unwrap();
    let captured = capture(&root);
    let snapshot = captured.index().unwrap();
    for cwd in [
        "/",
        "../project",
        "sub/..",
        "file",
        "hidden",
        "link",
        "missing",
    ] {
        assert!(
            matches!(
                plan.status_trusted_in_snapshot(&["/bin/sh"], &snapshot, Path::new(cwd)),
                Err(BuildError::Invalid(_))
            ),
            "{cwd}"
        );
    }
}

#[test]
#[ignore = "requires Linux Bubblewrap, glibc Bash and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn hook_writes_are_shared_with_one_command_only() {
    exercise_snapshot(0);
}

#[test]
#[ignore = "requires prlimit, Bubblewrap --tmp-overlay, glibc Bash and trusted MISE_PKG_TEST_STATIC_SH"]
fn large_snapshot_shares_writes_only_with_one_command() {
    const CHILD: &str = "MISE_PKG_TEST_PRLIMIT_CHILD";
    if std::env::var_os(CHILD).is_some() {
        exercise_snapshot(6600);
        // Cleanup must use fewer descriptors than the directory depth.
        let temp = tempfile::tempdir().unwrap();
        let (closure, objects) = fixture(temp.path());
        stage_bash(&objects[1]);
        fs::write(objects[0].path.join("setup"), "true\n").unwrap();
        let plan = DevShellPlan::new(&closure, &objects).unwrap();
        let deep = "d/".repeat(48);
        let names: Vec<_> = (0..513).map(|i| format!("{deep}{i}")).collect();
        let nar =
            nar_from_files(names.iter().map(|s| (s.as_str(), b"x".as_slice(), false))).unwrap();
        let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
        let result = plan
            .status_trusted_in_snapshot(
                &["/bin/sh", "-ec", "test -f 512 && exit 29"],
                &source,
                Path::new(&deep),
            )
            .unwrap();
        assert_eq!(result.code(), Some(29));
        return;
    }
    // Limit only the child, never the host test runner or Cargo.
    let status = Command::new("/usr/bin/prlimit")
        .arg("--nofile=32:32")
        .arg("--")
        .arg(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            std::thread::current().name().unwrap(),
        ])
        .env(CHILD, "1")
        .status()
        .unwrap();
    assert!(status.success(), "{status}");
}

fn exercise_snapshot(extra: usize) {
    let temp = tempfile::tempdir().unwrap();
    let (mut closure, objects) = fixture(temp.path());
    stage_bash(&objects[1]);
    fs::write(
        objects[0].path.join("setup"),
        r#"
[[ ! -v shellHook && $(<"$MESSAGEPath") == 'literal $(exit 77)' ]]
[[ ! -e /workspace/hidden && ! -e /workspace/.git/hooks/check ]]
[[ ! -e /proc/self/fd/3 && ! -e /proc/self/fd/4 && ! -e /proc/self/fd/5 && ! -e /proc/self/fd/6 ]]
"#,
    )
    .unwrap();
    let env = &mut closure.derivations.get_mut(&closure.drv_path).unwrap().json["env"];
    env["passAsFile"] = json!("MESSAGE");
    env["shellHook"] = json!(
        r#"
[[ $PWD == '/workspace/sub dir' && $(<link) == original && -x script && ! -x file ]] || exit 82
printf 'installed' > ../.git/hooks/check || exit 83
printf 'changed' > link || exit 84
"#
    );
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let root = temp.path().join("project");
    fs::create_dir_all(root.join(".git/hooks")).unwrap();
    let sub = root.join("sub dir");
    fs::create_dir(&sub).unwrap();
    fs::write(root.join("hidden"), "excluded").unwrap();
    fs::write(sub.join("file"), "original").unwrap();
    fs::write(sub.join("script"), "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(sub.join("script"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("file", sub.join("link")).unwrap();
    for i in 0..extra {
        fs::write(sub.join(i.to_string()), i.to_string()).unwrap();
    }
    let captured = capture(&root);
    let snapshot = captured.index().unwrap();
    fs::write(sub.join("file"), "host").unwrap();
    let cwd = Path::new("sub dir");
    let check = r#"
[[ ! -e 0 || ( $(<0) == 0 && $(<6599) == 6599 ) ]]
[[ $(<../.git/hooks/check) == installed && $(<file) == changed && $1 == '$(exit 88)' ]]
exit 37
"#;
    for _ in 0..2 {
        let status = plan
            .status_trusted_in_snapshot_with_hook(
                &["/bin/sh", "-ec", check, "bash", "$(exit 88)"],
                &snapshot,
                cwd,
            )
            .unwrap();
        assert_eq!(status.code(), Some(37));
    }
    let plain = r#"
[[ ! -v shellHook && ! -e .git/hooks/check && $(<"sub dir/file") == original ]]
: > new
"#;
    let plain = format!("{plain}\ncd 'sub dir'\nset -- *\n[[ $# == {} ]]", extra + 3);
    let status = plan
        .status_trusted_in_snapshot(&["/bin/sh", "-ec", &plain], &snapshot, Path::new("."))
        .unwrap();
    assert!(status.success(), "{status}");
    assert_eq!(fs::read(sub.join("file")).unwrap(), b"host");
    assert!(!root.join(".git/hooks/check").exists());
    assert!(!root.join("new").exists());
}

#[test]
fn oversized_snapshot_fails_before_launch() {
    let temp = tempfile::tempdir().unwrap();
    let (closure, objects) = fixture(temp.path());
    let plan = DevShellPlan::new(&closure, &objects).unwrap();
    let names: Vec<_> = (0..=DevShellPlan::MAX_SNAPSHOT_ENTRIES)
        .map(|i| i.to_string())
        .collect();
    let nar = nar_from_files(names.iter().map(|s| (s.as_str(), b"".as_slice(), false))).unwrap();
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    assert!(matches!(
        plan.status_trusted_in_snapshot_with_hook(&["/bin/sh"], &source, Path::new(".")),
        Err(BuildError::Unsupported(message)) if message.contains("16384 entries")
    ));
}

#[test]
fn cleanup_io_failure_preserves_a_completed_command_status() {
    use std::io;
    use std::os::unix::process::ExitStatusExt;
    let error = BuildError::from(mise_pkg_nix_build::SnapshotCleanup {
        directory: "/private/snapshot".into(),
        started: true,
        outcome: Ok(std::process::ExitStatus::from_raw(37 << 8)),
        source: io::ErrorKind::PermissionDenied.into(),
    });
    assert!(matches!(&error, BuildError::Io(e) if e.kind() == io::ErrorKind::PermissionDenied));
    let cleanup = error.snapshot_cleanup().unwrap();
    assert_eq!(cleanup.outcome.as_ref().unwrap().code(), Some(37));
    assert!(
        BuildError::Io(io::Error::other("unrelated"))
            .snapshot_cleanup()
            .is_none()
    );
}
