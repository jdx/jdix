//! Helpers shared by this crate's unit tests.

#[cfg(unix)]
#[path = "../tests/support/temp.rs"]
mod temp;
#[cfg(unix)]
pub(crate) use temp::TempDir;

// Only the graph tests use it, which run on Linux.
#[cfg(target_os = "linux")]
#[path = "../tests/support/child.rs"]
mod child;
#[cfg(target_os = "linux")]
pub(crate) use child::{child, is_child};

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "../tests/support/terminal.rs"]
pub(crate) mod terminal;

#[cfg(target_os = "linux")]
#[path = "../tests/support/trace.rs"]
pub(crate) mod trace;

/// A temporary directory that a test can leave sealed outputs in.
#[cfg(unix)]
pub(crate) fn temp_dir() -> TempDir {
    tempfile::tempdir().unwrap().into()
}

/// [alone] in a child process that may hold at most `limit` descriptors, a
/// limit no concurrent test should share.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn with_descriptor_limit(limit: u64) -> bool {
    use rustix::process::{Resource, Rlimit, setrlimit};
    if !alone() {
        return false;
    }
    let limit = Rlimit {
        current: Some(limit),
        maximum: Some(limit),
    };
    setrlimit(Resource::Nofile, limit).unwrap();
    true
}

/// Run the calling test again alone in a child process, for what a concurrent
/// test in the same process would notice. Returns whether this is that child,
/// which runs the test's body.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn alone() -> bool {
    const CHILD: &str = "MISE_TEST_ALONE";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .env(CHILD, "1")
        .args(["--exact", "--test-threads=1"])
        .arg(std::thread::current().name().unwrap())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
    false
}
