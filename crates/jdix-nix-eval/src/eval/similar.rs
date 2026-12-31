//! What to suggest for a name that isn't there. This runs once evaluation has failed. It
//! only looks at values that are evaluated already, and at the names that a set in the
//! source has, so it evaluates and fetches nothing and cannot fail.
use super::{Env, Eval, Fields, Frame, Head, Id, Rc, Thunk};
use crate::Error;
use crate::parse::{Binding, Bindings, Expr};
use crate::suggestions::{Similar, Suggestion, Suggestions, is_system};

/// Where a name was looked up last without finding it.
pub(super) enum Miss<'a> {
    Field(Rc<Fields<'a>>),
    /// A variable, which one of the `with` around it could have.
    Variable(Env<'a>),
}

/// The names of a set whose value may not be known yet.
#[derive(Clone)]
enum Names<'a> {
    Known(Rc<Fields<'a>>),
    Source(&'a Bindings),
}

enum Value<'a> {
    Set(Names<'a>),
    /// Something else, or not evaluated yet.
    Unknown,
}

/// What a flake has for other systems.
#[derive(Default)]
struct Elsewhere {
    /// Those that have the attribute.
    systems: Vec<String>,
    /// Whether others can have it too, which only evaluating them would tell.
    maybe_more: bool,
    /// The first group without this system, with those that it has.
    group: Option<(String, Vec<String>)>,
    /// Whether a group has this system.
    here: bool,
    /// Whether there is more than `group` can say: a group with other systems, or a name that
    /// may be one of a system.
    unclear: bool,
}

impl<'a> Eval<'a> {
    pub(super) fn missed(&mut self, set: &Head<'a>) {
        if let Head::Set(fields) = set {
            self.miss = Some(Miss::Field(fields.clone()));
        }
    }

    /// Add what there is to suggest for `error`, which ended the evaluation. It needs its
    /// position, which callers see too. Not for an error of [Self::suggest_attribute].
    pub(super) fn suggest(&self, error: &Error, suggestions: Option<&Suggestions>) {
        let Some(suggestions) = suggestions else {
            return;
        };
        let root = error.root();
        let (Error::Missing(name) | Error::Undefined(name)) = root else {
            return;
        };
        let mut similar = Similar::new(name);
        let mut add = |other: &str| {
            // The same name means that the error is about another set.
            similar.add(other, || (other != name).then(|| other.to_owned()));
            similar.has_room()
        };
        match (root, &self.miss) {
            (Error::Missing(_), Some(Miss::Field(fields))) => {
                self.names(fields).all(add);
            }
            (Error::Undefined(_), Some(Miss::Variable(env))) => {
                for scope in super::variables::frames(env) {
                    let more = match &scope.frame {
                        Frame::With(id) => match self.value(*id) {
                            Value::Set(Names::Known(fields)) => self.names(&fields).all(&mut add),
                            _ => true,
                        },
                        Frame::Let(fields, _) => fields.named.iter().all(|(name, _)| add(name)),
                        Frame::Argument(name, _) => add(name),
                        Frame::Pattern(fields) => fields.iter().all(|(name, _)| add(name)),
                        Frame::Shared(fields) | Frame::Import(fields) => {
                            // Not the internal ones, such as `__sub`.
                            (self.names(fields).filter(|name| !name.starts_with("__")))
                                .all(&mut add)
                        }
                    };
                    if !more {
                        break;
                    }
                }
            }
            _ => {}
        }
        suggestions.add(error, similar.finish().map(Suggestion::SimilarNames));
    }

    /// Without those that Nix might not have. The evaluation has failed, so
    /// there is no result that depends on them.
    fn names<'s>(&'s self, fields: &'s Fields<'a>) -> impl Iterator<Item = &'s str> {
        (fields.iter_unobserved())
            .filter(|(_, id)| !self.is_optional(*id))
            .filter_map(|(name, _)| name.as_str())
    }

    /// The same for `error` about an attribute of the flake with these `outputs`.
    /// `typed` is what the user named, `None` for the default, and `candidates` are the
    /// paths that `system` made of it.
    pub(super) fn suggest_attribute(
        &self,
        error: &Error,
        outputs: &Head<'a>,
        (system, typed): (&str, Option<&str>),
        suggestions: Option<&Suggestions>,
    ) {
        if let (Some(suggestions), Error::MissingAttribute(candidates)) = (suggestions, error) {
            let found = self.like(outputs, system, typed, candidates);
            suggestions.add(error, found);
        }
    }

    fn like(
        &self,
        outputs: &Head<'a>,
        system: &str,
        typed: Option<&str>,
        candidates: &[String],
    ) -> Option<Suggestion> {
        let Head::Set(outputs) = outputs else {
            return None;
        };
        let typed = typed
            .filter(|path| !path.is_empty())
            .map(|path| path.strip_prefix('.').unwrap_or(path));
        let wanted = match typed {
            Some(path) => super::closure::components(path).ok()?,
            None => Vec::new(),
        };
        let mut elsewhere = Elsewhere::default();
        // How far the typed path got, and the best names for its next part.
        let mut similar: Option<(usize, Similar)> = None;
        for candidate in candidates {
            let path = super::closure::components(candidate).ok()?;
            // How much of it the user didn't type.
            let own = match typed {
                Some(_) => path.len() - wanted.len().min(path.len()),
                None => path.len(),
            };
            if let ([group, of, rest @ ..], 1..) = (&path[..], own)
                && *of == system
            {
                match self.field(&Names::Known(outputs.clone()), group) {
                    Some(Value::Set(names)) => {
                        self.elsewhere(&names, (group, system), rest, &mut elsewhere);
                    }
                    Some(Value::Unknown) => elsewhere.maybe_more = true,
                    None => {}
                }
            }
            let mut names = Names::Known(outputs.clone());
            for (i, part) in path.iter().enumerate() {
                match self.field(&names, part) {
                    Some(Value::Set(next)) => names = next,
                    Some(Value::Unknown) => break,
                    None if i < own => break,
                    None => {
                        let at = i - own;
                        if similar.as_ref().is_none_or(|(furthest, _)| at > *furthest) {
                            similar = Some((at, Similar::new(part)));
                        }
                        if let Some((furthest, best)) = &mut similar
                            && at == *furthest
                        {
                            self.compare(&names, &path[own..], at, best);
                        }
                        break;
                    }
                }
            }
        }
        if !elsewhere.systems.is_empty() {
            elsewhere.systems.sort();
            elsewhere.systems.dedup();
            return Some(Suggestion::OtherSystems {
                name: typed.unwrap_or("the default").to_owned(),
                systems: elsewhere.systems,
                only: !elsewhere.maybe_more,
            });
        }
        if let Some(found) = similar.and_then(|(_, best)| best.finish()) {
            return Some(Suggestion::SimilarPaths(found));
        }
        let clear = !elsewhere.here && !elsewhere.unclear;
        let (group, systems) = elsewhere.group.filter(|_| clear)?;
        Some(Suggestion::NotForSystem { group, systems })
    }

    /// Compare the part `at` of `path` with the names of the set that should have it.
    fn compare(&self, names: &Names<'a>, path: &[&str], at: usize, best: &mut Similar) {
        let mut each = |name: &str| {
            best.add(name, || {
                let after = path[at + 1..].iter().copied();
                let rest = match self.has(names, std::iter::once(name).chain(after.clone())) {
                    Some(true) => after,
                    // Its attributes aren't known. It can still be the right one.
                    None => path[..0].iter().copied(),
                    Some(false) => return None,
                };
                let parts = path[..at].iter().copied();
                let all = parts.chain([name]).chain(rest);
                Some(all.map(quoted).collect::<Vec<_>>().join("."))
            });
            best.has_room()
        };
        match names {
            Names::Known(fields) => {
                self.names(fields).all(each);
            }
            Names::Source(bindings) => {
                bindings.named.keys().all(|name| each(name));
            }
        }
    }

    /// Note for which other systems `names`, which is `group`, has the attribute `rest`.
    fn elsewhere(
        &self,
        names: &Names<'a>,
        (group, system): (&str, &str),
        rest: &[&str],
        found: &mut Elsewhere,
    ) {
        if self.field(names, system).is_some() {
            found.here = true;
        }
        // Every system has a dash in its name, also those that [is_system] doesn't know.
        let is_other = |name: &str| name != system && name.contains('-');
        let others: Vec<String> = match names {
            // As in `names`, only for the message of an error.
            Names::Known(fields) => (fields.iter_unobserved())
                .filter_map(|(name, _)| name.as_str())
                .filter(|name| is_other(name))
                .map(str::to_owned)
                .collect(),
            Names::Source(bindings) => (bindings.named.keys())
                .filter(|name| is_other(name))
                .cloned()
                .collect(),
        };
        let (systems, unknown): (Vec<_>, Vec<_>) =
            others.into_iter().partition(|name| is_system(name));
        if !unknown.is_empty() {
            found.maybe_more = true;
            found.unclear = true;
        }
        for other in &systems {
            let path = std::iter::once(other.as_str()).chain(rest.iter().copied());
            match self.has(names, path) {
                Some(true) => found.systems.push(other.clone()),
                Some(false) => {}
                None => found.maybe_more = true,
            }
        }
        match &found.group {
            _ if systems.is_empty() => {}
            None => found.group = Some((group.to_owned(), systems)),
            Some((_, first)) => found.unclear |= systems != *first,
        }
    }

    /// Whether a set has the attribute `path`. `None` if that isn't known.
    fn has<'p>(&self, names: &Names<'a>, path: impl Iterator<Item = &'p str>) -> Option<bool> {
        let mut value = Value::Set(names.clone());
        for part in path {
            let Value::Set(names) = &value else {
                return None;
            };
            match self.field(names, part) {
                Some(next) => value = next,
                None => return Some(false),
            }
        }
        Some(true)
    }

    fn field(&self, names: &Names<'a>, name: &str) -> Option<Value<'a>> {
        match names {
            Names::Known(fields) => {
                let mut range = 0..fields.len();
                while !range.is_empty() {
                    let middle = range.start.midpoint(range.end);
                    let (other, id) = &fields[middle];
                    match name.as_bytes().cmp(other.as_bytes()) {
                        std::cmp::Ordering::Equal => return Some(self.value(*id)),
                        std::cmp::Ordering::Less => range.end = middle,
                        std::cmp::Ordering::Greater => range.start = middle + 1,
                    }
                }
                None
            }
            Names::Source(bindings) => {
                let (binding, _) = bindings.named.get(name)?;
                Some(match binding {
                    Binding::Value(expr) => in_source(expr),
                    _ => Value::Unknown,
                })
            }
        }
    }

    fn value(&self, mut id: Id) -> Value<'a> {
        for _ in 0..64 {
            match &self.heap[id] {
                Thunk::Alias(target) => id = *target,
                Thunk::Done(Head::Set(fields)) => {
                    return Value::Set(Names::Known(fields.clone()));
                }
                Thunk::Pending(expr, _) => return in_source(expr),
                _ => break,
            }
        }
        Value::Unknown
    }
}

/// A set that is written out, whose names are known without evaluating it.
fn in_source(expr: &Expr) -> Value<'_> {
    match expr {
        Expr::Set { fields, .. } if fields.dynamic.is_empty() => Value::Set(Names::Source(fields)),
        _ => Value::Unknown,
    }
}

fn quoted(name: &str) -> String {
    match name.contains('.') {
        true => format!("\"{name}\""),
        false => name.to_owned(),
    }
}
