//! Whether a question can be answered, and asking it. mise-pkg asks only
//! when stdin and stderr are terminals and `CI` is not set. CI agents such
//! as Buildkite run steps in a pseudo-terminal that nobody types into, so a
//! terminal alone does not mean a person, and a question there would wait
//! until the step times out.
use std::ffi::OsStr;
use std::io::{self, BufRead, IsTerminal, Write};

/// Whether someone can answer a question.
pub(crate) fn interactive() -> bool {
    // A unit test never reads the test runner's stdin, whatever terminal
    // it runs in.
    !cfg!(test)
        && allowed(
            io::stdin().is_terminal(),
            io::stderr().is_terminal(),
            std::env::var_os("CI").as_deref(),
        )
}

fn allowed(stdin: bool, stderr: bool, ci: Option<&OsStr>) -> bool {
    let ci = ci.is_some_and(|value| !matches!(value.to_str(), Some("" | "0" | "false")));
    stdin && stderr && !ci
}

/// Ask a yes-or-no question on stderr. Call only when [`interactive`]; an
/// end of input is no.
pub(crate) fn ask(question: &str) -> io::Result<bool> {
    eprint!("{question} [y/N] ");
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer)?;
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
