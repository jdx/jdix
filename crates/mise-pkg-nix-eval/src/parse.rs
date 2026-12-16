use crate::{Error, Result};
use std::collections::BTreeMap;

pub(crate) enum Name {
    Static(String),
    Dynamic(Expr),
}

#[derive(Default)]
pub(crate) struct Bindings {
    pub named: BTreeMap<String, Binding>,
    pub sources: Vec<Expr>,
    pub dynamic: Vec<(Expr, Expr)>,
}

pub(crate) enum Binding {
    Value(Expr),
    // Plain inherit reads a variable in the enclosing lexical scope.
    Outer(Expr),
    // Fields in one inherit (expr) group share a single lazy source.
    From(usize),
}

pub(crate) enum Param {
    Name(String),
    Fields {
        names: BTreeMap<String, Option<Expr>>,
        open: bool,
    },
}

pub(crate) enum Expr {
    Int(i64),
    String(String),
    Interpolate(Vec<Expr>),
    List(Vec<Expr>),
    Concat(Vec<Expr>),
    Var(String),
    Let(Box<Bindings>, Box<Expr>),
    Set {
        recursive: bool,
        fields: Box<Bindings>,
    },
    Select {
        set: Box<Expr>,
        path: Vec<Name>,
        fallback: Option<Box<Expr>>,
    },
    Update(Vec<Expr>),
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

#[derive(Clone, Copy)]
enum Quote {
    Double,
    Indented,
}

impl Quote {
    // Return the byte length through the delimiter and whether it opens
    // an interpolation. Skip escapes before looking for the next delimiter.
    fn segment(self, text: &str, offset: usize) -> Result<(usize, bool)> {
        let mut chars = text.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            match (self, c) {
                (Self::Double, '"') => return Ok((i + 1, false)),
                (Self::Double, '\\') => {
                    chars.next();
                }
                (Self::Indented, '\0') => {
                    return Err(Error::Syntax {
                        offset,
                        expected: "indented string without raw NUL",
                    });
                }
                (Self::Indented, '\'') if chars.next_if(|(_, c)| *c == '\'').is_some() => {
                    match chars.peek() {
                        Some((_, '\'' | '$')) => {
                            chars.next();
                        }
                        Some((_, '\\')) => {
                            chars.next();
                            chars.next();
                        }
                        _ => return Ok((i + 2, false)),
                    }
                }
                (_, '$') => match chars.peek() {
                    Some((_, '$')) => {
                        chars.next();
                    }
                    Some((_, '{')) => return Ok((i + 2, true)),
                    _ => {}
                },
                _ => {}
            }
        }
        Err(Error::Syntax {
            offset,
            expected: "closing quote",
        })
    }
}

fn tokenize(source: &str) -> Result<Vec<Token<'_>>> {
    let mut tokens = Vec::new();
    let mut rest = source;
    // Each open interpolation tracks its own unmatched expression braces.
    // String segments include their delimiters, so offsets stay source-relative.
    let mut interpolations = Vec::<(Quote, usize)>::new();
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
            b'$' if !rest.starts_with("${") => return Err(Error::Unsupported("bare dollar")),
            b'{' | b'$' => {
                if let Some((_, level)) = interpolations.last_mut() {
                    *level += 1;
                }
                if bytes[0] == b'$' { 2 } else { 1 }
            }
            b'}' if !matches!(interpolations.last(), Some((_, 0))) => {
                if let Some((_, level)) = interpolations.last_mut() {
                    *level -= 1;
                }
                1
            }
            b'"' | b'\'' | b'}' => {
                let (quote, start) = match bytes[0] {
                    b'"' => (Quote::Double, 1),
                    b'\'' if rest.starts_with("''") => (Quote::Indented, 2),
                    b'\'' => {
                        return Err(Error::Syntax {
                            offset,
                            expected: "opening ''",
                        });
                    }
                    // A zero brace count resumes the enclosing string.
                    _ => (interpolations.pop().unwrap().0, 1),
                };
                let (len, interpolated) = quote.segment(&rest[start..], offset)?;
                if interpolated {
                    if interpolations.len() >= 64 {
                        return Err(Error::Limit);
                    }
                    interpolations.push((quote, 0));
                }
                start + len
            }
            b'.' if rest.starts_with("...") => 3,
            b'.' if rest.starts_with("./") || rest.starts_with("../") => {
                return Err(Error::Unsupported("paths"));
            }
            b'=' if rest.starts_with("==") => return Err(Error::Unsupported("equality")),
            b'+' if rest.starts_with("++") => 2,
            b'/' if rest.starts_with("//") => 2,
            b'?' => 1,
            b'[' | b']' | b'(' | b')' | b'.' | b',' | b':' | b'=' | b';' | b'+' | b'-' => 1,
            b'@' => return Err(Error::Unsupported("@ patterns")),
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

// Measure indentation on source lines while decoding escapes. Each
// interpolation and escape counts as content, even if it yields a newline
// or an empty string. The segment after an interpolation starts mid-line.
fn indented_text(text: &str, first: bool, last: bool, minimum: &mut usize) -> Result<String> {
    let mut result = String::with_capacity(text.len());
    let mut leading = first.then_some(0);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => leading = Some(0),
            ' ' => {
                if let Some(spaces) = &mut leading {
                    *spaces += 1;
                }
            }
            _ => {
                if let Some(spaces) = leading.take() {
                    *minimum = (*minimum).min(spaces);
                }
            }
        }
        if c == '\'' && chars.next_if_eq(&'\'').is_some() {
            match chars.next() {
                Some('\'') => result.push_str("''"),
                Some('$') => result.push('$'),
                Some('\\') => result.push(match chars.next() {
                    Some('n') => '\n',
                    Some('r') => '\r',
                    Some('t') => '\t',
                    Some(other) => other,
                    None => return Err(Error::Unsupported("incomplete indented string escape")),
                }),
                _ => return Err(Error::Unsupported("indented string escape")),
            }
        } else {
            result.push(c);
        }
    }
    if let Some(spaces) = leading {
        if last {
            // A spaces-only closing line contributes no text.
            result.truncate(result.len() - spaces);
        } else {
            *minimum = (*minimum).min(spaces);
        }
    }
    Ok(result)
}

// Strip on decoded lines, including newlines produced by an escape.
// Interpolated values never pass through here.
fn dedent(mut text: String, first: bool, indent: usize) -> String {
    let mut remaining = if first { indent } else { 0 };
    text.retain(|c| {
        if c == ' ' && remaining > 0 {
            remaining -= 1;
            false
        } else {
            remaining = if c == '\n' { indent } else { 0 };
            true
        }
    });
    text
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
                || (identifier(self.peek(1)) && matches!(self.peek(2), "," | "}" | "?")))
        {
            let pattern = self.pattern(depth)?;
            return Ok(Expr::Lambda(pattern, Box::new(self.expression(depth + 1)?)));
        }
        let first = self.add(depth)?;
        if !self.eat("//") {
            return Ok(first);
        }
        let mut terms = vec![first, self.add(depth)?];
        while self.eat("//") {
            terms.push(self.add(depth)?);
        }
        Ok(Expr::Update(terms))
    }

    fn add(&mut self, depth: usize) -> Result<Expr> {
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

    fn pattern(&mut self, depth: usize) -> Result<Param> {
        self.take();
        let mut names = BTreeMap::new();
        let open = loop {
            if self.eat("...") {
                break true;
            }
            if !identifier(self.peek(0)) {
                break false;
            }
            let name = self.take();
            let default = if self.eat("?") {
                Some(self.expression(depth + 1)?)
            } else {
                None
            };
            if names.insert(name.to_owned(), default).is_some() {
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
            parts.push(self.interpolation(depth)?);
        }
    }

    fn interpolation(&mut self, depth: usize) -> Result<Expr> {
        let value = self.expression(depth + 1)?;
        if !self.peek(0).starts_with('}') || self.peek(0) == "}" {
            return Err(self.syntax("closing interpolation brace"));
        }
        Ok(value)
    }

    fn indented_string(&mut self, depth: usize) -> Result<Expr> {
        let opening = &self.take()[2..];
        let mut segment = opening
            .trim_start_matches(' ')
            .strip_prefix('\n')
            .unwrap_or(opening);
        let mut pieces = Vec::new();
        let mut indent = usize::MAX;
        while let Some(text) = segment.strip_suffix("${") {
            let text = indented_text(text, pieces.is_empty(), false, &mut indent)?;
            pieces.push((text, self.interpolation(depth)?));
            segment = &self.take()[1..];
        }
        let tail = segment
            .strip_suffix("''")
            .ok_or_else(|| self.syntax("closing ''"))?;
        let tail = indented_text(tail, pieces.is_empty(), true, &mut indent)?;
        let tail = dedent(tail, pieces.is_empty(), indent);
        if pieces.is_empty() {
            return Ok(Expr::String(tail));
        }
        let mut parts = Vec::new();
        for (index, (text, value)) in pieces.into_iter().enumerate() {
            let literal = dedent(text, index == 0, indent);
            if !literal.is_empty() {
                parts.push(Expr::String(literal));
            }
            parts.push(value);
        }
        if !tail.is_empty() {
            parts.push(Expr::String(tail));
        }
        Ok(Expr::Interpolate(parts))
    }

    fn application(&mut self, depth: usize) -> Result<Expr> {
        let first = self.selection(depth)?;
        let mut args = Vec::new();
        loop {
            let next = self.peek(0);
            if !identifier(next)
                && !matches!(next, "rec" | "{" | "(" | "[")
                && !next.starts_with('"')
                && !next.starts_with("''")
                && !next.starts_with(|c: char| c.is_ascii_digit())
            {
                break;
            }
            args.push(self.selection(depth)?);
        }
        if self.peek(0) == "?" {
            return Err(Error::Unsupported("attribute tests"));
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
            text if text.starts_with("''") => self.indented_string(depth)?,
            text if text.starts_with(|c: char| c.is_ascii_digit()) => {
                Expr::Int(self.take().parse().map_err(|_| Error::Overflow)?)
            }
            _ => return Err(self.syntax("expression")),
        };
        let mut path = Vec::new();
        while self.eat(".") {
            path.push(self.name(depth)?);
        }
        if path.is_empty() {
            return Ok(value);
        }
        // The fallback is itself a selection. Application and infix operators
        // outside parentheses apply to the result of the entire selection.
        let fallback = if self.eat("or") {
            Some(Box::new(self.selection(depth + 1)?))
        } else {
            None
        };
        Ok(Expr::Select {
            set: Box::new(value),
            path,
            fallback,
        })
    }

    fn name(&mut self, depth: usize) -> Result<Name> {
        if identifier(self.peek(0)) || self.peek(0) == "or" {
            return Ok(Name::Static(self.take().to_owned()));
        }
        let expr = if self.eat("${") {
            let expr = self.expression(depth + 1)?;
            self.expect("}", "closing attribute brace")?;
            expr
        } else if self.peek(0).starts_with('"') {
            self.string(depth)?
        } else {
            return Err(self.syntax("attribute name"));
        };
        Ok(match expr {
            Expr::String(text) => Name::Static(text),
            other => Name::Dynamic(other),
        })
    }

    fn bindings(&mut self, end: &str, depth: usize) -> Result<Box<Bindings>> {
        let mut fields = Box::<Bindings>::default();
        while !self.eat(end) {
            if self.eat("inherit") {
                let source = if self.eat("(") {
                    fields.sources.push(self.expression(depth + 1)?);
                    self.expect(")", "closing parenthesis")?;
                    Some(fields.sources.len() - 1)
                } else {
                    None
                };
                while !self.eat(";") {
                    let Name::Static(name) = self.name(depth)? else {
                        return Err(Error::Unsupported("dynamic inherit name"));
                    };
                    let binding = match source {
                        Some(index) => Binding::From(index),
                        None => Binding::Outer(Expr::Var(name.clone())),
                    };
                    fields.insert(name, binding)?;
                }
                continue;
            }
            let name = self.name(depth)?;
            if end == "in" && matches!(name, Name::Dynamic(_)) {
                return Err(Error::Unsupported("dynamic let binding"));
            }
            let mut path = Vec::new();
            while self.eat(".") {
                if depth + path.len() + 2 >= 64 {
                    return Err(Error::Limit);
                }
                path.push(self.name(depth + path.len() + 1)?);
            }
            self.expect("=", "equals sign")?;
            let mut expr = self.expression(depth + path.len() + 1)?;
            self.expect(";", "semicolon")?;
            for component in path.into_iter().rev() {
                let mut nested = Box::<Bindings>::default();
                nested.assign(component, expr)?;
                expr = Expr::Set {
                    recursive: false,
                    fields: nested,
                };
            }
            fields.assign(name, expr)?;
        }
        Ok(fields)
    }
}

impl Bindings {
    fn assign(&mut self, name: Name, expr: Expr) -> Result<()> {
        match name {
            Name::Static(key) => self.insert(key, Binding::Value(expr)),
            Name::Dynamic(key) => {
                self.dynamic.push((key, expr));
                Ok(())
            }
        }
    }

    // Dotted bindings and literal sets can both contribute to one subtree.
    // As in Nix 2.35, the first declaration determines that subtree's rec flag.
    fn insert(&mut self, name: String, binding: Binding) -> Result<()> {
        match (self.named.get_mut(&name), binding) {
            (None, value) => {
                self.named.insert(name, value);
            }
            (
                Some(Binding::Value(Expr::Set { fields, .. })),
                Binding::Value(Expr::Set { fields: more, .. }),
            ) => {
                let offset = fields.sources.len();
                fields.sources.extend(more.sources);
                fields.dynamic.extend(more.dynamic);
                for (key, mut value) in more.named {
                    if let Binding::From(index) = &mut value {
                        *index += offset;
                    }
                    fields.insert(key, value)?;
                }
            }
            _ => return Err(Error::Duplicate(name)),
        }
        Ok(())
    }
}
