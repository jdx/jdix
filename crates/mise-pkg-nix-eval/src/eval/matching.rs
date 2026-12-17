mod class;

use super::{Eval, Head, Id, Thunk};
use crate::{Error, Result};
use class::Class;
use std::ops::Range;
use std::rc::Rc;

enum Atom<'a> {
    Single(Single),
    Alternatives(Vec<&'a [u8]>),
}

struct Single {
    class: Class,
    optional: bool,
    repeat: bool,
}

struct Pattern<'a> {
    atoms: Vec<Atom<'a>>,
    alternative_bytes: usize,
    captures: Vec<Range<usize>>,
}

impl<'a> Pattern<'a> {
    fn parse(pattern: &'a str) -> Result<Self> {
        const META: &[u8] = br"\[{()^$?*+|.";
        let unsupported = Error::Unsupported("match regular expression");
        if !pattern.is_ascii() || pattern.contains('\0') {
            return Err(unsupported);
        }
        let mut bytes = pattern.bytes().peekable();
        let mut captures = Vec::new();
        let mut atoms = Vec::with_capacity(pattern.len());
        let mut open = None;
        let mut alternative_bytes = 0;
        while let Some(byte) = bytes.next() {
            let class = match byte {
                // A final unescaped anchor is redundant for a whole match.
                b'$' if open.is_none() && bytes.len() == 0 => break,
                b'(' if open.is_none() => {
                    let start = atoms.len();
                    let rest = &pattern[pattern.len() - bytes.len()..];
                    // Recognize a complete literal choice as one atom. Leave
                    // escapes and bracket sets to the ordinary parser below.
                    if let Some((body, _)) = rest.split_once(')')
                        && body.contains('|')
                        && body.bytes().all(|b| b == b'|' || !META.contains(&b))
                    {
                        let choices: Vec<_> = body.split('|').map(str::as_bytes).collect();
                        if choices.iter().any(|choice| choice.is_empty()) {
                            return Err(unsupported);
                        }
                        alternative_bytes += body.len();
                        atoms.push(Atom::Alternatives(choices));
                        captures.push(start..atoms.len());
                        bytes.nth(body.len()); // consume the closing parenthesis
                    } else {
                        open = Some(start);
                    }
                    continue;
                }
                b')' => {
                    let Some(start) = open.take() else {
                        return Err(unsupported);
                    };
                    captures.push(start..atoms.len());
                    continue;
                }
                b'.' => Class::ANY,
                b'[' => Class::parse(&mut bytes)
                    .ok_or(Error::Unsupported("match bracket expression"))?,
                b'\\' => {
                    let Some(escaped) = bytes.next().filter(|b| META.contains(b)) else {
                        return Err(unsupported);
                    };
                    Class::literal(escaped)
                }
                _ if META.contains(&byte) => return Err(unsupported),
                _ => Class::literal(byte),
            };
            let quantifier = bytes.next_if(|b| matches!(b, b'?' | b'*' | b'+'));
            atoms.push(Atom::Single(Single {
                class,
                optional: matches!(quantifier, Some(b'?' | b'*')),
                repeat: matches!(quantifier, Some(b'+' | b'*')),
            }));
        }
        if open.is_some() {
            return Err(unsupported);
        }
        Ok(Self {
            atoms,
            captures,
            alternative_bytes,
        })
    }

    // Each cell gives the greedy end of one atom, provided the remaining
    // atoms can consume the entire suffix. Compute once from right to left.
    fn boundaries(&self, text: &[u8], cells: usize) -> Option<Vec<usize>> {
        let width = text.len() + 1;
        let mut ends = vec![None; cells];
        ends[cells - 1] = Some(text.len());
        for (i, atom) in self.atoms.iter().enumerate().rev() {
            let atom = match atom {
                Atom::Single(atom) => atom,
                Atom::Alternatives(choices) => {
                    // Keep declaration order for ties. Take the first branch
                    // that leaves a match for the rest of the pattern.
                    for j in 0..text.len() {
                        ends[i * width + j] = choices.iter().find_map(|choice| {
                            let end = j + choice.len();
                            (text[j..].starts_with(choice) && ends[(i + 1) * width + end].is_some())
                                .then_some(end)
                        });
                    }
                    continue;
                }
            };
            for j in (0..width).rev() {
                let pos = i * width + j;
                let mut end = None;
                if j < text.len() && atom.class.contains(text[j]) {
                    if atom.repeat {
                        end = ends[pos + 1];
                    }
                    if end.is_none() && ends[pos + width + 1].is_some() {
                        end = Some(j + 1);
                    }
                }
                if end.is_none() && atom.optional && ends[pos + width].is_some() {
                    end = Some(j);
                }
                ends[pos] = end;
            }
        }
        ends[0]?;
        let mut offsets = vec![0];
        for i in 0..self.atoms.len() {
            offsets.push(ends[i * width + offsets[i]]?);
        }
        Some(offsets)
    }
}

impl<'a> Eval<'a> {
    pub(super) fn match_string(&mut self, pattern: Id, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::String(pattern) = self.force(pattern, depth)? else {
            return Err(Error::Type("string pattern for match"));
        };
        if pattern.len() > 1024 {
            return Err(Error::Limit);
        }
        self.charge(64 * pattern.len())?;
        let pattern = Pattern::parse(&pattern)?;
        // Nix allows context on the subject only. Captures are plain strings.
        let Head::String(text) = self.force(arg, depth)?.without_context() else {
            return Err(Error::Type("string argument to match"));
        };
        let width = text.len() + 1;
        // Charge all candidate comparisons at every offset, even though
        // only one table row is allocated per group of alternatives.
        self.charge(
            width
                .checked_mul(pattern.alternative_bytes)
                .ok_or(Error::Limit)?,
        )?;
        let cells = width
            .checked_mul(pattern.atoms.len() + 1)
            .ok_or(Error::Limit)?;
        self.charge(
            cells
                .checked_mul(size_of::<Option<usize>>())
                .ok_or(Error::Limit)?,
        )?;
        let Some(offsets) = pattern.boundaries(text.as_bytes(), cells) else {
            return Ok(Head::Null);
        };
        let mut ids = Vec::new();
        for range in pattern.captures {
            let capture = text
                .get(offsets[range.start]..offsets[range.end])
                .ok_or(Error::Unsupported("non-UTF-8 match capture"))?;
            self.charge(128 + capture.len())?;
            ids.push(self.push(Thunk::Done(Head::String(capture.into()))));
        }
        Ok(Head::List(Rc::new(ids)))
    }
}
