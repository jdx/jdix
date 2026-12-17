use super::class::Class;
use super::{Eval, Head, Id, Thunk};
use crate::{Error, Result};
use std::ops::Range;
use std::rc::Rc;

enum Atom {
    // Separate a quantified capture's start offset from the preceding
    // capture's end. An optional capture can jump over its entire body.
    Enter { skip: Option<usize> },
    // The first branch of ($|expr) can match only at the subject's end.
    EndOr { end: usize },
    // A loop always passes a mandatory byte before it can return here.
    Repeat { start: usize, required: usize },
    Single(Single),
    Alternatives(Vec<Choice>),
}

struct Single {
    class: Class,
    optional: bool,
    repeat: bool,
}

struct Pattern {
    atoms: Vec<Atom>,
    alternative_bytes: usize,
    captures: Vec<Range<usize>>,
}

const MAX_PATTERN: usize = 1024;
const META: &[u8] = br"\[{()^$?*+|.";

// A branch is a nonempty sequence of literal bytes and single-byte
// wildcards (None). Leave other groups to the normal parser, including
// brackets containing a literal pipe.
type Choice = Vec<Option<u8>>;

fn choices(rest: &str) -> Option<(usize, Vec<Choice>)> {
    let mut bytes = rest.bytes();
    let mut choices = Vec::new();
    let mut choice = Vec::new();
    loop {
        match bytes.next()? {
            b'\\' => choice.push(Some(bytes.next().filter(|b| META.contains(b))?)),
            b'|' if !choice.is_empty() => choices.push(std::mem::take(&mut choice)),
            b')' if !choices.is_empty() && !choice.is_empty() => {
                choices.push(choice);
                return Some((rest.len() - bytes.len() - 1, choices));
            }
            b'.' => choice.push(None),
            b if META.contains(&b) => return None,
            b => choice.push(Some(b)),
        }
    }
}

impl Pattern {
    fn parse(pattern: &str, mut charge: impl FnMut(usize) -> Result<()>) -> Result<Self> {
        let unsupported = Error::Unsupported("match regular expression");
        if !pattern.is_ascii() || pattern.contains('\0') {
            return Err(unsupported);
        }
        // The pattern already accounts for at most one atom per byte.
        // Reserve extra rows for exact counts before expanding any atom.
        let mut remaining = MAX_PATTERN.checked_sub(pattern.len()).ok_or(Error::Limit)?;
        // match requires the entire subject, so one leading anchor is
        // redundant. Keep interior and escaped carets for the parser.
        let pattern = pattern.strip_prefix('^').unwrap_or(pattern);
        let mut bytes = pattern.bytes().peekable();
        let mut captures = Vec::new();
        let mut atoms = Vec::with_capacity(pattern.len());
        let mut open = Vec::new();
        let mut alternative_bytes = 0;
        while let Some(byte) = bytes.next() {
            let class = match byte {
                // A final unescaped anchor is redundant for a whole match.
                b'$' if open.is_empty() && bytes.len() == 0 => break,
                b'(' if open.len() < 2 => {
                    let start = atoms.len();
                    // Number captures by opening parenthesis. Reserve an
                    // entry row before any child so an optional parent
                    // can skip its body without moving child jumps.
                    open.push((start, captures.len()));
                    captures.push(start..start);
                    atoms.push(Atom::Enter { skip: None });
                    let rest = &pattern[pattern.len() - bytes.len()..];
                    if rest.starts_with("$|") {
                        bytes.nth(1);
                        atoms[start] = Atom::EndOr { end: 0 };
                    } else if let Some((length, choices)) = choices(rest) {
                        alternative_bytes += length;
                        atoms.push(Atom::Alternatives(choices));
                        // Let the usual closing parenthesis handle the capture.
                        bytes.nth(length - 1);
                    }
                    continue;
                }
                b')' => {
                    let Some((start, index)) = open.pop() else {
                        return Err(unsupported);
                    };
                    if matches!(atoms[start], Atom::EndOr { .. }) {
                        let end = atoms.len();
                        if start + 1 == end {
                            return Err(unsupported);
                        }
                        atoms[start] = Atom::EndOr { end };
                        captures[index] = start..end;
                        continue;
                    }
                    if let Some(op) = bytes.next_if(|b| matches!(b, b'*' | b'+' | b'?')) {
                        let repeat = op != b'?';
                        // The loop solver needs a flat body. In particular
                        // it cannot infer a mandatory byte inside a group.
                        if repeat && (!open.is_empty() || index + 1 != captures.len()) {
                            return Err(unsupported);
                        }
                        let end = atoms.len();
                        let skip = (op != b'+').then_some(end + usize::from(repeat));
                        atoms[start] = Atom::Enter { skip };
                        // An empty optional body always participates when
                        // reached. Keep its entry offset: the endpoint can
                        // also be the target of a skipped enclosing group.
                        captures[index] = if start + 1 == end {
                            start..end
                        } else {
                            start + 1..end
                        };
                        if repeat {
                            // Reject nullable bodies. Their final iteration
                            // can be empty and would create a zero-byte cycle.
                            let start = start + 1;
                            let required = (start..end).find(|&i| {
                                matches!(&atoms[i], Atom::Single(single) if !single.optional)
                            }).ok_or(unsupported.clone())?;
                            atoms.push(Atom::Repeat { start, required });
                        }
                    } else {
                        // Avoid another table row for ordinary flat captures.
                        // A nested capture needs its own entry even when
                        // empty, to distinguish a skipped parent from a
                        // successful zero-length match.
                        if open.is_empty() && index + 1 == captures.len() {
                            atoms.remove(start);
                        }
                        captures[index] = start..atoms.len();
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
            if bytes.next_if_eq(&b'{').is_some() {
                let mut n = 0usize;
                while let Some(digit) = bytes.next_if(u8::is_ascii_digit) {
                    n = n * 10 + usize::from(digit - b'0');
                    if n > MAX_PATTERN {
                        return Err(Error::Limit);
                    }
                }
                if n == 0 || bytes.next() != Some(b'}') {
                    return Err(unsupported);
                }
                remaining = remaining.checked_sub(n - 1).ok_or(Error::Limit)?;
                charge(64 * (n - 1))?;
                atoms.extend((0..n).map(|_| {
                    Atom::Single(Single {
                        class: class.clone(),
                        optional: false,
                        repeat: false,
                    })
                }));
                continue;
            }
            let quantifier = bytes.next_if(|b| matches!(b, b'?' | b'*' | b'+'));
            atoms.push(Atom::Single(Single {
                class,
                optional: matches!(quantifier, Some(b'?' | b'*')),
                repeat: matches!(quantifier, Some(b'+' | b'*')),
            }));
        }
        if !open.is_empty() {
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
    fn boundaries(&self, text: &[u8], cells: usize) -> Option<Vec<Option<Range<usize>>>> {
        let width = text.len() + 1;
        let mut ends = vec![None; cells];
        ends[cells - 1] = Some(text.len());
        let mut row = self.atoms.len();
        while row > 0 {
            row -= 1;
            if let Atom::Repeat { start, required } = self.atoms[row] {
                // The suffix after the loop is already known. At each byte
                // compute the mandatory atom first, using only later columns.
                // Its entry then determines whether the loop can repeat,
                // even if the body ends with optional atoms.
                for j in (0..width).rev() {
                    for i in (start..=required).rev().chain((required + 1..=row).rev()) {
                        let pos = i * width + j;
                        ends[pos] = self.atoms[i].end(text, j, &ends, pos);
                    }
                }
                row = start;
            } else {
                for j in (0..width).rev() {
                    let pos = row * width + j;
                    ends[pos] = self.atoms[row].end(text, j, &ends, pos);
                }
            }
        }
        ends[0]?;
        let mut offsets = vec![Some(0)];
        while offsets.len() <= self.atoms.len() {
            let i = offsets.len() - 1;
            let j = offsets[i]?;
            match self.atoms[i] {
                Atom::Enter { skip: Some(end) } if ends[(i + 1) * width + j].is_none() => {
                    // Skipping differs from participating with an empty match.
                    offsets.resize(end, None);
                }
                Atom::EndOr { end } if j == text.len() => {
                    // The first alternative won. Keep this capture's two
                    // endpoints and mark the entire second branch absent.
                    offsets.resize(end, None);
                }
                Atom::Repeat { start, .. } if ends[start * width + j].is_some() => {
                    // Prefer another iteration to the suffix whenever both
                    // can finish. Keep offsets only for the final iteration.
                    offsets.truncate(start);
                }
                _ => {}
            }
            offsets.push(Some(ends[i * width + j]?));
        }
        Some(
            self.captures
                .iter()
                .map(|range| Some(offsets[range.start]?..offsets[range.end]?))
                .collect(),
        )
    }
}

impl Atom {
    fn end(&self, text: &[u8], j: usize, ends: &[Option<usize>], pos: usize) -> Option<usize> {
        let width = text.len() + 1;
        let atom = match self {
            Self::Enter { skip } => {
                return (ends[pos + width].is_some()
                    || skip.is_some_and(|end| ends[end * width + j].is_some()))
                .then_some(j);
            }
            Self::EndOr { end } => {
                let suffix = if j == text.len() {
                    end * width + j
                } else {
                    pos + width
                };
                return ends[suffix].is_some().then_some(j);
            }
            Self::Repeat { start, .. } => {
                return (ends[start * width + j].is_some() || ends[pos + width].is_some())
                    .then_some(j);
            }
            Self::Single(atom) => atom,
            Self::Alternatives(choices) => {
                // Keep declaration order for ties.
                return choices.iter().find_map(|choice| {
                    (text[j..]
                        .get(..choice.len())?
                        .iter()
                        .zip(choice)
                        .all(|(byte, expected)| expected.is_none_or(|c| c == *byte))
                        && ends[pos + width + choice.len()].is_some())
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
        if pattern.len() > MAX_PATTERN {
            return Err(Error::Limit);
        }
        self.charge(64 * pattern.len())?;
        let pattern = Pattern::parse(&pattern, |amount| self.charge(amount))?;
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
