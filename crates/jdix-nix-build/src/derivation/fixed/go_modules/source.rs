//! What a Go source file says before its declarations: the packages it
//! imports, its build constraint and the files it embeds.
//!
//! `go mod vendor` takes a file for every system, so a build constraint only
//! matters if no choice of tags meets it. See
//! <https://pkg.go.dev/cmd/go#hdr-Build_constraints> and
//! <https://pkg.go.dev/embed>.

/// Why the start of a file cannot be read: it has a NUL byte.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Binary;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Header {
    pub(super) package: String,
    pub(super) imports: Vec<String>,
}

/// The text of a file without its byte order mark.
fn text(contents: &[u8]) -> &[u8] {
    contents.strip_prefix(b"\xef\xbb\xbf").unwrap_or(contents)
}

/// Read a file's package clause and imports. After a syntax error, what came
/// before it counts.
pub(super) fn header(contents: &[u8]) -> Result<Header, Binary> {
    let mut reader = Reader {
        rest: text(contents),
    };
    let mut header = Header::default();
    let end = match reader.header(&mut header) {
        Ok(()) => contents.len() - reader.rest.len(),
        // Go reads on to the end of the file.
        Err(Syntax) => contents.len(),
    };
    if contents[..end].contains(&0) {
        return Err(Binary);
    }
    Ok(header)
}

struct Syntax;

struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn header(&mut self, header: &mut Header) -> Result<(), Syntax> {
        self.keyword(b"package")?;
        header.package = String::from_utf8_lossy(self.identifier()?).into_owned();
        while self.peek()? == Some(b'i') {
            self.keyword(b"import")?;
            if self.peek()? != Some(b'(') {
                self.import(&mut header.imports)?;
                continue;
            }
            self.rest = &self.rest[1..];
            while self.peek()? != Some(b')') {
                self.import(&mut header.imports)?;
            }
            self.rest = &self.rest[1..];
        }
        Ok(())
    }

    /// Skip space and comments, and look at what follows.
    fn peek(&mut self) -> Result<Option<u8>, Syntax> {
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

    fn keyword(&mut self, word: &[u8]) -> Result<(), Syntax> {
        self.peek()?;
        self.rest = self.rest.strip_prefix(word).ok_or(Syntax)?;
        if self.rest.first().is_some_and(|b| in_identifier(*b)) {
            return Err(Syntax);
        }
        Ok(())
    }

    fn identifier(&mut self) -> Result<&'a [u8], Syntax> {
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

    fn import(&mut self, imports: &mut Vec<String>) -> Result<(), Syntax> {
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
        imports.extend(std::str::from_utf8(word).ok().and_then(unquote));
        Ok(())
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
pub(super) fn unquote(literal: &str) -> Option<String> {
    if let Some(raw) = literal.strip_prefix('`') {
        let raw = raw.strip_suffix('`')?;
        return (!raw.contains('`')).then(|| raw.replace('\r', ""));
    }
    let mut rest = literal.strip_prefix('"')?.strip_suffix('"')?;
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
    String::from_utf8(value).ok()
}

/// Whether some choice of tags builds the file. `go` is the minor version of
/// Go 1: `//go:build` lines count since Go 1.17, see
/// <https://go.dev/doc/go1.17#build-lines>.
pub(super) fn can_build(contents: &[u8], go: Option<u32>) -> bool {
    let (mut build, plus) = constraints(text(contents));
    if go.is_some_and(|minor| minor < 17) {
        build.clear();
    }
    match build.as_slice() {
        [] => plus.iter().all(|line| can_meet_plus(line)),
        [line] => Expression::parse(line).is_some_and(|value| value.met),
        _ => false,
    }
}

/// Whether a file has only `//go:build` lines. Go 1.16 vendors no dependency
/// with such a file.
pub(super) fn only_go_build(contents: &[u8]) -> bool {
    let (build, plus) = constraints(text(contents));
    !build.is_empty() && plus.is_empty()
}

/// The `//go:build` lines of a file, and its `// +build` lines, without what
/// introduces them.
fn constraints(text: &[u8]) -> (Vec<String>, Vec<String>) {
    // What follows a word that ends the line or has a space after it.
    fn after(line: &str, word: &str) -> Option<String> {
        let rest = line.strip_prefix(word)?;
        (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim().to_owned())
    }
    let (mut build, mut plus, mut pending) = (Vec::new(), Vec::new(), Vec::new());
    // `// +build` lines count only before a blank line, before other text.
    let mut others = false;
    let mut comment = false;
    for line in text.split(|b| *b == b'\n') {
        let line = String::from_utf8_lossy(line);
        let mut line = line.trim();
        if line.is_empty() {
            if !others {
                plus.append(&mut pending);
            }
            continue;
        }
        if let Some(line) = line.strip_prefix("//") {
            if !others {
                pending.extend(after(line.trim(), "+build"));
            }
        } else {
            others = true;
        }
        if !comment {
            build.extend(after(line, "//go:build"));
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
                return (build, plus);
            }
        }
    }
    (build, plus)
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

/// The patterns of a file's `//go:embed` lines.
pub(super) fn embeds(contents: &[u8]) -> Vec<String> {
    const DIRECTIVE: &[u8] = b"//go:embed";
    let mut rest = text(contents);
    let mut patterns = Vec::new();
    // Whether only spaces came before on this line.
    let mut start = false;
    while let [b, after @ ..] = rest {
        rest = match b {
            0 => break,
            b' ' | b'\t' => after,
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
                    let arguments = std::str::from_utf8(arguments).ok();
                    patterns.extend(arguments.and_then(embed_arguments).unwrap_or_default());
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
    patterns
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

/// Patterns with space between them, which can be strings.
fn embed_arguments(line: &str) -> Option<Vec<String>> {
    let mut patterns = Vec::new();
    let mut rest = line.trim_start();
    while let Some(first) = rest.chars().next() {
        let end = if matches!(first, '"' | '`') {
            string_end(rest.as_bytes())?
        } else {
            rest.find(char::is_whitespace).unwrap_or(rest.len())
        };
        let (word, after) = rest.split_at(end);
        patterns.push(if matches!(first, '"' | '`') {
            unquote(word)?
        } else {
            word.to_owned()
        });
        if !after.is_empty() && !after.starts_with(char::is_whitespace) {
            return None;
        }
        rest = after.trim_start();
    }
    Some(patterns)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn imports(text: &str) -> Vec<String> {
        header(text.as_bytes()).unwrap().imports
    }

    #[test]
    fn reads_the_imports() {
        let read = header(
            b"\xef\xbb\xbf// Package a.\n/* and\nmore */ package a; import \"fmt\"\n\
              import . `example.org/raw`\nimport (\n\t_ \"example.org/one\" // why\n\
              \tnam\xc3\xa9 \"example.org/\\x74wo\"; \"C\"\n)\nfunc main() { \"example.org/no\" }\n\0",
        )
        .unwrap();
        assert_eq!(read.package, "a");
        assert_eq!(
            read.imports,
            [
                "fmt",
                "example.org/raw",
                "example.org/one",
                "example.org/two",
                "C"
            ]
        );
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
        assert_eq!(header(b"package a\nimport two\n\0"), Err(Binary));
        assert_eq!(header(b"package \0a"), Err(Binary));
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
        assert_eq!(embeds(b"x\n//go:embed a\n\0\n//go:embed b\n"), ["a"]);
    }
}
