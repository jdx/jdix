//! Who is at the terminal. Every decision here is a pure function of a
//! [Situation], so tests never depend on the terminal or environment they
//! run in.
use std::ffi::{OsStr, OsString};
use std::io::IsTerminal;

/// The variables that turn every question off when set to a false value
/// (`false`, `0`, `no` or `off`). jdix runs inside mise too, so mise's
/// variable counts as well.
pub const PROMPT_VARS: [&str; 2] = ["JDIX_PROMPT", "MISE_PROMPT"];

/// The variable that turns progress off when set to a false value, for
/// scripts that read stderr.
pub const PROGRESS_VAR: &str = "JDIX_PROGRESS";

/// What the process knows about whoever would answer a question.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Situation {
    /// stdin is a terminal.
    pub stdin_tty: bool,
    /// stderr is a terminal.
    pub stderr_tty: bool,
    /// `CI` is set to a true value.
    pub ci: bool,
    /// `JDIX_PROMPT` or `MISE_PROMPT` is set to a false value.
    pub prompts_disabled: bool,
    /// An AI coding agent runs the command.
    pub agent: bool,
    /// `JDIX_PROGRESS` is set to a false value.
    pub progress_disabled: bool,
}

impl Situation {
    /// The situation of this process.
    pub fn detect() -> Self {
        Self::detect_with(
            std::io::stdin().is_terminal(),
            std::io::stderr().is_terminal(),
            |name| std::env::var_os(name),
        )
    }

    /// The situation for the given terminals and environment lookup.
    pub fn detect_with(
        stdin_tty: bool,
        stderr_tty: bool,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Self {
        Self {
            stdin_tty,
            stderr_tty,
            ci: ci_value(env("CI").as_deref()),
            prompts_disabled: prompt_opt_out(&env),
            agent: mise_agent_env::detect_with_env(&env).is_some(),
            progress_disabled: env(PROGRESS_VAR).is_some_and(|value| is_false(&value)),
        }
    }

    /// Whether a question can be answered. Both ends must be terminals:
    /// a question is drawn on stderr and answered on stdin. A terminal
    /// alone does not mean a person: CI agents such as Buildkite run steps
    /// in a pseudo-terminal nobody types into, and nobody sits at an AI
    /// agent's terminal either.
    pub fn can_ask(&self) -> bool {
        self.stdin_tty && self.stderr_tty && !self.ci && !self.prompts_disabled && !self.agent
    }

    /// Whether progress may redraw in place. CI systems often give a step a
    /// pseudo-terminal for colors and then log every spinner frame as a
    /// row, and an agent reads the output as text, so both get plain lines.
    pub fn progress_ui(&self) -> bool {
        self.stderr_tty && !self.ci && !self.agent && !self.progress_disabled
    }

    /// Whether to show progress at all, as plain lines if not
    /// [Self::progress_ui]. Only `JDIX_PROGRESS` turns it off.
    pub fn progress(&self) -> bool {
        !self.progress_disabled
    }
}

/// Whether a value of `CI` means CI: set to anything but empty, `0` or
/// `false`. No vendor detection: CI systems set `CI`, and anything else
/// that wants plain output can set it too.
pub fn ci_value(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| {
        let value = value.to_string_lossy();
        let value = value.trim();
        !(value.is_empty() || value == "0" || value.eq_ignore_ascii_case("false"))
    })
}

/// Whether one of [PROMPT_VARS] turns prompts off.
pub fn prompt_opt_out(env: impl Fn(&str) -> Option<OsString>) -> bool {
    PROMPT_VARS
        .iter()
        .any(|name| env(name).is_some_and(|value| is_false(&value)))
}

fn is_false(value: &OsStr) -> bool {
    matches!(
        value.to_string_lossy().trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;

    pub(crate) fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), OsString::from(v)))
            .collect();
        move |name| map.get(name).cloned()
    }

    pub(crate) fn attended() -> Situation {
        Situation {
            stdin_tty: true,
            stderr_tty: true,
            ..Situation::default()
        }
    }

    /// Every situation in which nobody can be asked.
    pub(crate) fn unattended() -> [Situation; 6] {
        [
            Situation {
                stdin_tty: false,
                ..attended()
            },
            Situation {
                stderr_tty: false,
                ..attended()
            },
            Situation {
                ci: true,
                ..attended()
            },
            Situation {
                prompts_disabled: true,
                ..attended()
            },
            Situation {
                agent: true,
                ..attended()
            },
            Situation::default(),
        ]
    }

    #[test]
    fn ci_is_a_boolean() {
        assert!(!ci_value(None));
        for off in ["", "0", "false", "FALSE", "False", " false "] {
            assert!(!ci_value(Some(OsStr::new(off))), "{off:?}");
        }
        for on in ["true", "1", "TRUE", "buildkite", "yes"] {
            assert!(ci_value(Some(OsStr::new(on))), "{on:?}");
        }
    }

    #[test]
    fn asks_only_an_attended_terminal() {
        assert!(attended().can_ask());
        for situation in unattended() {
            assert!(!situation.can_ask(), "{situation:?}");
        }
    }

    #[test]
    fn reads_the_environment() {
        let situation = Situation::detect_with(true, true, env(&[]));
        assert_eq!(situation, attended());
        let ci = Situation::detect_with(true, true, env(&[("CI", "true")]));
        assert!(ci.ci && !ci.can_ask());
        let not_ci = Situation::detect_with(true, true, env(&[("CI", "0")]));
        assert!(not_ci.can_ask());
        let agent = Situation::detect_with(true, true, env(&[("CLAUDECODE", "1")]));
        assert!(agent.agent && !agent.can_ask());
        let agent = Situation::detect_with(true, true, env(&[("AI_AGENT", "codex")]));
        assert!(agent.agent && !agent.can_ask());
    }

    #[test]
    fn prompts_can_be_turned_off() {
        for name in PROMPT_VARS {
            for off in ["false", "0", "no", "off", "FALSE"] {
                let situation = Situation::detect_with(true, true, env(&[(name, off)]));
                assert!(situation.prompts_disabled, "{name}={off}");
                assert!(!situation.can_ask(), "{name}={off}");
            }
            for on in ["true", "1", ""] {
                let situation = Situation::detect_with(true, true, env(&[(name, on)]));
                assert!(situation.can_ask(), "{name}={on}");
            }
        }
    }

    #[test]
    fn progress_can_be_turned_off() {
        for off in ["false", "0", "no", "off"] {
            let situation = Situation::detect_with(true, true, env(&[(PROGRESS_VAR, off)]));
            assert!(!situation.progress() && !situation.progress_ui(), "{off}");
        }
        for on in ["true", "1", ""] {
            let situation = Situation::detect_with(true, true, env(&[(PROGRESS_VAR, on)]));
            assert!(situation.progress() && situation.progress_ui(), "{on}");
        }
        // CI and agents get plain progress, not none.
        let ci = Situation::detect_with(false, false, env(&[("CI", "true")]));
        assert!(ci.progress() && !ci.progress_ui());
    }

    #[test]
    fn progress_redraws_only_for_a_person() {
        assert!(attended().progress_ui());
        // Progress is drawn on stderr only; stdin does not matter.
        assert!(
            Situation {
                stdin_tty: false,
                ..attended()
            }
            .progress_ui()
        );
        for situation in [
            Situation {
                stderr_tty: false,
                ..attended()
            },
            Situation {
                ci: true,
                ..attended()
            },
            Situation {
                agent: true,
                ..attended()
            },
        ] {
            assert!(!situation.progress_ui(), "{situation:?}");
        }
    }
}
