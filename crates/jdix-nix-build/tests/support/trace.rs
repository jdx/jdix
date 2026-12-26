//! Tracing a program's calls that name files, for the tests that look at them.

use std::path::Path;
use std::process::Command;

/// strace for the program and arguments that the caller adds. It writes a file
/// for each process, so that no call is cut in two: `to` plus a process ID.
pub(crate) fn file_calls(to: &Path) -> Command {
    let mut command = Command::new("strace");
    command
        .args(["-ff", "-qq", "-s", "512", "-e", "trace=%file", "-o"])
        .arg(to);
    command
}
