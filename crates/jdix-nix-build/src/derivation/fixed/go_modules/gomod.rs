//! `go.mod` files and the versions in them.
//!
//! The syntax is that of <https://go.dev/ref/mod#go-mod-file>, and versions are
//! compared as <https://go.dev/ref/mod#versions> and
//! <https://go.dev/ref/mod#go-mod-file-go> say.

use super::Stop;
use super::budget::{Budget, STEP, check_length};
use super::source::unquote;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

/// A module at a version, or a directory if the version is empty.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Version {
    pub(super) path: String,
    pub(super) version: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Replace {
    /// For every version if its version is empty.
    pub(super) old: Version,
    pub(super) new: Version,
}

/// What a `go.mod` file says that matters for a vendor directory.
#[derive(Debug, Default)]
pub(super) struct GoMod {
    pub(super) module: Option<String>,
    pub(super) go: Option<String>,
    pub(super) require: Vec<Version>,
    pub(super) replace: Vec<Replace>,
    /// Where in `replace` the first directive for each module is.
    replaced: BTreeMap<Version, usize>,
    pub(super) exclude: BTreeSet<Version>,
    pub(super) tool: Vec<String>,
    pub(super) ignore: Vec<String>,
}

/// Whose `go.mod` file is read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Of {
    Main,
    /// Whether the versions that it requires are needed.
    Dependency(bool),
}

impl GoMod {
    /// The main module's file.
    pub(super) fn parse(text: &[u8], budget: &Budget) -> Result<Self, Stop> {
        Self::read(text, Of::Main, budget)
    }

    /// The file of a dependency, of which only `module`, `go` and, if `require`
    /// is set, what it requires matter. A newer Go may have written lines that
    /// nobody here knows.
    pub(super) fn parse_dependency(
        text: &[u8],
        require: bool,
        budget: &Budget,
    ) -> Result<Self, Stop> {
        Self::read(text, Of::Dependency(require), budget)
    }

    fn read(text: &[u8], of: Of, budget: &Budget) -> Result<Self, Stop> {
        let text = std::str::from_utf8(text).map_err(|_| "is not UTF-8".to_owned())?;
        let mut file = Self::default();
        let mut block: Option<&str> = None;
        for (index, line) in text.lines().enumerate() {
            budget.step(STEP + line.len() as u64)?;
            let mut add = || -> Result<(), Stop> {
                match (block, tokens(line)?.as_slice()) {
                    (_, []) => {}
                    (Some(_), [")"]) => block = None,
                    (Some(verb), words) => file.add(verb, words, of, budget)?,
                    (None, [_, "(", ")"]) => {}
                    (None, [verb, "("]) => block = Some(*verb),
                    (None, [verb, words @ ..]) => file.add(verb, words, of, budget)?,
                }
                Ok(())
            };
            add().map_err(|stop| stop.in_file(format_args!("line {}:", index + 1)))?;
        }
        match block {
            Some(verb) => Err(format!("the {verb} block has no end").into()),
            None => Ok(file),
        }
    }

    fn add(&mut self, verb: &str, words: &[&str], of: Of, budget: &Budget) -> Result<(), Stop> {
        let bad = || Stop::from(format!("unsupported {verb} directive"));
        let main = of == Of::Main;
        match (verb, words) {
            ("module", &[path]) if self.module.is_none() => {
                let path = string(path)?;
                budget.keep(1, path.len())?;
                self.module = Some(path);
            }
            ("go", &[version]) if self.go.is_none() => {
                check_length(version)?;
                budget.keep(1, version.len())?;
                let version = if is_go_version(version) {
                    Some(version)
                } else if main {
                    None
                } else {
                    lax_go_version(version)
                };
                self.go = Some(version.ok_or_else(bad)?.to_owned());
            }
            ("require", &[path, version]) => {
                let module = module(path, version)?;
                if of != Of::Dependency(false) {
                    budget.keep_version(&module, 1)?;
                    self.require.push(module);
                }
            }
            ("module" | "go" | "require", _) => return Err(bad()),
            _ if !main => {}
            ("exclude", &[path, version]) => {
                let module = module(path, version)?;
                budget.keep_version(&module, 1)?;
                self.exclude.insert(module);
            }
            ("replace", words) => {
                let at = words.iter().position(|word| *word == "=>");
                let (old, new) = words.split_at(at.ok_or_else(bad)?);
                let old = match *old {
                    [path] => directory(path)?,
                    [path, version] => module(path, version)?,
                    _ => return Err(bad()),
                };
                let new = match new[1..] {
                    [path] => directory(path)?,
                    [path, version] => module(path, version)?,
                    _ => return Err(bad()),
                };
                if new.version.is_empty() && !is_directory(&new.path) {
                    return Err(format!("the replacement {} has no version", new.path).into());
                }
                if !new.version.is_empty() && is_directory(&new.path) {
                    return Err(format!("the directory {} has a version", new.path).into());
                }
                budget.keep_version(&old, 2)?;
                budget.keep_version(&new, 1)?;
                match self.replaced.get(&old) {
                    Some(known) if self.replace[*known].new != new => {
                        return Err(format!("another replacement of {}", old.path).into());
                    }
                    Some(_) => {}
                    None => _ = self.replaced.insert(old.clone(), self.replace.len()),
                }
                self.replace.push(Replace { old, new });
            }
            ("tool" | "ignore", &[path]) => {
                let path = string(path)?;
                budget.keep(1, path.len())?;
                let list = if verb == "tool" {
                    &mut self.tool
                } else {
                    &mut self.ignore
                };
                list.push(path);
            }
            ("exclude" | "tool" | "ignore", _) => return Err(bad()),
            ("retract" | "toolchain" | "godebug", _) => {}
            _ => return Err(format!("unknown directive {verb:?}").into()),
        }
        Ok(())
    }

    /// What `replace` directives put in the place of `module`.
    pub(super) fn replacement(&self, module: &Version) -> Option<&Version> {
        let any = || Version {
            path: module.path.clone(),
            version: String::new(),
        };
        let known = self.replaced.get(module);
        let known = known.or_else(|| self.replaced.get(&any()))?;
        Some(&self.replace[*known].new)
    }

    /// Whether the main module's `go` directive is for at least Go 1.`minor`.
    /// Go takes 1.16 if there is none.
    pub(super) fn at_least(&self, minor: u32) -> bool {
        let version = self.go.as_deref().unwrap_or("1.16");
        let mut parts = version.splitn(3, '.');
        let mut number = || {
            let part = parts.next().unwrap_or_default();
            let digits = part.find(|c: char| !c.is_ascii_digit());
            let (number, rest) = part.split_at(digits.unwrap_or(part.len()));
            (number.parse().unwrap_or(u32::MAX), rest.to_owned())
        };
        let (major, _) = number();
        let (found, prerelease) = number();
        // Since Go 1.21 the language version 1.N is before its prereleases.
        let before = !prerelease.is_empty() && minor < 21;
        major > 1 || found > minor || (found == minor && !before)
    }
}

/// Whether a replacement is a path in the file system, not a module.
fn is_directory(path: &str) -> bool {
    path == "." || path == ".." || ["./", "../", "/"].iter().any(|dots| path.starts_with(dots))
}

fn string(word: &str) -> Result<String, Stop> {
    let word = if word.starts_with(['"', '`']) {
        unquote(word).ok_or_else(|| format!("invalid string {word}"))?
    } else {
        word.into()
    };
    check_length(&word)?;
    Ok(word.into_owned())
}

fn directory(path: &str) -> Result<Version, Stop> {
    Ok(Version {
        path: string(path)?,
        version: String::new(),
    })
}

fn module(path: &str, version: &str) -> Result<Version, Stop> {
    let version = string(version)?;
    Ok(Version {
        path: string(path)?,
        version: canonical(&version).ok_or_else(|| format!("invalid version {version:?}"))?,
    })
}

/// The words of a line without its comment. Of a line with more words than any
/// directive that matters can have, only the first.
fn tokens(line: &str) -> Result<Vec<&str>, String> {
    const PUNCTUATION: [char; 7] = ['(', ')', '[', ']', '{', '}', ','];
    // `replace old v1 => new v2` has 6.
    const MAX_WORDS: usize = 8;
    let mut tokens = Vec::new();
    let mut rest = line.trim();
    while !rest.is_empty() && !rest.starts_with("//") {
        let end = match rest.chars().next() {
            Some(c) if PUNCTUATION.contains(&c) => 1,
            Some('`') => rest[1..].find('`').ok_or("a string has no end")? + 2,
            Some('"') => {
                let mut escaped = false;
                let end = rest[1..].find(|c| {
                    let end = c == '"' && !escaped;
                    escaped = c == '\\' && !escaped;
                    end
                });
                end.ok_or("a string has no end")? + 2
            }
            _ => {
                let end = rest.find(|c: char| c.is_whitespace() || PUNCTUATION.contains(&c));
                let end = end.unwrap_or(rest.len());
                rest[..end].find("//").unwrap_or(end)
            }
        };
        if tokens.len() < MAX_WORDS {
            tokens.push(&rest[..end]);
        }
        rest = rest[end..].trim_start();
    }
    Ok(tokens)
}

/// `1.21`, `1.21.0` or `1.21rc1`.
fn is_go_version(version: &str) -> bool {
    let number = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && (part == "0" || !part.starts_with('0'))
    };
    let kind = version.find(|c: char| c.is_ascii_lowercase());
    let (numbers, kind) = version.split_at(kind.unwrap_or(version.len()));
    let parts: Vec<_> = numbers.split('.').collect();
    let digits = kind.trim_start_matches(|c: char| c.is_ascii_lowercase());
    matches!(parts.len(), 2 | 3)
        && parts.iter().all(|part| number(part))
        && parts[0] != "0"
        && (kind.is_empty() || (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())))
}

/// The version `1.N` at the start of something else, in a dependency.
fn lax_go_version(version: &str) -> Option<&str> {
    let version = version.strip_prefix('v').unwrap_or(version);
    let (major, rest) = version.split_once('.')?;
    let end = rest.find(|c: char| !c.is_ascii_digit())?;
    let version = &version[..major.len() + 1 + end];
    is_go_version(version).then_some(version)
}

/// Go's canonical form of a semantic version, which may leave out its last
/// numbers, and has no build metadata except `+incompatible`.
fn canonical(version: &str) -> Option<String> {
    let (rest, build) = match version.split_once('+') {
        Some((rest, build)) => (rest, Some(build)),
        None => (version, None),
    };
    let (core, prerelease) = match rest.split_once('-') {
        Some((core, prerelease)) => (core, Some(prerelease)),
        None => (rest, None),
    };
    let number = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && (part == "0" || !part.starts_with('0'))
    };
    let mut parts: Vec<_> = core.strip_prefix('v')?.split('.').collect();
    if parts.len() > 3 || !parts.iter().all(|part| number(part)) {
        return None;
    }
    let complete = parts.len() == 3;
    parts.resize(3, "0");
    let identifiers = |text: &str| {
        text.split('.').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    };
    let numeric = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    if prerelease.is_some_and(|text| {
        !complete || !identifiers(text) || text.split('.').any(|p| numeric(p) && !number(p))
    }) || build.is_some_and(|text| !complete || !identifiers(text))
    {
        return None;
    }
    let mut text = format!("v{}", parts.join("."));
    if let Some(prerelease) = prerelease {
        text.push('-');
        text.push_str(prerelease);
    }
    if build == Some("incompatible") {
        text.push_str("+incompatible");
    }
    Some(text)
}

/// Compare canonical versions by precedence.
pub(super) fn compare(a: &str, b: &str) -> Ordering {
    fn split(version: &str) -> (&str, Option<&str>) {
        let version = version.split('+').next().unwrap_or_default();
        match version.split_once('-') {
            Some((core, prerelease)) => (core, Some(prerelease)),
            None => (version, None),
        }
    }
    let number = |a: &str, b: &str| a.len().cmp(&b.len()).then_with(|| a.cmp(b));
    let ((a, a_pre), (b, b_pre)) = (split(a), split(b));
    let core = |text: &str| text.trim_start_matches('v').to_owned();
    let (a, b) = (core(a), core(b));
    for (a, b) in a.split('.').zip(b.split('.')) {
        let order = number(a, b);
        if order.is_ne() {
            return order;
        }
    }
    let (a, b) = match (a_pre, b_pre) {
        (None, None) => return Ordering::Equal,
        (None, Some(_)) => return Ordering::Greater,
        (Some(_), None) => return Ordering::Less,
        (Some(a), Some(b)) => (a, b),
    };
    let numeric = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    let (mut a, mut b) = (a.split('.'), b.split('.'));
    loop {
        let order = match (a.next(), b.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(a), Some(b)) => match (numeric(a), numeric(b)) {
                (true, true) => number(a, b),
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                (false, false) => a.cmp(b),
            },
        };
        if order.is_ne() {
            return order;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(stop: Stop) -> String {
        match stop {
            Stop::Reason(reason) => reason,
            other => panic!("{other:?}"),
        }
    }

    fn parse(file: &[u8]) -> Result<GoMod, String> {
        GoMod::parse(file, &Budget::new()).map_err(text)
    }

    fn parse_dependency(file: &[u8]) -> Result<GoMod, String> {
        GoMod::parse_dependency(file, true, &Budget::new()).map_err(text)
    }

    fn version(path: &str, version: &str) -> Version {
        Version {
            path: path.into(),
            version: version.into(),
        }
    }

    #[test]
    fn reads_every_form_of_a_directive() {
        let file = parse(
            br#"// A comment.
module "example.org/app" // another

go 1.21.0
toolchain go1.22.1
require example.org/one v1.2.3// indirect
require (
	`example.org/two` v0.0.0-20240102030405-abcdefabcdef

	example.org/three v2.0.0+incompatible // indirect
)
exclude ()
exclude example.org/one v1.2.4
replace (
	example.org/one => ../one
	example.org/two v0.0.0-20240102030405-abcdefabcdef => example.org/fork v1.0.0
)
retract [v1.0.0, v1.1.0]
tool example.org/one/cmd
ignore ./static
"#,
        )
        .unwrap();
        assert_eq!(file.module.as_deref(), Some("example.org/app"));
        assert_eq!(file.go.as_deref(), Some("1.21.0"));
        assert_eq!(
            file.require,
            [
                version("example.org/one", "v1.2.3"),
                version("example.org/two", "v0.0.0-20240102030405-abcdefabcdef"),
                version("example.org/three", "v2.0.0+incompatible"),
            ]
        );
        assert!(file.exclude.contains(&version("example.org/one", "v1.2.4")));
        assert_eq!(file.tool, ["example.org/one/cmd"]);
        assert_eq!(file.ignore, ["./static"]);
        assert_eq!(
            file.replacement(&file.require[0]),
            Some(&version("../one", ""))
        );
        assert_eq!(
            file.replacement(&file.require[1]),
            Some(&version("example.org/fork", "v1.0.0"))
        );
        assert_eq!(
            file.replacement(&version("example.org/two", "v1.0.0")),
            None
        );
    }

    #[test]
    fn only_a_dependency_may_have_unknown_lines() {
        let text = b"module example.org/a\nfuture (\n\tx y z\n)\ngo 1.18.x\n";
        assert!(parse(text).unwrap_err().contains("line 3"));
        let file = parse_dependency(text).unwrap();
        assert_eq!(file.go.as_deref(), Some("1.18"));
        for text in [
            "require example.org/a master",
            "require example.org/a",
            "replace example.org/a => example.org/b",
            "replace example.org/a => ../b v1.0.0",
            "replace example.org/a => ../b\nreplace example.org/a => ../c",
            "go 1.18.x",
            "go 1.18\ngo 1.19",
            "require (",
            "module \"example.org",
        ] {
            assert!(parse(text.as_bytes()).is_err(), "{text}");
        }
    }

    #[test]
    fn finds_the_replacement_of_a_version_first() {
        let repeated = "replace example.org/a => ../any\n";
        let text = format!(
            "{repeated}replace example.org/a v1.0.0 => ../one\n\
             replace example.org/b v1.0.0 => ../b\n{repeated}"
        );
        let file = parse(text.as_bytes()).unwrap();
        for (path, number, new) in [
            ("example.org/a", "v1.0.0", Some("../one")),
            ("example.org/a", "v1.1.0", Some("../any")),
            ("example.org/a", "", Some("../any")),
            ("example.org/b", "v1.0.0", Some("../b")),
            ("example.org/b", "v1.1.0", None),
            ("example.org", "v1.0.0", None),
        ] {
            let found = file.replacement(&version(path, number));
            assert_eq!(found, new.map(|new| version(new, "")).as_ref());
        }
        // A repeated directive stays in the list.
        assert_eq!(file.replace.len(), 4);
        assert_eq!(file.replace[3], file.replace[0]);

        let text = format!("{text}replace example.org/a v1.0.0 => ../two\n");
        let err = parse(text.as_bytes()).unwrap_err();
        assert_eq!(err, "line 5: another replacement of example.org/a");
    }

    #[test]
    fn orders_versions() {
        let versions = [
            "v0.0.0-20190101000000-aaaaaaaaaaaa",
            "v0.0.0-20200101000000-000000000000",
            "v0.0.0",
            "v0.9.0",
            "v0.10.0-2",
            "v0.10.0-10",
            "v0.10.0-rc",
            "v0.10.0-rc.1",
            "v0.10.0",
            "v2.0.0+incompatible",
        ];
        for (i, a) in versions.iter().enumerate() {
            for (j, b) in versions.iter().enumerate() {
                assert_eq!(compare(a, b), i.cmp(&j), "{a} {b}");
            }
        }
        assert_eq!(canonical("v1.2").as_deref(), Some("v1.2.0"));
        assert_eq!(canonical("v1.2.3+meta").as_deref(), Some("v1.2.3"));
        for bad in [
            "1.2.3",
            "v1.02.3",
            "v1.2-rc",
            "v1.2.3.4",
            "v1.2.3-01",
            "v1.2.3-",
        ] {
            assert_eq!(canonical(bad), None, "{bad}");
        }
    }

    #[test]
    fn compares_go_directives() {
        let at_least = |go: Option<&str>, minor| {
            let file = GoMod {
                go: go.map(str::to_owned),
                ..GoMod::default()
            };
            file.at_least(minor)
        };
        assert!(!at_least(None, 17) && at_least(None, 14));
        assert!(at_least(Some("1.17"), 17) && !at_least(Some("1.17rc1"), 17));
        assert!(at_least(Some("1.22rc1"), 22) && at_least(Some("1.22.3"), 22));
        assert!(!at_least(Some("1.9"), 14) && at_least(Some("2.0"), 22));
    }
}
