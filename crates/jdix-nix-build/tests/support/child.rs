//! A test that runs again in a process of its own, to set variables there.
use std::ffi::OsString;
use std::process::Command;

/// The command that runs only the test `name` of this program again, without
/// the proxies and the Go settings of whoever runs the tests.
pub(crate) fn child(name: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", name, "--test-threads=1"]);
    for key in settings() {
        command.env_remove(key);
    }
    // Not the file of `go env -w` either.
    command.env("GOENV", "off");
    command
}

/// The names of the proxies and the Go settings in this environment.
pub(crate) fn settings() -> impl Iterator<Item = OsString> {
    std::env::vars_os().map(|(key, _)| key).filter(|key| {
        let upper = key.to_string_lossy().to_ascii_uppercase();
        upper.starts_with("GO") || upper.ends_with("_PROXY")
    })
}
