//! The evaluator starts with only the descriptors it needs.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use jdix_nix_runtime::NixRuntime;
use std::fs;
use std::os::unix::fs::PermissionsExt;

/// The only test of this program, because a concurrent one could start a process
/// that inherits the file.
#[test]
fn the_evaluator_starts_with_only_its_own_descriptors() {
    if cfg!(target_os = "linux") && !fs::exists("/usr/bin/bwrap").unwrap() {
        eprintln!("skipped: no Bubblewrap");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    fs::write(&path, "from the caller").unwrap();
    let file = fs::File::open(&path).unwrap();
    rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::empty()).unwrap();
    // In place of Nix. The error shows what it prints.
    let program = dir.path().join("nix");
    let script = "#!/bin/sh\nfor fd in 3 4 5 6 7 8 9; do cat /dev/fd/$fd >&2; done\n\
                  echo read >&2\nexit 1\n";
    fs::write(&program, script).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let source = dir.path().join("source");
    fs::create_dir(&source).unwrap();
    for name in ["flake.nix", "flake.lock"] {
        fs::write(source.join(name), "{}").unwrap();
    }
    assert!((3..10).contains(&std::os::fd::AsRawFd::as_raw_fd(&file)));
    let runtime = NixRuntime::new(&program).unwrap();
    let error = runtime.plan(&source, "x86_64-linux", "x").unwrap_err();
    let text = error.to_string();
    assert!(text.contains("read"), "{text}");
    assert!(!text.contains("from the caller"), "{text}");
}
