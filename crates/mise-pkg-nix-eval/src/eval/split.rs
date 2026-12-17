use super::{Eval, Head, Id, Thunk};
use crate::{Error, Result};
use std::rc::Rc;

// Only accept EREs with a single nonempty literal match. This avoids
// approximating POSIX leftmost-longest semantics with a different dialect.
fn delimiter(pattern: &str) -> Result<(String, bool)> {
    const META: &str = r"\[{()^$?*+|.";
    let unsupported = Error::Unsupported("split regular expression");
    let group = pattern.strip_prefix('(').and_then(|s| s.strip_suffix(')'));
    let mut chars = group.unwrap_or(pattern).chars();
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
    Ok((literal, group.is_some()))
}

impl<'a> Eval<'a> {
    pub(super) fn split(&mut self, pattern: Id, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::String(pattern) = self.force(pattern, depth)? else {
            return Err(Error::Type("string pattern for split"));
        };
        self.charge(pattern.len())?;
        let (literal, capture) = delimiter(&pattern)?;
        let input = self.force(arg, depth)?;
        let (Head::String(text) | Head::ContextString(text, _)) = &input else {
            return Err(Error::Type("string argument to split"));
        };
        self.charge(text.len())?;
        // An unmatched split retains the input itself. After a match the
        // fragments and captures are new context-free strings.
        if matches!(input, Head::ContextString(..)) && !text.contains(&literal) {
            self.charge(128)?;
            return Ok(Head::List(Rc::new(vec![arg])));
        }
        let mut ids = Vec::new();
        for part in text.split(&literal) {
            if !ids.is_empty() {
                self.charge(128)?;
                let mut captures = Vec::new();
                if capture {
                    self.charge(128 + literal.len())?;
                    captures.push(self.push(Thunk::Done(Head::String(literal.as_str().into()))));
                }
                ids.push(self.push(Thunk::Done(Head::List(Rc::new(captures)))));
            }
            self.charge(128 + part.len())?;
            ids.push(self.push(Thunk::Done(Head::String(part.into()))));
        }
        Ok(Head::List(Rc::new(ids)))
    }
}
