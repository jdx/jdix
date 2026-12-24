//! The evaluator starts with only the descriptors it needs.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use jdix_nix_runtime::NixRuntime;
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

/// Whether Bubblewrap can start a sandbox like the evaluator's at all. This
/// doesn't use the runtime, so that a fault there still fails the test.
fn bubblewrap_works() -> bool {
    let mut command = Command::new("/usr/bin/bwrap");
    command.args(["--die-with-parent", "--unshare-all", "--new-session"]);
    for dir in ["/usr", "/bin", "/lib", "/lib64"] {
        command.args(["--ro-bind-try", dir, dir]);
    }
    command.args(["--dev", "/dev", "--proc", "/proc", "--tmpfs", "/work"]);
    command.args(["--", "/bin/sh", "-c", ":"]);
    command.status().is_ok_and(|status| status.success())
}

/// The only test of this program, because a concurrent one could start a process
/// that inherits the file.
#[test]
fn the_evaluator_starts_with_only_its_own_descriptors() {
    if cfg!(target_os = "linux") && !bubblewrap_works() {
        eprintln!("skipped: no sandbox here");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    fs::write(&path, "from the caller").unwrap();
    let file = fs::File::open(&path).unwrap();
    rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::empty()).unwrap();
    // In place of Nix. The error shows what it prints.
    let program = dir.path().join("nix");
    let number = file.as_raw_fd();
    let script = format!("#!/bin/sh\ncat /dev/fd/{number} >&2\necho evaluated >&2\nexit 1\n");
    fs::write(&program, script).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let source = dir.path().join("source");
    fs::create_dir(&source).unwrap();
    for name in ["flake.nix", "flake.lock"] {
        fs::write(source.join(name), "{}").unwrap();
    }
    let runtime = NixRuntime::new(&program).unwrap();
    let error = runtime.plan(&source, "x86_64-linux", "x").unwrap_err();
    let text = error.to_string();
    assert!(text.contains("evaluated"), "{text}");
    assert!(!text.contains("from the caller"), "{text}");
}
