//! Names that are like one that isn't there, for the message about it.
use crate::Error;
use jdix_core::printable::{is_unprintable, printable_text};
use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// How many names a [Suggestion] has at most.
const MOST: usize = 3;
/// Longer names are neither compared nor suggested.
const MAX_NAME: usize = 64;
/// More than any package set has. Whatever comes after them is not compared.
const MAX_NAMES: usize = 1 << 18;
/// How many errors [Suggestions] remembers, the newest ones.
const MAX_ERRORS: usize = 16;

/// What to say about a name that isn't there. It is one line of text without control
/// characters, such as `did you mean hello?`. The names in it come from the flake and its
/// inputs, and none of them has been evaluated: it can still fail.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Suggestion {
    /// Up to three names like the missing one, the best first. For a missing attribute of
    /// a flake, each can be used in its place after the `#`. Otherwise it is a
    /// single name, which can stand in the place of the missing one.
    Similar(Vec<String>),
    /// The flake has the name, but only for these systems.
    #[non_exhaustive]
    OtherSystems { name: String, systems: Vec<String> },
    /// The flake has this group, such as `packages`, only for these systems. What is in it
    /// for them isn't known without evaluating it.
    #[non_exhaustive]
    NotForSystem { group: String, systems: Vec<String> },
}

impl fmt::Display for Suggestion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Similar(names) => write!(f, "did you mean {}?", list(names, "or")),
            Self::OtherSystems { name, systems } => write!(
                f,
                "{} exists only for {}",
                printable_text(name),
                list(systems, "and")
            ),
            Self::NotForSystem { group, systems } => write!(
                f,
                "the flake has {} only for {}",
                printable_text(group),
                list(systems, "and")
            ),
        }
    }
}

fn list(items: &[String], last: &str) -> String {
    let mut text = String::new();
    for (i, item) in items.iter().enumerate() {
        if i > 0 && i + 1 == items.len() {
            text += &format!(" {last} ");
        } else if i > 0 {
            text += ", ";
        }
        text += &printable_text(item);
    }
    text
}

/// The [Suggestion]s of failed evaluations. The errors themselves don't have them, so that
/// a caller can still compare those. Give this to an evaluation, and ask [Self::find] if
/// it fails. Several evaluations can use it, also at the same time.
#[derive(Debug, Default)]
pub struct Suggestions(Mutex<Vec<(String, Suggestion)>>);

impl Suggestions {
    /// The suggestion for the evaluation error that is in `message`, which can say more
    /// before and after it.
    pub fn find(&self, message: &str) -> Option<Suggestion> {
        let found = self.found();
        let mut newest = found.iter().rev();
        let (_, suggestion) = newest.find(|(error, _)| message.contains(error))?;
        Some(suggestion.clone())
    }

    pub(crate) fn add(&self, error: &Error, suggestion: Suggestion) {
        let error = error.root().to_string();
        let mut found = self.found();
        found.retain(|(other, _)| *other != error);
        if found.len() >= MAX_ERRORS {
            found.remove(0);
        }
        found.push((error, suggestion));
    }

    fn found(&self) -> MutexGuard<'_, Vec<(String, Suggestion)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Collects the names that are most like a missing one.
pub(crate) struct Similar {
    missing: Vec<char>,
    /// Names with more changes than this are not like it.
    worst: usize,
    best: BTreeSet<(Rank, String)>,
    left: usize,
}

/// Better ones are smaller.
type Rank = (usize, Reverse<bool>, Reverse<bool>, usize);

impl Similar {
    pub(crate) fn new(missing: &str) -> Self {
        let missing = simple(missing);
        let worst = match missing.len() {
            // Another name that short has little to do with it.
            0..=2 => 0,
            3..=5 => 1,
            6..=8 => 2,
            _ => 3,
        };
        Self {
            missing,
            worst,
            best: BTreeSet::new(),
            left: MAX_NAMES,
        }
    }

    /// Whether to go on with [Self::add].
    pub(crate) fn has_room(&self) -> bool {
        self.left > 0 && (1..=MAX_NAME).contains(&self.missing.len())
    }

    /// Compare `name`. `shown` is what to suggest for it, `None` for nothing.
    pub(crate) fn add(&mut self, name: &str, shown: impl FnOnce() -> Option<String>) {
        self.left = self.left.saturating_sub(1);
        // Most names end here. A character has at most four bytes.
        if name.len() > 4 * MAX_NAME || name.len() + self.worst < self.missing.len() {
            return;
        }
        let other = simple(name);
        let length = other.len().abs_diff(self.missing.len());
        if other.len() > MAX_NAME || length > self.worst {
            return;
        }
        let changes = changes(&self.missing, &other);
        if changes > self.worst || !is_plain(name) {
            return;
        }
        let rank = (
            changes,
            // A letter typed once too often, or not often enough.
            Reverse(once(&self.missing) == once(&other)),
            Reverse(self.missing.first() == other.first()),
            length,
        );
        let last = self.best.last();
        if self.best.len() == MOST && last.is_some_and(|(worst, _)| rank > *worst) {
            return;
        }
        let Some(shown) = shown() else { return };
        if self.best.iter().any(|(_, other)| *other == shown) {
            return;
        }
        self.best.insert((rank, shown));
        if self.best.len() > MOST {
            self.best.pop_last();
        }
    }

    /// Only those with the fewest changes: any other would be a worse guess.
    pub(crate) fn finish(self) -> Option<Suggestion> {
        let fewest = self.best.first()?.0.0;
        let best = (self.best.into_iter())
            .filter(|((changes, ..), _)| *changes == fewest)
            .map(|(_, name)| name);
        Some(Suggestion::Similar(best.collect()))
    }
}

/// Whether a name can be shown and typed as it is, or in quotes if it has a dot.
pub(crate) fn is_plain(name: &str) -> bool {
    let special = |c: char| matches!(c, '"' | '\\' | '^' | '#' | '$') || c.is_whitespace();
    !name.is_empty() && !name.contains(|c| special(c) || is_unprintable(c))
}

// Case and the kind of separator are the easiest to get wrong.
fn simple(name: &str) -> Vec<char> {
    name.chars()
        .take(MAX_NAME + 1)
        .map(|c| match c {
            '_' => '-',
            c => c.to_ascii_lowercase(),
        })
        .collect()
}

fn once(name: &[char]) -> Vec<char> {
    let mut name = name.to_vec();
    name.dedup();
    name
}

/// How many characters to add, remove, replace or swap with the next one to get from `a`
/// to `b`, without changing the same place twice.
fn changes(a: &[char], b: &[char]) -> usize {
    let mut before: Vec<usize> = Vec::new();
    let mut last: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut row = Vec::with_capacity(b.len() + 1);
        row.push(i);
        for j in 1..=b.len() {
            let replaced = last[j - 1] + usize::from(a[i - 1] != b[j - 1]);
            let mut fewest = replaced.min(last[j] + 1).min(row[j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                fewest = fewest.min(before[j - 2] + 1);
            }
            row.push(fewest);
        }
        before = std::mem::replace(&mut last, row);
    }
    last[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn similar(missing: &str, names: &[&str]) -> Option<String> {
        let mut similar = Similar::new(missing);
        for name in names {
            if similar.has_room() {
                similar.add(name, || Some((*name).to_owned()));
            }
        }
        similar.finish().map(|found| found.to_string())
    }

    #[test]
    fn finds_the_most_similar_names() {
        let names = [
            "help", "helm", "hello", "halo", "Hugo", "ripgrep", "fd", "fdupes", "add", "nodejs",
            "python3", "a_b", "évil",
        ];
        for (missing, expected) in [
            ("helo", Some("did you mean hello, halo or helm?")),
            ("helllo", Some("did you mean hello?")),
            ("ripgerp", Some("did you mean ripgrep?")),
            ("NodeJS", Some("did you mean nodejs?")),
            ("a-b", Some("did you mean a_b?")),
            ("fdd", Some("did you mean fd or add?")),
            ("evil", Some("did you mean évil?")),
            ("python", Some("did you mean python3?")),
            // Too short, and nothing alike.
            ("fg", None),
            ("FD", Some("did you mean fd?")),
            ("absent", None),
            ("", None),
        ] {
            assert_eq!(similar(missing, &names).as_deref(), expected, "{missing}");
        }
    }

    #[test]
    fn suggests_no_name_that_could_change_the_terminal() {
        let names = ["hello\u{1b}", "hell\u{202e}", "hello\n", "hel\"o", "hell o"];
        assert_eq!(similar("hello", &names), None);
        let long = "x".repeat(MAX_NAME + 1);
        assert_eq!(similar(&long, &[&long[1..]]), None);
        // Also not from a caller's own names.
        let own = Suggestion::Similar(vec!["a\u{1b}".into()]);
        assert_eq!(own.to_string(), "did you mean a\\u{1b}?");
    }

    #[test]
    fn remembers_the_newest_errors() {
        let suggestions = Suggestions::default();
        let error = |i| Error::Missing(format!("n{i}"));
        for i in 0..=MAX_ERRORS {
            suggestions.add(&error(i), Suggestion::Similar(vec![format!("m{i}")]));
        }
        assert_eq!(suggestions.found().len(), MAX_ERRORS);
        assert_eq!(suggestions.find(&error(0).to_string()), None);
        let found = suggestions.find(&format!("error: {}\n  at x", error(3)));
        assert_eq!(found, Some(Suggestion::Similar(vec!["m3".into()])));
        assert_eq!(suggestions.find("another error"), None);
    }

    #[test]
    fn compares_a_large_package_set_quickly() {
        let names: Vec<_> = (0..25_000).map(|i| format!("package-{i:x}")).collect();
        let start = std::time::Instant::now();
        let mut similar = Similar::new("package-zz");
        for name in &names {
            similar.add(name, || Some(name.clone()));
        }
        assert!(similar.finish().is_some());
        // About 2 ms in a release build. Without optimization and on a busy machine it
        // takes longer.
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }
}
