use super::class::Class;
use super::{Eval, Head, Id, Thunk};
use crate::{Error, Result};
use std::{iter::Peekable, ops::Range, str::Bytes};

const MAX_PATTERN: usize = 1024;
const MAX_NESTING: usize = 16;
const META: &[u8] = br"\[{()^$?*+|.";
const INVALID: Error = Error::Unsupported("match regular expression");

struct Parser<'p, F> {
    bytes: Peekable<Bytes<'p>>,
    remaining: usize,
    captures: usize,
    charge: F,
}

#[derive(Default)]
struct Expression(Vec<Vec<Term>>);

enum Term {
    Byte(Class, Option<u8>),
    Capture(usize, Expression, Option<u8>),
    Begin,
    End,
}

impl Expression {
    // With greedy wildcards at both ends, a leftmost longest split
    // consumes the whole string whenever it matches. A mandatory atom
    // prevents a second, empty match at the end.
    fn spanning_split(&self) -> bool {
        let [terms] = self.0.as_slice() else {
            return false;
        };
        let mut required = false;
        for (i, term) in terms.iter().enumerate() {
            let Term::Capture(_, inner, None) = term else {
                return false;
            };
            let [atoms] = inner.0.as_slice() else {
                return false;
            };
            let wildcard =
                |atom: Option<&Term>| matches!(atom, Some(Term::Byte(Class::ANY, Some(b'*'))));
            if (i == 0 && !wildcard(atoms.first()))
                || (i + 1 == terms.len() && !wildcard(atoms.last()))
            {
                return false;
            }
            for atom in atoms {
                let Term::Byte(_, repeat) = atom else {
                    return false;
                };
                required |= matches!(repeat, None | Some(b'+'));
            }
        }
        required
    }
}

impl<F: FnMut(usize) -> Result<()>> Parser<'_, F> {
    fn count(&mut self) -> Result<usize> {
        let mut n = 0;
        let mut found = false;
        while let Some(digit) = self.bytes.next_if(u8::is_ascii_digit) {
            found = true;
            n = n * 10 + usize::from(digit - b'0');
            if n > MAX_PATTERN {
                return Err(Error::Limit);
            }
        }
        found.then_some(n).ok_or(INVALID)
    }

    fn quantifier(&mut self) -> Option<u8> {
        self.bytes.next_if(|b| matches!(b, b'?' | b'*' | b'+'))
    }

    fn expression(&mut self, depth: usize) -> Result<Expression> {
        if depth > MAX_NESTING {
            return Err(INVALID);
        }
        let mut expr = Expression::default();
        let mut terms = Vec::new();
        while let Some(byte) = self.bytes.next_if(|b| *b != b')') {
            let class = match byte {
                b'|' if !terms.is_empty() => {
                    expr.0.push(std::mem::take(&mut terms));
                    continue;
                }
                // As in Nix, anchors are assertions anywhere in a branch:
                // `a$$` matches `a`, `a$b` and `x(^a)` never match. A
                // quantifier after one is invalid, and the next byte
                // refuses it.
                b'^' => {
                    terms.push(Term::Begin);
                    continue;
                }
                b'$' => {
                    terms.push(Term::End);
                    continue;
                }
                b'(' => {
                    let id = self.captures;
                    self.captures += 1;
                    let inner = self.expression(depth + 1)?;
                    if self.bytes.next() != Some(b')') {
                        return Err(INVALID);
                    }
                    terms.push(Term::Capture(id, inner, self.quantifier()));
                    continue;
                }
                b'.' => Class::ANY,
                b'[' => Class::parse(&mut self.bytes)
                    .ok_or(Error::Unsupported("match bracket expression"))?,
                b'\\' => Class::literal(
                    self.bytes
                        .next()
                        .filter(|b| META.contains(b))
                        .ok_or(INVALID)?,
                ),
                _ if META.contains(&byte) => return Err(INVALID),
                _ => Class::literal(byte),
            };
            if self.bytes.next_if_eq(&b'{').is_some() {
                let min = self.count()?;
                let max = if self.bytes.next_if_eq(&b',').is_some() {
                    self.count()?
                } else {
                    min
                };
                if max == 0 || min > max || self.bytes.next() != Some(b'}') {
                    return Err(INVALID);
                }
                self.remaining = self.remaining.checked_sub(max - 1).ok_or(Error::Limit)?;
                (self.charge)(64 * (max - 1))?;
                terms.extend(
                    (0..max).map(|i| Term::Byte(class.clone(), (i >= min).then_some(b'?'))),
                );
            } else {
                terms.push(Term::Byte(class, self.quantifier()));
            }
        }
        if !expr.0.is_empty() && terms.is_empty() {
            return Err(INVALID);
        }
        expr.0.push(terms);
        Ok(expr)
    }
}

// Compile backwards so every branch ends at the same suffix. Split tries
// its first edge first, including the greedy edge of a quantifier.
enum Step {
    Accept,
    Byte(Class, usize),
    Split(usize, usize),
    Save(usize, usize),
    Anchor(bool, usize),
}

struct Pattern {
    steps: Vec<Step>,
    start: usize,
    captures: usize,
    order: Vec<usize>,
    whole_captures: usize,
}

impl Pattern {
    fn parse(pattern: &str, split: bool, charge: impl FnMut(usize) -> Result<()>) -> Result<Self> {
        if !pattern.is_ascii() || pattern.contains('\0') {
            return Err(INVALID);
        }
        let mut parser = Parser {
            bytes: pattern.bytes().peekable(),
            remaining: MAX_PATTERN.checked_sub(pattern.len()).ok_or(Error::Limit)?,
            captures: 0,
            charge,
        };
        let mut expr = parser.expression(0)?;
        if parser.bytes.next().is_some() || (split && !expr.spanning_split()) {
            return Err(INVALID);
        }
        // A capture enclosing the entire expression always participates
        // and spans the subject. Its endpoints need no table rows.
        let mut whole_captures = 0;
        while let [terms] = expr.0.as_mut_slice() {
            // Match always consumes the whole subject. Anchors around
            // this sole branch are redundant, even inside a full capture.
            if matches!(terms.first(), Some(Term::Begin)) {
                terms.remove(0);
            }
            if matches!(terms.last(), Some(Term::End)) {
                terms.pop();
            }
            let [Term::Capture(_, inner, None)] = terms.as_mut_slice() else {
                break;
            };
            whole_captures += 1;
            expr = std::mem::take(inner);
        }
        let mut result = Self {
            whole_captures,
            steps: vec![Step::Accept],
            start: 0,
            captures: parser.captures,
            order: Vec::new(),
        };
        result.start = result.compile(expr, 0);
        result.schedule()?;
        Ok(result)
    }

    fn push(&mut self, step: Step) -> usize {
        let id = self.steps.len();
        self.steps.push(step);
        id
    }

    fn compile(&mut self, expr: Expression, end: usize) -> usize {
        let mut fallback = None;
        for terms in expr.0.into_iter().rev() {
            let mut next = end;
            for term in terms.into_iter().rev() {
                let op = match &term {
                    Term::Byte(_, op) | Term::Capture(_, _, op) => *op,
                    _ => None,
                };
                let repeat = matches!(op, Some(b'*' | b'+'));
                let tail = if repeat {
                    self.push(Step::Accept)
                } else {
                    next
                };
                let body = match term {
                    Term::Byte(class, _) => self.push(Step::Byte(class, tail)),
                    Term::Capture(id, inner, _) => {
                        let close = self.push(Step::Save(2 * id + 1, tail));
                        let inner = self.compile(inner, close);
                        self.push(Step::Save(2 * id, inner))
                    }
                    Term::Begin => self.push(Step::Anchor(true, tail)),
                    Term::End => self.push(Step::Anchor(false, tail)),
                };
                if repeat {
                    self.steps[tail] = Step::Split(body, next);
                }
                next = match op {
                    Some(b'*') => tail,
                    Some(b'?') => self.push(Step::Split(body, next)),
                    _ => body,
                };
            }
            fallback = Some(if let Some(other) = fallback {
                self.push(Step::Split(next, other))
            } else {
                next
            });
        }
        fallback.unwrap_or(end)
    }

    // Byte edges use the next column. All other edges must be acyclic:
    // a cycle would repeat a group without consuming any text. Compute
    // the dependency order once, before forcing the subject.
    fn schedule(&mut self) -> Result<()> {
        let mut edges = vec![Vec::new(); self.steps.len()];
        let mut needed = vec![0u8; self.steps.len()];
        for (i, step) in self.steps.iter().enumerate() {
            let mut depends = |j: usize| {
                edges[j].push(i);
                needed[i] += 1;
            };
            match *step {
                Step::Split(x, y) => {
                    depends(x);
                    depends(y);
                }
                Step::Save(_, x) | Step::Anchor(_, x) => depends(x),
                Step::Byte(..) | Step::Accept => self.order.push(i),
            }
        }
        let mut i = 0;
        while i < self.order.len() {
            for &parent in &edges[self.order[i]] {
                needed[parent] -= 1;
                if needed[parent] == 0 {
                    self.order.push(parent);
                }
            }
            i += 1;
        }
        if self.order.len() != self.steps.len() {
            return Err(INVALID);
        }
        Ok(())
    }

    fn boundaries(&self, text: &[u8], cells: usize) -> Option<Vec<Option<Range<usize>>>> {
        // Can this instruction and offset finish the entire subject?
        let stride = self.steps.len();
        let mut ok = vec![false; cells];
        for pos in (0..=text.len()).rev() {
            let base = pos * stride;
            for &i in &self.order {
                ok[base + i] = match &self.steps[i] {
                    Step::Accept => pos == text.len(),
                    Step::Byte(c, next) => {
                        pos < text.len() && c.contains(text[pos]) && ok[base + stride + next]
                    }
                    Step::Split(x, y) => ok[base + x] || ok[base + y],
                    Step::Save(_, next) => ok[base + next],
                    Step::Anchor(begin, next) => {
                        pos == if *begin { 0 } else { text.len() } && ok[base + next]
                    }
                };
            }
        }
        if !ok[self.start] {
            return None;
        }
        // Only walk the winning path. A capture skipped by a later
        // iteration retains its most recent participating match.
        let mut slots = vec![[None; 2]; self.captures];
        slots[..self.whole_captures].fill([Some(0), Some(text.len())]);
        let mut i = self.start;
        let mut pos = 0;
        loop {
            i = match self.steps[i] {
                Step::Accept => break,
                Step::Byte(_, next) => {
                    pos += 1;
                    next
                }
                Step::Split(x, y) => {
                    if ok[pos * stride + x] {
                        x
                    } else {
                        y
                    }
                }
                Step::Save(slot, next) => {
                    slots[slot / 2][slot % 2] = Some(pos);
                    next
                }
                Step::Anchor(_, next) => next,
            };
        }
        Some(
            slots
                .into_iter()
                .map(|[start, end]| Some(start?..end?))
                .collect(),
        )
    }
}

impl<'a> Eval<'a> {
    pub(super) fn match_string(&mut self, pattern: Id, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::String(pattern) = self.force(pattern, depth)? else {
            return Err(Error::Type("string pattern for match"));
        };
        self.match_fields(&pattern, arg, depth, false)
    }

    pub(super) fn match_fields(
        &mut self,
        pattern: &str,
        arg: Id,
        depth: usize,
        split: bool,
    ) -> Result<Head<'a>> {
        if pattern.len() > MAX_PATTERN {
            return Err(Error::Limit);
        }
        self.charge(64 * pattern.len())?;
        let pattern =
            Pattern::parse(pattern, split, |amount| self.charge(amount)).map_err(|e| match e {
                Error::Unsupported(_) if split => Error::Unsupported("split regular expression"),
                other => other,
            })?;
        // Nix allows context on the subject only. Captures are plain strings.
        let Head::String(text) = self.force(arg, depth)?.without_context() else {
            return Err(Error::Type(if split {
                "string argument to split"
            } else {
                "string argument to match"
            }));
        };
        let width = text.len() + 1;
        let cells = width.checked_mul(pattern.steps.len()).ok_or(Error::Limit)?;
        // Precharge every cell. A split tests reachability in the same
        // column. Byte tests and capture writes do more work. In particular,
        // a byte, its greedy split and the accepting state still cost the
        // same 32 units per offset as a single repeated atom did previously.
        let work: usize = pattern
            .steps
            .iter()
            .map(|step| match step {
                Step::Accept | Step::Split(..) => 8,
                Step::Save(..) | Step::Anchor(..) | Step::Byte(..) => 16,
            })
            .sum();
        self.charge(width.checked_mul(work).ok_or(Error::Limit)?)?;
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
        Ok(self.list(ids))
    }
}
