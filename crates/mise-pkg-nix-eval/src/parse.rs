use crate::{Error, Result};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) type Bindings = BTreeMap<String, Expr>;

pub(crate) enum Param {
    Name(String),
    Fields { names: BTreeSet<String>, open: bool },
}

pub(crate) enum Expr {
    Int(i64),
    String(String),
    Interpolate(Vec<Expr>),
    List(Vec<Expr>),
    Concat(Vec<Expr>),
    Var(String),
    Let(Bindings, Box<Expr>),
    Set { recursive: bool, fields: Bindings },
    Select(Box<Expr>, Vec<String>),
    Lambda(Param, Box<Expr>),
    Call(Box<Expr>, Vec<Expr>),
    Add(Vec<Expr>),
    If(Box<Expr>, Box<Expr>, Box<Expr>),
}

pub(crate) fn parse(source: &str) -> Result<Expr> {
    if source.len() > 1024 * 1024 {
        return Err(Error::Limit);
    }
    let tokens = tokenize(source)?;
    let mut parser = Parser { tokens: &tokens };
    let expr = parser.expression(0)?;
    parser.expect("", "end of expression")?;
    Ok(expr)
}

struct Token<'a> {
    text: &'a str,
    offset: usize,
}

fn tokenize(source: &str) -> Result<Vec<Token<'_>>> {
    let mut tokens = Vec::new();
    let mut rest = source;
    // Each open interpolation tracks its own unmatched expression braces.
    // String segments include their delimiters, so offsets stay source-relative.
    let mut interpolations = Vec::<usize>::new();
    while !rest.is_empty() {
        if tokens.len() >= 131_072 {
            return Err(Error::Limit);
        }
        let offset = source.len() - rest.len();
        let bytes = rest.as_bytes();
        let len = match bytes[0] {
            b' ' | b'\t' | b'\r' | b'\n' => {
                rest = rest.trim_start_matches([' ', '\t', '\r', '\n']);
                continue;
            }
            b'#' => {
                rest = rest.split_once(['\r', '\n']).map_or("", |(_, after)| after);
                continue;
            }
            b'/' if rest.starts_with("/*") => {
                rest = rest[2..]
                    .split_once("*/")
                    .ok_or(Error::Syntax {
                        offset,
                        expected: "closing */",
                    })?
                    .1;
                continue;
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let len = bytes
                    .iter()
                    .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'\''))
                    .count();
                // An unquoted URI such as x:x takes precedence over a lambda.
                if bytes.get(len) == Some(&b':')
                    && !rest[..len].contains(['_', '\''])
                    && bytes.get(len + 1).is_some_and(|b| {
                        b.is_ascii_alphanumeric() || b"!$%&'*+,-./:=?@_~".contains(b)
                    })
                {
                    return Err(Error::Unsupported("unquoted URI"));
                }
                len
            }
            b'0'..=b'9' => {
                let n = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
                if matches!(bytes.get(n), Some(b'.' | b'e' | b'E')) {
                    return Err(Error::Unsupported("floating-point numbers"));
                }
                n
            }
            b'{' => {
                if let Some(level) = interpolations.last_mut() {
                    *level += 1;
                }
                1
            }
            b'}' if interpolations.last() != Some(&0) => {
                if let Some(level) = interpolations.last_mut() {
                    *level -= 1;
                }
                1
            }
            b'"' | b'}' => {
                if bytes[0] == b'}' {
                    interpolations.pop();
                }
                let mut chars = rest[1..].char_indices().peekable();
                loop {
                    match chars.next() {
                        Some((i, '"')) => break i + 2,
                        Some((_, '\\')) => {
                            chars.next();
                        }
                        Some((_, '$')) if chars.peek().is_some_and(|(_, c)| *c == '$') => {
                            chars.next();
                        }
                        Some((i, '$')) if chars.peek().is_some_and(|(_, c)| *c == '{') => {
                            if interpolations.len() >= 64 {
                                return Err(Error::Limit);
                            }
                            interpolations.push(0);
                            break i + 3;
                        }
                        None => {
                            return Err(Error::Syntax {
                                offset,
                                expected: "closing quote",
                            });
                        }
                        _ => {}
                    }
                }
            }
            b'.' if rest.starts_with("...") => 3,
            b'.' if rest.starts_with("./") || rest.starts_with("../") => {
                return Err(Error::Unsupported("paths"));
            }
            b'=' if rest.starts_with("==") => return Err(Error::Unsupported("equality")),
            b'+' if rest.starts_with("++") => 2,
            b'[' | b']' | b'(' | b')' | b'.' | b',' | b':' | b'=' | b';' | b'+' | b'-' => 1,
            b'\'' => return Err(Error::Unsupported("indented strings")),
            b'@' | b'?' => {
                return Err(Error::Unsupported(
                    "@ patterns, defaults or attribute tests",
                ));
            }
            b'$' => return Err(Error::Unsupported("dynamic attributes")),
            _ => return Err(Error::Unsupported("token outside the supported grammar")),
        };
        let (text, after) = rest.split_at(len);
        tokens.push(Token { text, offset });
        rest = after;
    }
    tokens.push(Token {
        text: "",
        offset: source.len(),
    });
    Ok(tokens)
}

fn identifier(text: &str) -> bool {
    matches!(
        text.as_bytes().first(),
        Some(b'a'..=b'z' | b'A'..=b'Z' | b'_')
    ) && !matches!(
        text,
        "let" | "in" | "rec" | "if" | "then" | "else" | "with" | "assert" | "inherit" | "or"
    )
}

fn unescape(text: &str) -> Result<String> {
    let mut result = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        result.push(if c == '\r' {
            chars.next_if_eq(&'\n');
            '\n'
        } else if c == '\\' {
            match chars.next() {
                Some('n') => '\n',
                Some('t') => '\t',
                Some('r') => '\r',
                Some(c @ ('"' | '\\' | '$')) => c,
                _ => return Err(Error::Unsupported("string escape")),
            }
        } else {
            c
        });
    }
    Ok(result)
}

struct Parser<'a> {
    tokens: &'a [Token<'a>],
}

impl<'a> Parser<'a> {
    fn peek(&self, n: usize) -> &'a str {
        self.tokens.get(n).map_or("", |token| token.text)
    }

    fn take(&mut self) -> &'a str {
        let text = self.tokens[0].text;
        self.tokens = &self.tokens[1..];
        text
    }

    fn eat(&mut self, text: &str) -> bool {
        if self.peek(0) == text {
            self.take();
            true
        } else {
            false
        }
    }

    fn syntax(&self, expected: &'static str) -> Error {
        Error::Syntax {
            offset: self.tokens[0].offset,
            expected,
        }
    }

    fn expect(&mut self, text: &str, expected: &'static str) -> Result<()> {
        if !self.eat(text) {
            return Err(self.syntax(expected));
        }
        Ok(())
    }

    fn expression(&mut self, depth: usize) -> Result<Expr> {
        if depth >= 64 {
            return Err(Error::Limit);
        }
        if self.eat("let") {
            if self.peek(0) == "{" {
                return Err(Error::Unsupported("legacy let expression"));
            }
            let bindings = self.bindings("in", depth)?;
            return Ok(Expr::Let(bindings, Box::new(self.expression(depth + 1)?)));
        }
        if self.eat("if") {
            let test = self.expression(depth + 1)?;
            self.expect("then", "then")?;
            let yes = self.expression(depth + 1)?;
            self.expect("else", "else")?;
            let no = self.expression(depth + 1)?;
            return Ok(Expr::If(Box::new(test), Box::new(yes), Box::new(no)));
        }
        if identifier(self.peek(0)) && self.peek(1) == ":" {
            let name = self.take().to_owned();
            self.take();
            return Ok(Expr::Lambda(
                Param::Name(name),
                Box::new(self.expression(depth + 1)?),
            ));
        }
        // Distinguish a field pattern from a set before consuming its opening brace.
        if self.peek(0) == "{"
            && (self.peek(1) == "..."
                || (self.peek(1) == "}" && self.peek(2) == ":")
                || (identifier(self.peek(1)) && matches!(self.peek(2), "," | "}")))
        {
            let pattern = self.pattern()?;
            return Ok(Expr::Lambda(pattern, Box::new(self.expression(depth + 1)?)));
        }
        let first = self.concat(depth)?;
        if !self.eat("+") {
            return Ok(first);
        }
        let mut terms = vec![first, self.concat(depth)?];
        while self.eat("+") {
            terms.push(self.concat(depth)?);
        }
        Ok(Expr::Add(terms))
    }

    fn pattern(&mut self) -> Result<Param> {
        self.take();
        let mut names = BTreeSet::new();
        let open = loop {
            if self.eat("...") {
                break true;
            }
            if !identifier(self.peek(0)) {
                break false;
            }
            let name = self.take();
            if !names.insert(name.to_owned()) {
                return Err(Error::Duplicate(name.to_owned()));
            }
            if !self.eat(",") {
                break false;
            }
        };
        self.expect("}", "closing brace")?;
        self.expect(":", "colon")?;
        Ok(Param::Fields { names, open })
    }

    fn concat(&mut self, depth: usize) -> Result<Expr> {
        let first = self.operand(depth)?;
        if !self.eat("++") {
            return Ok(first);
        }
        let mut terms = vec![first, self.operand(depth)?];
        while self.eat("++") {
            terms.push(self.operand(depth)?);
        }
        Ok(Expr::Concat(terms))
    }

    fn operand(&mut self, depth: usize) -> Result<Expr> {
        if self.eat("-") {
            if !self.peek(0).starts_with(|c: char| c.is_ascii_digit()) {
                return Err(Error::Unsupported("non-literal negation"));
            }
            let n: i64 = self.take().parse().map_err(|_| Error::Overflow)?;
            return Ok(Expr::Int(-n));
        }
        self.application(depth)
    }

    fn string(&mut self, depth: usize) -> Result<Expr> {
        let mut parts = Vec::new();
        loop {
            let token = self.take();
            let segment = &token[1..];
            if let Some(text) = segment.strip_suffix('"') {
                let tail = Expr::String(unescape(text)?);
                if parts.is_empty() {
                    return Ok(tail);
                }
                if !text.is_empty() {
                    parts.push(tail);
                }
                return Ok(Expr::Interpolate(parts));
            }
            // The only other segment terminator is an interpolation opener.
            let text = &segment[..segment.len() - 2];
            if !text.is_empty() {
                parts.push(Expr::String(unescape(text)?));
            }
            parts.push(self.expression(depth + 1)?);
            if !self.peek(0).starts_with('}') || self.peek(0) == "}" {
                return Err(self.syntax("closing interpolation brace"));
            }
        }
    }

    fn application(&mut self, depth: usize) -> Result<Expr> {
        let first = self.selection(depth)?;
        let mut args = Vec::new();
        loop {
            let next = self.peek(0);
            if !identifier(next)
                && !matches!(next, "rec" | "{" | "(" | "[")
                && !next.starts_with('"')
                && !next.starts_with(|c: char| c.is_ascii_digit())
            {
                break;
            }
            args.push(self.selection(depth)?);
        }
        if args.is_empty() {
            Ok(first)
        } else {
            Ok(Expr::Call(Box::new(first), args))
        }
    }

    fn selection(&mut self, depth: usize) -> Result<Expr> {
        if depth >= 64 {
            return Err(Error::Limit);
        }
        let value = match self.peek(0) {
            "[" => {
                self.take();
                let mut items = Vec::new();
                while !self.eat("]") {
                    // An application or operator in a list needs parentheses.
                    items.push(self.selection(depth + 1)?);
                }
                Expr::List(items)
            }
            "(" => {
                self.take();
                let inner = self.expression(depth + 1)?;
                self.expect(")", "closing parenthesis")?;
                inner
            }
            "{" | "rec" => {
                let recursive = self.eat("rec");
                self.expect("{", "opening brace")?;
                Expr::Set {
                    recursive,
                    fields: self.bindings("}", depth)?,
                }
            }
            "with" | "assert" => return Err(Error::Unsupported("with or assert")),
            name if identifier(name) => Expr::Var(self.take().to_owned()),
            text if text.starts_with('"') => self.string(depth)?,
            text if text.starts_with(|c: char| c.is_ascii_digit()) => {
                Expr::Int(self.take().parse().map_err(|_| Error::Overflow)?)
            }
            _ => return Err(self.syntax("expression")),
        };
        let mut path = Vec::new();
        while self.eat(".") {
            path.push(self.name()?);
        }
        if self.peek(0) == "or" {
            return Err(Error::Unsupported("selection defaults"));
        }
        if path.is_empty() {
            Ok(value)
        } else {
            Ok(Expr::Select(Box::new(value), path))
        }
    }

    fn name(&mut self) -> Result<String> {
        if identifier(self.peek(0)) || self.peek(0) == "or" {
            Ok(self.take().to_owned())
        } else if self.peek(0).starts_with('"') {
            let text = self.take();
            let literal = text[1..]
                .strip_suffix('"')
                .ok_or(Error::Unsupported("dynamic attributes"))?;
            unescape(literal)
        } else {
            Err(self.syntax("attribute name"))
        }
    }

    fn bindings(&mut self, end: &str, depth: usize) -> Result<Bindings> {
        let mut fields = Bindings::new();
        while !self.eat(end) {
            if self.peek(0) == "inherit" {
                return Err(Error::Unsupported("inherit"));
            }
            let name = self.name()?;
            let mut path = Vec::new();
            while self.eat(".") {
                if depth + path.len() + 2 >= 64 {
                    return Err(Error::Limit);
                }
                path.push(self.name()?);
            }
            self.expect("=", "equals sign")?;
            let mut expr = self.expression(depth + path.len() + 1)?;
            self.expect(";", "semicolon")?;
            for component in path.into_iter().rev() {
                expr = Expr::Set {
                    recursive: false,
                    fields: [(component, expr)].into(),
                };
            }
            insert_binding(&mut fields, name, expr)?;
        }
        Ok(fields)
    }
}

// Dotted bindings and literal sets can both contribute to one subtree.
// As in Nix 2.35, the first declaration determines that subtree's rec flag.
fn insert_binding(fields: &mut Bindings, name: String, expr: Expr) -> Result<()> {
    match (fields.get_mut(&name), expr) {
        (None, value) => {
            fields.insert(name, value);
        }
        (Some(Expr::Set { fields, .. }), Expr::Set { fields: more, .. }) => {
            for (key, value) in more {
                insert_binding(fields, key, value)?;
            }
        }
        _ => return Err(Error::Duplicate(name)),
    }
    Ok(())
}
