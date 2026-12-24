//! A time limit per test, shared by the unit and the integration tests. A
//! test that hangs ends the test process with its name within seconds,
//! instead of holding a CI step until the step's own timeout.
use std::io::Write;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::Duration;

/// Seconds a test may run, unless `JDIX_TEST_TIMEOUT` says otherwise.
const LIMIT: u64 = 60;

/// Ends the test process unless dropped within the limit.
pub struct Watchdog {
    _done: Sender<()>,
}

impl Watchdog {
    pub fn start() -> Self {
        Self::start_with(LIMIT)
    }

    /// [Self::start] with `seconds` instead of [LIMIT].
    pub fn start_with(seconds: u64) -> Self {
        let limit = std::env::var("JDIX_TEST_TIMEOUT")
            .ok()
            .and_then(|seconds| seconds.parse().ok())
            .unwrap_or(seconds);
        let name = std::thread::current().name().unwrap_or("a test").to_owned();
        let (done, wait) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            if let Err(RecvTimeoutError::Timeout) = wait.recv_timeout(Duration::from_secs(limit)) {
                // Past the test harness's capture, which exiting would lose.
                let _ = writeln!(
                    std::io::stderr(),
                    "{name} is still running after {limit} seconds (JDIX_TEST_TIMEOUT); ending the tests"
                );
                std::process::exit(124);
            }
        });
        Self { _done: done }
    }
}
