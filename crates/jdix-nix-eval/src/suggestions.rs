//! Names that are like one that isn't there, for the message about it.
use crate::Error;
use jdix_core::printable::printable_text;
use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// How many similar names a [Suggestion] has at most.
const MOST: usize = 3;
/// How many systems its text names. The value has all of them.
const SHOWN_SYSTEMS: usize = 4;
/// Longer names are neither compared nor suggested.
const MAX_NAME: usize = 64;
/// More than any package set has. Whatever comes after them is not compared.
const MAX_NAMES: usize = 1 << 18;
/// How many errors [Suggestions] remembers, the newest ones.
const MAX_ERRORS: usize = 16;

/// What to say about a name that isn't there. As text it is one line without control
/// characters, such as `did you mean hello?`. The names in it come from the flake and its
/// inputs, and none of them has been evaluated for this: one can still fail.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Suggestion {
    /// Up to three attribute paths like the missing one of a flake, the best first. Each
    /// can be used in its place after the `#`. A path is shorter than the missing one if the rest
    /// of it isn't known without evaluating it.
    SimilarPaths(Vec<String>),
    /// Up to three names like the missing one, the best first. The evaluated code used that
    /// one for an attribute or a variable, and each of these could stand there. With an
    /// attribute path it is only one part of it.
    SimilarNames(Vec<String>),
    /// The flake does not have an attribute for this system, but for others.
    #[non_exhaustive]
    OtherSystems {
        /// The attribute as the user named it.
        name: String,
        /// The systems that have it, as far as that is known without evaluating more.
        systems: Vec<String>,
        /// Whether no other system has it. If this is false, there may be more.
        only: bool,
    },
    /// The flake has this group, such as `packages`, only for these systems. What is in it
    /// for them isn't known without evaluating it.
    #[non_exhaustive]
    NotForSystem { group: String, systems: Vec<String> },
}

impl fmt::Display for Suggestion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (what, systems, only) = match self {
            Self::SimilarPaths(names) | Self::SimilarNames(names) => {
                return write!(f, "did you mean {}?", list(names, "or"));
            }
            Self::OtherSystems {
                name,
                systems,
                only,
            } => (format!("{} exists", printable_text(name)), systems, *only),
            Self::NotForSystem { group, systems } => {
                let what = format!("the flake has {}", printable_text(group));
                (what, systems, true)
            }
        };
        if systems.len() > SHOWN_SYSTEMS {
            let mut shown = systems[..SHOWN_SYSTEMS - 1].to_vec();
            shown.push(format!("{} more systems", systems.len() - shown.len()));
            return write!(f, "{what} for {}", list(&shown, "and"));
        }
        let only = if only { "only " } else { "" };
        write!(f, "{what} {only}for {}", list(systems, "and"))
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
/// it fails. Several evaluations can use it, one after the other or at the same time. If two of
/// them fail with the same text, the suggestion is that of the last one.
#[derive(Debug, Default)]
pub struct Suggestions(Mutex<Vec<(String, Option<Suggestion>)>>);

impl Suggestions {
    /// The suggestion for the evaluation error that is in `message`, which can say more
    /// before and after it.
    pub fn find(&self, message: &str) -> Option<Suggestion> {
        let found = self.found();
        // An error with a position has the text of the same one without it.
        let (_, suggestion) = (found.iter())
            .filter(|(error, _)| message.contains(error))
            .max_by_key(|(error, _)| error.len())?;
        suggestion.clone()
    }

    /// Remember what there is to say about `error`, also if that is nothing: an earlier
    /// evaluation can have failed with the same text for another reason.
    pub(crate) fn add(&self, error: &Error, suggestion: Option<Suggestion>) {
        let error = error.to_string();
        let mut found = self.found();
        found.retain(|(other, _)| *other != error);
        if found.len() >= MAX_ERRORS {
            found.remove(0);
        }
        found.push((error, suggestion));
    }

    fn found(&self) -> MutexGuard<'_, Vec<(String, Option<Suggestion>)>> {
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
    pub(crate) fn finish(self) -> Option<Vec<String>> {
        let fewest = self.best.first()?.0.0;
        let best = (self.best.into_iter())
            .filter(|((changes, ..), _)| *changes == fewest)
            .map(|(_, name)| name);
        Some(best.collect())
    }
}

/// Whether a name can be shown and typed as it is, or in quotes if it has a dot. That
/// leaves out names that look like others, or that a shell would run if somebody pastes them.
pub(crate) fn is_plain(name: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"_-+.'".contains(&b);
    !name.is_empty() && name.bytes().all(plain)
}

/// Whether a name is one of a system, such as `x86_64-linux`. Other names can be beside
/// those by mistake.
pub(crate) fn is_system(name: &str) -> bool {
    const MACHINES: [&str; 21] = [
        "x86_64",
        "aarch64",
        "i686",
        "armv5tel",
        "armv6l",
        "armv7a",
        "armv7l",
        "loongarch64",
        "m68k",
        "mips",
        "mips64",
        "mips64el",
        "mipsel",
        "powerpc",
        "powerpc64",
        "powerpc64le",
        "riscv32",
        "riscv64",
        "s390",
        "s390x",
        "wasm32",
    ];
    const KERNELS: [&str; 8] = [
        "linux", "darwin", "freebsd", "netbsd", "openbsd", "cygwin", "windows", "wasi",
    ];
    let parts = name.split_once('-');
    parts.is_some_and(|(machine, kernel)| MACHINES.contains(&machine) && KERNELS.contains(&kernel))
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
        let found = similar.finish().map(Suggestion::SimilarNames);
        found.map(|found| found.to_string())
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
            ("evil", None),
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
    fn suggests_no_name_that_is_not_what_it_looks_like() {
        // Neither those that change the terminal or can't be seen, nor those that a shell
        // would run.
        let names = [
            "hello\u{3164}",
            "hello\u{115f}",
            "hello\u{fe0f}",
            "hell\u{43e}",
            "hello;",
            "hello|",
            "hello&",
            "hello`",
            "hello$",
            "hello/",
            "hello\u{1b}",
            "hell\u{202e}",
            "hello\n",
            "hel\"o",
            "hell o",
        ];
        assert_eq!(similar("hello", &names), None);
        let long = "x".repeat(MAX_NAME + 1);
        assert_eq!(similar(&long, &[&long[1..]]), None);
        // Also not from a caller's own names.
        let own = Suggestion::SimilarNames(vec!["a\u{1b}".into()]);
        assert_eq!(own.to_string(), "did you mean a\\u{1b}?");
    }

    #[test]
    fn remembers_the_newest_errors() {
        let suggestions = Suggestions::default();
        let error = |i| Error::Missing(format!("n{i}"));
        let names = |name: &str| Some(Suggestion::SimilarNames(vec![name.into()]));
        for i in 0..=MAX_ERRORS {
            suggestions.add(&error(i), names(&format!("m{i}")));
        }
        assert_eq!(suggestions.found().len(), MAX_ERRORS);
        assert_eq!(suggestions.find(&error(0).to_string()), None);
        let text = format!("error: {}\n  at x", error(3));
        assert_eq!(suggestions.find(&text), names("m3"));
        assert_eq!(suggestions.find("another error"), None);
        // The same error again, but now there is nothing like it.
        suggestions.add(&error(3), None);
        assert_eq!(suggestions.find(&text), None);
    }

    #[test]
    fn a_position_tells_errors_apart() {
        let suggestions = Suggestions::default();
        let names = |name: &str| Some(Suggestion::SimilarNames(vec![name.into()]));
        let bare = Error::Missing("n".into());
        let at = |line| Error::At {
            file: "/f.nix".into(),
            line,
            column: 1,
            error: Box::new(bare.clone()),
        };
        suggestions.add(&at(1), None);
        suggestions.add(&at(2), names("m2"));
        suggestions.add(&bare, names("m"));
        assert_eq!(suggestions.find(&at(1).to_string()), None);
        assert_eq!(suggestions.find(&at(2).to_string()), names("m2"));
        assert_eq!(suggestions.find(&bare.to_string()), names("m"));
    }

    #[test]
    fn says_only_for_a_complete_list_of_systems() {
        let text = |count: usize, only| {
            let systems = [
                "aarch64-darwin",
                "aarch64-linux",
                "i686-linux",
                "x86_64-darwin",
                "x86_64-freebsd",
            ];
            let systems = systems[..count].iter().map(|s| (*s).to_owned()).collect();
            let name = "tool".to_owned();
            Suggestion::OtherSystems {
                name,
                systems,
                only,
            }
            .to_string()
        };
        assert_eq!(text(1, true), "tool exists only for aarch64-darwin");
        assert_eq!(text(1, false), "tool exists for aarch64-darwin");
        assert_eq!(
            text(2, true),
            "tool exists only for aarch64-darwin and aarch64-linux"
        );
        for only in [true, false] {
            assert_eq!(
                text(5, only),
                "tool exists for aarch64-darwin, aarch64-linux, i686-linux and 2 more systems"
            );
        }
        for system in ["x86_64-linux", "aarch64-darwin", "riscv64-linux"] {
            assert!(is_system(system), "{system}");
        }
        for other in [
            "foo-bar",
            "x86_64",
            "x86_64-linux-musl",
            "x86_64-",
            "-linux",
            "hello-linux",
        ] {
            assert!(!is_system(other), "{other}");
        }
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
