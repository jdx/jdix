use super::*;
use serde_json::json;
use std::fs;

const SYSTEM: &str = "x86_64-linux";
const DRV: &str = "00000000000000000000000000000000-demo.drv";
const BIN: &str = "11111111111111111111111111111111-demo-bin";
const DEV: &str = "22222222222222222222222222222222-demo-dev";

fn document() -> serde_json::Value {
    json!({
        "version": 4,
        "derivations": {
            (DRV): {
                "version": 4, "system": SYSTEM, "name": "demo",
                "builder": "/bin/sh", "args": ["-c", "exit 1"], "env": {},
                "inputs": {"drvs": {}, "srcs": []},
                "outputs": {"bin": {"path": BIN}, "dev": {"path": DEV}}
            }
        }
    })
}

fn fake_nix(script: &str) -> Command {
    // Executing a freshly written script can race a concurrent test's fork
    // and fail with ETXTBSY while that child still has the writer open.
    let mut command = Command::new("/bin/sh");
    command
        .args(["-eu", "-c", script, "fake nix"])
        .env("NIX_CONFIG", "builders = ssh://example.invalid")
        .env("GITHUB_TOKEN", "fixture-credential");
    command
}

#[test]
fn plans_multiple_outputs_with_private_state_and_no_builds() {
    let work = tempfile::tempdir().unwrap();
    let script = format!(
        r#"
        test -z "${{NIX_CONFIG-}}"
        test -z "${{GITHUB_TOKEN-}}"
        test "$NIX_REMOTE" = "$HOME/root"
        test "$NIX_CONF_DIR" = "$HOME/empty"
        test "$NIX_USER_CONF_FILES" = "$HOME/empty/nix.conf"
        test "$XDG_CONFIG_DIRS" = "$HOME/empty"
        test "$TMPDIR" = "$HOME"
        printf '%s\n' "$@" > "$HOME/args"
        printf '%s\n' '{}'
    "#,
        document()
    );
    let fake = fake_nix(&script);
    let stdout = run_nix(fake, work.path(), SYSTEM, "demo", false).unwrap();
    let plan = DerivationPlan::parse(&stdout, SYSTEM).unwrap();
    let args = fs::read_to_string(work.path().join("args")).unwrap();
    assert_eq!(
        args.lines().collect::<Vec<_>>(),
        [
            "--extra-experimental-features",
            "nix-command flakes",
            "derivation",
            "show",
            "--offline",
            "--pure-eval",
            "--no-accept-flake-config",
            "--no-use-registries",
            "--no-update-lock-file",
            "--no-eval-cache",
            "--no-substitute",
            "--option",
            "substituters",
            "",
            "--option",
            "builders",
            "",
            "--option",
            "max-jobs",
            "0",
            "--option",
            "allow-import-from-derivation",
            "false",
            "path:.#.packages.x86_64-linux.demo",
        ]
    );
    assert_eq!(plan.drv_path, format!("/nix/store/{DRV}"));
    assert_eq!(plan.outputs["bin"], format!("/nix/store/{BIN}"));
    assert_eq!(plan.outputs["dev"], format!("/nix/store/{DEV}"));
    assert_eq!(plan.derivation, document()["derivations"][DRV]);
}

#[test]
fn closure_requests_recursive_output_and_finds_the_unique_root() {
    const DEP: &str = "33333333333333333333333333333333-dep.drv";
    const DEP_OUT: &str = "44444444444444444444444444444444-dep";
    let mut doc = document();
    doc["derivations"][DRV]["inputs"]["drvs"] = json!({(DEP): {"outputs": ["out"]}});
    doc["derivations"][DEP] = json!({
        "version": 4, "system": SYSTEM, "name": "dep",
        "builder": "/bin/sh", "args": [], "env": {},
        "inputs": {"drvs": {}, "srcs": []},
        "outputs": {"out": {"path": DEP_OUT}}
    });
    let work = tempfile::tempdir().unwrap();
    let script = format!("printf '%s\\n' \"$@\" > \"$HOME/args\"\nprintf '%s\\n' '{doc}'");
    let stdout = run_nix(fake_nix(&script), work.path(), SYSTEM, "demo", true).unwrap();
    let args = fs::read_to_string(work.path().join("args")).unwrap();
    let args: Vec<_> = args.lines().collect();
    assert_eq!(
        args[args.len() - 2..],
        ["--recursive", "path:.#.packages.x86_64-linux.demo"]
    );
    let closure = DerivationClosure::parse(&stdout, SYSTEM).unwrap();
    assert_eq!(closure.root.drv_path, format!("/nix/store/{DRV}"));
    assert_eq!(closure.root.outputs["bin"], format!("/nix/store/{BIN}"));
    assert_eq!(
        closure.derivations.keys().collect::<Vec<_>>(),
        [&format!("/nix/store/{DRV}"), &format!("/nix/store/{DEP}")]
    );
    assert_eq!(
        closure.derivations[&format!("/nix/store/{DEP}")]["name"],
        "dep"
    );

    // Two unrelated roots, or a cycle with none, cannot identify the package.
    let mut two = doc.clone();
    two["derivations"][DRV]["inputs"]["drvs"] = json!({});
    assert!(DerivationClosure::parse(two.to_string().as_bytes(), SYSTEM).is_err());
    let mut cycle = doc.clone();
    cycle["derivations"][DEP]["inputs"]["drvs"] = json!({(DRV): {"outputs": ["bin"]}});
    assert!(DerivationClosure::parse(cycle.to_string().as_bytes(), SYSTEM).is_err());
    // A dependency named only as a plain source still has a referencing root.
    let mut source = doc.clone();
    source["derivations"][DRV]["inputs"]["drvs"] = json!({});
    source["derivations"][DRV]["inputs"]["srcs"] = json!([DEP]);
    let closure = DerivationClosure::parse(source.to_string().as_bytes(), SYSTEM).unwrap();
    assert_eq!(closure.root.drv_path, format!("/nix/store/{DRV}"));
    // The root is still checked like a single plan.
    assert!(DerivationClosure::parse(doc.to_string().as_bytes(), "aarch64-darwin").is_err());
}

#[test]
fn failed_process_cannot_supply_a_plan() {
    let work = tempfile::tempdir().unwrap();
    let script = format!("echo '{}'\necho 'stale lock' >&2\nexit 1", document());
    let error = run_nix(fake_nix(&script), work.path(), SYSTEM, "demo", false).unwrap_err();
    assert!(error.to_string().contains("stale lock"), "{error}");
}

#[test]
fn rejects_missing_lock_or_ambiguous_installables_before_execution() {
    assert!(NixRuntime::new("nix").is_err());
    let work = tempfile::tempdir().unwrap();
    let runtime = NixRuntime::new("/bin/sh").unwrap();
    fs::write(work.path().join("flake.nix"), "{}").unwrap();
    assert_eq!(
        runtime
            .plan(work.path(), SYSTEM, "demo")
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    for (system, package) in [
        (SYSTEM, ""),
        ("a.b", "demo"),
        (SYSTEM, "demo^out"),
        (SYSTEM, "a#b"),
    ] {
        assert_eq!(
            runtime
                .plan(work.path(), system, package)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
    }
}

#[test]
fn refuses_invalid_plans_or_outputs_that_need_a_build_to_resolve() {
    assert!(DerivationPlan::parse(b"garbage", SYSTEM).is_err());
    assert!(DerivationPlan::parse(document().to_string().as_bytes(), "aarch64-darwin").is_err());
    for (field, value) in [
        ("version", json!(5)),
        ("system", json!("builtin")),
        ("outputs", json!({})),
        ("outputs", json!({"out": {"hashAlgo": "sha256"}})),
        ("outputs", json!({"out": {"path": "../escape"}})),
    ] {
        let mut doc = document();
        doc["derivations"][DRV][field] = value;
        assert!(DerivationPlan::parse(doc.to_string().as_bytes(), SYSTEM).is_err());
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_sandbox_protects_source_and_allows_private_state() {
    let source = tempfile::tempdir().unwrap();
    fs::write(source.path().join("flake.nix"), "{}").unwrap();
    fs::write(source.path().join("flake.lock"), "{}").unwrap();
    let script = format!(
        r#"
        test -f flake.lock
        if /usr/bin/touch blocked; then exit 1; fi
        /usr/bin/touch "$HOME/allowed"
        printf '%s\n' '{}'
    "#,
        document()
    );
    use std::os::unix::fs::PermissionsExt;
    let executable = source.path().join("fake nix");
    fs::write(&executable, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let runtime = NixRuntime::new(executable).unwrap();
    runtime.plan(source.path(), SYSTEM, "demo").unwrap();
    assert!(!source.path().join("blocked").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn macos_sandbox_shows_only_its_own_processes() {
    use std::io::Read;

    let source = tempfile::tempdir().unwrap();
    for name in ["flake.nix", "flake.lock"] {
        fs::write(source.path().join(name), "{}").unwrap();
    }
    let program = source.path().join("processes");
    let compiled = Command::new("/usr/bin/cc")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/processes.c"
        ))
        .arg("-o")
        .arg(&program)
        .status();
    assert!(compiled.unwrap().success());
    let mut outside = Command::new(&program)
        .args(["wait", "jdix-test-word"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = [0; 6];
    let read = outside.stdout.as_mut().unwrap().read_exact(&mut ready);
    fs::write(source.path().join("outside"), outside.id().to_string()).unwrap();
    // In place of Nix. The error shows what it prints.
    let runtime = NixRuntime::new(&program).unwrap();
    let error = runtime.plan(source.path(), SYSTEM, "demo").unwrap_err();
    outside.kill().unwrap();
    outside.wait().unwrap();
    read.unwrap();
    let error = error.to_string();
    let (_, shown) = error.split_once("): ").unwrap();
    assert_eq!(shown, "child: arguments\nchild: path\nchild: details\ndone");
}

#[test]
fn accepts_only_concrete_fixed_outputs_for_builtin_builders() {
    let mut doc = document();
    let drv = &mut doc["derivations"][DRV];
    drv["system"] = json!("builtin");
    drv["builder"] = json!("builtin:fetchurl");
    drv["env"]["out"] = json!(format!("/nix/store/{BIN}"));
    drv["outputs"] = json!({"out": {"method": "flat", "hash": "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="}});
    let plan = DerivationPlan::parse(doc.to_string().as_bytes(), SYSTEM).unwrap();
    assert_eq!(plan.outputs["out"], format!("/nix/store/{BIN}"));
    doc["derivations"][DRV]["outputs"]["out"]["hash"] = json!(null);
    assert!(DerivationPlan::parse(doc.to_string().as_bytes(), SYSTEM).is_err());
}

#[test]
fn bounds_evaluation_time_and_both_output_streams() {
    use std::time::Duration;
    let fake = fake_nix("exec /bin/sleep 30");
    let error = capture::run(fake, Duration::from_millis(50), 128).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::TimedOut);
    for script in ["echo oversize", "echo oversize >&2"] {
        let fake = fake_nix(script);
        let error = capture::run(fake, Duration::from_secs(5), 4).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }
}

#[test]
fn timeout_stops_the_descendant_holding_the_pipe() {
    use rustix::fs::{Mode, OFlags, open};
    use std::io::Read;
    use std::time::{Duration, Instant};

    let work = tempfile::tempdir().unwrap();
    let fifo = work.path().join("fifo");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let mut reader = fs::File::from(
        open(
            &fifo,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap(),
    );
    let mut fake = fake_nix("(printf x; exec /bin/sleep 30) >fifo & wait");
    fake.current_dir(work.path());
    let error = capture::run(fake, Duration::from_millis(500), 128).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::TimedOut);
    let mut byte = [0];
    reader.read_exact(&mut byte).unwrap();
    assert_eq!(byte, [b'x']);
    // The actual sleep process inherited the writer. EOF proves it closed.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match reader.read(&mut byte) {
            Ok(0) => break,
            Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => panic!("descendant still holds the pipe: {result:?}"),
        }
    }
}
