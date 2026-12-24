//! A test that runs again in a process of its own, to set variables there.
use std::ffi::OsString;
use std::process::Command;

/// Names the test that a process was started for.
const MARKER: &str = "JDIX_TEST_CHILD";

/// Whether this process is a [child] for the test `name`. Its other variables
/// can't tell, as whoever runs the tests may have the same.
pub(crate) fn is_child(name: &str) -> bool {
    std::env::var_os(MARKER).is_some_and(|child| child == name)
}

/// The command that runs only the test `name` of this program again, without
/// the proxies and the Go settings of whoever runs the tests.
pub(crate) fn child(name: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", name, "--test-threads=1"]);
    for key in settings() {
        command.env_remove(key);
    }
    // Not the file of `go env -w` either.
    command.env("GOENV", "off").env(MARKER, name);
    command
}

/// The names of the proxies and the Go settings in this environment.
pub(crate) fn settings() -> impl Iterator<Item = OsString> {
    std::env::vars_os().map(|(key, _)| key).filter(|key| {
        let upper = key.to_string_lossy().to_ascii_uppercase();
        upper.starts_with("GO") || upper.ends_with("_PROXY")
    })
}
