//! What one command does while another one has the root locked.
use crate::sharing::{COPY, build, command, fixture};
use crate::support::{Fixture, assert_success, stderr, stdout};
use jdix_core::FileLock;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

/// Far more than any wait here needs.
const LONG: Duration = Duration::from_secs(40);

/// As a build holds it, of any version.
fn hold(fx: &Fixture) -> FileLock {
    FileLock::exclusive(File::open(fx.root.join("runtime")).unwrap()).unwrap()
}

/// Kills what a failed test leaves waiting.
struct Running(Child, Receiver<String>);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(mut command: std::process::Command) -> Running {
    command.stdin(Stdio::null());
    let mut child = (command.stdout(Stdio::piped()).stderr(Stdio::piped()))
        .spawn()
        .unwrap();
    let (send, lines) = channel();
    let err = BufReader::new(child.stderr.take().unwrap());
    std::thread::spawn(move || {
        for line in err.lines().map_while(Result::ok) {
            let _ = send.send(line);
        }
    });
    Running(child, lines)
}

#[test]
fn a_command_says_once_that_it_waits() {
    let Some(fx) = fixture(COPY) else { return };
    assert_success(&build(&fx));
    // No build has read this one yet.
    crate::sharing::edit(&fx, "second");
    let held = hold(&fx);
    let mut waiting = start(command(&fx, "local"));
    let mut seen = Vec::new();
    while !seen
        .iter()
        .any(|line: &String| line.starts_with("waiting for "))
    {
        seen.push(waiting.1.recv_timeout(LONG).expect("nothing said"));
    }
    if cfg!(target_os = "linux") {
        let own = format!("(process {})", std::process::id());
        assert!(seen.last().unwrap().ends_with(&own), "{seen:?}");
    }
    drop(held);
    while let Ok(line) = waiting.1.recv_timeout(LONG) {
        assert!(!line.starts_with("waiting for "), "{line}");
    }
    assert!(waiting.0.wait().unwrap().success());
    let mut out = String::new();
    let pipe = waiting.0.stdout.as_mut().unwrap();
    pipe.read_to_string(&mut out).unwrap();
    // The path alone, as for a build that did not wait.
    let again = build(&fx);
    assert_success(&again);
    assert_eq!(out, stdout(&again));
    assert!(!stderr(&again).contains("waiting for "));
}
