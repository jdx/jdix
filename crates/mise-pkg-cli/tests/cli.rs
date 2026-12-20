use ed25519_dalek::{Signer, SigningKey};
use mise_pkg_index::{InstallRecord, Resolution, feed::encode_snapshot, generate_install};
use std::fs;
use std::process::Command;

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mise-pkg"))
}

#[test]
fn usage_matches_checked_in_spec() {
    let out = cli().arg("usage").output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        include_str!("../../../mise-pkg.usage.kdl"),
        "run mise run render"
    );
}

#[test]
fn completions_and_version() {
    let out = cli().args(["completion", "bash"]).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8(out.stdout).unwrap().contains("mise-pkg"));
    let version = cli().arg("--version").output().unwrap();
    assert!(version.status.success());
    assert!(
        String::from_utf8(version.stdout)
            .unwrap()
            .contains(env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn lookup_requires_an_authentic_exact_match() {
    let tmp = tempfile::tempdir().unwrap();
    let index = tmp.path().join("index");
    let key = tmp.path().join("trusted.pub");
    let row: Resolution = serde_json::from_str(include_str!(
        "../../../tests/fixtures/jq-1.8.2/resolution.json"
    ))
    .unwrap();
    let bundle = generate_install(vec![InstallRecord {
        resolution: row.clone(),
        narinfo_sha256: "ab".repeat(32),
        max_prefix_bytes: 50,
    }])
    .unwrap();
    let snapshot = encode_snapshot(1, 100, 200, &bundle.root).unwrap();
    let signing = SigningKey::from_bytes(&[7; 32]);
    let mut signature = signing.sign(&snapshot).to_bytes();
    fs::write(&key, signing.verifying_key().to_bytes()).unwrap();
    for (kind, objects) in [("buckets", &bundle.buckets), ("shards", &bundle.shards)] {
        fs::create_dir_all(index.join(kind)).unwrap();
        for (digest, bytes) in objects {
            fs::write(index.join(kind).join(digest), bytes).unwrap();
        }
    }
    fs::write(index.join("root.json"), &bundle.root).unwrap();
    fs::write(index.join("snapshot.json"), &snapshot).unwrap();
    fs::write(index.join("snapshot.sig"), signature).unwrap();
    let shard = index
        .join("shards")
        .join(bundle.shards.keys().next().unwrap());

    let lookup = |version: &str, now: &str| {
        cli()
            .args([
                "lookup",
                "jq",
                version,
                "--system",
                "x86_64-linux",
                "--output",
                "bin",
                "--now",
                now,
                "--index",
            ])
            .arg(&index)
            .arg("--key")
            .arg(&key)
            .output()
            .unwrap()
    };
    let out = lookup("1.8.2", "150");
    assert!(out.status.success(), "{:?}", out);
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        row.store_path
    );
    assert!(!lookup("latest", "150").status.success());
    let expired = lookup("1.8.2", "200");
    assert!(!expired.status.success() && expired.stdout.is_empty());
    assert!(String::from_utf8_lossy(&expired.stderr).contains("validity window"));
    fs::write(&shard, b"[]").unwrap();
    let bad_shard = lookup("1.8.2", "150");
    assert!(!bad_shard.status.success() && bad_shard.stdout.is_empty());
    assert!(String::from_utf8_lossy(&bad_shard.stderr).contains("SHA-256 mismatch"));
    signature[0] ^= 1;
    fs::write(index.join("snapshot.sig"), signature).unwrap();
    let bad_signature = lookup("1.8.2", "150");
    assert!(!bad_signature.status.success() && bad_signature.stdout.is_empty());
    assert!(String::from_utf8_lossy(&bad_signature.stderr).contains("signature"));
}

/// Run `command` with `input` on a stdin pipe that then stays open, as
/// under a CI agent or an editor. A command still running after 30 seconds
/// is killed and fails the test, instead of hanging the test step.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn bounded(command: &mut Command, input: &[u8]) -> std::process::Output {
    use std::io::Write;
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input).unwrap();
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(30) {
            child.kill().unwrap();
            let out = child.wait_with_output().unwrap();
            panic!(
                "still running after 30 seconds:\n{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(stdin);
    child.wait_with_output().unwrap()
}

/// `mise-pkg store system setup` in a pseudo-terminal through `script`,
/// whose syntax differs between Linux and macOS. None without `script`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn in_a_terminal() -> Option<Command> {
    let bin = env!("CARGO_BIN_EXE_mise-pkg");
    if !["/usr/bin/script", "/bin/script"]
        .iter()
        .any(|path| std::path::Path::new(path).exists())
    {
        eprintln!("skipped: no script(1)");
        return None;
    }
    let mut command = Command::new("script");
    if cfg!(target_os = "macos") {
        command.args(["-q", "/dev/null", bin, "store", "system", "setup"]);
    } else {
        assert!(!bin.contains('\''), "{bin}");
        command.args([
            "-q",
            "-e",
            "-c",
            &format!("'{bin}' store system setup"),
            "/dev/null",
        ]);
    }
    Some(command)
}

/// Whether setup got as far as asking: on a host whose store is already
/// set up, or where a Nix installation refuses it, there is no plan.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn offered_a_plan(text: &str) -> bool {
    let offered = text.contains("mise-pkg will run these commands as root");
    if !offered {
        eprintln!("skipped: setup has no plan to confirm here:\n{text}");
    }
    offered
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn an_open_stdin_does_not_confirm_a_root_plan() {
    let out = bounded(
        cli().args(["store", "system", "setup"]).env_remove("CI"),
        b"",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !offered_a_plan(&stdout) {
        return;
    }
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("nothing was changed")
            && stderr.contains("mise-pkg store system setup --yes"),
        "{stderr}"
    );
    assert!(!stderr.contains("[y/N]"), "{stderr}");
}

/// CI agents such as Buildkite run steps in a pseudo-terminal nobody types
/// into. With `CI` set, mise-pkg does not ask there either.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_terminal_under_ci_does_not_confirm_a_root_plan() {
    let Some(mut command) = in_a_terminal() else {
        return;
    };
    let out = bounded(command.env("CI", "true"), b"");
    let text = String::from_utf8_lossy(&out.stdout);
    if !offered_a_plan(&text) {
        return;
    }
    assert!(text.contains("mise-pkg store system setup --yes"), "{text}");
    assert!(!text.contains("[y/N]"), "{text}");
}

/// Outside CI a terminal is still asked; `n` changes nothing.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_terminal_outside_ci_is_asked() {
    let Some(mut command) = in_a_terminal() else {
        return;
    };
    // Only a person is asked: no CI, and no AI agent's variables from
    // whatever runs the tests.
    command.env_clear();
    for name in ["PATH", "HOME", "USER", "LOGNAME", "TMPDIR", "LANG", "TERM"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let out = bounded(&mut command, b"n\n");
    let text = String::from_utf8_lossy(&out.stdout);
    if !offered_a_plan(&text) {
        return;
    }
    // `demand` draws the question; the `n` key answers it.
    assert!(text.contains("Run the remaining steps as root?"), "{text}");
    assert!(!text.contains("[y/N]"), "{text}");
    assert!(text.contains("cancelled. Nothing was changed"), "{text}");
}
