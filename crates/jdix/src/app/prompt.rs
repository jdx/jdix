//! The one place jdix asks a question. It asks only when someone can
//! answer: stdin and stderr are terminals and `CI` is not set. CI agents
//! such as Buildkite run steps in a pseudo-terminal that nobody types into,
//! so a terminal alone does not mean a person. Without a person every
//! question is answered no, and the caller refuses with the command to run.
use super::Result;
use std::ffi::OsStr;
use std::io::{BufRead, IsTerminal, Write};

/// Whether a question can be answered.
pub fn interactive() -> bool {
    // A unit test never reads the test runner's stdin, whatever terminal
    // it runs in.
    !cfg!(test)
        && allowed(
            std::io::stdin().is_terminal(),
            std::io::stderr().is_terminal(),
            std::env::var_os("CI").as_deref(),
        )
}

fn allowed(stdin: bool, stderr: bool, ci: Option<&OsStr>) -> bool {
    let ci = ci.is_some_and(|value| !matches!(value.to_str(), Some("" | "0" | "false")));
    stdin && stderr && !ci
}

/// Ask a yes-or-no question. Without a person the answer is no, and an
/// end of input is no too.
pub fn ask(question: &str) -> Result<bool> {
    if !interactive() {
        return Ok(false);
    }
    eprint!("{question} [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_only_a_terminal_outside_ci() {
        assert!(allowed(true, true, None));
        assert!(!allowed(false, true, None));
        assert!(!allowed(true, false, None));
        for ci in ["true", "1", "buildkite"] {
            assert!(!allowed(true, true, Some(OsStr::new(ci))), "{ci}");
        }
        for unset in ["", "0", "false"] {
            assert!(allowed(true, true, Some(OsStr::new(unset))), "{unset}");
        }
        // Whatever runs the tests, a unit test is never asked.
        assert!(!interactive());
    }
}
