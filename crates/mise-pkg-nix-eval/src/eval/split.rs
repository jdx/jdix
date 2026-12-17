use super::{Eval, Head, Id, Thunk, class::Class};
use crate::{Error, Result};
use std::rc::Rc;

enum Delimiter {
    Literal(String),
    Run(Class),
}

impl Delimiter {
    // Each supported delimiter is nonempty and has a unique longest
    // match at the first matching position.
    fn next<'s>(&self, text: &'s str) -> Option<(&'s str, &'s str, &'s str)> {
        let (start, length) = match self {
            Self::Literal(literal) => (text.find(literal)?, literal.len()),
            Self::Run(class) => {
                let start = text.bytes().position(|byte| class.contains(byte))?;
                // An ASCII class either matches all bytes of a non-ASCII
                // character (negated set) or none, so runs cannot split UTF-8.
                let length = text[start..]
                    .bytes()
                    .take_while(|&byte| class.contains(byte))
                    .count();
                (start, length)
            }
        };
        let (field, rest) = text.split_at(start);
        let (matched, tail) = rest.split_at(length);
        Some((field, matched, tail))
    }
}

fn delimiter(pattern: &str) -> Result<(Delimiter, bool)> {
    const META: &str = r"\[{()^$?*+|.";
    let unsupported = Error::Unsupported("split regular expression");
    let group = pattern.strip_prefix('(').and_then(|s| s.strip_suffix(')'));
    let body = group.unwrap_or(pattern);
    if let Some(bracket) = body.strip_prefix('[') {
        if !body.is_ascii() || body.contains('\0') || body.len() > 1024 {
            return Err(unsupported);
        }
        let mut bytes = bracket.bytes().peekable();
        let class = Class::parse(&mut bytes).ok_or(unsupported.clone())?;
        if bytes.next() != Some(b'+') || bytes.next().is_some() {
            return Err(unsupported);
        }
        return Ok((Delimiter::Run(class), group.is_some()));
    }
    let mut chars = body.chars();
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
    Ok((Delimiter::Literal(literal), group.is_some()))
}

impl<'a> Eval<'a> {
    pub(super) fn split(&mut self, pattern: Id, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::String(pattern) = self.force(pattern, depth)? else {
            return Err(Error::Type("string pattern for split"));
        };
        self.charge(pattern.len())?;
        let (delimiter, capture) = delimiter(&pattern)?;
        let input = self.force(arg, depth)?;
        let (Head::String(text) | Head::ContextString(text, _)) = &input else {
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
