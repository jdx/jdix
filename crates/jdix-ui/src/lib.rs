//! Terminal prompts and progress output for the jdix and mise-pkg
//! command-line tools.
//!
//! Library crates must not depend on this crate: they report through their
//! own traits and leave the terminal to the CLI.
//!
//! - [Situation] says who is at the terminal: whether stdin and stderr are
//!   terminals, whether `CI` is set, whether an AI agent runs the command,
//!   and whether prompts are turned off.
//! - [prompt] asks yes-or-no questions with `demand`, and never waits for an
//!   answer nobody can give.
//! - [progress] shows progress with `clx`, as plain lines in CI and for
//!   agents.

mod situation;

pub mod progress;
pub mod prompt;

pub use situation::{PROMPT_VARS, Situation, ci_value, prompt_opt_out};
