//! The files that `//go:embed` patterns name, see <https://pkg.go.dev/embed>.

use super::Stop;
use super::budget::{ITEM, MAX_PATH};
use super::tree::{Entries, Kind, Tree};
use std::collections::BTreeSet;
use std::rc::Rc;

/// The most patterns that one package has, and the bytes of one. A pattern names
/// a path, and those have at most 4 KiB.
const MAX_PATTERNS: usize = 10_000;
const MAX_PATTERN: usize = MAX_PATH;

/// The paths that one pattern goes through: its files, and what its first parts
/// match. That is enough for as many files as an output can have, with paths of
/// 200 bytes.
const MAX_FOUND: usize = 128 << 20;

/// What all patterns of an output may cost, and the least for listing a
/// directory and for each of its entries. The unit is one token of a pattern for
/// one character of a name.
const MAX_WORK: u64 = 1 << 32;
const LIST_WORK: u64 = 512;
const ENTRY_WORK: u64 = 64;

/// What the search for embedded files may still cost. Patterns can overlap, so
/// the limits on patterns and files alone do not bound it.
pub(super) struct Work {
    left: u64,
    /// What the paths of one pattern may take, [`MAX_FOUND`].
    room: usize,
}

impl Work {
    pub(super) fn new() -> Self {
        Self {
            left: MAX_WORK,
            room: MAX_FOUND,
        }
    }

    fn charge(&mut self, dir: &str, work: u64) -> Result<(), Stop> {
        let left = self.left.checked_sub(work);
        self.left = left
            .ok_or_else(|| Stop::Limit(format!("{dir}: the embed patterns take too much work")))?;
        Ok(())
    }

    /// The entries of the directory `path`, or none if it is not one.
    fn list(&mut self, tree: &Tree, path: &str) -> Result<Entries, Stop> {
        let entries = tree.list(path)?.unwrap_or_default();
        // Each of its parents is looked up. Each entry gets its path.
        let depth = path.split('/').count() as u64;
        let names = entries.keys().map(|name| name.len() as u64);
        let each = ENTRY_WORK + path.len() as u64;
        let work = names.map(|name| each + name).sum::<u64>();
        self.charge(path, LIST_WORK + 8 * depth * depth + work)?;
        Ok(entries)
    }

    /// Whether `path` is the root of another module.
    fn is_module(&mut self, tree: &Tree, path: &str) -> Result<bool, Stop> {
        has_go_mod(tree, path, &self.list(tree, path)?)
    }
}

/// The directories that the last pattern of a package was matched in, by their
/// depth. Packages can name each file of a large directory in a pattern of its
/// own, so those are not listed again for each.
#[derive(Default)]
pub(super) struct Listed(Vec<(String, Rc<Entries>)>);

impl Listed {
    /// The entries of the directory `path` in the package directory `dir`.
    fn get(
        &mut self,
        tree: &Tree,
        dir: &str,
        path: &str,
        depth: usize,
        work: &mut Work,
    ) -> Result<Rc<Entries>, Stop> {
        if let Some((last, entries)) = self.0.get(depth)
            && last == path
        {
            return Ok(entries.clone());
        }
        self.0.truncate(depth);
        let entries = Rc::new(work.list(tree, &join(dir, path))?);
        self.0.push((path.to_owned(), entries.clone()));
        Ok(entries)
    }
}

/// Add a pattern of a file in the package directory `dir` to `patterns`.
pub(super) fn add(patterns: &mut BTreeSet<String>, dir: &str, new: &str) -> Result<(), Stop> {
    let limit = if new.len() > MAX_PATTERN {
        format!("a pattern exceeds {MAX_PATTERN} bytes")
    } else if patterns.contains(new) {
        return Ok(());
    } else if patterns.len() == MAX_PATTERNS {
        format!("more than {MAX_PATTERNS} patterns")
    } else {
        patterns.insert(new.to_owned());
        return Ok(());
    };
    Err(Stop::Limit(format!("{dir}: {limit}")))
}

/// What is left for the paths of a pattern.
struct Room(usize);

impl Room {
    /// Count a path of `len` bytes before it is stored.
    fn take(&mut self, dir: &str, len: usize) -> Result<(), Stop> {
        self.0 = self.0.checked_sub(ITEM + len).ok_or_else(|| {
            let limit = MAX_FOUND >> 20;
            Stop::Limit(format!(
                "{dir}: the paths that a pattern embeds take over {limit} MiB"
            ))
        })?;
        Ok(())
    }
}

/// The paths of all files in the package directory `dir` that `pattern` embeds,
/// relative to `dir`. `listed` is for all patterns of this package only.
pub(super) fn resolve(
    tree: &Tree,
    dir: &str,
    pattern: &str,
    listed: &mut Listed,
    work: &mut Work,
) -> Result<BTreeSet<String>, Stop> {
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
    let mut room = Room(work.room);
    for (depth, part) in glob.iter().enumerate() {
        let literal = part.literal();
        let mut next = Vec::new();
        for (path, kind) in found {
            // A module in the package's directory is no part of the package.
            if kind != Kind::Directory {
                continue;
            }
            let entries = listed.get(tree, dir, &path, depth, work)?;
            if !path.is_empty() && has_go_mod(tree, &join(dir, &path), &entries)? {
                continue;
            }
            if let Some(name) = &literal {
                work.charge(dir, ENTRY_WORK + (path.len() + name.len()) as u64)?;
                if let Some(kind) = entries.get(name) {
                    room.take(dir, path.len() + name.len())?;
                    next.push((join(&path, name), *kind));
                }
                continue;
            }
            for (name, kind) in entries.iter() {
                let mut steps = ENTRY_WORK;
                if part.matches(name, &mut steps) {
                    steps += (path.len() + name.len()) as u64;
                    room.take(dir, path.len() + name.len())?;
                    next.push((join(&path, name), *kind));
                }
                work.charge(dir, steps)?;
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
            Kind::Directory if work.is_module(tree, &join(dir, &path))? => {
                return Err(bad(&format!("cannot embed {path}: in different module")));
            }
            Kind::Directory => {
                let inside = walk(tree, dir, &path, all, work, &mut room)?;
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

fn walk(
    tree: &Tree,
    dir: &str,
    root: &str,
    all: bool,
    work: &mut Work,
    room: &mut Room,
) -> Result<BTreeSet<String>, Stop> {
    let mut files = BTreeSet::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(path) = dirs.pop() {
        for (name, kind) in work.list(tree, &join(dir, &path))? {
            let hidden = name.starts_with(['.', '_']);
            if hidden && !all {
                continue;
            }
            let path = join(&path, &name);
            room.take(dir, path.len())?;
            match kind {
                Kind::Directory => {
                    if is_embeddable(&name) && !work.is_module(tree, &join(dir, &path))? {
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

/// Whether the directory `path` with these entries has a `go.mod`. Here a
/// directory of this name counts too, but not a link to nothing.
fn has_go_mod(tree: &Tree, path: &str, entries: &Entries) -> Result<bool, Stop> {
    Ok(match entries.get("go.mod") {
        Some(Kind::Link) => tree.target(&join(path, "go.mod"))?.is_some(),
        kind => kind.is_some(),
    })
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
        && name.chars().all(|c| ascii(c) || is_letter(c))
        && !RESERVED.contains(&short.as_str())
        && !numbered
}

/// Whether `c` is a Unicode letter (general category L), as names in a module
/// need. `char::is_alphabetic` also has numerals, vowel signs and the like.
fn is_letter(c: char) -> bool {
    let bounds = NO_LETTERS.partition_point(|bound| *bound <= u32::from(c));
    c.is_alphabetic() && !c.is_numeric() && bounds % 2 == 0
}

/// Where ranges of characters start and end that are alphabetic, but neither
/// letters nor numeric, in Unicode 17. Characters that are not alphabetic can be
/// in them too. An end is the first character after its range.
const NO_LETTERS: [u32; 374] = [
    0x345, 0x370, 0x558, 0x559, 0x58b, 0x5ca, 0x610, 0x61b, 0x64b, 0x660, 0x670, 0x671, 0x6d6,
    0x6e5, 0x6e7, 0x6ee, 0x711, 0x712, 0x730, 0x740, 0x7a6, 0x7b1, 0x816, 0x818, 0x81b, 0x824,
    0x825, 0x828, 0x829, 0x82d, 0x897, 0x898, 0x8d4, 0x904, 0x93a, 0x93c, 0x93e, 0x950, 0x955,
    0x958, 0x962, 0x964, 0x981, 0x984, 0x9be, 0x9cd, 0x9d7, 0x9d8, 0x9e2, 0x9e4, 0xa01, 0xa04,
    0xa3e, 0xa52, 0xa70, 0xa72, 0xa75, 0xa84, 0xabe, 0xacd, 0xae2, 0xae4, 0xafa, 0xb04, 0xb3e,
    0xb58, 0xb62, 0xb64, 0xb82, 0xb83, 0xbbe, 0xbcd, 0xbd7, 0xc05, 0xc3e, 0xc57, 0xc62, 0xc64,
    0xc81, 0xc84, 0xcbe, 0xcd7, 0xce2, 0xce4, 0xcf3, 0xd04, 0xd3e, 0xd4d, 0xd57, 0xd58, 0xd62,
    0xd64, 0xd81, 0xd84, 0xdcf, 0xdf4, 0xe31, 0xe32, 0xe34, 0xe3b, 0xe4d, 0xe4e, 0xeb1, 0xeb2,
    0xeb4, 0xebd, 0xecd, 0xece, 0xf71, 0xf84, 0xf8d, 0xfbd, 0x102b, 0x103f, 0x1056, 0x105a, 0x105e,
    0x1061, 0x1062, 0x1065, 0x1067, 0x106e, 0x1071, 0x1075, 0x1082, 0x108e, 0x108f, 0x109e, 0x1712,
    0x1714, 0x1732, 0x1734, 0x1752, 0x1754, 0x1772, 0x1774, 0x17b6, 0x17c9, 0x1885, 0x1887, 0x18a9,
    0x18aa, 0x1920, 0x1939, 0x1a17, 0x1a1c, 0x1a55, 0x1a75, 0x1abf, 0x1b05, 0x1b35, 0x1b44, 0x1b80,
    0x1b83, 0x1ba1, 0x1bae, 0x1be7, 0x1bf2, 0x1c24, 0x1c37, 0x1dd3, 0x1df5, 0x208f, 0x2090, 0x209d,
    0x20a0, 0x24b6, 0x24ea, 0x2de0, 0x2e00, 0xa674, 0xa67c, 0xa69e, 0xa6a0, 0xa7dd, 0xa7e3, 0xa802,
    0xa803, 0xa80b, 0xa80c, 0xa823, 0xa828, 0xa880, 0xa882, 0xa8b4, 0xa8c6, 0xa8ff, 0xa900, 0xa926,
    0xa92b, 0xa947, 0xa953, 0xa980, 0xa984, 0xa9b4, 0xa9c0, 0xa9e5, 0xa9e6, 0xaa29, 0xaa37, 0xaa43,
    0xaa44, 0xaa4c, 0xaa4e, 0xaa7b, 0xaa7e, 0xaab0, 0xaab1, 0xaab2, 0xaab5, 0xaab7, 0xaab9, 0xaabe,
    0xaabf, 0xaaeb, 0xaaf0, 0xaaf5, 0xaaf6, 0xab6c, 0xab6e, 0xabe3, 0xabeb, 0xfb1e, 0xfb1f,
    0x10376, 0x1037b, 0x107bb, 0x107c0, 0x10a01, 0x10a10, 0x10d24, 0x10d28, 0x10d69, 0x10d6a,
    0x10eab, 0x10ead, 0x10ecb, 0x10efd, 0x11000, 0x11003, 0x11038, 0x11046, 0x11073, 0x11075,
    0x11080, 0x11083, 0x110b0, 0x110c3, 0x11100, 0x11103, 0x11127, 0x11133, 0x11145, 0x11147,
    0x11180, 0x11183, 0x111b3, 0x111c0, 0x111ce, 0x111d0, 0x1122c, 0x1123f, 0x11241, 0x11242,
    0x112df, 0x11304, 0x1133e, 0x1134d, 0x11357, 0x11358, 0x11362, 0x11364, 0x113b8, 0x113ce,
    0x11435, 0x11446, 0x114b0, 0x114c2, 0x115af, 0x115bf, 0x115dc, 0x115de, 0x11630, 0x11641,
    0x116ab, 0x116b6, 0x1171d, 0x1172b, 0x1182c, 0x11839, 0x11930, 0x1193d, 0x11940, 0x11941,
    0x11942, 0x11943, 0x119d1, 0x119e0, 0x119e4, 0x119e5, 0x11a01, 0x11a0b, 0x11a35, 0x11a3a,
    0x11a3b, 0x11a3f, 0x11a51, 0x11a5c, 0x11a8a, 0x11a98, 0x11b0a, 0x11b68, 0x11c2f, 0x11c3f,
    0x11c92, 0x11cb7, 0x11d31, 0x11d44, 0x11d47, 0x11d48, 0x11d8a, 0x11d97, 0x11df0, 0x11df2,
    0x11ef3, 0x11f02, 0x11f03, 0x11f04, 0x11f34, 0x11f41, 0x1611e, 0x1612f, 0x16f4f, 0x16f50,
    0x16f51, 0x16f93, 0x16ff0, 0x16ff2, 0x18cd6, 0x18cdb, 0x18d1f, 0x18d21, 0x18e00, 0x191d3,
    0x1b123, 0x1b129, 0x1b168, 0x1b169, 0x1bc9e, 0x1bc9f, 0x1d6a6, 0x1d6a7, 0x1df1f, 0x1df25,
    0x1df2b, 0x1e02b, 0x1e08f, 0x1e090, 0x1e6e3, 0x1e6e4, 0x1e6e6, 0x1e6e7, 0x1e6ee, 0x1e6f0,
    0x1e6f5, 0x1e6f6, 0x1e947, 0x1e948, 0x1f130, 0x1f18a, 0x2b81e, 0x2b81f, 0x3d000, 0x3fc40,
];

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

    /// The only name that this matches, if it has no special characters.
    fn literal(&self) -> Option<String> {
        let chars = self.0.iter().map(|token| match token {
            Token::Char(c) => Some(*c),
            _ => None,
        });
        chars.collect()
    }

    /// Adds what it did to `steps`.
    fn matches(&self, name: &str, steps: &mut u64) -> bool {
        // Which numbers of tokens can match what was read of the name.
        let mut states = vec![false; self.0.len() + 1];
        states[0] = true;
        self.skip(&mut states);
        *steps += states.len() as u64;
        for c in name.chars() {
            if !states.contains(&true) {
                return false;
            }
            *steps += states.len() as u64;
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
                        *steps += ranges.len() as u64;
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
    use super::super::budget::Budget;
    use super::super::tree::Directory;
    use super::*;
    use std::fs;
    use std::path::Path;

    fn directory(path: &Path) -> Tree {
        let budget = Rc::new(Budget::new());
        Tree::Directory(Directory::new(path, "", &budget).unwrap().unwrap())
    }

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
            assert_eq!(matcher.matches(name, &mut 0), matches, "{pattern} {name}");
        }
        for bad in ["[", "[]a]", "[-]", "[a-]", "\\", "[a"] {
            assert!(Matcher::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn limits_patterns() {
        let mut patterns = BTreeSet::new();
        for _ in 0..=MAX_PATTERNS {
            add(&mut patterns, "p", "*").unwrap();
        }
        assert_eq!(patterns.len(), 1);
        add(&mut patterns, "p", &"*".repeat(MAX_PATTERN)).unwrap();
        let stop = add(&mut patterns, "p", &"*".repeat(MAX_PATTERN + 1));
        let Err(Stop::Limit(reason)) = stop else {
            panic!("{stop:?}");
        };
        assert_eq!(reason, "p: a pattern exceeds 4096 bytes");
        for i in 0..MAX_PATTERNS - 2 {
            add(&mut patterns, "p", &i.to_string()).unwrap();
        }
        add(&mut patterns, "p", "*").unwrap();
        let stop = add(&mut patterns, "p", "new");
        let Err(Stop::Limit(reason)) = stop else {
            panic!("{stop:?}");
        };
        assert_eq!(reason, "p: more than 10000 patterns");
    }

    #[test]
    fn names_have_no_other_characters_than_letters() {
        for letter in ['\u{e9}', '\u{2b0}', '\u{e01}', '\u{4e00}', '\u{10428}'] {
            assert!(is_embeddable(&letter.to_string()), "{letter:?}");
        }
        // Categories Mn, Mc, Nl, Nd and So. All but the digit are alphabetic.
        for other in [
            '\u{345}',
            '\u{93e}',
            '\u{94c}',
            '\u{2160}',
            '\u{3007}',
            '\u{661}',
            '\u{24b6}',
            '\u{1f130}',
        ] {
            assert!(!is_embeddable(&other.to_string()), "{other:?}");
        }
        assert!(NO_LETTERS.is_sorted_by(|a, b| a < b));
    }

    #[test]
    fn bounds_the_work_of_all_patterns() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("p/a/b/c")).unwrap();
        for i in 0..100 {
            fs::write(dir.path().join(format!("p/a/b/c/{i}")), "").unwrap();
        }
        let tree = directory(dir.path());
        let mut work = Work::new();
        // Each of these has the same files.
        for pattern in ["a", "a/b", "a/*/c", "all:a"] {
            assert_eq!(
                resolve(&tree, "p", pattern, &mut Listed::default(), &mut work)
                    .unwrap()
                    .len(),
                100
            );
        }
        let used = MAX_WORK - work.left;
        assert!(used > 4 * 100 * ENTRY_WORK && used < MAX_WORK / 10_000);
        // The limit is for all of them together.
        let mut work = Work {
            left: used / 2,
            ..Work::new()
        };
        resolve(&tree, "p", "a", &mut Listed::default(), &mut work).unwrap();
        let stop = ["a/b", "a/*/c", "all:a"].iter().find_map(|pattern| {
            resolve(&tree, "p", pattern, &mut Listed::default(), &mut work).err()
        });
        let Some(Stop::Limit(reason)) = stop else {
            panic!("{stop:?}");
        };
        assert!(
            reason.ends_with(": the embed patterns take too much work"),
            "{reason}"
        );
        // Matching costs something too, not only the entries.
        let (mut short, mut long) = (Work::new(), Work::new());
        resolve(&tree, "p", "a/b/c/*", &mut Listed::default(), &mut short).unwrap();
        let pattern = format!("a/b/c/{}", "*".repeat(1000));
        resolve(&tree, "p", &pattern, &mut Listed::default(), &mut long).unwrap();
        assert!(short.left - long.left > 100 * 1000);
    }

    #[test]
    fn counts_the_paths_of_a_pattern_before_they_are_stored() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("p/a")).unwrap();
        for i in 10..30 {
            fs::write(dir.path().join(format!("p/a/{i}")), "").unwrap();
        }
        let tree = directory(dir.path());
        // `a` and the 20 files, whose paths are `a` and a name.
        for (pattern, path) in [("a", 4), ("a/*", 3)] {
            let room = 21 * ITEM + 1 + 20 * path;
            for (room, enough) in [(room, true), (room - 1, false)] {
                let mut work = Work {
                    room,
                    ..Work::new()
                };
                let found = resolve(&tree, "p", pattern, &mut Listed::default(), &mut work);
                assert_eq!(found.is_ok(), enough, "{pattern}: {found:?}");
                assert!(enough || matches!(found, Err(Stop::Limit(_))));
            }
        }
    }

    /// `cogentcore.org/core/icons` v0.5.68 has 8,068 patterns like these.
    #[test]
    fn a_pattern_for_each_file_of_a_large_directory_is_no_large_work() {
        const FILES: u64 = 2000;
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("p/svg")).unwrap();
        for i in 0..FILES {
            fs::write(dir.path().join(format!("p/svg/{i}.svg")), "").unwrap();
        }
        let tree = directory(dir.path());
        let (mut listed, mut work) = (Listed::default(), Work::new());
        for i in 0..FILES {
            let name = format!("svg/{i}.svg");
            let files = resolve(&tree, "p", &name, &mut listed, &mut work).unwrap();
            assert_eq!(files.into_iter().collect::<Vec<_>>(), [name]);
        }
        assert!(MAX_WORK - work.left < 1000 * FILES);
        // Neither a pattern for another directory nor one for no file is
        // answered from what the last one listed.
        fs::create_dir(dir.path().join("p/other")).unwrap();
        fs::write(dir.path().join("p/other/a.svg"), "").unwrap();
        let mut listed = Listed::default();
        for (pattern, found) in [
            ("svg/1.svg", true),
            ("other/a.svg", true),
            ("other/1.svg", false),
            ("svg/a.svg", false),
            ("*/a.svg", true),
            ("svg/2.svg", true),
            ("svg/\\3.svg", true),
        ] {
            let files = resolve(&tree, "p", pattern, &mut listed, &mut work);
            assert_eq!(files.is_ok(), found, "{pattern}");
        }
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
            "p/dir/go.mod/x.txt",
            "p/links/broken/x.txt",
            "p/links/file/x.txt",
            "p/links/dir/x.txt",
        ] {
            let path = dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, file).unwrap();
        }
        for (target, link) in [
            ("a.txt", "link.txt"),
            ("nothing", "links/broken/go.mod"),
            ("x.txt", "links/file/go.mod"),
            ("../../d", "links/dir/go.mod"),
        ] {
            std::os::unix::fs::symlink(target, dir.path().join("p").join(link)).unwrap();
        }
        let tree = directory(dir.path());
        let files = |pattern| {
            let files = resolve(
                &tree,
                "p",
                pattern,
                &mut Listed::default(),
                &mut Work::new(),
            )
            .ok()?;
            Some(files.into_iter().collect::<Vec<_>>().join(" "))
        };
        assert_eq!(files("a.txt").unwrap(), "a.txt");
        assert_eq!(files("d").unwrap(), "d/b.txt");
        assert_eq!(files("all:d").unwrap(), "d/.hidden d/_e/c.txt d/b.txt");
        assert_eq!(files("d/_*").unwrap(), "d/_e/c.txt");
        assert_eq!(files("d/.hidden").unwrap(), "d/.hidden");
        assert_eq!(files("links").unwrap(), "links/broken/x.txt");
        assert_eq!(files("links/broken").unwrap(), "links/broken/x.txt");
        for bad in [
            "dir",
            "links/file",
            "links/dir",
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
