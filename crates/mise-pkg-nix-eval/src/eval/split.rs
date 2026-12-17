use super::{Eval, Head, Id, Thunk, class::Class};
use crate::{Error, Result};
use std::rc::Rc;

enum Delimiter {
    Literal(String),
    Padded(String),
    Separated {
        atom: char,
        separator: char,
    },
    Run {
        first: Class,
        rest: Option<Class>,
        single: Option<u8>,
    },
}

impl Delimiter {
    // Each supported delimiter is nonempty and has a unique longest
    // match at the first matching position.
    fn next<'s>(&self, text: &'s str) -> Option<(&'s str, &'s str, &'s str)> {
        let (start, length) = match self {
            Self::Literal(literal) => (text.find(literal)?, literal.len()),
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

// A+(BA+)* with two distinct ASCII literals. Each separator starts a
// new capture exactly when another run follows it. The match therefore
// needs no backtracking and the last capture is unambiguous.
fn separated(pattern: &str) -> Option<Delimiter> {
    fn literal(chars: &mut std::str::Chars<'_>) -> Option<char> {
        match chars.next()? {
            '\\' => chars.next().filter(|&c| META.contains(c)),
            c if c.is_ascii() && c != '\0' && !META.contains(c) => Some(c),
            _ => None,
        }
    }
    let mut chars = pattern.chars();
    let atom = literal(&mut chars)?;
    let mut group = chars.as_str().strip_prefix("+(")?.chars();
    let separator = literal(&mut group)?;
    (separator != atom && literal(&mut group)? == atom && group.as_str() == "+)*")
        .then_some(Delimiter::Separated { atom, separator })
}

fn delimiter(pattern: &str) -> Result<(Delimiter, bool)> {
    let unsupported = Error::Unsupported("split regular expression");
    if let Some(delimiter) = separated(pattern) {
        return Ok((delimiter, false));
    }
    let group = pattern.strip_prefix('(').and_then(|s| s.strip_suffix(')'));
    let body = group.unwrap_or(pattern);
    if let Some(run) = run(body) {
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
        let (delimiter, capture) = delimiter(&pattern)?;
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
            } else if let Delimiter::Separated { separator, .. } = delimiter {
                // A group that didn't participate is null. For a repeated
                // group, Nix returns the final iteration including the separator.
                self.charge(128 + matched.len())?;
                let last = matched
                    .rfind(separator)
                    .map_or(Head::Null, |start| Head::String(matched[start..].into()));
                captures.push(self.push(Thunk::Done(last)));
            }
            ids.push(self.push(Thunk::Done(Head::List(Rc::new(captures)))));
            tail = rest;
        }
        // An unmatched split retains the input itself. After a match the
        // fragments and captures are new context-free strings.
        if ids.is_empty() && matches!(input, Head::ContextString(..)) {
            self.charge(128)?;
            return Ok(Head::List(Rc::new(vec![arg])));
        }
        self.charge(128 + tail.len())?;
        ids.push(self.push(Thunk::Done(Head::String(tail.into()))));
        Ok(Head::List(Rc::new(ids)))
    }
}
