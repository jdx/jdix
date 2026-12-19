//! `builtins.split` iterates over matches as Nix's std::regex_iterator
//! does, with the expressions `builtins.match` accepts.
use super::matching::bytes;
use super::{Eval, Head, Id, Thunk};
use crate::{Error, Result};

const NON_UTF8: Error = Error::Unsupported("non-UTF-8 split capture");

impl<'a> Eval<'a> {
    pub(super) fn split(&mut self, pattern: Id, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::String(pattern) = self.force(pattern, depth)? else {
            return Err(Error::Type("string pattern for split"));
        };
        let pattern = self.regex(&pattern, true)?;
        let input = self.force(arg, depth)?;
        let (Head::String(super::Plain { text, .. }) | Head::ContextString(text, _)) = &input
        else {
            return Err(Error::Type("string argument to split"));
        };
        let text: &str = text;
        let ends = self.search_table(&pattern, text.as_bytes())?;
        let mut ids = Vec::new();
        let (mut from, mut field) = (0, 0);
        while let Some(found) = pattern.search(&ends, text.as_bytes(), from) {
            let range = found.range;
            self.charge(256 + 16 * found.steps + (range.start - field))?;
            let prefix = bytes(text, field..range.start).ok_or(NON_UTF8)?;
            ids.push(self.push(Thunk::Done(Head::String(prefix.into()))));
            let captures = self.captures(text, found.captures, "non-UTF-8 split capture")?;
            ids.push(self.push(Thunk::Done(captures)));
            field = range.end;
            // After an empty match Nix searches again one byte later. A
            // nonempty match there would have been longer, so the skipped
            // byte begins the next field.
            from = if !range.is_empty() {
                range.end
            } else if range.end < text.len() {
                range.end + 1
            } else {
                break;
            };
        }
        // An unmatched split retains the input itself. After a match the
        // fragments and captures are new context-free strings.
        if ids.is_empty() && matches!(input, Head::ContextString(..)) {
            self.charge(128)?;
            return Ok(self.list(vec![arg]));
        }
        let tail = bytes(text, field..text.len()).ok_or(NON_UTF8)?;
        self.charge(128 + tail.len())?;
        ids.push(self.push(Thunk::Done(Head::String(tail.into()))));
        Ok(self.list(ids))
    }
}
