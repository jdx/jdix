use super::{Eval, Head, Id, Thunk, class::Class};
use crate::{Error, Result};

enum Delimiter {
    Literal(String),
    Escaped {
        open: char,
        close: char,
    },
    Either(char, char),
    Edge {
        start: bool,
        atom: EdgeAtom,
    },
    Padded(String),
    Separated {
        atom: char,
        separator: char,
    },
    // One ASCII byte from a class that excludes every byte above 127, so
    // a match never splits a UTF-8 sequence.
    Byte(Class),
    Run {
        first: Class,
        rest: Option<Class>,
        single: Option<u8>,
    },
}

impl Delimiter {
    // Each delimiter has a unique longest match at the first matching
    // position. Only an edge can match the empty string.
    fn next<'s>(&self, text: &'s str) -> Option<(&'s str, &'s str, &'s str)> {
        let (start, length) = match self {
            Self::Escaped { open, close } => {
                // The body accepts every non-backslash byte, including both
                // delimiters. From the first opening byte the last unescaped
                // close therefore wins. No later start can reach a later end.
                let start = text.find(*open)?;
                let mut end = None;
                let mut bytes = text[start + 1..].bytes().enumerate();
                while let Some((i, b)) = bytes.next() {
                    if b == b'\\' {
                        bytes.next();
                    } else if i > 0 && b == *close as u8 {
                        end = Some(i + 2);
                    }
                }
                (start, end?)
            }
            Self::Literal(literal) => (text.find(literal)?, literal.len()),
            Self::Either(a, b) => (text.find([*a, *b])?, 1),
            Self::Byte(class) => (text.bytes().position(|b| class.contains(b))?, 1),
            Self::Edge { start, atom } => {
                let length = atom.matched_len(text, *start)?;
                (if *start { 0 } else { text.len() - length }, length)
            }
            Self::Padded(literal) => {
                let at = text.find(literal)?;
                let start = text[..at].trim_end_matches(' ').len();
                let rest = text[at + literal.len()..].trim_start_matches(' ');
                (start, text.len() - rest.len() - start)
            }
            Self::Separated { atom, separator } => {
                let start = text.find(*atom)?;
                let mut rest = text[start..].trim_start_matches(*atom);
                while let Some(next) = rest.strip_prefix(*separator)
                    && next.starts_with(*atom)
                {
                    rest = next.trim_start_matches(*atom);
                }
                (start, text.len() - rest.len() - start)
            }
            Self::Run {
                first,
                rest,
                single,
            } => {
                let start = text
                    .bytes()
                    .position(|b| first.contains(b) || *single == Some(b))?;
                // The single literal can overlap the run. Prefer the longest
                // match at the first position, independent of branch order.
                let suffix = if first.contains(text.as_bytes()[start]) {
                    let rest = rest.as_ref().unwrap_or(first);
                    text.as_bytes()[start + 1..]
                        .iter()
                        .take_while(|&&b| rest.contains(b))
                        .count()
                } else {
                    0
                };
                (start, 1 + suffix)
            }
        };
        let (field, rest) = text.split_at(start);
        let (matched, tail) = rest.split_at(length);
        Some((field, matched, tail))
    }
}

const META: &str = r"\[{()^$?*+|.";

// A nonempty class run ([a]+ or [a][b]*) can have one single-byte
// alternative on either side. This keeps each search linear in its input.
fn run(body: &str) -> Option<Delimiter> {
    if !body.is_ascii() || body.contains('\0') || body.len() > 1024 {
        return None;
    }
    let literal = |b: &u8| !META.contains(*b as char);
    let mut bytes = body.bytes().peekable();
    let single = if bytes.peek() != Some(&b'[') {
        let byte = bytes.next().filter(literal)?;
        bytes.next_if_eq(&b'|')?;
        Some(byte)
    } else {
        None
    };
    bytes.next_if_eq(&b'[')?;
    let first = Class::parse(&mut bytes)?;
    let rest = match bytes.next()? {
        b'+' => None,
        b'[' => {
            let rest = Class::parse(&mut bytes)?;
            // An ASCII class matches all high bytes or none. If the first
            // class can start a UTF-8 character, also consume its tail.
            if first.contains(128) && !rest.contains(128) {
                return None;
            }
            bytes.next_if_eq(&b'*')?;
            Some(rest)
        }
        _ => return None,
    };
    let single = if single.is_none() && bytes.next_if_eq(&b'|').is_some() {
        Some(bytes.next().filter(literal)?)
    } else {
        single
    };
    bytes.next().is_none().then_some(Delimiter::Run {
        first,
        rest,
        single,
    })
}

// One repeated ASCII literal such as `-+` or `\*+` is the run [x]+.
// nixpkgs lib.sources.sourceByGlobs splits globs with the latter.
fn repeated(body: &str) -> Option<Delimiter> {
    let mut chars = body.chars();
    let atom = literal(&mut chars)?;
    (chars.as_str() == "+").then(|| Delimiter::Run {
        first: Class::literal(atom as u8),
        rest: None,
        single: None,
    })
}

// A single bracket expression such as [A-Z]. Nix matches bytes, so a
// negated class would split multibyte characters. Refuse those.
fn byte(body: &str) -> Option<Delimiter> {
    if !body.is_ascii() || body.contains('\0') {
        return None;
    }
    let mut bytes = body.bytes().peekable();
    bytes.next_if_eq(&b'[')?;
    let class = Class::parse(&mut bytes)?;
    (bytes.next().is_none() && !class.contains(128)).then_some(Delimiter::Byte(class))
}

fn literal(chars: &mut std::str::Chars<'_>) -> Option<char> {
    match chars.next()? {
        '\\' => chars.next().filter(|&c| META.contains(c)),
        c if c.is_ascii() && c != '\0' && !META.contains(c) => Some(c),
        _ => None,
    }
}

enum EdgeAtom {
    Boundary,
    One(char),
    Run { atom: char, allow_empty: bool },
}

impl EdgeAtom {
    fn matched_len(&self, text: &str, start: bool) -> Option<usize> {
        let rest = match *self {
            Self::Boundary => return Some(0),
            Self::One(atom) if start => text.strip_prefix(atom)?,
            Self::One(atom) => text.strip_suffix(atom)?,
            Self::Run { atom, allow_empty } => {
                let rest = if start {
                    text.trim_start_matches(atom)
                } else {
                    text.trim_end_matches(atom)
                };
                if !allow_empty && rest.len() == text.len() {
                    return None;
                }
                rest
            }
        };
        Some(text.len() - rest.len())
    }
}

fn capture(body: &str) -> Option<&str> {
    body.strip_prefix('(')?.strip_suffix(')')
}

// One anchor and at most one ASCII literal, optionally repeated. A
// single capture may include the anchor or only its consuming part.
fn edge(body: &str, outer: bool) -> Option<(Delimiter, bool)> {
    let (start, body) = match body.strip_prefix('^') {
        Some(rest) => (true, rest),
        None => (false, body.strip_suffix('$')?),
    };
    let group = capture(body);
    if outer && group.is_some() {
        return None;
    }
    let atom = if body.is_empty() {
        EdgeAtom::Boundary
    } else {
        let mut chars = group.unwrap_or(body).chars();
        let atom = literal(&mut chars)?;
        match chars.as_str() {
            "" => EdgeAtom::One(atom),
            "*" | "+" => EdgeAtom::Run {
                atom,
                allow_empty: chars.as_str() == "*",
            },
            _ => return None,
        }
    };
    Some((Delimiter::Edge { start, atom }, outer || group.is_some()))
}

fn either(body: &str) -> Option<Delimiter> {
    let mut chars = body.chars();
    let first = literal(&mut chars)?;
    if chars.next()? != '|' {
        return None;
    }
    let second = literal(&mut chars)?;
    chars
        .next()
        .is_none()
        .then_some(Delimiter::Either(first, second))
}

// A+(BA+)* with two distinct ASCII literals. Each separator starts a
// new capture exactly when another run follows it. The match therefore
// needs no backtracking and the last capture is unambiguous.
fn separated(pattern: &str) -> Option<Delimiter> {
    let mut chars = pattern.chars();
    let atom = literal(&mut chars)?;
    let mut group = chars.as_str().strip_prefix("+(")?.chars();
    let separator = literal(&mut group)?;
    (separator != atom && literal(&mut group)? == atom && group.as_str() == "+)*")
        .then_some(Delimiter::Separated { atom, separator })
}

// Captured literals around a nonempty run of escaped or ordinary
// bytes, as used by nix-gitignore to protect bracket expressions.
fn escaped(body: &str) -> Option<Delimiter> {
    let mut chars = body.chars();
    let open = literal(&mut chars)?;
    let mut rest = chars.as_str().strip_prefix(r"([^\\]|\\.)+")?.chars();
    let close = literal(&mut rest)?;
    (open != '\\' && close != '\\' && rest.as_str().is_empty())
        .then_some(Delimiter::Escaped { open, close })
}

fn delimiter(pattern: &str) -> Result<(Delimiter, bool)> {
    let unsupported = Error::Unsupported("split regular expression");
    if let Some(delimiter) = separated(pattern) {
        return Ok((delimiter, false));
    }
    let group = capture(pattern);
    if let Some(pair) = group.and_then(escaped) {
        return Ok((pair, true));
    }
    let body = group.unwrap_or(pattern);
    if let Some(result) = edge(body, group.is_some()) {
        return Ok(result);
    }
    if let Some(run) = run(body)
        .or_else(|| repeated(body))
        .or_else(|| byte(body))
        .or_else(|| either(body))
    {
        return Ok((run, group.is_some()));
    }
    let padded = body.strip_prefix(" *").and_then(|s| s.strip_suffix(" *"));
    let mut chars = padded.unwrap_or(body).chars();
    let mut literal = String::new();
    while let Some(c) = chars.next() {
        if c == '\\' {
            let Some(escaped) = chars.next().filter(|&c| META.contains(c)) else {
                return Err(unsupported);
            };
            literal.push(escaped);
        } else if META.contains(c) || c == '\0' {
            return Err(unsupported);
        } else {
            literal.push(c);
        }
    }
    if literal.is_empty() {
        return Err(unsupported);
    }
    let delimiter = if padded.is_some() {
        if literal.starts_with(' ') || literal.ends_with(' ') {
            return Err(unsupported);
        }
        Delimiter::Padded(literal)
    } else {
        Delimiter::Literal(literal)
    };
    Ok((delimiter, group.is_some()))
}

impl<'a> Eval<'a> {
    pub(super) fn split(&mut self, pattern: Id, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::String(pattern) = self.force(pattern, depth)? else {
            return Err(Error::Type("string pattern for split"));
        };
        self.charge(pattern.len())?;
        let (delimiter, capture) = match delimiter(&pattern) {
            Err(Error::Unsupported(_))
                if pattern.starts_with("(.*") && pattern.ends_with(".*)") =>
            {
                let groups = self.match_fields(&pattern, arg, depth, true)?;
                if matches!(groups, Head::Null) {
                    self.charge(128)?;
                    return Ok(self.list(vec![arg]));
                }
                self.charge(384)?;
                let empty = self.push(Thunk::Done(Head::String("".into())));
                let group = self.push(Thunk::Done(groups));
                return Ok(self.list(vec![empty, group, empty]));
            }
            other => other?,
        };
        let input = self.force(arg, depth)?;
        let (Head::String(super::Plain { text, .. }) | Head::ContextString(text, _)) = &input
        else {
            return Err(Error::Type("string argument to split"));
        };
        self.charge(text.len())?;
        let mut ids = Vec::new();
        let mut tail = text.as_ref();
        while let Some((field, matched, rest)) = delimiter.next(tail) {
            self.charge(256 + field.len())?;
            ids.push(self.push(Thunk::Done(Head::String(field.into()))));
            let mut captures = Vec::new();
            if capture {
                self.charge(128 + matched.len())?;
                captures.push(self.push(Thunk::Done(Head::String(matched.into()))));
                if matches!(delimiter, Delimiter::Escaped { .. }) {
                    // The inner capture is the last byte or escaped pair.
                    let body = &matched[1..matched.len() - 1];
                    let last = body.len() - 1;
                    let escaped = body.as_bytes()[..last]
                        .iter()
                        .rev()
                        .take_while(|&&b| b == b'\\')
                        .count()
                        % 2;
                    let part = body
                        .get(last - escaped..)
                        .ok_or(Error::Unsupported("non-UTF-8 split capture"))?;
                    self.charge(128 + part.len())?;
                    captures.push(self.push(Thunk::Done(Head::String(part.into()))));
                }
            } else if let Delimiter::Separated { separator, .. } = delimiter {
                // A group that didn't participate is null. For a repeated
                // group, Nix returns the final iteration including the separator.
                self.charge(128 + matched.len())?;
                let last = matched
                    .rfind(separator)
                    .map_or(Head::Null, |start| Head::String(matched[start..].into()));
                captures.push(self.push(Thunk::Done(last)));
            }
            ids.push(self.push(Thunk::Done(self.list(captures))));
            tail = rest;
            // A start anchor applies only once. An end-anchored star can
            // match again at the end of a nonempty match. Nix emits that
            // final empty match once, even for an initially empty input.
            if matched.is_empty() || matches!(delimiter, Delimiter::Edge { start: true, .. }) {
                break;
            }
        }
        // An unmatched split retains the input itself. After a match the
        // fragments and captures are new context-free strings.
        if ids.is_empty() && matches!(input, Head::ContextString(..)) {
            self.charge(128)?;
            return Ok(self.list(vec![arg]));
        }
        self.charge(128 + tail.len())?;
        ids.push(self.push(Thunk::Done(Head::String(tail.into()))));
        Ok(self.list(ids))
    }
}
