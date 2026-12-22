//! Reading literals from Elixir source text, such as `mix.exs`, without
//! evaluating anything.
//!
//! What is not a literal is [`Term::Opaque`]. The caller decides whether that
//! matters.

use std::ops::Range;

/// Nested containers, also those within an interpolation.
const MAX_DEPTH: usize = 64;
/// Local functions that make up a list, like `deps: deps()`.
const MAX_CALLS: usize = 64;
/// Terms in such a list, also those within others.
const MAX_TERMS: usize = 100_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Term {
    /// Also `true`, `false` and `nil`.
    Atom(String),
    Str(String),
    /// A string that is only known at run time.
    Text,
    /// Keywords are tuples of an atom and their value.
    List(Vec<Term>),
    Tuple(Vec<Term>),
    Map(Vec<(Term, Term)>),
    /// Anything else.
    Opaque,
}

impl Term {
    pub(super) fn atom(&self) -> Option<&str> {
        match self {
            Self::Atom(name) => Some(name),
            _ => None,
        }
    }

    pub(super) fn str(&self) -> Option<&str> {
        match self {
            Self::Str(text) => Some(text),
            _ => None,
        }
    }

    pub(super) fn list(&self) -> Option<&[Term]> {
        match self {
            Self::List(items) => Some(items),
            _ => None,
        }
    }

    /// It and all terms within it.
    fn count(&self) -> usize {
        1 + match self {
            Self::List(items) | Self::Tuple(items) => items.iter().map(Self::count).sum(),
            Self::Map(pairs) => pairs.iter().map(|(k, v)| k.count() + v.count()).sum(),
            _ => 0,
        }
    }

    /// The pairs of a keyword list.
    pub(super) fn keywords(&self) -> Option<Vec<(&str, &Term)>> {
        fn pair(item: &Term) -> Option<(&str, &Term)> {
            match item {
                Term::Tuple(pair) => match &pair[..] {
                    [Term::Atom(key), value] => Some((key.as_str(), value)),
                    _ => None,
                },
                _ => None,
            }
        }
        self.list()?.iter().map(pair).collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bracket {
    Paren,
    List,
    Tuple,
    Map,
    Binary,
    /// `do` or `fn` up to `end`.
    Block,
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Open(Bracket),
    Close(Bracket),
    Comma,
    Dot,
    /// `++`
    Concat,
    /// `=>`
    Arrow,
    /// `name:` or `"name":`
    Key(String),
    Literal(Term),
    Name(String),
    /// `@` or `;`, which cannot go on with a value.
    Start,
    Other,
}

struct Lexer<'a> {
    text: &'a str,
    at: usize,
    depth: usize,
}

impl<'a> Lexer<'a> {
    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += c.len_utf8();
        Some(c)
    }

    fn eat(&mut self, text: &str) -> bool {
        let found = self.rest().starts_with(text);
        if found {
            self.at += text.len();
        }
        found
    }

    fn take(&mut self, used: impl Fn(char) -> bool) -> &'a str {
        let rest = self.rest();
        let end = rest.find(|c| !used(c)).unwrap_or(rest.len());
        self.at += end;
        &rest[..end]
    }

    /// Whether a `:` that makes the text before it a keyword is next.
    fn key(&mut self) -> bool {
        let rest = self.rest();
        let key = rest.starts_with(':') && !rest.starts_with("::");
        if key {
            self.at += 1;
        }
        key
    }

    /// What is up to `end`, after the opening delimiter. Nothing for a string
    /// with an interpolation or an escape that is not worth decoding.
    fn string(&mut self, end: &str, escapes: bool) -> Result<Option<String>, String> {
        let heredoc = end.len() == 3;
        // A heredoc ends with a line of its own.
        let mut blank = false;
        let mut text = Some(String::new());
        loop {
            if (!heredoc || blank) && self.eat(end) {
                return Ok(text);
            }
            if escapes && self.eat("#{") {
                blank = false;
                text = None;
                self.interpolation()?;
                continue;
            }
            let c = self.bump().ok_or("has an unterminated string")?;
            blank = c == '\n' || (blank && c.is_whitespace());
            let c = if c != '\\' {
                Some(c)
            } else {
                let c = self.bump().ok_or("has an unterminated string")?;
                match c {
                    _ if !escapes => None,
                    'n' => Some('\n'),
                    't' => Some('\t'),
                    'r' => Some('\r'),
                    's' => Some(' '),
                    c if c.is_ascii_alphanumeric() || c == '\n' => None,
                    c => Some(c),
                }
            };
            match (c, &mut text) {
                (Some(c), Some(text)) => text.push(c),
                _ => text = None,
            }
        }
    }

    /// Skip what is up to the `}` of an interpolation.
    fn interpolation(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err("is nested too deeply".into());
        }
        let mut open = 0usize;
        loop {
            match self.token()? {
                Some(Token::Open(Bracket::Tuple | Bracket::Map)) => open += 1,
                Some(Token::Close(Bracket::Tuple)) if open == 0 => break,
                Some(Token::Close(Bracket::Tuple)) => open -= 1,
                Some(_) => {}
                None => return Err("has an unterminated string".into()),
            }
        }
        self.depth -= 1;
        Ok(())
    }

    /// A string or a keyword after its opening quote.
    fn quoted(&mut self, quote: &str) -> Result<Token, String> {
        if self.eat(&quote.repeat(2)) {
            self.string(&quote.repeat(3), true)?;
            return Ok(Token::Literal(if quote == "\"" {
                Term::Text
            } else {
                Term::Opaque
            }));
        }
        let text = self.string(quote, true)?;
        Ok(match text {
            text if self.key() => text.map_or(Token::Other, Token::Key),
            _ if quote != "\"" => Token::Literal(Term::Opaque),
            Some(text) => Token::Literal(Term::Str(text)),
            None => Token::Literal(Term::Text),
        })
    }

    /// A sigil after its `~`, such as `w(dev test)a`.
    fn sigil(&mut self) -> Result<Token, String> {
        let name = self.take(|c| c.is_ascii_alphanumeric());
        let escapes = name.starts_with(|c: char| c.is_ascii_lowercase());
        let open = self.bump().ok_or("has an unterminated sigil")?;
        let end = match open {
            '(' => ")",
            '[' => "]",
            '{' => "}",
            '<' => ">",
            '"' if self.eat("\"\"") => "\"\"\"",
            '\'' if self.eat("''") => "'''",
            '"' => "\"",
            '\'' => "'",
            '/' => "/",
            '|' => "|",
            _ => return Err(format!("has an unknown sigil ~{name}{open}")),
        };
        let text = self.string(end, escapes)?;
        let modifiers = self.take(|c| c.is_ascii_alphanumeric());
        Ok(Token::Literal(match (name, text) {
            ("w" | "W", Some(text)) if matches!(modifiers, "" | "s" | "a") => {
                let word = |word: &str| match modifiers {
                    "a" => Term::Atom(word.into()),
                    _ => Term::Str(word.into()),
                };
                Term::List(text.split_whitespace().map(word).collect())
            }
            ("s" | "S", _) => Term::Text,
            _ => Term::Opaque,
        }))
    }

    /// The next token, or nothing at the end.
    fn token(&mut self) -> Result<Option<Token>, String> {
        loop {
            self.take(char::is_whitespace);
            if !self.rest().starts_with('#') {
                break;
            }
            self.take(|c| c != '\n');
        }
        let start = self.at;
        for (text, token) in [
            ("<<<", Token::Other),
            (">>>", Token::Other),
            ("<<~", Token::Other),
            ("~>>", Token::Other),
            ("~>", Token::Other),
            ("<~", Token::Other),
            ("+++", Token::Other),
            ("...", Token::Other),
            ("..", Token::Other),
            ("::", Token::Other),
            ("%{", Token::Open(Bracket::Map)),
            ("<<", Token::Open(Bracket::Binary)),
            (">>", Token::Close(Bracket::Binary)),
            ("++", Token::Concat),
            ("=>", Token::Arrow),
        ] {
            if self.eat(text) {
                return Ok(Some(token));
            }
        }
        let Some(c) = self.bump() else {
            return Ok(None);
        };
        let name = |c: char| c.is_alphanumeric() || c == '_';
        Ok(Some(match c {
            '(' => Token::Open(Bracket::Paren),
            ')' => Token::Close(Bracket::Paren),
            '[' => Token::Open(Bracket::List),
            ']' => Token::Close(Bracket::List),
            '{' => Token::Open(Bracket::Tuple),
            '}' => Token::Close(Bracket::Tuple),
            ',' => Token::Comma,
            '.' => Token::Dot,
            '@' | ';' => Token::Start,
            '"' => self.quoted("\"")?,
            '\'' => self.quoted("'")?,
            // A character, like `?"`.
            '?' => {
                if self.bump() == Some('\\') {
                    self.bump();
                }
                Token::Literal(Term::Opaque)
            }
            '~' if self.peek().is_some_and(|c| c.is_ascii_alphabetic()) => self.sigil()?,
            ':' if self.eat("\"") => {
                let text = self.string("\"", true)?;
                Token::Literal(text.map_or(Term::Opaque, Term::Atom))
            }
            ':' if self.peek().is_some_and(|c| c.is_alphabetic() || c == '_') => {
                self.take(|c| name(c) || c == '@');
                self.mark();
                Token::Literal(Term::Atom(self.text[start + 1..self.at].into()))
            }
            c if c.is_ascii_digit() => {
                self.take(name);
                Token::Literal(Term::Opaque)
            }
            c if c.is_alphabetic() || c == '_' => {
                self.take(name);
                self.mark();
                let word = &self.text[start..self.at];
                if self.key() {
                    return Ok(Some(Token::Key(word.into())));
                }
                match word {
                    "do" | "fn" => Token::Open(Bracket::Block),
                    "end" => Token::Close(Bracket::Block),
                    "true" | "false" | "nil" => Token::Literal(Term::Atom(word.into())),
                    _ => Token::Name(word.into()),
                }
            }
            _ => Token::Other,
        }))
    }

    /// The `?` or `!` that a name may end with.
    fn mark(&mut self) {
        let rest = self.rest();
        if rest.starts_with(['?', '!']) && !rest[1..].starts_with('=') {
            self.at += 1;
        }
    }
}

/// The tokens of a source file.
pub(super) struct Source {
    tokens: Vec<Token>,
    /// For each opening token, where its closing one is.
    close: Vec<usize>,
}

impl Source {
    /// Errors complete a sentence that starts with the name of the file.
    pub(super) fn new(text: &str) -> Result<Self, String> {
        let mut lexer = Lexer {
            text,
            at: 0,
            depth: 0,
        };
        let mut tokens = Vec::new();
        let mut close = Vec::new();
        let mut open = Vec::new();
        while let Some(mut token) = lexer.token()? {
            // `map.end` is a field.
            if tokens.last() == Some(&Token::Dot)
                && matches!(
                    token,
                    Token::Open(Bracket::Block) | Token::Close(Bracket::Block)
                )
            {
                token = Token::Other;
            }
            match token {
                Token::Open(bracket) => open.push((tokens.len(), bracket)),
                Token::Close(bracket) => {
                    let (at, opened) = open.pop().ok_or("has unbalanced brackets")?;
                    let matching =
                        opened == bracket || (opened == Bracket::Map && bracket == Bracket::Tuple);
                    if !matching {
                        return Err("has unbalanced brackets".into());
                    }
                    close[at] = tokens.len();
                }
                _ => {}
            }
            tokens.push(token);
            close.push(0);
        }
        if !open.is_empty() {
            return Err("has unbalanced brackets".into());
        }
        Ok(Self { tokens, close })
    }

    fn all(&self) -> Range<usize> {
        0..self.tokens.len()
    }

    /// The only literal of the file.
    pub(super) fn term(&self) -> Term {
        self.value(self.all(), 0)
    }

    /// Whether the file has this keyword or atom anywhere.
    pub(super) fn mentions(&self, name: &str) -> bool {
        self.tokens.iter().any(|token| match token {
            Token::Key(key) => key == name,
            Token::Literal(term) => term.atom() == Some(name),
            _ => false,
        })
    }

    /// Split `range` at the tokens for which `at` holds, but not within brackets.
    fn split(&self, range: Range<usize>, at: impl Fn(&Token) -> bool) -> Vec<Range<usize>> {
        let mut parts = Vec::new();
        let mut start = range.start;
        let mut next = range.start;
        while next < range.end {
            match &self.tokens[next] {
                Token::Open(_) => next = self.close[next],
                token if at(token) => {
                    parts.push(start..next);
                    start = next + 1;
                }
                _ => {}
            }
            next += 1;
        }
        parts.push(start..range.end);
        parts
    }

    /// The elements of a container, which a comma may end.
    fn elements(&self, range: Range<usize>) -> Vec<Range<usize>> {
        let mut parts = self.split(range, |token| *token == Token::Comma);
        if parts.last().is_some_and(Range::is_empty) {
            parts.pop();
        }
        parts
    }

    /// What is within the brackets that `range` consists of.
    fn inside(&self, range: &Range<usize>, bracket: Bracket) -> Option<Range<usize>> {
        let open = self.tokens.get(range.start)? == &Token::Open(bracket);
        (open && !range.is_empty() && self.close[range.start] + 1 == range.end)
            .then(|| range.start + 1..range.end - 1)
    }

    fn value(&self, range: Range<usize>, depth: usize) -> Term {
        if depth > MAX_DEPTH {
            return Term::Opaque;
        }
        if range.len() == 1 {
            return match &self.tokens[range.start] {
                Token::Literal(term) => term.clone(),
                _ => Term::Opaque,
            };
        }
        if let Some(inside) = self.inside(&range, Bracket::Map) {
            let pair = |element: Range<usize>| {
                if let Token::Key(key) = &self.tokens[element.start] {
                    let value = self.value(element.start + 1..element.end, depth + 1);
                    return Some((Term::Atom(key.clone()), value));
                }
                let parts = self.split(element, |token| *token == Token::Arrow);
                let [key, value] = &parts[..] else {
                    return None;
                };
                let value = self.value(value.clone(), depth + 1);
                Some((self.value(key.clone(), depth + 1), value))
            };
            let elements = self.elements(inside).into_iter();
            let pairs = elements.map(|element| (!element.is_empty()).then(|| pair(element))?);
            return pairs.collect::<Option<_>>().map_or(Term::Opaque, Term::Map);
        }
        let (inside, list) = match self.inside(&range, Bracket::List) {
            Some(inside) => (inside, true),
            None => match self.inside(&range, Bracket::Tuple) {
                Some(inside) => (inside, false),
                None => return Term::Opaque,
            },
        };
        let mut items = Vec::new();
        let mut keywords = Vec::new();
        for element in self.elements(inside) {
            match self.tokens.get(element.start) {
                _ if element.is_empty() => return Term::Opaque,
                Some(Token::Key(key)) => {
                    let value = self.value(element.start + 1..element.end, depth + 1);
                    keywords.push(Term::Tuple(vec![Term::Atom(key.clone()), value]));
                }
                _ if keywords.is_empty() => items.push(self.value(element, depth + 1)),
                _ => return Term::Opaque,
            }
        }
        if list {
            items.extend(keywords);
            return Term::List(items);
        }
        // The keywords at the end of a tuple are one list.
        if !keywords.is_empty() {
            items.push(Term::List(keywords));
        }
        Term::Tuple(items)
    }

    /// Where the value at `start` ends, if it consists of lists and calls
    /// without arguments, joined by `++`, and nothing goes on with it.
    fn end(&self, start: usize) -> Option<usize> {
        let mut at = start;
        loop {
            let open = match self.tokens.get(at)? {
                Token::Open(Bracket::List) => at,
                Token::Name(_)
                    if self.tokens.get(at + 1) == Some(&Token::Open(Bracket::Paren))
                        && self.close[at + 1] == at + 2 =>
                {
                    at + 1
                }
                _ => return None,
            };
            at = self.close[open] + 1;
            match self.tokens.get(at) {
                Some(Token::Concat) => at += 1,
                None | Some(Token::Close(_) | Token::Start) => return Some(at),
                Some(Token::Name(name))
                    if !matches!(name.as_str(), "and" | "in" | "not" | "or" | "when") =>
                {
                    return Some(at);
                }
                _ => return None,
            }
        }
    }

    /// The body of the only function `name` without parameters.
    fn body(&self, name: &str) -> Result<Range<usize>, String> {
        let mut found = None;
        for (at, token) in self.tokens.iter().enumerate() {
            let def = matches!(token, Token::Name(def) if def == "def" || def == "defp");
            if !def || !matches!(self.tokens.get(at + 1), Some(Token::Name(n)) if n == name) {
                continue;
            }
            if found.is_some() {
                return Err(format!("defines {name} more than once"));
            }
            let mut at = at + 2;
            if self.tokens.get(at) == Some(&Token::Open(Bracket::Paren)) && self.close[at] == at + 1
            {
                at += 2;
            }
            found = Some(match (self.tokens.get(at), self.tokens.get(at + 1)) {
                (Some(Token::Open(Bracket::Block)), _) => at + 1..self.close[at],
                (Some(Token::Comma), Some(Token::Key(key))) if key == "do" => {
                    let start = at + 2;
                    let end = self.end(start);
                    start..end.ok_or_else(|| format!("computes {name}"))?
                }
                _ => return Err(format!("computes {name}")),
            });
        }
        found.ok_or_else(|| format!("does not define {name}"))
    }

    /// The keywords in the list that the function `name` consists of.
    pub(super) fn keywords(&self, name: &str) -> Result<Keywords<'_>, String> {
        let body = self.body(name)?;
        let list = self
            .inside(&body, Bracket::List)
            .ok_or_else(|| format!("computes {name}"))?;
        let mut fields = Vec::new();
        for element in self.elements(list) {
            let Some(Token::Key(key)) = self.tokens.get(element.start) else {
                return Err(format!("computes {name}"));
            };
            fields.push((key.as_str(), element.start + 1..element.end));
        }
        Ok(Keywords {
            source: self,
            fields,
        })
    }

    /// The elements of literal lists, of functions that return one, and of these
    /// joined by `++`.
    fn list(
        &self,
        name: &str,
        range: Range<usize>,
        calls: &mut usize,
        terms: &mut usize,
        items: &mut Vec<Term>,
    ) -> Result<(), String> {
        let computed = || format!("computes {name}");
        for part in self.split(range, |token| *token == Token::Concat) {
            if let Term::List(list) = self.value(part.clone(), 0) {
                *terms += list.iter().map(Term::count).sum::<usize>();
                if *terms > MAX_TERMS {
                    return Err(format!("has more than {MAX_TERMS} terms in {name}"));
                }
                items.extend(list);
                continue;
            }
            let function = match &self.tokens[part] {
                [Token::Name(function)]
                | [
                    Token::Name(function),
                    Token::Open(Bracket::Paren),
                    Token::Close(Bracket::Paren),
                ] if *calls < MAX_CALLS => function,
                _ => return Err(computed()),
            };
            let body = self.body(function).map_err(|_| computed())?;
            *calls += 1;
            self.list(name, body, calls, terms, items)?;
        }
        Ok(())
    }
}

pub(super) struct Keywords<'a> {
    source: &'a Source,
    fields: Vec<(&'a str, Range<usize>)>,
}

impl Keywords<'_> {
    fn field(&self, key: &str) -> Option<Range<usize>> {
        let mut fields = self.fields.iter();
        // Elixir also takes the first one.
        let (_, range) = fields.find(|(name, _)| *name == key)?;
        Some(range.clone())
    }

    pub(super) fn get(&self, key: &str) -> Option<Term> {
        Some(self.source.value(self.field(key)?, 0))
    }

    /// The elements of a list, or none without this keyword.
    pub(super) fn list(&self, key: &str) -> Result<Vec<Term>, String> {
        let mut items = Vec::new();
        if let Some(range) = self.field(key) {
            self.source.list(key, range, &mut 0, &mut 0, &mut items)?;
        }
        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atom(name: &str) -> Term {
        Term::Atom(name.into())
    }

    fn string(text: &str) -> Term {
        Term::Str(text.into())
    }

    fn term(text: &str) -> Term {
        Source::new(text).unwrap().term()
    }

    #[test]
    fn literals() {
        for (text, expected) in [
            (":app", atom("app")),
            (r#":"a b""#, atom("a b")),
            ("true", atom("true")),
            (r#""~> 1.0 \"x\"\n" # comment"#, string("~> 1.0 \"x\"\n")),
            (r##""a#{"}" <> b.({})}c""##, Term::Text),
            (r#""\x41""#, Term::Text),
            ("\"\"\"\na \"\"\" b\n\"\"\"", Term::Text),
            ("~w(dev test)a", Term::List(vec![atom("dev"), atom("test")])),
            ("~w[a b]", Term::List(vec![string("a"), string("b")])),
            ("@version", Term::Opaque),
            ("f(1, 2)", Term::Opaque),
            ("1..2", Term::Opaque),
            (
                "[:a, b: 1, c: ?\",]",
                Term::List(vec![
                    atom("a"),
                    Term::Tuple(vec![atom("b"), Term::Opaque]),
                    Term::Tuple(vec![atom("c"), Term::Opaque]),
                ]),
            ),
            (
                "{:a, only: :dev, \"x-y\": &F.g/1}",
                Term::Tuple(vec![
                    atom("a"),
                    Term::List(vec![
                        Term::Tuple(vec![atom("only"), atom("dev")]),
                        Term::Tuple(vec![atom("x-y"), Term::Opaque]),
                    ]),
                ]),
            ),
            (
                "%{a: :b, \"c\" => []}",
                Term::Map(vec![
                    (atom("a"), atom("b")),
                    (string("c"), Term::List(vec![])),
                ]),
            ),
            ("[fn a, b -> {a, b} end, x.end]", {
                Term::List(vec![Term::Opaque, Term::Opaque])
            }),
            ("[a: 1, :b]", Term::Opaque),
            ("[a != b, c?: 1]", {
                Term::List(vec![
                    Term::Opaque,
                    Term::Tuple(vec![atom("c?"), Term::Opaque]),
                ])
            }),
        ] {
            assert_eq!(term(text), expected, "{text}");
        }
    }

    #[test]
    fn malformed_text() {
        for text in [
            "[",
            "]",
            "(]",
            "do",
            "\"a",
            "\"#{\"",
            "~w(a",
            "\"\"\"\na\"\"\"",
        ] {
            assert!(Source::new(text).is_err(), "{text}");
        }
        let nested = "\"#{".repeat(100_000);
        assert_eq!(Source::new(&nested).err().unwrap(), "is nested too deeply");
        let brackets = "[".repeat(100_000) + &"]".repeat(100_000);
        assert!(matches!(term(&brackets), Term::List(_)));
    }

    #[test]
    fn functions_with_literal_lists() {
        let source = Source::new(
            r#"
            defmodule App.MixProject do
              use Mix.Project
              @version File.read!("VERSION") |> String.trim()
              def project do
                [app: :app, version: @version, deps: deps() ++ more, other: other(),
                 twice: twice(), given: given(1), loop: loop(), none: none()]
              end
              def application, do: [mod: {App, []}]
              defp deps, do: [{:a, "1"}]
              defp more() do
                [b: "2"] ++ []
              end
              defp other do
                if true do [] else [] end
              end
              defp twice, do: []
              defp twice, do: []
              defp given(x), do: [x]
              defp loop, do: [] ++ loop()
              defp loop do loop() end
            end"#,
        )
        .unwrap();
        let project = source.keywords("project").unwrap();
        assert_eq!(project.get("app"), Some(atom("app")));
        assert_eq!(project.get("version"), Some(Term::Opaque));
        assert_eq!(project.get("name"), None);
        assert_eq!(project.list("name"), Ok(vec![]));
        assert_eq!(
            project.list("deps"),
            Ok(vec![
                Term::Tuple(vec![atom("a"), string("1")]),
                Term::Tuple(vec![atom("b"), string("2")]),
            ])
        );
        for key in ["other", "twice", "given", "loop", "none"] {
            assert_eq!(project.list(key), Err(format!("computes {key}")), "{key}");
        }
        let source = Source::new("defp loop do loop() end def project do [x: loop()] end").unwrap();
        let project = source.keywords("project").unwrap();
        assert_eq!(project.list("x"), Err("computes x".into()));
        let source = Source::new("def project do x = 1 [] end").unwrap();
        assert!(source.keywords("project").is_err());
    }

    #[test]
    fn a_list_has_a_limited_number_of_terms() {
        let list = |calls: usize, item: &str| {
            let calls = vec!["d()"; calls].join(" ++ ");
            let text = format!("def project, do: [deps: {calls}] defp d, do: [{item}]");
            let source = Source::new(&text).unwrap();
            let list = source.keywords("project").unwrap().list("deps");
            list.map(|items| items.len())
        };
        // Ten calls have exactly as many terms as there may be.
        let flat = ":a,".repeat(MAX_TERMS / 10);
        let nested = format!("{{:a, ~w({})a}}", "a ".repeat(MAX_TERMS / 10 - 3));
        assert_eq!(list(10, &flat), Ok(MAX_TERMS));
        assert_eq!(list(10, &nested), Ok(10));
        for item in [flat, nested] {
            let error = Err("has more than 100000 terms in deps".into());
            assert_eq!(list(11, &item), error);
        }
    }

    #[test]
    fn a_body_on_one_line_is_read_to_its_end() {
        let deps = |body: &str| {
            let text = format!(
                "defmodule M do def project, do: [deps: deps()]
                defp deps, do: {body}
                defp more, do: [:m] end"
            );
            let source = Source::new(&text).unwrap();
            source.keywords("project").unwrap().list("deps")
        };
        for (body, expected) in [
            ("[:a]", &["a"][..]),
            ("[:a] ++ [:b]", &["a", "b"]),
            ("[:a] ++\n [:b] ++ more() ++ [:c]", &["a", "b", "m", "c"]),
            ("more() ++ [:a] # ++ [:b]", &["m", "a"]),
            ("more()", &["m"]),
            ("[:a]\n@doc false", &["a"]),
            ("[:a]; @x 1", &["a"]),
        ] {
            let expected = expected.iter().map(|name| atom(name)).collect();
            assert_eq!(deps(body), Ok(expected), "{body}");
        }
        for body in [
            "[:a] -- [:b]",
            "[:a] |> more()",
            "[:a]\n|> more()",
            "[:a] ++ [:b] -- [:a]",
            "[:a] ++ more",
            "[:a] ++ more(1)",
            "[:a] ++ M.more()",
            "[:a] ++ @more",
            "[:a] in []",
            "[:a][:b]",
            "more().a",
            "if(true, do: [:a])",
        ] {
            assert_eq!(deps(body), Err("computes deps".into()), "{body}");
        }
    }
}
