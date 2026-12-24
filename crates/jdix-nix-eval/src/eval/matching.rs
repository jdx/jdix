use super::class::Class;
use super::{Eval, Head, Id, Thunk};
use crate::{Error, Result};
use std::{collections::BTreeMap, iter::Peekable, ops::Range, rc::Rc, str::Bytes};

const MAX_PATTERN: usize = 1024;
const MAX_NESTING: usize = 16;
// A flake applies a few patterns to thousands of names. At most 1024 bytes
// each, so the ones kept stay below 16 MiB whatever the work budget.
const MAX_PATTERNS: usize = 64;
const META: &[u8] = br"\[{()^$?*+|.";
const INVALID: Error = Error::Unsupported("match regular expression");

struct Parser<'p, F> {
    bytes: Peekable<Bytes<'p>>,
    remaining: usize,
    captures: usize,
    charge: F,
}

#[derive(Clone, Default)]
struct Expression(Vec<Vec<Term>>);

#[derive(Clone)]
enum Term {
    Byte(Class, Option<u8>),
    Capture(usize, Expression, Option<u8>),
    Begin,
    End,
}

impl Term {
    // About the pattern length that would spell this term without counts.
    fn len(&self) -> usize {
        match self {
            Self::Byte(_, op) => 1 + usize::from(op.is_some()),
            Self::Capture(_, inner, op) => {
                let branches = inner.0.iter();
                let inner: usize = branches
                    .map(|terms| 1 + terms.iter().map(Self::len).sum::<usize>())
                    .sum();
                2 + inner + usize::from(op.is_some())
            }
            Self::Begin | Self::End => 1,
        }
    }

    fn quantified(self, op: Option<u8>) -> Self {
        match self {
            Self::Byte(class, _) => Self::Byte(class, op),
            Self::Capture(id, inner, _) => Self::Capture(id, inner, op),
            anchor => anchor,
        }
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

    // As in Nix, `.*?` is an optional `.*`, not a lazy one. Stacked
    // quantifiers reduce to the one that allows the same repetitions.
    fn quantifier(&mut self) -> Option<u8> {
        let mut op = None;
        while let Some(next) = self.bytes.next_if(|b| matches!(b, b'?' | b'*' | b'+')) {
            op = Some(match op {
                Some(op) if op != next => b'*',
                _ => next,
            });
        }
        op
    }

    // Add an atom with the quantifier or count that follows it. A count spells
    // out its copies. Those of a group share one capture, which keeps the last
    // copy that took part, as in Nix.
    fn repeat(&mut self, atom: Term, terms: &mut Vec<Term>) -> Result<()> {
        if self.bytes.next_if_eq(&b'{').is_none() {
            let op = self.quantifier();
            terms.push(atom.quantified(op));
            return Ok(());
        }
        let min = self.count()?;
        // How many copies may be left out, or none for `{2,}`.
        let optional = if self.bytes.next_if_eq(&b',').is_none() {
            Some(0)
        } else if self.bytes.peek() == Some(&b'}') {
            None
        } else {
            Some(self.count()?.checked_sub(min).ok_or(INVALID)?)
        };
        let copies = min + optional.unwrap_or(1);
        if copies == 0 || self.bytes.next() != Some(b'}') {
            return Err(INVALID);
        }
        // Nested counts multiply, so pay for the copies before making them.
        let added = atom.len() * (copies - 1);
        self.remaining = self.remaining.checked_sub(added).ok_or(Error::Limit)?;
        (self.charge)(64 * added)?;
        let op = if optional.is_none() { b'*' } else { b'?' };
        terms.extend((0..copies).map(|i| atom.clone().quantified((i >= min).then_some(op))));
        Ok(())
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
                    self.repeat(Term::Capture(id, inner, None), &mut terms)?;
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
            self.repeat(Term::Byte(class, None), &mut terms)?;
        }
        if !expr.0.is_empty() && terms.is_empty() {
            return Err(INVALID);
        }
        expr.0.push(terms);
        Ok(expr)
    }
}

// Compile backwards so every branch ends at the same suffix. Split is a
// quantifier and tries its greedy edge first. Alt tries the left branch
// of an alternation first.
enum Step {
    Accept,
    Byte(Class, usize),
    Split(usize, usize),
    Alt(usize, usize),
    Save(usize, usize),
    Anchor(bool, usize),
}

// A search table entry for a state that reaches no accepting state.
const NO_MATCH: u32 = u32::MAX;
// At most 64 MiB of search table, whatever the work budget.
const MAX_SEARCH_CELLS: usize = 1 << 24;
// At most 64 MiB for the record of a match's visits, whatever the work budget.
const MAX_VISIT_CELLS: usize = 1 << 29;
// Untried edges and set captures a match may hold at once, 12 bytes at most each.
const MAX_PATH_ENTRIES: usize = 1 << 24;

/// The leftmost match at or after a position: its byte range, each
/// capture's range, and the number of steps its path took.
pub(super) struct Found {
    pub(super) range: Range<usize>,
    pub(super) captures: Vec<Option<Range<usize>>>,
    pub(super) steps: usize,
}

/// Compiled `match` patterns by their source.
pub(super) type Patterns = BTreeMap<Box<str>, Rc<Pattern>>;

pub(super) struct Pattern {
    steps: Vec<Step>,
    start: usize,
    captures: usize,
    order: Vec<usize>,
    whole_captures: usize,
}

impl Pattern {
    fn parse(pattern: &str, search: bool, charge: impl FnMut(usize) -> Result<()>) -> Result<Self> {
        if pattern.contains('\0') {
            return Err(INVALID);
        }
        let mut parser = Parser {
            bytes: pattern.bytes().peekable(),
            remaining: MAX_PATTERN.checked_sub(pattern.len()).ok_or(Error::Limit)?,
            captures: 0,
            charge,
        };
        let mut expr = parser.expression(0)?;
        if parser.bytes.next().is_some() {
            return Err(INVALID);
        }
        // A capture enclosing the entire expression always participates
        // and spans the subject. Its endpoints need no table rows. A search
        // matches only part of the subject.
        let mut whole_captures = 0;
        while !search && let [terms] = expr.0.as_mut_slice() {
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
                self.push(Step::Alt(next, other))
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
                Step::Split(x, y) | Step::Alt(x, y) => {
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

    // Follow the preferred edge first. The first path to finish the entire
    // subject is then the one Nix takes. Whether a state can finish depends
    // only on its offset, so a state reached again there has already failed.
    // Most states never meet most offsets: a literal prefix is one path.
    fn boundaries(
        &self,
        text: &[u8],
        mut charge: impl FnMut(usize) -> Result<()>,
    ) -> Result<Option<Vec<Option<Range<usize>>>>> {
        let stride = self.steps.len();
        let words = (text.len() + 1)
            .checked_mul(stride)
            .filter(|&cells| cells <= MAX_VISIT_CELLS)
            .ok_or(Error::Limit)?
            .div_ceil(64);
        charge(words.checked_mul(8).ok_or(Error::Limit)?)?;
        let small = |n: usize| u32::try_from(n).map_err(|_| Error::Limit);
        small(text.len())?;
        let mut seen = vec![0u64; words];
        // Untried edges, with the number of captures set before each.
        let mut untried = Vec::new();
        let mut saved = Vec::new();
        let (mut i, mut pos) = (self.start, 0);
        loop {
            // Pays for the visit and the one entry it can add below.
            charge(16)?;
            let full = untried.len() + saved.len() >= MAX_PATH_ENTRIES;
            let cell = pos * stride + i;
            let bit = 1 << (cell % 64);
            let fresh = seen[cell / 64] & bit == 0;
            seen[cell / 64] |= bit;
            let next = match self.steps[i] {
                _ if !fresh => None,
                Step::Accept if pos == text.len() => break,
                Step::Accept => None,
                Step::Byte(ref class, next) => (pos < text.len() && class.contains(text[pos]))
                    .then(|| {
                        pos += 1;
                        next
                    }),
                // Only these add an entry.
                Step::Split(..) | Step::Alt(..) | Step::Save(..) if full => {
                    return Err(Error::Limit);
                }
                Step::Split(x, y) | Step::Alt(x, y) => {
                    untried.push([small(y)?, small(pos)?, small(saved.len())?]);
                    Some(x)
                }
                Step::Save(slot, next) => {
                    saved.push([small(slot)?, small(pos)?]);
                    Some(next)
                }
                Step::Anchor(begin, next) => {
                    (pos == if begin { 0 } else { text.len() }).then_some(next)
                }
            };
            i = if let Some(next) = next {
                next
            } else {
                let Some([next, at, captures]) = untried.pop() else {
                    return Ok(None);
                };
                saved.truncate(captures as usize);
                pos = at as usize;
                next as usize
            };
        }
        // A capture skipped by a later iteration retains its most recent
        // participating match.
        let mut slots = vec![[None; 2]; self.captures];
        slots[..self.whole_captures].fill([Some(0), Some(text.len())]);
        for [slot, at] in saved {
            slots[slot as usize / 2][slot as usize % 2] = Some(at as usize);
        }
        Ok(Some(
            slots
                .into_iter()
                .map(|[start, end]| Some(start?..end?))
                .collect(),
        ))
    }
}

impl Pattern {
    // The end of the match each state and offset finds, searching like
    // libstdc++'s std::regex_search with POSIX extended syntax: a
    // depth-first search that keeps the longest match, the first one
    // found on ties. An alternation tries both branches. A quantifier
    // only stops repeating when the repeated branch finds no match at
    // all, so `a?(abc)?` finds only `a` in `abc`.
    fn ends(&self, text: &[u8]) -> Vec<u32> {
        let stride = self.steps.len();
        let mut ends = vec![NO_MATCH; (text.len() + 1) * stride];
        for pos in (0..=text.len()).rev() {
            let base = pos * stride;
            for &i in &self.order {
                ends[base + i] = match &self.steps[i] {
                    // Bounded by the caller's text length check.
                    Step::Accept => pos as u32,
                    Step::Byte(c, next) if pos < text.len() && c.contains(text[pos]) => {
                        ends[base + stride + next]
                    }
                    Step::Byte(..) => NO_MATCH,
                    Step::Split(x, y) if ends[base + x] == NO_MATCH => ends[base + y],
                    Step::Split(x, _) => ends[base + x],
                    Step::Alt(x, y) => match (ends[base + x], ends[base + y]) {
                        (NO_MATCH, other) | (other, NO_MATCH) => other,
                        (x, y) => x.max(y),
                    },
                    Step::Save(_, next) => ends[base + next],
                    Step::Anchor(begin, next) => {
                        if pos == if *begin { 0 } else { text.len() } {
                            ends[base + next]
                        } else {
                            NO_MATCH
                        }
                    }
                };
            }
        }
        ends
    }

    /// The leftmost match starting at or after `from`. Its captures follow
    /// the first path the search finds to the match's end.
    pub(super) fn search(&self, ends: &[u32], text: &[u8], from: usize) -> Option<Found> {
        let stride = self.steps.len();
        let first = (from..=text.len()).find(|&pos| ends[pos * stride + self.start] != NO_MATCH)?;
        let mut slots = vec![[None; 2]; self.captures];
        let (mut i, mut pos, mut steps) = (self.start, first, 0);
        loop {
            steps += 1;
            let end = ends[pos * stride + i];
            i = match self.steps[i] {
                Step::Accept => break,
                Step::Byte(_, next) => {
                    pos += 1;
                    next
                }
                Step::Split(x, y) | Step::Alt(x, y) => {
                    if ends[pos * stride + x] == end {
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
        Some(Found {
            range: first..pos,
            captures: slots
                .into_iter()
                .map(|[start, end]| Some(start?..end?))
                .collect(),
            steps,
        })
    }
}

impl<'a> Eval<'a> {
    pub(super) fn match_string(&mut self, pattern: Id, arg: Id, depth: usize) -> Result<Head<'a>> {
        let pattern = self
            .force(pattern, depth)?
            .plain_string("string pattern for match")?;
        let pattern = self.match_pattern(&pattern)?;
        // Nix allows context on the subject only. Captures are plain strings.
        let text = self
            .force(arg, depth)?
            .without_context()
            .plain_string("string argument to match")?;
        let found = pattern.boundaries(text.as_bytes(), |amount| self.charge(amount))?;
        let Some(captures) = found else {
            return Ok(Head::Null);
        };
        self.captures(&text, captures, "non-UTF-8 match capture")
    }

    fn match_pattern(&mut self, source: &str) -> Result<Rc<Pattern>> {
        // Finding one compares the source with a few others.
        self.charge(64 + source.len())?;
        if let Some(pattern) = self.patterns.get(source) {
            return Ok(pattern.clone());
        }
        let pattern = Rc::new(self.regex(source, false)?);
        if self.patterns.len() == MAX_PATTERNS {
            self.patterns.clear();
        }
        self.patterns.insert(source.into(), pattern.clone());
        Ok(pattern)
    }

    /// Parse a pattern for `match`, or for `split` to search with.
    pub(super) fn regex(&mut self, pattern: &str, search: bool) -> Result<Pattern> {
        if pattern.len() > MAX_PATTERN {
            return Err(Error::Limit);
        }
        self.charge(64 * pattern.len())?;
        Pattern::parse(pattern, search, |amount| self.charge(amount)).map_err(|e| match e {
            Error::Unsupported(_) if search => Error::Unsupported("split regular expression"),
            other => other,
        })
    }

    /// The search table for `split`, bounded in memory as well as work.
    pub(super) fn search_table(&mut self, pattern: &Pattern, text: &[u8]) -> Result<Vec<u32>> {
        let width = text.len() + 1;
        let cells = width.checked_mul(pattern.steps.len()).ok_or(Error::Limit)?;
        // Precharge every cell. A split tests reachability in the same
        // column. Byte tests and capture writes do more work.
        let work: usize = pattern
            .steps
            .iter()
            .map(|step| match step {
                Step::Accept | Step::Split(..) | Step::Alt(..) => 8,
                Step::Save(..) | Step::Anchor(..) | Step::Byte(..) => 16,
            })
            .sum();
        self.charge(width.checked_mul(work).ok_or(Error::Limit)?)?;
        if cells > MAX_SEARCH_CELLS || text.len() >= NO_MATCH as usize {
            return Err(Error::Limit);
        }
        Ok(pattern.ends(text))
    }

    /// Captures as strings, or null where a group didn't participate.
    pub(super) fn captures(
        &mut self,
        text: &str,
        captures: Vec<Option<Range<usize>>>,
        invalid: &'static str,
    ) -> Result<Head<'a>> {
        let mut ids = Vec::new();
        for range in captures {
            let Some(range) = range else {
                self.charge(128)?;
                ids.push(self.push(Thunk::Done(Head::Null)));
                continue;
            };
            let capture = bytes(text, range).ok_or(Error::Unsupported(invalid))?;
            self.charge(128 + capture.len())?;
            self.count_text(capture.len())?;
            ids.push(self.push(Thunk::Done(Head::String(capture.into()))));
        }
        Ok(self.list(ids))
    }
}

/// A range of a subject. Nix compares bytes, so a nonempty range must
/// still hold whole characters. An empty one can fall inside a character.
pub(super) fn bytes(text: &str, range: Range<usize>) -> Option<&str> {
    if range.is_empty() {
        return Some("");
    }
    text.get(range)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_the_memory_of_a_match_whatever_the_work_budget() {
        let free = |_| Ok(());
        let run = |pattern: &str, len: usize| {
            let pattern = Pattern::parse(pattern, false, free).unwrap();
            let cells = (len + 1) * pattern.steps.len();
            (cells, pattern.boundaries(&vec![b'a'; len], free))
        };
        // The first byte fails, so only the record of visits is large.
        let wide = format!("b{}", "a?".repeat(400));
        let (cells, fits) = run(&wide, 1 << 19);
        assert!(cells <= MAX_VISIT_CELLS);
        assert!(matches!(fits, Ok(None)));
        let (cells, refused) = run(&wide, 1 << 20);
        assert!(cells > MAX_VISIT_CELLS);
        assert!(matches!(refused, Err(Error::Limit)));

        // Each repetition leaves one untried edge behind.
        // A full path may still end or fail.
        assert!(matches!(run("a*", MAX_PATH_ENTRIES - 1).1, Ok(Some(_))));
        assert!(matches!(run("a*b", MAX_PATH_ENTRIES - 1).1, Ok(None)));
        let (cells, refused) = run("a*", MAX_PATH_ENTRIES);
        assert!(cells <= MAX_VISIT_CELLS);
        assert!(matches!(refused, Err(Error::Limit)));
    }
}
