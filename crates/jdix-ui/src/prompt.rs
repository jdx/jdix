//! Yes-or-no questions that never wait for an answer nobody can give.
//!
//! A question is asked only when [Situation::can_ask]: stdin and stderr are
//! terminals, `CI` is not set, no AI agent runs the command, and neither
//! `JDIX_PROMPT` nor `MISE_PROMPT` is false. Otherwise the answer is
//! [Answer::Unavailable] without touching the terminal, and the helpers
//! that need a decision fail with the command to run instead.
//!
//! Nothing here reads an approval from the environment. A `yes` passed to
//! [Prompter::confirm_or_fail] or [Prompter::confirm_destructive] is the
//! caller's `--yes` flag. Trust questions go through
//! [Prompter::confirm_trust], whose only approvals are a person at the
//! terminal and an explicit per-command flag.
use crate::Situation;
use std::fmt;
use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::Mutex;

/// One question at a time, even from several threads.
static ASKING: Mutex<()> = Mutex::new(());

/// The outcome of a question. A `bool` cannot tell "declined" from "never
/// asked", and treating one as the other credits a decision to someone who
/// never made it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    /// The question was shown, but stdin ended before an answer.
    Unanswered,
    /// Nobody could be asked: see [Situation::can_ask].
    Unavailable,
}

impl Answer {
    pub fn is_yes(self) -> bool {
        self == Self::Yes
    }
}

/// Why a helper could not get a decision.
#[derive(Debug)]
pub enum Error {
    /// Reading the answer failed, or the answer was not yes or no.
    Io(io::Error),
    /// Nobody could be asked. Carries the command that confirms in advance.
    Unavailable { command: String },
    /// The question got no answer before the end of input.
    Unanswered { command: String },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(f),
            Self::Unavailable { command } => write!(
                f,
                "nothing was changed: confirming needs a person at a terminal on stdin and stderr, outside CI and AI agents, with JDIX_PROMPT not false. To go ahead, run: {command} --yes"
            ),
            Self::Unanswered { command } => write!(
                f,
                "nothing was changed: the question got no answer before the end of input. To go ahead, run: {command} --yes"
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Asks questions for one [Situation].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prompter {
    situation: Situation,
}

impl Prompter {
    /// A prompter for this process. A CLI's own unit tests should use
    /// [Prompter::unattended] instead, as this crate's do: a test must
    /// never wait on the terminal it runs in.
    pub fn from_env() -> Self {
        if cfg!(test) {
            Self::unattended()
        } else {
            Self::new(Situation::detect())
        }
    }

    pub fn new(situation: Situation) -> Self {
        Self { situation }
    }

    /// A prompter that asks nobody: every question is
    /// [Answer::Unavailable].
    pub fn unattended() -> Self {
        Self::new(Situation::default())
    }

    /// Whether a question would reach a person.
    pub fn can_ask(&self) -> bool {
        self.situation.can_ask()
    }

    /// Ask `question`; `default_yes` is the answer to a bare Enter.
    pub fn confirm(&self, question: &str, default_yes: bool) -> io::Result<Answer> {
        if !self.can_ask() {
            return Ok(Answer::Unavailable);
        }
        let _one = ASKING.lock().unwrap_or_else(|poison| poison.into_inner());
        let _paused = crate::progress::Paused::new();
        // Checked again: the situation may be older than the terminals.
        if !(io::stdin().is_terminal() && io::stderr().is_terminal()) {
            return read_answer(
                &mut io::stdin().lock(),
                &mut io::stderr(),
                question,
                default_yes,
            );
        }
        // `Confirm` reads keys from the terminal. It cannot tell an end of
        // input from Enter outside a terminal, which is why a non-terminal
        // stdin is read above instead.
        match demand::Confirm::new(question)
            .selected(default_yes)
            .run()
            .inspect_err(|_| restore_cursor())
        {
            Ok(true) => Ok(Answer::Yes),
            Ok(false) => Ok(Answer::No),
            // Escape.
            Err(err) if err.kind() == io::ErrorKind::Interrupted => Ok(Answer::No),
            Err(err) => Err(err),
        }
    }

    /// For a step the user can decline: `yes` (the command's `--yes` flag)
    /// approves without asking, an answer decides, and no answer is no.
    /// When nobody can be asked, fail with `command --yes`.
    pub fn confirm_or_fail(&self, question: &str, yes: bool, command: &str) -> Result<bool, Error> {
        if yes {
            return Ok(true);
        }
        match self.confirm(question, false)? {
            Answer::Yes => Ok(true),
            Answer::No | Answer::Unanswered => Ok(false),
            Answer::Unavailable => Err(Error::Unavailable {
                command: command.to_owned(),
            }),
        }
    }

    /// For a change that cannot be undone, such as running commands as
    /// root: like [Prompter::confirm_or_fail], but an unanswered question
    /// is an error too, so a closed stdin never reads as a decision.
    pub fn confirm_destructive(
        &self,
        question: &str,
        yes: bool,
        command: &str,
    ) -> Result<bool, Error> {
        if yes {
            return Ok(true);
        }
        match self.confirm(question, false)? {
            Answer::Yes => Ok(true),
            Answer::No => Ok(false),
            Answer::Unanswered => Err(Error::Unanswered {
                command: command.to_owned(),
            }),
            Answer::Unavailable => Err(Error::Unavailable {
                command: command.to_owned(),
            }),
        }
    }

    /// Ask whether to trust something: run a project's code, such as a
    /// dev shell's `shellHook`, or use its caches and keys.
    ///
    /// Only two things approve trust: a person at the terminal, and
    /// `yes_flag`, which must be the command's own `--yes` flag as parsed
    /// from its arguments. Never pass a value derived from the
    /// environment. `CI`, `JDIX_PROMPT`, an agent and a missing terminal
    /// all make the answer [Answer::Unavailable], never [Answer::Yes].
    /// Enter means no.
    pub fn confirm_trust(&self, question: &str, yes_flag: bool) -> io::Result<Answer> {
        if yes_flag {
            return Ok(Answer::Yes);
        }
        // Approval must come from a person at the terminal. `confirm` falls
        // back to reading a line from stdin when stdin is no longer a
        // terminal, which would let piped input approve trust, so that
        // fallback is refused here.
        if !(io::stdin().is_terminal() && io::stderr().is_terminal()) {
            return Ok(Answer::Unavailable);
        }
        self.confirm(question, false)
    }
}

/// Ask on `output` and read one line of `input`. An end of input before
/// any answer is [Answer::Unanswered], never the default.
pub fn read_answer(
    input: &mut impl BufRead,
    output: &mut impl Write,
    question: &str,
    default_yes: bool,
) -> io::Result<Answer> {
    let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
    write!(output, "{question} {hint} ")?;
    output.flush()?;
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Ok(Answer::Unanswered);
    }
    parse_answer(&line, default_yes)
}

/// One typed answer: any prefix of yes or no, in any case, or an empty
/// line for the default. Anything else is an error rather than a guess.
fn parse_answer(line: &str, default_yes: bool) -> io::Result<Answer> {
    let answer = line.trim().to_lowercase();
    if answer.is_empty() {
        Ok(if default_yes { Answer::Yes } else { Answer::No })
    } else if "yes".starts_with(&answer) {
        Ok(Answer::Yes)
    } else if "no".starts_with(&answer) {
        Ok(Answer::No)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("expected y/yes or n/no, got {:?}", line.trim()),
        ))
    }
}

/// `Confirm` hides the cursor while it draws and shows it again on an
/// answer, but not when reading fails.
fn restore_cursor() {
    let _ = console::Term::stderr().show_cursor();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::situation::tests::{attended, env, unattended};

    #[test]
    fn trust_is_never_read_from_a_stdin_that_is_not_a_terminal() {
        // A situation that claims both terminals, as if detected before stdin
        // was redirected. Test runners give tests a stdin that is not a
        // terminal, so this must not read an answer from it.
        let prompter = Prompter::new(Situation {
            stdin_tty: true,
            stderr_tty: true,
            ..Situation::default()
        });
        if io::stdin().is_terminal() {
            return;
        }
        assert_eq!(
            prompter.confirm_trust("trust?", false).unwrap(),
            Answer::Unavailable
        );
        assert_eq!(prompter.confirm_trust("trust?", true).unwrap(), Answer::Yes);
    }

    fn read(input: &str, default_yes: bool) -> io::Result<Answer> {
        read_answer(&mut input.as_bytes(), &mut Vec::new(), "go?", default_yes)
    }

    #[test]
    fn end_of_input_is_unanswered() {
        assert_eq!(read("", true).unwrap(), Answer::Unanswered);
        assert_eq!(read("", false).unwrap(), Answer::Unanswered);
    }

    #[test]
    fn empty_line_takes_the_default() {
        for line in ["\n", "  \n", "\r\n"] {
            assert_eq!(read(line, true).unwrap(), Answer::Yes);
            assert_eq!(read(line, false).unwrap(), Answer::No);
        }
    }

    #[test]
    fn typed_answers() {
        for line in ["y\n", "Y\n", "ye\n", "yes\n", "YES"] {
            assert_eq!(read(line, false).unwrap(), Answer::Yes, "{line:?}");
        }
        for line in ["n\n", "N", "no\n", "No"] {
            assert_eq!(read(line, true).unwrap(), Answer::No, "{line:?}");
        }
        for line in ["maybe\n", "1\n", "yep\n"] {
            assert!(read(line, false).is_err(), "{line:?}");
        }
    }

    #[test]
    fn shows_the_question_and_default() {
        let mut out = Vec::new();
        read_answer(&mut "n\n".as_bytes(), &mut out, "Run them?", false).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "Run them? [y/N] ");
    }

    #[test]
    fn nobody_to_ask_is_unavailable() {
        for situation in unattended() {
            let prompter = Prompter::new(situation);
            assert!(!prompter.can_ask(), "{situation:?}");
            assert_eq!(
                prompter.confirm("go?", true).unwrap(),
                Answer::Unavailable,
                "{situation:?}"
            );
        }
        // This crate's own tests never ask, whatever terminal runs them.
        assert!(!Prompter::from_env().can_ask());
        assert_eq!(
            Prompter::from_env().confirm("go?", true).unwrap(),
            Answer::Unavailable
        );
    }

    #[test]
    fn helpers_name_the_command_when_nobody_can_be_asked() {
        let prompter = Prompter::unattended();
        for result in [
            prompter.confirm_or_fail("go?", false, "jdix store setup"),
            prompter.confirm_destructive("go?", false, "jdix store setup"),
        ] {
            let err = result.unwrap_err();
            assert!(matches!(err, Error::Unavailable { .. }), "{err:?}");
            assert!(err.to_string().contains("jdix store setup --yes"), "{err}");
            assert!(err.to_string().contains("nothing was changed"), "{err}");
        }
        // The command's --yes flag decides without asking.
        assert!(prompter.confirm_or_fail("go?", true, "x").unwrap());
        assert!(prompter.confirm_destructive("go?", true, "x").unwrap());
    }

    #[test]
    fn trust_is_never_approved_without_a_person_or_the_flag() {
        // CI, an agent, JDIX_PROMPT=false, no terminal: none of them is a
        // person, and none of them approves.
        for situation in unattended() {
            let answer = Prompter::new(situation)
                .confirm_trust("run the hook?", false)
                .unwrap();
            assert_eq!(answer, Answer::Unavailable, "{situation:?}");
        }
        // No variable approves: with stdin closed, yes-style variables
        // leave nobody to ask, and CI or an agent on a terminal does too.
        let yes = env(&[("JDIX_YES", "1"), ("MISE_YES", "1"), ("YES", "1")]);
        for (stdin_tty, env) in [
            (false, yes),
            (true, env(&[("CI", "true"), ("MISE_YES", "1")])),
            (true, env(&[("CLAUDECODE", "1"), ("JDIX_YES", "1")])),
            (true, env(&[("JDIX_PROMPT", "false"), ("MISE_YES", "1")])),
        ] {
            let situation = Situation::detect_with(stdin_tty, true, env);
            assert_eq!(
                Prompter::new(situation)
                    .confirm_trust("run the hook?", false)
                    .unwrap(),
                Answer::Unavailable,
                "{situation:?}"
            );
        }
        // Only the explicit flag approves without a person.
        assert_eq!(
            Prompter::unattended()
                .confirm_trust("run the hook?", true)
                .unwrap(),
            Answer::Yes
        );
        // An attended terminal would be asked; a unit test must not get
        // that far, so only the decision is checked.
        assert!(Prompter::new(attended()).can_ask());
    }
}
