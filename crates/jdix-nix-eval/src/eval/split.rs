//! `builtins.split` iterates over matches as Nix's std::regex_iterator
//! does, with the expressions `builtins.match` accepts.
use super::class::Class;
use super::matching::bytes;
use super::{Eval, Head, Id, Thunk};
use crate::{Error, Result};

const NON_UTF8: Error = Error::Unsupported("non-UTF-8 split capture");

impl<'a> Eval<'a> {
    pub(super) fn split(&mut self, pattern: Id, arg: Id, depth: usize) -> Result<Head<'a>> {
        let pattern = self
            .force(pattern, depth)?
            .plain_string("string pattern for split")?;
        self.charge(pattern.len())?;
        // A literal delimiter, or one ASCII byte or bracket set with an
        // optional `+`, optionally in one capture group, needs no search
        // table or pattern limit: its leftmost match starts at its first
        // occurrence.
        let fast = Fast::parse(&pattern);
        let pattern = match fast {
            Some(_) => None,
            None => Some(self.regex(&pattern, true)?),
        };
        let input = self.force(arg, depth)?;
        if matches!(input, Head::ByteString(..)) {
            return Err(Error::Unsupported("non-UTF-8 string"));
        }
        let (Head::String(super::Plain { text, .. }) | Head::ContextString(text, _)) = &input
        else {
            return Err(Error::Type("string argument to split"));
        };
        let text: &str = text;
        let ends = match &pattern {
            Some(pattern) => Some(self.search_table(pattern, text.as_bytes())?),
            None => {
                self.charge(text.len())?;
                None
            }
        };
        let search = |from: usize| match (&fast, &pattern, &ends) {
            (Some(fast), _, _) => fast.search(text, from),
            (None, Some(pattern), Some(ends)) => pattern.search(ends, text.as_bytes(), from),
            _ => None,
        };
        let mut ids = Vec::new();
        let (mut from, mut field) = (0, 0);
        while let Some(found) = search(from) {
            let range = found.range;
            self.charge(256 + 16 * found.steps + (range.start - field))?;
            self.count_text(range.start - field)?;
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
        self.count_text(tail.len())?;
        ids.push(self.push(Thunk::Done(Head::String(tail.into()))));
        Ok(self.list(ids))
    }
}

const META: &[u8] = br"\[{()^$?*+|.";

// A delimiter matched by direct search, linear in the text.
struct Fast {
    delimiter: Delimiter,
    captured: bool,
}

enum Delimiter {
    Literal(String),
    // One byte from an ASCII-only set. A greedy run takes every following
    // byte of the set.
    Set { class: Class, run: bool },
}

impl Fast {
    fn parse(pattern: &str) -> Option<Self> {
        // The regular expression parser refuses NUL anywhere, brackets
        // included, and so does this path.
        if pattern.contains('\0') {
            return None;
        }
        let (body, captured) = match pattern.strip_prefix('(').and_then(|p| p.strip_suffix(')')) {
            Some(body) => (body, true),
            None => (pattern, false),
        };
        let delimiter = match body.strip_suffix('+').and_then(atom) {
            Some(class) => Delimiter::Set { class, run: true },
            None if body.starts_with('[') => Delimiter::Set {
                class: atom(body)?,
                run: false,
            },
            None => Delimiter::Literal(literal(body)?),
        };
        Some(Self {
            delimiter,
            captured,
        })
    }

    // A UTF-8 literal only matches whole characters and a set only ASCII
    // bytes, so each search starts on a boundary.
    fn search(&self, text: &str, from: usize) -> Option<super::matching::Found> {
        let rest = text.get(from..)?;
        let range = match &self.delimiter {
            Delimiter::Literal(literal) => {
                let at = from + rest.find(literal.as_str())?;
                at..at + literal.len()
            }
            Delimiter::Set { class, run } => {
                let at = from + rest.bytes().position(|b| class.contains(b))?;
                let len = if *run {
                    text.as_bytes()[at..]
                        .iter()
                        .take_while(|b| class.contains(**b))
                        .count()
                } else {
                    1
                };
                at..at + len
            }
        };
        Some(super::matching::Found {
            captures: if self.captured {
                vec![Some(range.clone())]
            } else {
                Vec::new()
            },
            range,
            steps: 0,
        })
    }
}

// One ordinary ASCII byte, escaped metacharacter or bracket set that holds
// only ASCII bytes. A negated set also matches bytes above 127.
fn atom(body: &str) -> Option<Class> {
    match body.as_bytes() {
        [b'\\', byte] if META.contains(byte) => Some(Class::literal(*byte)),
        // Outside brackets `]` and `}` are ordinary bytes.
        [byte] if byte.is_ascii() && *byte != 0 && !META.contains(byte) => {
            Some(Class::literal(*byte))
        }
        [b'[', ..] => {
            let mut bytes = body[1..].bytes().peekable();
            let class = Class::parse(&mut bytes)?;
            (bytes.next().is_none() && class.is_ascii()).then_some(class)
        }
        _ => None,
    }
}

// A nonempty pattern of ordinary bytes and escaped metacharacters.
fn literal(pattern: &str) -> Option<String> {
    let mut bytes = pattern.bytes();
    let mut literal = Vec::with_capacity(pattern.len());
    while let Some(byte) = bytes.next() {
        literal.push(match byte {
            b'\\' => bytes.next().filter(|b| META.contains(b))?,
            b'\0' => return None,
            b if META.contains(&b) => return None,
            b => b,
        });
    }
    // Escapes remove only ASCII bytes, so the rest stays UTF-8.
    String::from_utf8(literal).ok().filter(|l| !l.is_empty())
}
