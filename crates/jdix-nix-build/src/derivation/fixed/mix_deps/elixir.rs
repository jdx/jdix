//! Reading literals from Elixir source text, such as `mix.exs`, without
//! evaluating anything.
//!
//! What is not a literal is [`Term::Opaque`]. The caller decides whether that
//! matters.

use std::borrow::Cow;
use std::cell::Cell;
use std::ops::Range;

/// Nested containers, also those within an interpolation.
const MAX_DEPTH: usize = 64;
/// Local functions that make up a list, like `deps: deps()`.
const MAX_CALLS: usize = 64;
/// Terms in the value of a keyword, also those within others.
const MAX_TERMS: usize = 100_000;
/// What a [`Budget`] counts for each token, term and dependency, besides its text.
/// They take about as many bytes.
pub(super) const ITEM: usize = 64;

/// What may still be read or done. Everything counts before it takes memory or
/// time.
pub(super) struct Budget {
    /// Nothing once it was not enough.
    left: Cell<Option<usize>>,
    /// The error, which completes a sentence.
    reason: &'static str,
}

impl Budget {
    pub(super) fn new(limit: usize, reason: &'static str) -> Self {
        Self {
            left: Cell::new(Some(limit)),
            reason,
        }
    }

    pub(super) fn spend(&self, size: usize) -> Result<(), String> {
        let left = self.left.get().and_then(|left| left.checked_sub(size));
        self.left.set(left);
        left.map(|_| ()).ok_or_else(|| self.reason.into())
    }

    pub(super) fn exceeded(&self) -> bool {
        self.left.get().is_none()
    }
}

/// The terms that one value may still have.
struct Terms<'a> {
    /// The keyword.
    name: &'a str,
    left: usize,
    budget: &'a Budget,
}

impl Terms<'_> {
    fn count(&mut self, terms: usize) -> Result<(), String> {
        self.left = self.left.checked_sub(terms).ok_or_else(|| {
            let name = self.name;
            format!("has more than {MAX_TERMS} terms in {name}")
        })?;
        self.budget.spend(terms.saturating_mul(ITEM))
    }
}

/// A literal, whose texts are those of its [`Source`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Term<'a> {
    /// Also `true`, `false` and `nil`.
    Atom(&'a str),
    Str(&'a str),
    /// A string that is only known at run time.
    Text,
    /// Keywords are tuples of an atom and their value.
    List(Vec<Term<'a>>),
    Tuple(Vec<Term<'a>>),
    Map(Vec<(Term<'a>, Term<'a>)>),
    /// Anything else.
    Opaque,
}

impl<'a> Term<'a> {
    pub(super) fn atom(&self) -> Option<&'a str> {
        match self {
            Self::Atom(name) => Some(name),
            _ => None,
        }
    }

    pub(super) fn str(&self) -> Option<&'a str> {
        match self {
            Self::Str(text) => Some(text),
            _ => None,
        }
    }

    pub(super) fn list(&self) -> Option<&[Self]> {
        match self {
            Self::List(items) => Some(items),
            _ => None,
        }
    }

    /// The pairs of a keyword list.
    pub(super) fn keywords(&self) -> Option<Vec<(&'a str, &Self)>> {
        fn pair<'a, 'b>(item: &'b Term<'a>) -> Option<(&'a str, &'b Term<'a>)> {
            match item {
                Term::Tuple(pair) => match &pair[..] {
                    [Term::Atom(key), value] => Some((key, value)),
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

/// A literal of one token. A text is only copied if it has escapes.
#[derive(Debug, PartialEq, Eq)]
enum Literal<'a> {
    Atom(Cow<'a, str>),
    Str(Cow<'a, str>),
    /// The text of `~w(a b)`.
    Strs(Cow<'a, str>),
    /// The text of `~w(a b)a`.
    Atoms(Cow<'a, str>),
    /// A string that is only known at run time.
    Text,
    Opaque,
}

#[derive(Debug, PartialEq, Eq)]
enum Token<'a> {
    Open(Bracket),
    Close(Bracket),
    Comma,
    Dot,
    /// `++`
    Concat,
    /// `=>`
    Arrow,
    /// `name:` or `"name":`
    Key(Cow<'a, str>),
    Literal(Literal<'a>),
    Name(&'a str),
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
    fn string(&mut self, end: &str, escapes: bool) -> Result<Option<Cow<'a, str>>, String> {
        let source = self.text;
        let start = self.at;
        let heredoc = end.len() == 3;
        // A heredoc ends with a line of its own.
        let mut blank = false;
        let mut text = Some(Cow::Borrowed(""));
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
            let plain = c != '\\';
            let c = if plain {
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
                (Some(_), Some(Cow::Borrowed(text))) if plain => *text = &source[start..self.at],
                (Some(c), Some(text)) => text.to_mut().push(c),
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
    fn quoted(&mut self, quote: &str) -> Result<Token<'a>, String> {
        if self.eat(&quote.repeat(2)) {
            self.string(&quote.repeat(3), true)?;
            return Ok(Token::Literal(if quote == "\"" {
                Literal::Text
            } else {
                Literal::Opaque
            }));
        }
        let text = self.string(quote, true)?;
        Ok(match text {
            text if self.key() => text.map_or(Token::Other, Token::Key),
            _ if quote != "\"" => Token::Literal(Literal::Opaque),
            Some(text) => Token::Literal(Literal::Str(text)),
            None => Token::Literal(Literal::Text),
        })
    }

    /// A sigil after its `~`, such as `w(dev test)a`.
    fn sigil(&mut self) -> Result<Token<'a>, String> {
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
            ("w" | "W", Some(text)) if matches!(modifiers, "" | "s") => Literal::Strs(text),
            ("w" | "W", Some(text)) if modifiers == "a" => Literal::Atoms(text),
            ("s" | "S", _) => Literal::Text,
            _ => Literal::Opaque,
        }))
    }

    /// The next token, or nothing at the end.
    fn token(&mut self) -> Result<Option<Token<'a>>, String> {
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
                Token::Literal(Literal::Opaque)
            }
            '~' if self.peek().is_some_and(|c| c.is_ascii_alphabetic()) => self.sigil()?,
            ':' if self.eat("\"") => {
                let text = self.string("\"", true)?;
                Token::Literal(text.map_or(Literal::Opaque, Literal::Atom))
            }
            ':' if self.peek().is_some_and(|c| c.is_alphabetic() || c == '_') => {
                self.take(|c| name(c) || c == '@');
                self.mark();
                Token::Literal(Literal::Atom(self.text[start + 1..self.at].into()))
            }
            c if c.is_ascii_digit() => {
                self.take(name);
                Token::Literal(Literal::Opaque)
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
                    "true" | "false" | "nil" => Token::Literal(Literal::Atom(word.into())),
                    _ => Token::Name(word),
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
pub(super) struct Source<'a> {
    budget: &'a Budget,
    tokens: Vec<Token<'a>>,
    /// For each opening token, where its closing one is.
    close: Vec<usize>,
}

impl<'a> Source<'a> {
    /// Errors complete a sentence that starts with the name of the file. `budget`
    /// also counts what is read from the source later.
    pub(super) fn new(text: &'a str, budget: &'a Budget) -> Result<Self, String> {
        budget.spend(text.len())?;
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
            budget.spend(ITEM)?;
            tokens.push(token);
            close.push(0);
        }
        if !open.is_empty() {
            return Err("has unbalanced brackets".into());
        }
        Ok(Self {
            budget,
            tokens,
            close,
        })
    }

    fn all(&self) -> Range<usize> {
        0..self.tokens.len()
    }

    /// The only literal of the file.
    pub(super) fn term(&self) -> Result<Term<'_>, String> {
        // It has hardly more terms than the file has tokens and words.
        let mut terms = Terms {
            name: "",
            left: usize::MAX,
            budget: self.budget,
        };
        self.value(self.all(), 0, &mut terms)
    }

    /// Whether the file has this keyword or atom anywhere.
    pub(super) fn mentions(&self, name: &str) -> bool {
        self.tokens.iter().any(|token| match token {
            Token::Key(key) => key == name,
            Token::Literal(Literal::Atom(atom)) => atom == name,
            _ => false,
        })
    }

    /// Split `range` at the tokens for which `at` holds, but not within brackets.
    fn split(
        &self,
        range: Range<usize>,
        at: impl Fn(&Token<'_>) -> bool,
    ) -> impl Iterator<Item = Range<usize>> {
        let mut start = Some(range.start);
        std::iter::from_fn(move || {
            let first = start?;
            let mut next = first;
            while next < range.end {
                match &self.tokens[next] {
                    Token::Open(_) => next = self.close[next],
                    token if at(token) => {
                        start = Some(next + 1);
                        return Some(first..next);
                    }
                    _ => {}
                }
                next += 1;
            }
            start = None;
            Some(first..range.end)
        })
    }

    /// The elements of a container, which a comma may end.
    fn elements(&self, range: Range<usize>) -> impl Iterator<Item = Range<usize>> {
        let end = range.end;
        self.split(range, |token| *token == Token::Comma)
            .filter(move |element| element.start < end)
    }

    /// What is within the brackets that `range` consists of.
    fn inside(&self, range: &Range<usize>, bracket: Bracket) -> Option<Range<usize>> {
        let open = self.tokens.get(range.start)? == &Token::Open(bracket);
        (open && !range.is_empty() && self.close[range.start] + 1 == range.end)
            .then(|| range.start + 1..range.end - 1)
    }

    /// Every term within the value counts before it is stored.
    fn value(
        &self,
        range: Range<usize>,
        depth: usize,
        terms: &mut Terms<'_>,
    ) -> Result<Term<'_>, String> {
        if depth > MAX_DEPTH {
            return Ok(Term::Opaque);
        }
        if range.len() == 1 {
            return match &self.tokens[range.start] {
                Token::Literal(literal) => self.literal(literal, terms),
                _ => Ok(Term::Opaque),
            };
        }
        if let Some(inside) = self.inside(&range, Bracket::Map) {
            let mut pairs = Vec::new();
            for element in self.elements(inside) {
                if element.is_empty() {
                    return Ok(Term::Opaque);
                }
                terms.count(2)?;
                if let Token::Key(key) = &self.tokens[element.start] {
                    let value = self.value(element.start + 1..element.end, depth + 1, terms)?;
                    pairs.push((Term::Atom(key), value));
                    continue;
                }
                let mut parts = self.split(element, |token| *token == Token::Arrow);
                let (Some(key), Some(value), None) = (parts.next(), parts.next(), parts.next())
                else {
                    return Ok(Term::Opaque);
                };
                let key = self.value(key, depth + 1, terms)?;
                pairs.push((key, self.value(value, depth + 1, terms)?));
            }
            return Ok(Term::Map(pairs));
        }
        let (inside, list) = match self.inside(&range, Bracket::List) {
            Some(inside) => (inside, true),
            None => match self.inside(&range, Bracket::Tuple) {
                Some(inside) => (inside, false),
                None => return Ok(Term::Opaque),
            },
        };
        let mut items = Vec::new();
        let mut keywords = Vec::new();
        for element in self.elements(inside) {
            match self.tokens.get(element.start) {
                _ if element.is_empty() => return Ok(Term::Opaque),
                Some(Token::Key(key)) => {
                    terms.count(3)?;
                    let value = self.value(element.start + 1..element.end, depth + 1, terms)?;
                    keywords.push(Term::Tuple(vec![Term::Atom(key), value]));
                }
                _ if keywords.is_empty() => {
                    terms.count(1)?;
                    items.push(self.value(element, depth + 1, terms)?);
                }
                _ => return Ok(Term::Opaque),
            }
        }
        if list {
            items.extend(keywords);
            return Ok(Term::List(items));
        }
        // The keywords at the end of a tuple are one list.
        if !keywords.is_empty() {
            terms.count(1)?;
            items.push(Term::List(keywords));
        }
        Ok(Term::Tuple(items))
    }

    fn literal<'s>(
        &self,
        literal: &'s Literal<'_>,
        terms: &mut Terms<'_>,
    ) -> Result<Term<'s>, String> {
        let mut words = |text: &'s str, term: fn(&'s str) -> Term<'s>| {
            // The same list can be read again for each call of a function.
            self.budget.spend(text.len())?;
            terms.count(text.split_whitespace().count())?;
            Ok(Term::List(text.split_whitespace().map(term).collect()))
        };
        match literal {
            Literal::Atom(name) => Ok(Term::Atom(name)),
            Literal::Str(text) => Ok(Term::Str(text)),
            Literal::Strs(text) => words(text, Term::Str),
            Literal::Atoms(text) => words(text, Term::Atom),
            Literal::Text => Ok(Term::Text),
            Literal::Opaque => Ok(Term::Opaque),
        }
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
                    if !matches!(*name, "and" | "in" | "not" | "or" | "when") =>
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
            let def = matches!(token, Token::Name("def" | "defp"));
            if !def || !matches!(self.tokens.get(at + 1), Some(Token::Name(n)) if *n == name) {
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
            fields.push((&**key, element.start + 1..element.end));
        }
        Ok(Keywords {
            source: self,
            fields,
        })
    }

    /// The elements of literal lists, of functions that return one, and of these
    /// joined by `++`.
    fn list<'s>(
        &'s self,
        range: Range<usize>,
        calls: &mut usize,
        terms: &mut Terms<'_>,
        items: &mut Vec<Term<'s>>,
    ) -> Result<(), String> {
        let name = terms.name;
        let computed = || format!("computes {name}");
        for part in self.split(range, |token| *token == Token::Concat) {
            if let Term::List(list) = self.value(part.clone(), 0, terms)? {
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
            self.list(body, calls, terms, items)?;
        }
        Ok(())
    }
}

pub(super) struct Keywords<'a> {
    source: &'a Source<'a>,
    fields: Vec<(&'a str, Range<usize>)>,
}

impl<'a> Keywords<'a> {
    fn field(&self, key: &str) -> Option<Range<usize>> {
        let mut fields = self.fields.iter();
        // Elixir also takes the first one.
        let (_, range) = fields.find(|(name, _)| *name == key)?;
        Some(range.clone())
    }

    fn terms<'b>(&self, name: &'b str) -> Terms<'b>
    where
        'a: 'b,
    {
        Terms {
            name,
            left: MAX_TERMS,
            budget: self.source.budget,
        }
    }

    pub(super) fn get(&self, key: &str) -> Result<Option<Term<'a>>, String> {
        let value = |range| self.source.value(range, 0, &mut self.terms(key));
        self.field(key).map(value).transpose()
    }

    /// The elements of a list, or none without this keyword.
    pub(super) fn list(&self, key: &str) -> Result<Vec<Term<'a>>, String> {
        let mut items = Vec::new();
        if let Some(range) = self.field(key) {
            let mut terms = self.terms(key);
            self.source.list(range, &mut 0, &mut terms, &mut items)?;
        }
        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atom(name: &str) -> Term<'_> {
        Term::Atom(name)
    }

    fn string(text: &str) -> Term<'_> {
        Term::Str(text)
    }

    fn large() -> Budget {
        Budget::new(1 << 30, "is too large")
    }

    /// Read `text` with more than enough of everything.
    fn read(text: &str, check: impl FnOnce(&Source<'_>)) {
        check(&Source::new(text, &large()).unwrap());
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
            read(text, |source| {
                assert_eq!(source.term(), Ok(expected), "{text}");
            });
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
            assert!(Source::new(text, &large()).is_err(), "{text}");
        }
        let nested = "\"#{".repeat(100_000);
        let budget = large();
        let error = Source::new(&nested, &budget).err().unwrap();
        assert_eq!(error, "is nested too deeply");
        let brackets = "[".repeat(100_000) + &"]".repeat(100_000);
        read(&brackets, |source| {
            assert!(matches!(source.term(), Ok(Term::List(_))));
        });
    }

    #[test]
    fn functions_with_literal_lists() {
        let budget = large();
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
            &budget,
        )
        .unwrap();
        let project = source.keywords("project").unwrap();
        assert_eq!(project.get("app"), Ok(Some(atom("app"))));
        assert_eq!(project.get("version"), Ok(Some(Term::Opaque)));
        assert_eq!(project.get("name"), Ok(None));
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
        let source = "defp loop do loop() end def project do [x: loop()] end";
        let source = Source::new(source, &budget).unwrap();
        let project = source.keywords("project").unwrap();
        assert_eq!(project.list("x"), Err("computes x".into()));
        let source = Source::new("def project do x = 1 [] end", &budget).unwrap();
        assert!(source.keywords("project").is_err());
    }

    #[test]
    fn a_list_has_a_limited_number_of_terms() {
        let list = |calls: usize, item: &str| {
            let calls = vec!["d()"; calls].join(" ++ ");
            let text = format!("def project, do: [deps: {calls}] defp d, do: [{item}]");
            let budget = large();
            let source = Source::new(&text, &budget).unwrap();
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

    /// Text without a single token or word still takes time.
    #[test]
    fn text_counts_each_time_it_is_read() {
        let budget = Budget::new(5_000, "is too large");
        assert!(Source::new(&"# ".repeat(3_000), &budget).is_err());

        let spaces = " ".repeat(1_000);
        let text = format!("def project do [x: d() ++ d()] end def d do ~w({spaces}) end");
        for (calls, valid) in [(2, true), (1, false)] {
            let budget = Budget::new(text.len() + 19 * ITEM + calls * 1_000, "is too large");
            let source = Source::new(&text, &budget).unwrap();
            let list = source.keywords("project").unwrap().list("x");
            assert_eq!(list.is_ok(), valid);
        }
    }

    #[test]
    fn a_body_on_one_line_is_read_to_its_end() {
        let check = |body: &str, expected: Result<Vec<Term<'_>>, String>| {
            let text = format!(
                "defmodule M do def project, do: [deps: deps()]
                defp deps, do: {body}
                defp more, do: [:m] end"
            );
            read(&text, |source| {
                let deps = source.keywords("project").unwrap().list("deps");
                assert_eq!(deps, expected, "{body}");
            });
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
            check(body, Ok(expected));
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
            check(body, Err("computes deps".into()));
        }
    }

    #[test]
    fn texts_are_only_copied_with_escapes() {
        read(r#"["a b", :"c", ~w(d e), "f\"g", ~w(h\ i)a]"#, |source| {
            let borrowed = source.tokens.iter().filter_map(|token| match token {
                Token::Literal(
                    Literal::Str(text)
                    | Literal::Atom(text)
                    | Literal::Strs(text)
                    | Literal::Atoms(text),
                ) => Some(matches!(text, Cow::Borrowed(_))),
                _ => None,
            });
            assert_eq!(
                borrowed.collect::<Vec<_>>(),
                [true, true, true, false, false]
            );
            let words = |words: &[&'static str], term: fn(&'static str) -> Term<'static>| {
                Term::List(words.iter().map(|word| term(word)).collect())
            };
            let expected = Term::List(vec![
                string("a b"),
                atom("c"),
                words(&["d", "e"], Term::Str),
                string("f\"g"),
                words(&["h", "i"], Term::Atom),
            ]);
            assert_eq!(source.term(), Ok(expected));
        });
    }

    /// Tokens, terms and words count before they are stored, whatever becomes of
    /// them.
    #[test]
    fn everything_that_is_kept_counts() {
        let error = |text: &str, items: usize, read: fn(&Source<'_>) -> Result<(), String>| {
            let budget = Budget::new(text.len() + 10 + items * ITEM, "is too large");
            let result = Source::new(text, &budget).and_then(|source| read(&source));
            assert_eq!(budget.exceeded(), result.is_err());
            result.err()
        };
        let term = |source: &Source<'_>| source.term().map(drop);
        // Tokens and terms. The rest is for the text, also of the words.
        for (text, items) in [
            ("[:a, 1,]", 6 + 2),
            // The tuple, its atom and its value.
            ("[a: 1]", 4 + 3),
            ("%{a: 1}", 4 + 2),
            ("%{1 => 2}", 5 + 2),
            ("~w(a b c)", 1 + 3),
            // The keywords are one more list.
            ("{:a, b: 1}", 6 + 1 + 3 + 1),
            // Not a list in the end.
            ("[:a, :b, , ]", 7 + 2),
        ] {
            assert_eq!(error(text, items, term), None, "{text}");
            let reason = Some("is too large".to_owned());
            assert_eq!(error(text, items - 1, term), reason, "{text}");
        }
        // Each call reads the list again.
        let calls = |source: &Source<'_>| source.keywords("project")?.list("x").map(drop);
        let text = "def project do [x: d() ++ d()] end def d do ~w(a b) end";
        assert_eq!(error(text, 19 + 4, calls), None);
        assert!(error(text, 19 + 3, calls).is_some());
    }
}
