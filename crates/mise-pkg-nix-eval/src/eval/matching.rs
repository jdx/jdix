use super::class::Class;
use super::{Eval, Head, Id, Thunk};
use crate::{Error, Result};
use std::ops::Range;
use std::rc::Rc;

enum Atom {
    // An extra table row chooses between taking a capture and jumping to
    // the first atom after it. A taken capture can itself match zero bytes.
    Optional(usize),
    Single(Single),
    Alternatives(Vec<Vec<u8>>),
}

struct Single {
    class: Class,
    optional: bool,
    repeat: bool,
}

struct Tail {
    start: usize,
    required: usize,
    optional: bool,
}

impl Tail {
    fn new(atoms: &[Atom], start: usize, op: u8) -> Result<Self> {
        // Each iteration must consume a byte. A nullable group has different
        // capture semantics, including a possible final empty iteration.
        let required = (start..atoms.len())
            .find(|&i| matches!(&atoms[i], Atom::Single(single) if !single.optional))
            .ok_or(Error::Unsupported("match regular expression"))?;
        Ok(Self {
            start,
            required,
            optional: op == b'*',
        })
    }
}

struct Pattern {
    atoms: Vec<Atom>,
    alternative_bytes: usize,
    captures: Vec<Range<usize>>,
    tail: Option<Tail>,
}

const META: &[u8] = br"\[{()^$?*+|.";

// Recognize only complete choices of nonempty literal strings. Leave other
// groups to the normal parser, including brackets containing a literal pipe.
fn literal_choices(rest: &str) -> Option<(usize, Vec<Vec<u8>>)> {
    let mut bytes = rest.bytes();
    let mut choices = Vec::new();
    let mut choice = Vec::new();
    loop {
        match bytes.next()? {
            b'\\' => choice.push(bytes.next().filter(|b| META.contains(b))?),
            b'|' if !choice.is_empty() => choices.push(std::mem::take(&mut choice)),
            b')' if !choices.is_empty() && !choice.is_empty() => {
                choices.push(choice);
                return Some((rest.len() - bytes.len() - 1, choices));
            }
            b if META.contains(&b) => return None,
            b => choice.push(b),
        }
    }
}

impl Pattern {
    fn parse(pattern: &str) -> Result<Self> {
        let unsupported = Error::Unsupported("match regular expression");
        if !pattern.is_ascii() || pattern.contains('\0') {
            return Err(unsupported);
        }
        // match requires the entire subject, so one leading anchor is
        // redundant. Keep interior and escaped carets for the parser.
        let pattern = pattern.strip_prefix('^').unwrap_or(pattern);
        let mut bytes = pattern.bytes().peekable();
        let mut captures = Vec::new();
        let mut atoms = Vec::with_capacity(pattern.len());
        let mut open = None;
        let mut tail = None;
        let mut alternative_bytes = 0;
        while let Some(byte) = bytes.next() {
            let class = match byte {
                // A final unescaped anchor is redundant for a whole match.
                b'$' if open.is_none() && bytes.len() == 0 => break,
                b'(' if open.is_none() => {
                    let start = atoms.len();
                    let rest = &pattern[pattern.len() - bytes.len()..];
                    if let Some((length, choices)) = literal_choices(rest) {
                        alternative_bytes += length;
                        atoms.push(Atom::Alternatives(choices));
                        // Let the usual closing parenthesis handle the capture.
                        bytes.nth(length - 1);
                    }
                    open = Some(start);
                    continue;
                }
                b')' => {
                    let Some(start) = open.take() else {
                        return Err(unsupported);
                    };
                    if let Some(op) = bytes.next_if(|b| matches!(b, b'*' | b'+')) {
                        let rest = &pattern[pattern.len() - bytes.len()..];
                        if !matches!(rest, "" | "$") {
                            return Err(unsupported);
                        }
                        tail = Some(Tail::new(&atoms, start, op)?);
                        break;
                    }
                    if bytes.next_if_eq(&b'?').is_some() {
                        atoms.insert(start, Atom::Optional(atoms.len() + 1));
                        captures.push(start + 1..atoms.len());
                    } else {
                        captures.push(start..atoms.len());
                    }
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
            tail,
            alternative_bytes,
        })
    }

    // Each cell gives the greedy end of one atom, provided the remaining
    // atoms can consume the entire suffix. Compute once from right to left.
    fn boundaries(&self, text: &[u8], cells: usize) -> Option<Vec<Option<Range<usize>>>> {
        let width = text.len() + 1;
        let mut ends = vec![None; cells];
        ends[cells - 1] = Some(text.len());
        let prefix = self
            .tail
            .as_ref()
            .map_or(self.atoms.len(), |tail| tail.start);
        if let Some(tail) = &self.tail {
            // Start each column at a mandatory atom. It only depends on
            // later columns because it must consume a byte. Work backwards
            // through the group, wrapping at its start so trailing optional
            // atoms can skip straight to a new iteration at the same byte.
            for j in (0..width).rev() {
                for i in (prefix..=tail.required).rev() {
                    let pos = i * width + j;
                    ends[pos] = self.atoms[i].end(text, j, &ends, pos);
                }
                if j < text.len() {
                    ends[self.atoms.len() * width + j] = ends[prefix * width + j];
                }
                for i in (tail.required + 1..self.atoms.len()).rev() {
                    let pos = i * width + j;
                    ends[pos] = self.atoms[i].end(text, j, &ends, pos);
                }
            }
            // Allow zero iterations only at the entry to a star, never
            // partway through a mandatory atom of the repeated group.
            if tail.optional {
                ends[prefix * width + text.len()] = Some(text.len());
            }
        }
        for (i, atom) in self.atoms[..prefix].iter().enumerate().rev() {
            for j in (0..width).rev() {
                let pos = i * width + j;
                ends[pos] = atom.end(text, j, &ends, pos);
            }
        }
        ends[0]?;
        let mut offsets = vec![Some(0)];
        while offsets.len() <= prefix {
            let i = offsets.len() - 1;
            let j = offsets[i]?;
            if let Atom::Optional(end) = self.atoms[i]
                && ends[(i + 1) * width + j].is_none()
            {
                // Prefer participation, even an empty match. Only a skipped
                // group lacks a start offset and produces a null capture.
                offsets.resize(end, None);
            }
            offsets.push(Some(ends[i * width + j]?));
        }
        let mut captures: Vec<_> = self
            .captures
            .iter()
            .map(|range| Some(offsets[range.start]?..offsets[range.end]?))
            .collect();
        if self.tail.is_some() {
            let mut j = offsets[prefix]?;
            let mut last = None;
            while j < text.len() {
                let start = j;
                for i in prefix..self.atoms.len() {
                    j = ends[i * width + j]?;
                }
                debug_assert!(j > start);
                last = Some(start..j);
            }
            captures.push(last);
        }
        Some(captures)
    }
}

impl Atom {
    fn end(&self, text: &[u8], j: usize, ends: &[Option<usize>], pos: usize) -> Option<usize> {
        let width = text.len() + 1;
        let atom = match self {
            Self::Optional(end) => {
                return (ends[pos + width].is_some() || ends[end * width + j].is_some())
                    .then_some(j);
            }
            Self::Single(atom) => atom,
            Self::Alternatives(choices) => {
                // Keep declaration order for ties.
                return choices.iter().find_map(|choice| {
                    (text[j..].starts_with(choice) && ends[pos + width + choice.len()].is_some())
                        .then_some(j + choice.len())
                });
            }
        };
        if j < text.len() && atom.class.contains(text[j]) {
            if atom.repeat
                && let Some(end) = ends[pos + 1]
            {
                return Some(end);
            }
            if ends[pos + width + 1].is_some() {
                return Some(j + 1);
            }
        }
        (atom.optional && ends[pos + width].is_some()).then_some(j)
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
        let Some(captures) = pattern.boundaries(text.as_bytes(), cells) else {
            return Ok(Head::Null);
        };
        let mut ids = Vec::new();
        for range in captures {
            let Some(range) = range else {
                self.charge(128)?;
                ids.push(self.push(Thunk::Done(Head::Null)));
                continue;
            };
            let capture = text
                .get(range)
                .ok_or(Error::Unsupported("non-UTF-8 match capture"))?;
            self.charge(128 + capture.len())?;
            ids.push(self.push(Thunk::Done(Head::String(capture.into()))));
        }
        Ok(Head::List(Rc::new(ids)))
    }
}
