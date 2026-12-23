//! The part of YAML that package managers write in lockfiles: block mappings and
//! sequences, one-line flow collections and one-line scalars. Anything else, such
//! as anchors, tags, merge keys, several documents or scalars that span lines, is
//! an error and never read as something it is not.

use std::collections::BTreeMap;

/// Deepest nesting of collections.
const MAX_DEPTH: usize = 32;

/// Most line ends and commas in a document. Each value but the first of its
/// collection follows one, so this bounds the memory that a document takes.
/// Lockfiles of large projects have one in every 33 bytes, which is half of this
/// in the largest file that is read.
const MAX_VALUES: usize = 1 << 20;

/// Most opening brackets and braces in a document. The first value of a flow
/// collection follows one, and a collection takes more memory than a scalar. The
/// densest lockfile of a large project would have half of this in the largest file
/// that is read.
const MAX_FLOWS: usize = 1 << 18;
/// The error for a document with more of them. It may be valid all the same.
pub(super) const TOO_MANY_FLOWS: &str = "has too many flow collections";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Yaml {
    /// A scalar as written, without its quotes. Null, booleans and numbers are
    /// not told apart from strings.
    Text(String),
    /// A block scalar, which no lockfile reader here needs the value of.
    Block,
    List(Vec<Yaml>),
    Map(BTreeMap<String, Yaml>),
}

impl Yaml {
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let values = text.bytes().filter(|byte| matches!(byte, b'\n' | b','));
        if values.count() > MAX_VALUES {
            return Err("too many values".into());
        }
        let flows = text.bytes().filter(|byte| matches!(byte, b'{' | b'['));
        if flows.count() > MAX_FLOWS {
            return Err(TOO_MANY_FLOWS.into());
        }
        let mut lines = Vec::new();
        for (number, line) in text.lines().enumerate() {
            let content = line.trim_start_matches(' ');
            lines.push(Line {
                number: number + 1,
                indent: line.len() - content.len(),
                content: content.trim_end_matches([' ', '\r']),
            });
        }
        let mut parser = Parser { lines, next: 0 };
        let value = match parser.peek() {
            None => Self::Map(BTreeMap::new()),
            Some(line) => parser.block(line.indent, 0)?,
        };
        match parser.peek() {
            None => Ok(value),
            Some(line) => Err(line.error("unexpected indentation")),
        }
    }

    /// A mapping's value, or nothing if the key is missing.
    pub(super) fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Map(fields) => fields.get(key),
            _ => None,
        }
    }

    pub(super) fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }

    pub(super) fn map(&self) -> Option<&BTreeMap<String, Self>> {
        match self {
            Self::Map(fields) => Some(fields),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
struct Line<'a> {
    number: usize,
    indent: usize,
    content: &'a str,
}

impl Line<'_> {
    fn error(&self, reason: &str) -> String {
        format!("line {}: {reason}", self.number)
    }

    fn is_blank(&self) -> bool {
        self.content.is_empty() || self.content.starts_with('#')
    }

    /// Whether the line is an item of a sequence.
    fn is_item(&self) -> bool {
        self.content == "-" || self.content.starts_with("- ")
    }
}

struct Parser<'a> {
    lines: Vec<Line<'a>>,
    next: usize,
}

impl<'a> Parser<'a> {
    /// The next line that is neither blank nor a comment.
    fn peek(&mut self) -> Option<Line<'a>> {
        while self.lines.get(self.next)?.is_blank() {
            self.next += 1;
        }
        self.lines.get(self.next).copied()
    }

    /// The collection whose first line is the next one, indented by `indent`.
    fn block(&mut self, indent: usize, depth: usize) -> Result<Yaml, String> {
        match self.peek() {
            Some(line) if depth > MAX_DEPTH => Err(line.error("nested too deeply")),
            Some(line) if line.is_item() => self.list(indent, depth),
            _ => self.map(indent, depth),
        }
    }

    fn list(&mut self, indent: usize, depth: usize) -> Result<Yaml, String> {
        let mut items = Vec::new();
        while let Some(line) = self.peek() {
            if line.indent != indent || !line.is_item() {
                break;
            }
            let rest = line.content[1..].trim_start_matches(' ');
            if rest.is_empty() || rest.starts_with('#') || rest == "-" || rest.starts_with("- ") {
                return Err(line.error("unsupported sequence item"));
            }
            items.push(self.inline(line, rest, depth)?);
        }
        Ok(Yaml::List(items))
    }

    fn map(&mut self, indent: usize, depth: usize) -> Result<Yaml, String> {
        let mut fields = BTreeMap::new();
        while let Some(line) = self.peek() {
            if line.indent != indent || line.is_item() {
                break;
            }
            if let Some(key) = line.content.strip_prefix("? ") {
                self.next += 1;
                let (key, value) = self.long_field(line, key, depth)?;
                insert(&mut fields, key, value).map_err(|e| line.error(e))?;
                continue;
            }
            let (key, rest) = split_key(line.content)
                .map_err(|e| line.error(&e))?
                .ok_or_else(|| line.error("expected a mapping key"))?;
            self.next += 1;
            let value = if rest.is_empty() || rest.starts_with('#') {
                match self.peek() {
                    Some(next) if next.indent > indent => self.block(next.indent, depth + 1)?,
                    // A sequence may have the indentation of its key.
                    Some(next) if next.indent == indent && next.is_item() => {
                        self.list(indent, depth + 1)?
                    }
                    _ => Yaml::Text(String::new()),
                }
            } else {
                self.value(line, rest, depth)?
            };
            insert(&mut fields, key, value).map_err(|e| line.error(e))?;
        }
        Ok(Yaml::Map(fields))
    }

    /// The field whose `key` is on `line`, which has been consumed, and whose
    /// value starts on the next one. pnpm writes keys over 1,024 characters so.
    fn long_field(
        &mut self,
        line: Line<'a>,
        key: &str,
        depth: usize,
    ) -> Result<(String, Yaml), String> {
        let (key, rest) = match key.starts_with(['"', '\'']) {
            true => quoted(key),
            false => plain(key).map(|key| (key, "")),
        }
        .map_err(|e| line.error(&e))?;
        if !is_end(rest) {
            return Err(line.error("unexpected text after a key"));
        }
        let next = self
            .peek()
            .filter(|next| next.indent == line.indent && next.content.starts_with(": "))
            .ok_or_else(|| line.error("expected a value for a key"))?;
        let value = next.content[1..].trim_start_matches(' ');
        if value.is_empty() || value.starts_with('#') || value == "-" || value.starts_with("- ") {
            return Err(next.error("unsupported value of a key"));
        }
        Ok((key, self.inline(next, value, depth)?))
    }

    /// The value that starts at `rest` on `line`, which comes next. It can be a
    /// mapping that goes on in the lines below.
    fn inline(&mut self, line: Line<'a>, rest: &'a str, depth: usize) -> Result<Yaml, String> {
        if split_key(rest).map_err(|e| line.error(&e))?.is_some() {
            let indent = line.indent + line.content.len() - rest.len();
            self.lines[self.next] = Line {
                indent,
                content: rest,
                ..line
            };
            return self.block(indent, depth + 1);
        }
        self.next += 1;
        self.value(line, rest, depth)
    }

    /// The value written at the end of `line`, which has been consumed.
    fn value(&mut self, line: Line<'a>, text: &str, depth: usize) -> Result<Yaml, String> {
        if text.starts_with(['|', '>']) {
            while let Some(next) = self.lines.get(self.next)
                && (next.content.is_empty() || next.indent > line.indent)
            {
                self.next += 1;
            }
            return Ok(Yaml::Block);
        }
        let mut flow = Flow { rest: text, depth };
        let value = flow.value(false).map_err(|e| line.error(&e))?;
        if !is_end(flow.rest) {
            return Err(line.error("unexpected text after a value"));
        }
        Ok(value)
    }
}

/// Add a field to a mapping. A merge key, whose value is a mapping that adds its
/// own fields, is refused. In quotes it would be an ordinary key, but no lockfile
/// has one.
fn insert(
    fields: &mut BTreeMap<String, Yaml>,
    key: String,
    value: Yaml,
) -> Result<(), &'static str> {
    if key == "<<" {
        return Err("unsupported merge key");
    }
    match fields.insert(key, value) {
        Some(_) => Err("duplicate key"),
        None => Ok(()),
    }
}

/// Whether only blank space or a comment is left of a line.
fn is_end(rest: &str) -> bool {
    let text = rest.trim_start_matches(' ');
    text.is_empty() || (text.len() < rest.len() && text.starts_with('#'))
}

/// Split `key: value`. Nothing if the text is a lone value.
fn split_key(text: &str) -> Result<Option<(String, &str)>, String> {
    let (key, rest) = if text.starts_with(['"', '\'']) {
        quoted(text)?
    } else if text.starts_with(['{', '[', '|', '>']) {
        return Ok(None);
    } else {
        let end = text
            .match_indices(':')
            .map(|(at, _)| at)
            .find(|at| matches!(text.as_bytes().get(at + 1), None | Some(b' ')));
        match end {
            Some(end) => (plain(&text[..end])?, &text[end..]),
            None => return Ok(None),
        }
    };
    Ok(rest
        .strip_prefix(':')
        .filter(|rest| rest.is_empty() || rest.starts_with(' '))
        .map(|rest| (key, rest.trim_start_matches(' '))))
}

/// Check a scalar without quotes.
fn plain(text: &str) -> Result<String, String> {
    let text = text.trim_end_matches(' ');
    let reserved = |c: char| "&*!%@`\"'{}[]|>#,".contains(c);
    if text.is_empty()
        || text.starts_with(reserved)
        || text == "-"
        || text == "?"
        || text.starts_with("- ")
        || text.starts_with("? ")
        || text.starts_with("---")
        || text.starts_with("...")
        || text.contains(" #")
        || text.contains(": ")
        || text.ends_with(':')
        || text.contains(char::is_control)
    {
        return Err(format!("unsupported scalar {text:?}"));
    }
    Ok(text.to_owned())
}

/// Read a quoted scalar and return the text after it.
fn quoted(text: &str) -> Result<(String, &str), String> {
    let unterminated = || "unterminated string".to_owned();
    let mut chars = text.char_indices();
    let quote = chars.next().ok_or_else(unterminated)?.1;
    let mut value = String::new();
    while let Some((at, c)) = chars.next() {
        if c == quote {
            let rest = &text[at + 1..];
            if quote == '\'' && rest.starts_with('\'') {
                chars.next();
                value.push('\'');
                continue;
            }
            return Ok((value, rest));
        }
        if c == '\\' && quote == '"' {
            value.push(match chars.next().ok_or_else(unterminated)?.1 {
                c @ ('"' | '\\' | '/') => c,
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                _ => return Err("unsupported escape in a string".into()),
            });
        } else if c.is_control() {
            return Err("control character in a string".into());
        } else {
            value.push(c);
        }
    }
    Err(unterminated())
}

/// The values of one line.
struct Flow<'a> {
    rest: &'a str,
    depth: usize,
}

impl Flow<'_> {
    fn skip_blanks(&mut self) {
        self.rest = self.rest.trim_start_matches(' ');
    }

    fn take(&mut self, c: char) -> bool {
        self.skip_blanks();
        match self.rest.strip_prefix(c) {
            Some(rest) => {
                self.rest = rest;
                true
            }
            None => false,
        }
    }

    /// `nested` tells whether the value is inside a flow collection.
    fn value(&mut self, nested: bool) -> Result<Yaml, String> {
        self.skip_blanks();
        if self.depth > MAX_DEPTH {
            return Err("nested too deeply".into());
        }
        if self.take('{') {
            self.depth += 1;
            let mut fields = BTreeMap::new();
            while !self.take('}') {
                let key = self.scalar(true, true)?;
                if !self.take(':') {
                    return Err("expected ':' in a flow mapping".into());
                }
                let value = self.value(true)?;
                insert(&mut fields, key, value)?;
                self.separator('}')?;
            }
            self.depth -= 1;
            return Ok(Yaml::Map(fields));
        }
        if self.take('[') {
            self.depth += 1;
            let mut items = Vec::new();
            while !self.take(']') {
                items.push(self.value(true)?);
                self.separator(']')?;
            }
            self.depth -= 1;
            return Ok(Yaml::List(items));
        }
        self.scalar(nested, false).map(Yaml::Text)
    }

    /// A comma, or the end of the collection, which is left for the caller.
    fn separator(&mut self, end: char) -> Result<(), String> {
        if self.take(',') || self.rest.starts_with(end) {
            Ok(())
        } else {
            Err("expected ',' in a flow collection".into())
        }
    }

    fn scalar(&mut self, nested: bool, key: bool) -> Result<String, String> {
        self.skip_blanks();
        if self.rest.starts_with(['"', '\'']) {
            let (value, rest) = quoted(self.rest)?;
            self.rest = rest;
            return Ok(value);
        }
        let bytes = self.rest.as_bytes();
        let end = (0..bytes.len())
            .find(|&at| match bytes[at] {
                b',' | b'[' | b']' | b'{' | b'}' => nested,
                b':' => key && matches!(bytes.get(at + 1), None | Some(b' ')),
                b' ' => bytes.get(at + 1) == Some(&b'#'),
                _ => false,
            })
            .unwrap_or(bytes.len());
        let (value, rest) = self.rest.split_at(end);
        self.rest = rest;
        plain(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> Yaml {
        Yaml::Text(text.into())
    }

    fn map<const N: usize>(fields: [(&str, Yaml); N]) -> Yaml {
        Yaml::Map(fields.map(|(key, value)| (key.to_owned(), value)).into())
    }

    #[test]
    fn bounds_the_values_of_a_document() {
        for (first, other, last) in [("a: 1", "\n", ""), ("a: [1", ",1", "]")] {
            let document = |others: usize| format!("{first}{}{last}", other.repeat(others));
            assert!(Yaml::parse(&document(MAX_VALUES)).is_ok(), "{first}");
            let error = Yaml::parse(&document(MAX_VALUES + 1)).unwrap_err();
            assert_eq!(error, "too many values");
        }
    }

    #[test]
    fn bounds_the_flow_collections_of_a_document() {
        for (open, close) in [("{a: ", "}"), ("[", "]")] {
            let document = |others: usize| {
                let line = format!(": {}b{}\n", open.repeat(16), close.repeat(16));
                let lines = (0..others / 16).map(|key| format!("k{key}{line}"));
                format!(
                    "{}last: {}",
                    lines.collect::<String>(),
                    &"[]"[..others % 16 * 2]
                )
            };
            assert!(Yaml::parse(&document(MAX_FLOWS)).is_ok(), "{open}");
            let error = Yaml::parse(&document(MAX_FLOWS + 1)).unwrap_err();
            assert_eq!(error, TOO_MANY_FLOWS);
        }
    }

    #[test]
    fn reads_keys_on_a_line_of_their_own() {
        let lock = "a:\n  ? '@s/a@1: 2' # why\n  : dependencies:\n      b: 1.0.0\n    optional: true\n  ? c@1\n  : {}\n  d: 1\n";
        let expected = map([(
            "a",
            map([
                (
                    "@s/a@1: 2",
                    map([
                        ("dependencies", map([("b", text("1.0.0"))])),
                        ("optional", text("true")),
                    ]),
                ),
                ("c@1", map([])),
                ("d", text("1")),
            ]),
        )]);
        assert_eq!(Yaml::parse(lock).unwrap(), expected);
        for lock in [
            "? a\n",
            "? a\nb: 1\n",
            "? a\n  : 1\n",
            "? a\n:\n  b: 1\n",
            "? a\n: - 1\n",
            "? 'a' b\n: 1\n",
            "? a: 1\n: 1\n",
            "? a\n: 1\na: 1\n",
            ": 1\n",
        ] {
            assert!(Yaml::parse(lock).is_err(), "{lock}");
        }
    }

    #[test]
    fn reads_the_shapes_of_lockfiles() {
        let lock = r#"# comment
lockfileVersion: '9.0'

importers:

  .:
    dependencies:
      '@scope/a':
        specifier: ^1.0.0 # why
        version: 1.0.0(b@2.0.0)
empty: {}
nothing:
packages:
  '@scope/a@1.0.0':
    resolution: {integrity: sha512-AA+/==, tarball: https://example.invalid/a.tgz}
    engines: {node: '>=10', "npm": '>= 1, < 3'}
    cpu: [x64, arm64]
    deprecated: |-
      Not this:
        # nor this

    peers:
    - react
    - name: it''s
      url: a:b
  "b@npm:^1, b@npm:^2":
    it's: 'it''s "x"'
    escaped: "a\\\"b"
"#;
        let expected = map([
            ("lockfileVersion", text("9.0")),
            (
                "importers",
                map([(
                    ".",
                    map([(
                        "dependencies",
                        map([(
                            "@scope/a",
                            map([
                                ("specifier", text("^1.0.0")),
                                ("version", text("1.0.0(b@2.0.0)")),
                            ]),
                        )]),
                    )]),
                )]),
            ),
            ("empty", map([])),
            ("nothing", text("")),
            (
                "packages",
                map([
                    (
                        "@scope/a@1.0.0",
                        map([
                            (
                                "resolution",
                                map([
                                    ("integrity", text("sha512-AA+/==")),
                                    ("tarball", text("https://example.invalid/a.tgz")),
                                ]),
                            ),
                            (
                                "engines",
                                map([("node", text(">=10")), ("npm", text(">= 1, < 3"))]),
                            ),
                            ("cpu", Yaml::List(vec![text("x64"), text("arm64")])),
                            ("deprecated", Yaml::Block),
                            (
                                "peers",
                                Yaml::List(vec![
                                    text("react"),
                                    map([("name", text("it''s")), ("url", text("a:b"))]),
                                ]),
                            ),
                        ]),
                    ),
                    (
                        "b@npm:^1, b@npm:^2",
                        map([("it's", text("it's \"x\"")), ("escaped", text("a\\\"b"))]),
                    ),
                ]),
            ),
        ]);
        assert_eq!(Yaml::parse(lock).unwrap(), expected);
        assert_eq!(Yaml::parse(&lock.replace('\n', "\r\n")).unwrap(), expected);
        assert_eq!(Yaml::parse("\n# nothing\n").unwrap(), map([]));
    }

    #[test]
    fn refuses_the_rest_of_yaml() {
        for lock in [
            "a: &x 1",
            "a: *x",
            "a: !!str 1",
            "a: 1\n---\nb: 2",
            "--- a",
            "a: 1\na: 2",
            "a: {b: 1, b: 2}",
            "a: 1\n   more",
            "a:\n    b: 1\n  c: 2",
            "a: 'open",
            "a: \"\\x41\"",
            "a: {b: 1",
            "a: [b",
            "a: [b] c",
            "a: b: c",
            "a:\n\tb: 1",
            "a: b\tc",
            "just text",
            "- a\nb: 1",
            "- - a",
            "a: @b",
            "a:\n  <<: {b: 1}",
            "a: {<<: {b: 1}}",
            "a:\n  '<<': {b: 1}",
        ] {
            assert!(Yaml::parse(lock).is_err(), "{lock:?}");
        }
        let deep = format!("a: {}{}", "[".repeat(100), "]".repeat(100));
        assert!(Yaml::parse(&deep).is_err());
    }
}
