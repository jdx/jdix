//! The files that `//go:embed` patterns name, see <https://pkg.go.dev/embed>.

use super::Stop;
use super::tree::{Kind, Tree};
use std::collections::BTreeSet;

/// The most patterns that one package has, and the bytes of one. A pattern names
/// a path, and those have at most 4 KiB.
const MAX_PATTERNS: usize = 10_000;
const MAX_PATTERN: usize = 4096;

/// Add the patterns of a file in the package directory `dir` to `patterns`.
pub(super) fn add(
    patterns: &mut BTreeSet<String>,
    dir: &str,
    new: Vec<String>,
) -> Result<(), Stop> {
    for pattern in new {
        if pattern.len() > MAX_PATTERN {
            return Err(format!("{dir}: a pattern exceeds {MAX_PATTERN} bytes").into());
        }
        patterns.insert(pattern);
        if patterns.len() > MAX_PATTERNS {
            return Err(format!("{dir}: more than {MAX_PATTERNS} patterns").into());
        }
    }
    Ok(())
}

/// The paths of all files in the package directory `dir` that `pattern` embeds,
/// relative to `dir`.
pub(super) fn resolve(tree: &Tree, dir: &str, pattern: &str) -> Result<BTreeSet<String>, Stop> {
    let (all, glob) = match pattern.strip_prefix("all:") {
        Some(glob) => (true, glob),
        None => (false, pattern),
    };
    let bad = |reason: &str| Stop::from(format!("{dir}: pattern {pattern}: {reason}"));
    if glob.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return Err(bad("invalid pattern syntax"));
    }
    let glob = glob
        .split('/')
        .map(|part| Matcher::parse(part).ok_or_else(|| bad("invalid pattern syntax")))
        .collect::<Result<Vec<_>, _>>()?;
    // Directories the first parts match, with paths relative to `dir`.
    let mut found = vec![(String::new(), Kind::Directory)];
    for part in &glob {
        let mut next = Vec::new();
        for (path, kind) in found {
            // A module in the package's directory is no part of the package.
            if kind != Kind::Directory || (!path.is_empty() && is_module(tree, &join(dir, &path))?)
            {
                continue;
            }
            for (name, kind) in tree.list(&join(dir, &path))?.unwrap_or_default() {
                if part.matches(&name) {
                    next.push((join(&path, &name), kind));
                }
            }
        }
        found = next;
    }
    let mut files = BTreeSet::new();
    for (path, kind) in found {
        if path.split('/').any(|name| !is_embeddable(name)) {
            return Err(bad(&format!("cannot embed {path}: invalid name")));
        }
        match kind {
            Kind::File => {
                files.insert(path);
            }
            Kind::Directory if is_module(tree, &join(dir, &path))? => {
                return Err(bad(&format!("cannot embed {path}: in different module")));
            }
            Kind::Directory => {
                let inside = walk(tree, dir, &path, all)?;
                if inside.is_empty() {
                    return Err(bad(&format!("cannot embed {path}: no embeddable files")));
                }
                files.extend(inside);
            }
            Kind::Link | Kind::Other => {
                return Err(bad(&format!("cannot embed irregular file {path}")));
            }
        }
    }
    if files.is_empty() {
        return Err(bad("no matching files found"));
    }
    Ok(files)
}

fn walk(tree: &Tree, dir: &str, root: &str, all: bool) -> Result<BTreeSet<String>, Stop> {
    let mut files = BTreeSet::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(path) = dirs.pop() {
        for (name, kind) in tree.list(&join(dir, &path))?.unwrap_or_default() {
            let hidden = name.starts_with(['.', '_']);
            if hidden && !all {
                continue;
            }
            let path = join(&path, &name);
            match kind {
                Kind::Directory => {
                    if is_embeddable(&name) && !is_module(tree, &join(dir, &path))? {
                        dirs.push(path);
                    }
                }
                Kind::File if is_embeddable(&name) => {
                    files.insert(path);
                }
                Kind::File if !hidden => {
                    return Err(format!("{dir}: cannot embed {path}: invalid name").into());
                }
                _ => {}
            }
        }
    }
    Ok(files)
}

pub(super) fn join(dir: &str, name: &str) -> String {
    match (dir, name) {
        ("", path) | (path, "") => path.to_owned(),
        _ => format!("{dir}/{name}"),
    }
}

/// Whether `dir` is the root of another module.
pub(super) fn is_module(tree: &Tree, dir: &str) -> Result<bool, Stop> {
    let entries = tree.list(dir)?.unwrap_or_default();
    Ok(entries
        .get("go.mod")
        .is_some_and(|kind| *kind != Kind::Directory))
}

/// Whether a module may have a file of this name, and it is not of a version
/// control system. See <https://go.dev/ref/mod#zip-path-size-constraints>.
fn is_embeddable(name: &str) -> bool {
    const RESERVED: [&str; 4] = ["con", "prn", "aux", "nul"];
    let ascii = |c: char| c.is_ascii_alphanumeric() || " !#$%&()+,-.=@[]^_{}~".contains(c);
    let short = name.split('.').next().unwrap_or_default();
    let short = short.to_ascii_lowercase();
    let numbered = ["com", "lpt"].iter().any(|device| {
        let digit = short.strip_prefix(device).map(str::as_bytes);
        matches!(digit, Some([b'1'..=b'9']))
    });
    !matches!(name, "" | ".bzr" | ".hg" | ".git" | ".svn")
        && !name.ends_with('.')
        && name.chars().all(|c| ascii(c) || c.is_alphabetic())
        && !RESERVED.contains(&short.as_str())
        && !numbered
}

/// One part of a pattern of <https://pkg.go.dev/path#Match>.
struct Matcher(Vec<Token>);

enum Token {
    Char(char),
    /// `?`.
    Any,
    /// `*`.
    Rest,
    /// Whether it is for all others, and the ranges.
    Class(bool, Vec<(char, char)>),
}

impl Matcher {
    fn parse(pattern: &str) -> Option<Self> {
        let mut chars = pattern.chars().peekable();
        let mut tokens = Vec::new();
        while let Some(c) = chars.next() {
            tokens.push(match c {
                '*' => Token::Rest,
                '?' => Token::Any,
                '\\' => Token::Char(chars.next()?),
                '[' => {
                    let not = chars.next_if_eq(&'^').is_some();
                    let mut ranges = Vec::new();
                    while ranges.is_empty() || chars.next_if_eq(&']').is_none() {
                        let mut one = || match chars.next()? {
                            '-' | ']' => None,
                            '\\' => chars.next(),
                            c => Some(c),
                        };
                        let from = one()?;
                        let to = if chars.next_if_eq(&'-').is_some() {
                            let mut one = || match chars.next()? {
                                '-' | ']' => None,
                                '\\' => chars.next(),
                                c => Some(c),
                            };
                            one()?
                        } else {
                            from
                        };
                        ranges.push((from, to));
                    }
                    Token::Class(not, ranges)
                }
                c => Token::Char(c),
            });
        }
        Some(Self(tokens))
    }

    fn matches(&self, name: &str) -> bool {
        // Which numbers of tokens can match what was read of the name.
        let mut states = vec![false; self.0.len() + 1];
        states[0] = true;
        self.skip(&mut states);
        for c in name.chars() {
            let mut next = vec![false; states.len()];
            for (at, token) in self.0.iter().enumerate() {
                if !states[at] {
                    continue;
                }
                match token {
                    Token::Rest => next[at] = true,
                    Token::Any => next[at + 1] = true,
                    Token::Char(expected) => next[at + 1] |= c == *expected,
                    Token::Class(not, ranges) => {
                        let found = ranges.iter().any(|(from, to)| (*from..=*to).contains(&c));
                        next[at + 1] |= found != *not;
                    }
                }
            }
            self.skip(&mut next);
            states = next;
        }
        states[self.0.len()]
    }

    /// `*` can be for nothing.
    fn skip(&self, states: &mut [bool]) {
        for (at, token) in self.0.iter().enumerate() {
            if states[at] && matches!(token, Token::Rest) {
                states[at + 1] = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tree::Directory;
    use super::*;
    use std::fs;

    #[test]
    fn matches_patterns_like_go() {
        for (pattern, name, matches) in [
            ("a", "a", true),
            ("a", "ab", false),
            ("*", "", true),
            ("*.t?t", "a.b.txt", true),
            ("a*b*c", "aXbXbc", true),
            ("a*b*c", "aXbXb", false),
            ("[a-c]x", "bx", true),
            ("[^a-c]x", "bx", false),
            ("[^a-cz]x", "dx", true),
            ("\\*", "*", true),
            ("\\*", "a", false),
            ("[\\]]", "]", true),
            ("\u{e9}?", "\u{e9}\u{e8}", true),
        ] {
            let matcher = Matcher::parse(pattern).unwrap();
            assert_eq!(matcher.matches(name), matches, "{pattern} {name}");
        }
        for bad in ["[", "[]a]", "[-]", "[a-]", "\\", "[a"] {
            assert!(Matcher::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn limits_patterns() {
        let mut patterns = BTreeSet::new();
        add(&mut patterns, "p", vec!["*".into(); MAX_PATTERNS + 1]).unwrap();
        assert_eq!(patterns.len(), 1);
        add(&mut patterns, "p", vec!["*".repeat(MAX_PATTERN)]).unwrap();
        let stop = add(&mut patterns, "p", vec!["*".repeat(MAX_PATTERN + 1)]);
        let Err(Stop::Reason(reason)) = stop else {
            panic!("{stop:?}");
        };
        assert_eq!(reason, "p: a pattern exceeds 4096 bytes");
        let new = |count| (0..count).map(|i| i.to_string()).collect();
        add(&mut patterns, "p", new(MAX_PATTERNS - 2)).unwrap();
        let stop = add(&mut patterns, "p", new(MAX_PATTERNS - 1));
        let Err(Stop::Reason(reason)) = stop else {
            panic!("{stop:?}");
        };
        assert_eq!(reason, "p: more than 10000 patterns");
    }

    #[test]
    fn embeds_files_of_the_package_only() {
        let dir = tempfile::tempdir().unwrap();
        for file in [
            "p/a.txt",
            "p/d/b.txt",
            "p/d/.hidden",
            "p/d/_e/c.txt",
            "p/d/.git/config",
            "p/d/other/go.mod",
            "p/d/other/x.txt",
            "p/empty/.x",
            "p/mod/go.mod",
        ] {
            let path = dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, file).unwrap();
        }
        std::os::unix::fs::symlink("a.txt", dir.path().join("p/link.txt")).unwrap();
        let tree = Tree::Directory(Directory::new(dir.path(), "").unwrap().unwrap());
        let files = |pattern| {
            let files = resolve(&tree, "p", pattern).ok()?;
            Some(files.into_iter().collect::<Vec<_>>().join(" "))
        };
        assert_eq!(files("a.txt").unwrap(), "a.txt");
        assert_eq!(files("d").unwrap(), "d/b.txt");
        assert_eq!(files("all:d").unwrap(), "d/.hidden d/_e/c.txt d/b.txt");
        assert_eq!(files("d/_*").unwrap(), "d/_e/c.txt");
        assert_eq!(files("d/.hidden").unwrap(), "d/.hidden");
        for bad in [
            "*.txt",
            "link.txt",
            "none",
            "empty",
            "mod",
            "mod/go.mod",
            "d/.git",
            "../p/a.txt",
            ".",
            "/a.txt",
        ] {
            assert_eq!(files(bad), None, "{bad}");
        }
    }
}
