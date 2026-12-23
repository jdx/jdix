//! What a Go source file says before its declarations: the packages it
//! imports, its build constraint and the files it embeds.
//!
//! `go mod vendor` takes a file for every system, so a build constraint only
//! matters if no choice of tags meets it. See
//! <https://pkg.go.dev/cmd/go#hdr-Build_constraints> and
//! <https://pkg.go.dev/embed>.

use super::Stop;
use std::borrow::Cow;

/// Why the start of a file cannot be read: it has a NUL byte.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Binary;

/// The text of a file without its byte order mark.
fn text(contents: &[u8]) -> &[u8] {
    contents.strip_prefix(b"\xef\xbb\xbf").unwrap_or(contents)
}

/// Read a file's package clause and imports, and return the package's name.
/// After a syntax error, what came before it counts. A file can have millions of
/// imports, so `import` gets one after the other and can stop it. It also gets
/// those of a file that turns out to be binary.
pub(super) fn header(
    contents: &[u8],
    mut import: impl FnMut(&str) -> Result<(), Stop>,
) -> Result<Result<&[u8], Binary>, Stop> {
    let mut reader = Reader {
        rest: text(contents),
        package: b"",
    };
    let end = match reader.header(&mut import) {
        Ok(()) => contents.len() - reader.rest.len(),
        // Go reads on to the end of the file.
        Err(End::Syntax) => contents.len(),
        Err(End::Stop(stop)) => return Err(stop),
    };
    if contents[..end].contains(&0) {
        return Ok(Err(Binary));
    }
    Ok(Ok(reader.package))
}

/// Why the rest of a file is not read.
enum End {
    Syntax,
    Stop(Stop),
}

use End::Syntax;

struct Reader<'a> {
    rest: &'a [u8],
    package: &'a [u8],
}

type Import<'a> = &'a mut dyn FnMut(&str) -> Result<(), Stop>;

impl<'a> Reader<'a> {
    fn header(&mut self, import: Import<'_>) -> Result<(), End> {
        self.keyword(b"package")?;
        self.package = self.identifier()?;
        while self.peek()? == Some(b'i') {
            self.keyword(b"import")?;
            if self.peek()? != Some(b'(') {
                self.import(import)?;
                continue;
            }
            self.rest = &self.rest[1..];
            while self.peek()? != Some(b')') {
                self.import(import)?;
            }
            self.rest = &self.rest[1..];
        }
        Ok(())
    }

    /// Skip space and comments, and look at what follows.
    fn peek(&mut self) -> Result<Option<u8>, End> {
        loop {
            match self.rest {
                [b' ' | b'\x0c' | b'\t' | b'\r' | b'\n' | b';', rest @ ..] => self.rest = rest,
                [b'/', b'/', rest @ ..] => {
                    let end = rest.iter().position(|b| *b == b'\n');
                    self.rest = &rest[end.unwrap_or(rest.len())..];
                }
                [b'/', b'*', rest @ ..] => {
                    self.rest = &rest[find(rest, b"*/").ok_or(Syntax)? + 2..];
                }
                [b'/', ..] => return Err(Syntax),
                rest => return Ok(rest.first().copied()),
            }
        }
    }

    fn keyword(&mut self, word: &[u8]) -> Result<(), End> {
        self.peek()?;
        self.rest = self.rest.strip_prefix(word).ok_or(Syntax)?;
        if self.rest.first().is_some_and(|b| in_identifier(*b)) {
            return Err(Syntax);
        }
        Ok(())
    }

    fn identifier(&mut self) -> Result<&'a [u8], End> {
        self.peek()?;
        let end = self.rest.iter().position(|b| !in_identifier(*b));
        let (word, rest) = self.rest.split_at(end.unwrap_or(self.rest.len()));
        self.rest = rest;
        if word.is_empty() {
            Err(Syntax)
        } else {
            Ok(word)
        }
    }

    fn import(&mut self, import: Import<'_>) -> Result<(), End> {
        match self.peek()? {
            Some(b'.') => self.rest = &self.rest[1..],
            Some(b) if in_identifier(b) => {
                self.identifier()?;
            }
            _ => {}
        }
        self.peek()?;
        let end = string_end(self.rest).ok_or(Syntax)?;
        let (word, rest) = self.rest.split_at(end);
        self.rest = rest;
        // Go passes over a path that is no valid string.
        match std::str::from_utf8(word).ok().and_then(unquote) {
            Some(path) => import(&path).map_err(End::Stop),
            None => Ok(()),
        }
    }
}

fn in_identifier(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

fn find(text: &[u8], what: &[u8]) -> Option<usize> {
    text.windows(what.len()).position(|part| part == what)
}

/// Where the string at the start of `text` ends.
fn string_end(text: &[u8]) -> Option<usize> {
    match text.first()? {
        b'`' => Some(find(&text[1..], b"`")? + 2),
        b'"' => {
            let mut at = 1;
            loop {
                match text.get(at)? {
                    b'"' => return Some(at + 1),
                    b'\n' => return None,
                    b'\\' => at += 2,
                    _ => at += 1,
                }
            }
        }
        _ => None,
    }
}

/// The value of a Go string literal, or `None` if it is invalid or not UTF-8.
pub(super) fn unquote(literal: &str) -> Option<Cow<'_, str>> {
    if let Some(raw) = literal.strip_prefix('`') {
        let raw = raw.strip_suffix('`')?;
        return match raw.contains(['`', '\r']) {
            false => Some(raw.into()),
            true => (!raw.contains('`')).then(|| raw.replace('\r', "").into()),
        };
    }
    let mut rest = literal.strip_prefix('"')?.strip_suffix('"')?;
    if !rest.contains(['\\', '"', '\n']) {
        return Some(rest.into());
    }
    let mut value = Vec::with_capacity(rest.len());
    let push = |value: &mut Vec<u8>, c: char| {
        value.extend(c.encode_utf8(&mut [0; 4]).as_bytes());
    };
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        if matches!(c, '"' | '\n') {
            return None;
        }
        if c != '\\' {
            push(&mut value, c);
            continue;
        }
        let kind = rest.chars().next()?;
        if let Some(at) = "abtnvfr".find(kind) {
            push(&mut value, char::from(b"\x07\x08\t\n\x0b\x0c\r"[at]));
            rest = &rest[1..];
            continue;
        }
        let (skip, count, radix) = match kind {
            '\\' | '"' => {
                push(&mut value, kind);
                rest = &rest[1..];
                continue;
            }
            'x' => (1, 2, 16),
            'u' => (1, 4, 16),
            'U' => (1, 8, 16),
            '0'..='7' => (0, 3, 8),
            _ => return None,
        };
        let digits = rest.get(skip..skip + count)?;
        if !digits.chars().all(|c| c.is_digit(radix)) {
            return None;
        }
        let number = u32::from_str_radix(digits, radix).ok()?;
        if matches!(kind, 'u' | 'U') {
            push(&mut value, char::from_u32(number)?);
        } else {
            value.push(u8::try_from(number).ok()?);
        }
        rest = &rest[skip + count..];
    }
    String::from_utf8(value).ok().map(Cow::Owned)
}

/// Whether some choice of tags builds the file. That depends on its `//go:build`
/// lines and its `// +build` lines, which are looked at one by one, as a file can
/// have millions. `go` is the minor version of Go 1: `//go:build` lines count
/// since Go 1.17, see <https://go.dev/doc/go1.17#build-lines>.
pub(super) fn can_build(contents: &[u8], go: Option<u32>) -> bool {
    let Constraints { build, plus } = constraints(contents);
    let build = build.filter(|_| go.is_none_or(|minor| minor >= 17));
    build.or(plus).unwrap_or(true)
}

/// Whether a file has only `//go:build` lines. Go 1.16 vendors no dependency
/// with such a file.
pub(super) fn only_go_build(contents: &[u8]) -> bool {
    let Constraints { build, plus } = constraints(contents);
    build.is_some() && plus.is_none()
}

/// Whether the lines of each kind can be met, or `None` without such lines.
struct Constraints {
    build: Option<bool>,
    plus: Option<bool>,
}

fn constraints(contents: &[u8]) -> Constraints {
    // What follows a word that ends the line or has a space after it.
    fn after<'a>(line: &'a str, word: &str) -> Option<&'a str> {
        let rest = line.strip_prefix(word)?;
        (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
    }
    // Whether the only `//go:build` line can be met, if there is one.
    let mut build = None;
    // `// +build` lines count only before a blank line, before other text.
    let (mut plus, mut pending) = (None, None);
    let both = |a: Option<bool>, b: Option<bool>| match (a, b) {
        (Some(a), Some(b)) => Some(a && b),
        (a, b) => a.or(b),
    };
    let mut others = false;
    let mut comment = false;
    'lines: for line in text(contents).split(|b| *b == b'\n') {
        let line = String::from_utf8_lossy(line);
        let mut line = line.trim();
        if line.is_empty() {
            if !others {
                plus = both(plus, pending.take());
            }
            continue;
        }
        if let Some(line) = line.strip_prefix("//") {
            if !others && let Some(line) = after(line.trim(), "+build") {
                pending = both(pending, Some(can_meet_plus(line)));
            }
        } else {
            others = true;
        }
        if !comment && let Some(line) = after(line, "//go:build") {
            // Go refuses a second one.
            build = Some(build.is_none() && Expression::parse(line).is_some_and(|all| all.met));
        }
        while !line.is_empty() {
            if comment {
                let Some((_, rest)) = line.split_once("*/") else {
                    break;
                };
                comment = false;
                line = rest.trim();
            } else if line.starts_with("//") {
                break;
            } else if let Some(rest) = line.strip_prefix("/*") {
                comment = true;
                line = rest.trim();
            } else {
                break 'lines;
            }
        }
    }
    Constraints { build, plus }
}

/// A tag can be set or not, except `ignore`, which never is.
fn tag_can_be(tag: &str, value: bool) -> bool {
    let valid = |c: char| c.is_alphanumeric() || c == '_' || c == '.';
    if tag.is_empty() || tag == "ignore" || !tag.chars().all(valid) {
        !value
    } else {
        true
    }
}

fn can_meet_plus(line: &str) -> bool {
    /// Go passes over a line with more than 100 operators.
    const MAX_TERMS: usize = 101;
    let terms = line.split_whitespace().flat_map(|clause| clause.split(','));
    if terms.take(MAX_TERMS + 1).count() > MAX_TERMS {
        return true;
    }
    line.split_whitespace().any(|clause| {
        clause.split(',').all(|term| match term.strip_prefix('!') {
            Some("") => false,
            Some(tag) if tag.starts_with('!') => false,
            Some(tag) => tag_can_be(tag, false),
            None => tag_can_be(term, true),
        })
    })
}

/// What some choice of tags can make of an expression. Go looks at each tag on
/// its own: `a && !a` can be met.
#[derive(Clone, Copy)]
struct Possible {
    met: bool,
    unmet: bool,
}

/// Parses the expression after `//go:build` and evaluates it on the way, so a
/// long chain of operators takes no memory.
struct Expression<'a> {
    rest: &'a str,
    /// How many more operands it may have.
    left: usize,
}

impl<'a> Expression<'a> {
    fn parse(line: &'a str) -> Option<Possible> {
        /// Go's own limit, which also counts what is in front of a parenthesis.
        const MAX_OPERANDS: usize = 1000;
        let mut parser = Self {
            rest: line,
            left: MAX_OPERANDS,
        };
        let value = parser.or()?;
        parser.rest.is_empty().then_some(value)
    }

    fn take(&mut self, word: &str) -> bool {
        match self.rest.strip_prefix(word) {
            Some(after) => {
                self.rest = after.trim_start_matches([' ', '\t']);
                true
            }
            None => false,
        }
    }

    fn or(&mut self) -> Option<Possible> {
        let mut value = self.and()?;
        while self.take("||") {
            let right = self.and()?;
            value.met |= right.met;
            value.unmet &= right.unmet;
        }
        Some(value)
    }

    fn and(&mut self) -> Option<Possible> {
        let mut value = self.not()?;
        while self.take("&&") {
            let right = self.not()?;
            value.met &= right.met;
            value.unmet |= right.unmet;
        }
        Some(value)
    }

    fn not(&mut self) -> Option<Possible> {
        self.left = self.left.checked_sub(1)?;
        if !self.take("!") {
            return self.atom();
        }
        // Go does not allow `!!`.
        if self.rest.starts_with('!') {
            return None;
        }
        let Possible { met, unmet } = self.atom()?;
        Some(Possible {
            met: unmet,
            unmet: met,
        })
    }

    fn atom(&mut self) -> Option<Possible> {
        if self.take("(") {
            let inner = self.or()?;
            return self.take(")").then_some(inner);
        }
        let in_tag = |c: char| c.is_alphanumeric() || c == '_' || c == '.';
        let end = self.rest.find(|c| !in_tag(c)).unwrap_or(self.rest.len());
        let tag = &self.rest[..end];
        if tag.is_empty() {
            return None;
        }
        self.take(tag);
        Some(Possible {
            met: tag_can_be(tag, true),
            unmet: tag_can_be(tag, false),
        })
    }
}

/// Give `add` the patterns of a file's `//go:embed` lines, one after the other.
pub(super) fn embeds(
    contents: &[u8],
    mut add: impl FnMut(&str) -> Result<(), Stop>,
) -> Result<(), Stop> {
    const DIRECTIVE: &[u8] = b"//go:embed";
    let mut rest = text(contents);
    // Whether only spaces came before on this line.
    let mut start = false;
    while let [b, after @ ..] = rest {
        rest = match b {
            0 => break,
            b' ' | b'\t' | b'\r' => after,
            b'\n' => {
                start = true;
                after
            }
            b'"' | b'\'' | b'`' => {
                start = false;
                let Some(end) = quoted_end(after, *b) else {
                    break;
                };
                &after[end..]
            }
            b'/' if after.starts_with(b"/") => {
                let end = rest.iter().position(|b| *b == b'\n');
                let (line, next) = rest.split_at(end.unwrap_or(rest.len()));
                if let Some(arguments) = line.strip_prefix(DIRECTIVE)
                    && start
                    && arguments.starts_with(b" ") | arguments.starts_with(b"\t")
                {
                    let arguments = std::str::from_utf8(arguments).unwrap_or_default();
                    // Nothing in a line counts if one of its patterns is invalid.
                    if embed_arguments(arguments, &mut |_| Ok(()))? {
                        embed_arguments(arguments, &mut add)?;
                    }
                }
                next
            }
            b'/' if after.starts_with(b"*") => {
                start = false;
                let Some(end) = find(&after[1..], b"*/") else {
                    break;
                };
                &after[end + 3..]
            }
            _ => {
                start = false;
                after
            }
        };
    }
    Ok(())
}

/// Where a string or a character ends, after its opening quote.
fn quoted_end(text: &[u8], quote: u8) -> Option<usize> {
    let mut at = 0;
    loop {
        match text.get(at)? {
            0 => return None,
            b if *b == quote => return Some(at + 1),
            b'\\' if quote != b'`' => at += 2,
            _ => at += 1,
        }
    }
}

/// Give `add` the patterns of a line, which have space between them and can be
/// strings. False if one is invalid.
fn embed_arguments(
    line: &str,
    add: &mut dyn FnMut(&str) -> Result<(), Stop>,
) -> Result<bool, Stop> {
    let mut rest = line.trim_start();
    while let Some(first) = rest.chars().next() {
        let quoted = matches!(first, '"' | '`');
        let end = if quoted {
            string_end(rest.as_bytes())
        } else {
            Some(rest.find(char::is_whitespace).unwrap_or(rest.len()))
        };
        let Some((word, after)) = end.map(|end| rest.split_at(end)) else {
            return Ok(false);
        };
        let word = if quoted {
            unquote(word)
        } else {
            Some(word.into())
        };
        let Some(word) =
            word.filter(|_| after.is_empty() || after.starts_with(char::is_whitespace))
        else {
            return Ok(false);
        };
        add(&word)?;
        rest = after.trim_start();
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The package's name and the imports.
    fn read(text: &[u8]) -> Result<(String, Vec<String>), Binary> {
        let mut imports = Vec::new();
        let package = header(text, |path| {
            imports.push(path.to_owned());
            Ok(())
        });
        let package = package.unwrap()?.to_vec();
        Ok((String::from_utf8(package).unwrap(), imports))
    }

    fn imports(text: &str) -> Vec<String> {
        read(text.as_bytes()).unwrap().1
    }

    #[test]
    fn reads_the_imports() {
        let (package, imports) = read(
            b"\xef\xbb\xbf// Package a.\n/* and\nmore */ package a; import \"fmt\"\n\
              import . `example.org/raw`\nimport (\n\t_ \"example.org/one\" // why\n\
              \tnam\xc3\xa9 \"example.org/\\x74wo\"; \"C\"\n)\nfunc main() { \"example.org/no\" }\n\0",
        )
        .unwrap();
        assert_eq!(package, "a");
        assert_eq!(
            imports,
            [
                "fmt",
                "example.org/raw",
                "example.org/one",
                "example.org/two",
                "C"
            ]
        );
    }

    /// Without a list of all of them.
    #[test]
    fn stops_at_the_first_import_or_pattern_that_is_refused() {
        for text in [
            "package a\nimport (\"a\"\"a\"\"a\")",
            "package a\n//go:embed a a a\n//go:embed a",
        ] {
            let mut left = 2;
            let mut add = |name: &str| {
                assert_eq!(name, "a");
                left -= 1;
                if left == 0 {
                    return Err(Stop::Limit("enough".into()));
                }
                Ok(())
            };
            let result = match text.contains("import") {
                true => header(text.as_bytes(), &mut add).map(drop),
                false => super::embeds(text.as_bytes(), &mut add),
            };
            assert!(matches!(result, Err(Stop::Limit(_))), "{result:?}");
            assert_eq!(left, 0);
        }
    }

    #[test]
    fn a_syntax_error_keeps_what_came_before() {
        assert_eq!(
            imports("package a\nimport \"one\"\nimport two\nimport \"three\""),
            ["one"]
        );
        assert_eq!(imports("not go"), [""; 0]);
        assert_eq!(imports(""), [""; 0]);
        assert_eq!(imports("package a\nimportant()"), [""; 0]);
        assert_eq!(imports("package a\nimport (\"\\q\"; \"b\")"), ["b"]);
        assert_eq!(read(b"package a\nimport two\n\0"), Err(Binary));
        assert_eq!(read(b"package \0a"), Err(Binary));
    }

    #[test]
    fn unquotes_strings() {
        assert_eq!(
            unquote(r#""a\tb\\\"\x41\101\u00e9\U0001F600""#).unwrap(),
            "a\tb\\\"AA\u{e9}\u{1f600}"
        );
        assert_eq!(unquote("`a\\n`").unwrap(), "a\\n");
        // The bytes of one character.
        assert_eq!(
            unquote(r#""d/\xc3\xa9\303\251""#).unwrap(),
            "d/\u{e9}\u{e9}"
        );
        for bad in [
            "\"a",
            "a",
            "\"\\'\"",
            "\"\\x4\"",
            "\"\\x+1\"",
            "\"\\xc3\"",
            "\"\\400\"",
            "\"\\ud800\"",
            "`a`b`",
            "\"a\"b\"",
            "\"",
        ] {
            assert_eq!(unquote(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_a_constraint_no_tags_meet_leaves_out_a_file() {
        for (text, can) in [
            ("package a", true),
            ("//go:build linux && !cgo\n\npackage a", true),
            ("//go:build a && !a\n\npackage a", true),
            ("//go:build !(a || ignore)\npackage a", true),
            ("//go:build ignore\n\npackage a", false),
            ("//go:build ignore || tools\n\npackage a", true),
            ("//go:build !ignore\n\npackage a", true),
            ("//go:build !!a\n\npackage a", false),
            ("//go:build (a\n\npackage a", false),
            ("//go:build\n\npackage a", false),
            ("//go:build a\n//go:build b\npackage a", false),
            ("//go:buildignore\npackage a", true),
            ("/*\n//go:build ignore\n*/\npackage a", true),
            ("/* c */ // d\n//go:build ignore\npackage a", false),
            ("package a\n//go:build ignore\n", true),
            ("// +build ignore\n\npackage a", false),
            ("// +build ignore\npackage a", true),
            ("//+build ignore tools\n\npackage a", true),
            (
                "// +build linux,!ignore\n// +build ignore\n\npackage a",
                false,
            ),
            ("// +build !!a !\n\npackage a", false),
            ("//go:build a\n// +build ignore\n\npackage a", true),
        ] {
            assert_eq!(can_build(text.as_bytes(), None), can, "{text}");
        }
    }

    #[test]
    fn a_long_constraint_has_the_limits_of_go() {
        let build = |expression: String| format!("//go:build {expression}\n\npackage a");
        let chain = |word: &str, operator: &str, n: usize| vec![word; n].join(operator);
        let nested = |n: usize| format!("{}a{}", "(".repeat(n), ")".repeat(n));
        for (text, can) in [
            (build(chain("a", " && ", 1000)), true),
            (build(chain("a", " && ", 1001)), false),
            (build(chain("a", "||", 1000)), true),
            (build(chain("a", "||", 1001)), false),
            (build(chain("a", " && ", 300_000)), false),
            (build(nested(999)), true),
            (build(nested(1000)), false),
            (build(nested(300_000)), false),
            // Go passes over the longer line instead.
            (build_plus(&chain("ignore", " ", 101)), false),
            (build_plus(&chain("ignore", " ", 102)), true),
            (build_plus(&chain("ignore", ",", 101)), false),
            (build_plus(&chain("ignore", ",", 102)), true),
        ] {
            let start: String = text.chars().take(40).collect();
            assert_eq!(
                can_build(text.as_bytes(), None),
                can,
                "{} {start}",
                text.len()
            );
        }
    }

    fn build_plus(line: &str) -> String {
        format!("// +build {line}\n\npackage a")
    }

    fn embeds(text: &[u8]) -> Vec<String> {
        let mut patterns = Vec::new();
        let add = |pattern: &str| {
            patterns.push(pattern.to_owned());
            Ok(())
        };
        super::embeds(text, add).unwrap();
        patterns
    }

    #[test]
    fn finds_embed_directives() {
        let text = r#"package a
import _ "embed"
//go:embed a.txt "with space" `raw`
var a string
	//go:embed	all:dir
/* c */ //go:embed no
var b = "
//go:embed no
" + '"' + `
//go:embed no
` // "
//go:embedded no
//go:embed "bad"no
//go:embed last*"#;
        assert_eq!(
            embeds(text.as_bytes()),
            ["a.txt", "with space", "raw", "all:dir", "last*"]
        );
        // Go 1.27 finds these too.
        assert_eq!(
            embeds(b"x\n\r//go:embed a\n \r\t//go:embed b\r\n"),
            ["a", "b"]
        );
        assert_eq!(embeds(b"x\n//go:embed a\n\0\n//go:embed b\n"), ["a"]);
    }
}
