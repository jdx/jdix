//! Names and reasons from a lock, a URL or a server, made safe to print.
use super::lock::reference::redact_url;
use jdix_nix_eval::{Error, locked_inputs};

const MAX_LABEL: usize = 80;
const MAX_REASON: usize = 200;

/// The warning for an input that evaluation did without. `reason` may name
/// the input's node, which the warning already does.
pub(super) fn skipped(label: &str, reason: &str) -> String {
    let node = format!("source node {label:?}: ");
    let reason = reason.split_once(&node).map_or(reason, |(_, rest)| rest);
    format!(
        "skipped flake input '{}', which was not needed: {}",
        printable(label, MAX_LABEL),
        printable(reason, MAX_REASON)
    )
}

/// `text` without credentials, control characters and text direction marks,
/// and at most `max` characters long.
fn printable(text: &str, max: usize) -> String {
    let plain: String = text
        .chars()
        .map(|c| if is_unprintable(c) { '?' } else { c })
        .collect();
    let words: Vec<String> = plain.split(' ').map(redact).collect();
    let words = words.join(" ");
    match words.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &words[..end]),
        None => words,
    }
}

/// `text` with control characters and text direction marks as escapes, so that
/// they cannot change what a terminal shows.
pub fn printable_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if is_unprintable(c) {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// The text of an evaluation error for a [BuildError](crate::BuildError) whose message
/// keeps its lines. A `throw` often explains in several lines what to do, so its line
/// breaks stay. Its further lines are indented, so none looks like a message of its own.
/// All other text from a flake, such as a name, loses its line breaks.
pub(crate) fn evaluation_text(err: &Error) -> String {
    evaluation(err, indented)
}

/// As [evaluation_text], for a lock that does not fit its flakes.
pub(crate) fn inputs_text(err: &locked_inputs::Error) -> String {
    inputs(err, indented)
}

/// The text of an evaluation error as the error itself shows it, but safe to print.
/// Only what a terminal could act on, or show wrongly, becomes an escape.
pub(crate) fn plain_evaluation_text(err: &Error) -> String {
    evaluation(err, |thrown| {
        let line = |line: &str| {
            let parts = line.split('\t').map(printable_text);
            parts.collect::<Vec<_>>().join("\t")
        };
        let thrown = thrown.replace("\r\n", "\n");
        let lines = thrown.split('\n').map(line);
        lines.collect::<Vec<_>>().join("\n")
    })
}

fn indented(thrown: &str) -> String {
    let lines = thrown.trim_end().lines().map(printable_text);
    lines.collect::<Vec<_>>().join("\n    ")
}

// `thrown` shows the text of a `throw` or an `abort`.
fn evaluation(err: &Error, thrown: fn(&str) -> String) -> String {
    let text = err.to_string();
    match err {
        Error::Throw(_) | Error::Abort(_) => thrown(&text),
        // The lines are jdix's own, with a command to copy.
        Error::UntrackedSource {
            path,
            repository,
            ignored,
        } => Error::UntrackedSource {
            path: printable_text(path),
            repository: printable_text(&repository.to_string_lossy()).into(),
            ignored: *ignored,
        }
        .to_string(),
        Error::At { error, .. } => match text.strip_prefix(&error.to_string()) {
            // Only the line break before the position is jdix's own.
            Some(position) => format!(
                "{}\n  {}",
                evaluation(error, thrown),
                printable_text(position.trim_start())
            ),
            None => printable_text(&text),
        },
        Error::Inputs(error) => around(&text, &error.to_string(), &inputs(error, thrown)),
        _ => printable_text(&text),
    }
}

fn inputs(err: &locked_inputs::Error, thrown: fn(&str) -> String) -> String {
    let text = err.to_string();
    match err {
        locked_inputs::Error::AtNode { error, .. } => {
            around(&text, &error.to_string(), &inputs(error, thrown))
        }
        locked_inputs::Error::Flake(error) => {
            around(&text, &error.to_string(), &evaluation(error, thrown))
        }
        _ => printable_text(&text),
    }
}

// `text`, which ends with the error inside it, with `shown` for that error.
fn around(text: &str, inner: &str, shown: &str) -> String {
    match text.strip_suffix(inner) {
        Some(before) => printable_text(before) + shown,
        None => printable_text(text),
    }
}

fn is_unprintable(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}')
}

// Hide the user info of every URL in a word, and all of its query and fragment.
fn redact(word: &str) -> String {
    let Some(first) = word.find("://") else {
        return word.to_owned();
    };
    let mut out = word.to_owned();
    let schemes: Vec<usize> = word.match_indices("://").map(|(at, _)| at).collect();
    for at in schemes.into_iter().rev() {
        let rest = redact_url(&out[at..]);
        out.replace_range(at.., &rest);
    }
    if let Some(at) = out[first..].find(['?', '#']) {
        out.truncate(first + at);
        out.push_str("?***");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_warning_holds_no_credentials() {
        for (reason, expected) in [
            (
                "https://user:pass@example.com/a.tar?token=pass: bad",
                "https://***@example.com/a.tar?*** bad",
            ),
            (
                "git+https://pass@example.com/a#pass",
                "git+https://***@example.com/a?***",
            ),
            (
                "https://user:pa/pass@example.com/a",
                "https://***@example.com/a",
            ),
            (
                "https://user:pass\n@example.com/a",
                "https://***@example.com/a",
            ),
            (
                "'https://a.example/x','https://user:pass@b.example/y'",
                "'https://a.example/x','https://***@b.example/y'",
            ),
        ] {
            let text = skipped(reason, reason);
            assert!(!text.contains("pass"), "{text}");
            assert!(text.ends_with(expected), "{text}");
        }
    }

    #[test]
    fn a_warning_is_one_short_printable_line() {
        let label = format!("a\u{1b}[2J\r\nwarning: b{}", "x".repeat(4096));
        let node = format!("source node {label:?}: ");
        let text = skipped(&label, &format!("{node}bad\u{7}\u{202e}\u{9b}31m"));
        assert!(!text.chars().any(is_unprintable), "{text:?}");
        assert!(
            text.starts_with("skipped flake input 'a?[2J??warning: bxx"),
            "{text}"
        );
        // A long name does not push out the reason.
        assert!(text.ends_with("not needed: bad???31m"), "{text}");
        let text = skipped("a", &"é".repeat(4096));
        assert_eq!(text.chars().filter(|c| *c == 'é').count(), MAX_REASON);
    }
}
