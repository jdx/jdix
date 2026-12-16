mod attributes;
mod builtins;
mod equality;
mod imports;
mod validate;
mod values;

use crate::bundle::{Bundle, SourcePath};
use crate::parse::{Binding, Bindings, Expr, Param};
use crate::{Error, Result, Value};
use attributes::Access;
use builtins::Primitive;
use imports::Imports;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::rc::Rc;
use validate::validate;

// Environments and attribute sets only hold indices into the evaluation's
// thunk arena. Even mutually recursive closures are released with the arena.
type Id = usize;
const MAX_EVAL_DEPTH: usize = 96;
// Sorted for metered binary search. Only computed names need owned storage.
type Fields<'a> = Vec<(Cow<'a, str>, Id)>;
type Env<'a> = Rc<Scope<'a>>;

#[derive(Default)]
struct Scope<'a> {
    parent: Option<Env<'a>>,
    with_source: Option<Id>,
    fields: Rc<Fields<'a>>,
}

impl<'a> Scope<'a> {
    fn extend(self: &Rc<Self>, fields: Rc<Fields<'a>>) -> Env<'a> {
        Rc::new(Self {
            parent: Some(self.clone()),
            with_source: None,
            fields,
        })
    }
}

#[derive(Clone)]
enum Thunk<'a> {
    Pending(&'a Expr, Env<'a>),
    Inherited(Id, &'a str),
    Mapped { function: Id, argument: Id },
    // A forced variable alias points directly at the memoized target. Nested
    // equality distinguishes a shared value from two equivalent expressions.
    Alias(Id),
    Unsupported(&'static str),
    Busy,
    Done(Head<'a>),
}

#[derive(Clone)]
enum Head<'a> {
    Null,
    Bool(bool),
    Int(i64),
    String(Rc<str>),
    Path(&'a SourcePath),
    Set(Rc<Fields<'a>>),
    List(Rc<Vec<Id>>),
    Builtins,
    Primitive(Primitive),
    Recipe(Id),
    Closure(&'a Param, &'a Expr, Env<'a>),
}

struct Eval<'a> {
    heap: Vec<Thunk<'a>>,
    budget: usize,
    planning: bool,
    imports: Option<Imports<'a>>,
}

pub(crate) fn run(
    expr: &Expr,
    inputs: Option<&BTreeMap<String, Value>>,
    path: &[&str],
) -> Result<Value> {
    let (mut eval, globals) = Eval::new(expr, false, None)?;
    let mut head = eval.evaluate(expr, &globals, 0)?;
    if let Some(inputs) = inputs {
        let outputs = eval.select(head, "outputs", 0)?;
        let args = eval.input_set(inputs, 0)?;
        let id = eval.push(Thunk::Done(args));
        head = eval.apply(outputs, id, 0)?;
        for name in path {
            head = eval.select(head, name, 0)?;
        }
    }
    eval.materialize(head, &mut Vec::new())
}

pub(crate) fn package(
    expr: &Expr,
    bundle: Option<&Bundle<'_>>,
    system: &str,
    name: &str,
) -> Result<Value> {
    let (mut eval, globals) = Eval::new(expr, true, bundle)?;
    let root = eval.evaluate(expr, &globals, 0)?;
    let outputs = eval.select(root, "outputs", 0)?;
    // Root-only flakes can bind self, but reading it needs the recursive graph.
    let this = eval.push(Thunk::Unsupported("recursive flake self"));
    let args = eval.push(Thunk::Done(Head::Set(Rc::new(vec![("self".into(), this)]))));
    let mut result = eval.apply(outputs, args, 0)?;
    for component in ["packages", system, name] {
        result = eval.select(result, component, 0)?;
    }
    let Head::Recipe(id) = result else {
        return Err(Error::Type("derivation package"));
    };
    let attrs = eval.force(id, 0)?;
    eval.materialize(attrs, &mut Vec::new())
}

impl<'a> Eval<'a> {
    fn new(expr: &Expr, planning: bool, bundle: Option<&'a Bundle<'a>>) -> Result<(Self, Env<'a>)> {
        // Globals are lexical bindings too. They take precedence over with.
        let mut eval = Self {
            heap: Vec::new(),
            budget: 8 * 1024 * 1024,
            planning,
            imports: None,
        };
        let globals = BTreeMap::from([
            ("builtins", Thunk::Done(Head::Builtins)),
            (
                "derivation",
                if planning {
                    Thunk::Done(Head::Primitive(Primitive::Derivation))
                } else {
                    Thunk::Unsupported("built-in")
                },
            ),
            ("false", Thunk::Done(Head::Bool(false))),
            (
                "import",
                if bundle.is_some() {
                    Thunk::Done(Head::Primitive(Primitive::Import))
                } else {
                    Thunk::Unsupported("built-in")
                },
            ),
            ("map", Thunk::Done(Head::Primitive(Primitive::Map(None)))),
            ("null", Thunk::Done(Head::Null)),
            ("throw", Thunk::Done(Head::Primitive(Primitive::Throw))),
            (
                "toString",
                Thunk::Done(Head::Primitive(Primitive::ToString)),
            ),
            ("true", Thunk::Done(Head::Bool(true))),
        ]);
        validate(expr, &mut vec![globals.keys().copied().collect()])?;
        let fields = globals
            .into_iter()
            .map(|(name, thunk)| (name.into(), eval.push(thunk)))
            .collect();
        let scope = Rc::new(Scope {
            fields: Rc::new(fields),
            ..Scope::default()
        });
        eval.imports = bundle.map(|bundle| Imports::new(bundle, scope.clone()));
        Ok((eval, scope))
    }

    // Bound work, including expansion of shared subtrees and repeated concatenation.
    fn charge(&mut self, cost: usize) -> Result<()> {
        self.budget = self.budget.checked_sub(cost).ok_or(Error::Limit)?;
        Ok(())
    }

    // Account for copying a field and comparing keys along the insertion path.
    fn charge_insert(&mut self, name: &str, count: usize) -> Result<()> {
        self.charge(128 + name.len() * (2 + (count + 1).ilog2() as usize))
    }

    // Charge before each comparison, including repeated long common prefixes.
    fn lookup(&mut self, mut fields: &[(Cow<'_, str>, Id)], name: &str) -> Result<Option<Id>> {
        while !fields.is_empty() {
            let mid = fields.len() / 2;
            let (key, id) = &fields[mid];
            self.charge(1 + key.len().min(name.len()))?;
            match name.cmp(key) {
                Ordering::Equal => return Ok(Some(*id)),
                Ordering::Less => fields = &fields[..mid],
                Ordering::Greater => fields = &fields[mid + 1..],
            }
        }
        Ok(None)
    }

    fn push(&mut self, thunk: Thunk<'a>) -> Id {
        let id = self.heap.len();
        self.heap.push(thunk);
        id
    }

    fn lexical(&mut self, name: &str, env: &Env<'a>) -> Result<Option<Id>> {
        let frames = std::iter::successors(Some(env.as_ref()), |scope| scope.parent.as_deref());
        for frame in frames {
            if let Some(id) = self.lookup(&frame.fields, name)? {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    fn resolve_with(&mut self, name: &str, env: &Env<'a>, depth: usize) -> Result<Head<'a>> {
        let frames = std::iter::successors(Some(env.as_ref()), |scope| scope.parent.as_deref());
        // Only consult the nearest dynamic scopes after all lexical bindings
        // have been checked, and only demand a scope as far as a set.
        for source in frames.filter_map(|scope| scope.with_source) {
            let set = self.force(source, depth)?;
            match set {
                Head::Set(fields) => {
                    if let Some(id) = self.lookup(&fields, name)? {
                        return self.force(id, depth);
                    }
                }
                Head::Builtins => return self.select(set, name, depth),
                Head::Recipe(_) => {
                    return Err(Error::Unsupported("derivation attribute selection"));
                }
                _ => return Err(Error::Type("attribute set in with")),
            }
        }
        Err(Error::Undefined(name.into()))
    }

    fn identity(&self, id: Id) -> Id {
        match self.heap[id] {
            Thunk::Alias(target) => target,
            _ => id,
        }
    }

    fn force(&mut self, id: Id, depth: usize) -> Result<Head<'a>> {
        let result = match self.heap[id].clone() {
            Thunk::Unsupported(feature) => return Err(Error::Unsupported(feature)),
            Thunk::Alias(target) => return self.force(target, depth),
            Thunk::Busy => return Err(Error::Recursion),
            Thunk::Done(value) => return Ok(value),
            Thunk::Pending(Expr::Var(name), env) => {
                if depth + 1 >= MAX_EVAL_DEPTH {
                    return Err(Error::Limit);
                }
                self.charge(128)?;
                self.heap[id] = Thunk::Busy;
                if let Some(target) = self.lexical(name, &env)? {
                    let value = self.force(target, depth + 1)?;
                    self.heap[id] = Thunk::Alias(self.identity(target));
                    return Ok(value);
                }
                // Each dynamic lookup is a distinct expression, even when
                // two lookups happen to choose the same field.
                self.resolve_with(name, &env, depth + 1)?
            }
            Thunk::Pending(expr, env) => {
                self.heap[id] = Thunk::Busy;
                self.evaluate(expr, &env, depth + 1)?
            }
            Thunk::Mapped { function, argument } => {
                self.heap[id] = Thunk::Busy;
                let func = self.force(function, depth + 1)?;
                self.apply(func, argument, depth + 1)?
            }
            Thunk::Inherited(source, name) => {
                if depth >= MAX_EVAL_DEPTH {
                    return Err(Error::Limit);
                }
                self.heap[id] = Thunk::Busy;
                let set = self.force(source, depth + 1)?;
                self.select(set, name, depth + 1)?
            }
        };
        self.heap[id] = Thunk::Done(result.clone());
        Ok(result)
    }

    fn bind(
        &mut self,
        fields: &'a Bindings,
        env: &Env<'a>,
        recursive: bool,
        depth: usize,
    ) -> Result<Rc<Fields<'a>>> {
        let mut ids = Fields::new();
        for (name, id) in fields.named.keys().zip(self.heap.len()..) {
            self.charge(128 + name.len())?;
            ids.push((name.as_str().into(), id));
        }
        // Only static names introduce lexical bindings, even in a recursive set.
        let ids = Rc::new(ids);
        let scope = if recursive {
            env.extend(ids.clone())
        } else {
            env.clone()
        };
        self.charge(128 * fields.sources.len())?;
        let source_base = self.heap.len() + ids.len();
        for (name, binding) in &fields.named {
            self.push(match binding {
                Binding::Value(expr) => Thunk::Pending(expr, scope.clone()),
                Binding::Outer(var) => Thunk::Pending(var, env.clone()),
                Binding::From(index) => Thunk::Inherited(source_base + index, name),
            });
        }
        for source in &fields.sources {
            self.push(Thunk::Pending(source, scope.clone()));
        }
        if fields.dynamic.is_empty() {
            return Ok(ids);
        }
        let mut all: BTreeMap<_, _> = ids.iter().cloned().collect();
        for (key, value) in &fields.dynamic {
            let name = match self.evaluate(key, &scope, depth + 1)? {
                Head::Null => continue,
                Head::String(name) => name,
                _ => return Err(Error::Type("string or null attribute name")),
            };
            self.charge_insert(&name, all.len())?;
            let id = self.push(Thunk::Pending(value, scope.clone()));
            if all.insert(Cow::Owned(name.to_string()), id).is_some() {
                return Err(Error::Duplicate(name.to_string()));
            }
        }
        Ok(Rc::new(all.into_iter().collect()))
    }

    fn update(&mut self, terms: &'a [Expr], env: &Env<'a>, depth: usize) -> Result<Head<'a>> {
        // Nix evaluates the right operand first. Retain its field IDs on
        // collisions without forcing values or rebuilding intermediate sets.
        let mut merged = BTreeMap::new();
        for term in terms.iter().rev() {
            let fields = match self.evaluate(term, env, depth + 1)? {
                Head::Set(fields) => fields,
                Head::Builtins | Head::Recipe(_) => {
                    return Err(Error::Unsupported("updating builtins or derivations"));
                }
                _ => return Err(Error::Type("attribute set operands for //")),
            };
            for (name, id) in fields.iter() {
                self.charge_insert(name, merged.len())?;
                merged.entry(name.clone()).or_insert(*id);
            }
        }
        Ok(Head::Set(Rc::new(merged.into_iter().collect())))
    }

    fn apply(&mut self, func: Head<'a>, arg: Id, depth: usize) -> Result<Head<'a>> {
        if depth >= MAX_EVAL_DEPTH {
            return Err(Error::Limit);
        }
        match func {
            Head::Closure(param, body, env) => {
                let scope = self.bind_argument(param, arg, &env, depth)?;
                self.evaluate(body, &scope, depth + 1)
            }
            Head::Primitive(op) => self.apply_primitive(op, arg, depth),
            Head::Set(fields) if self.lookup(&fields, "__functor")?.is_some() => {
                Err(Error::Unsupported("callable attribute sets"))
            }
            _ => Err(Error::Type("function")),
        }
    }

    fn bind_argument(
        &mut self,
        param: &'a Param,
        arg: Id,
        env: &Env<'a>,
        depth: usize,
    ) -> Result<Env<'a>> {
        let mut defaults = Vec::new();
        let bindings = match param {
            Param::Name(name) => [(name.as_str().into(), arg)].into(),
            Param::Fields { names, open, alias } => {
                let Head::Set(fields) = self.force(arg, depth)? else {
                    return Err(Error::Type("attribute set argument"));
                };
                let mut bindings = Fields::new();
                for (name, default) in names {
                    self.charge(64 + name.len())?;
                    let id = match self.lookup(&fields, name)? {
                        Some(id) => id,
                        None => {
                            let expr = default
                                .as_ref()
                                .ok_or_else(|| Error::Missing(name.clone()))?;
                            self.charge(128)?;
                            let id = self.heap.len() + defaults.len();
                            defaults.push(expr);
                            id
                        }
                    };
                    bindings.push((name.as_str().into(), id));
                }
                if !open && fields.len() != names.len() - defaults.len() {
                    for (name, _) in fields.iter() {
                        if self.lookup(&bindings, name)?.is_none() {
                            return Err(Error::Unexpected(name.to_string()));
                        }
                    }
                }
                // The alias names the raw argument. It is not an accepted
                // keyword and does not acquire any absent default fields.
                if let Some(name) = alias {
                    self.charge_insert(name, bindings.len())?;
                    let position =
                        bindings.partition_point(|(key, _)| key.as_ref() < name.as_str());
                    bindings.insert(position, (name.as_str().into(), arg));
                }
                bindings
            }
        };
        // Install all parameters before capturing the scope for defaults.
        // A missing field can refer to any sibling, including a later default.
        let scope = env.extend(Rc::new(bindings));
        self.heap.extend(
            defaults
                .into_iter()
                .map(|expr| Thunk::Pending(expr, scope.clone())),
        );
        Ok(scope)
    }

    fn condition(&mut self, expr: &'a Expr, env: &Env<'a>, depth: usize) -> Result<bool> {
        let Head::Bool(value) = self.evaluate(expr, env, depth + 1)? else {
            return Err(Error::Type("boolean condition"));
        };
        Ok(value)
    }

    fn evaluate(&mut self, expr: &'a Expr, env: &Env<'a>, depth: usize) -> Result<Head<'a>> {
        if depth >= MAX_EVAL_DEPTH {
            return Err(Error::Limit);
        }
        self.charge(128)?;
        match expr {
            Expr::Path(path) => Ok(Head::Path(path)),
            Expr::Int(n) => Ok(Head::Int(*n)),
            Expr::String(s) => {
                self.charge(s.len())?;
                Ok(Head::String(s.as_str().into()))
            }
            Expr::Var(name) => match self.lexical(name, env)? {
                Some(id) => self.force(id, depth),
                None => self.resolve_with(name, env, depth),
            },
            Expr::With(source, body) => {
                let scope = Rc::new(Scope {
                    parent: Some(env.clone()),
                    with_source: Some(self.push(Thunk::Pending(source, env.clone()))),
                    ..Scope::default()
                });
                self.evaluate(body, &scope, depth + 1)
            }
            Expr::Equal {
                left,
                right,
                negate,
                order,
            } => {
                let lhs = self.evaluate(left, env, depth + 1)?;
                let rhs = self.evaluate(right, env, depth + 1)?;
                Ok(Head::Bool(self.equal(lhs, rhs, depth, order)? != *negate))
            }
            Expr::Let(fields, body) => {
                let bindings = self.bind(fields, env, true, depth)?;
                self.evaluate(body, &env.extend(bindings), depth + 1)
            }
            Expr::Set { recursive, fields } => {
                Ok(Head::Set(self.bind(fields, env, *recursive, depth)?))
            }
            Expr::HasAttr(set, paths) => {
                let mut head = self.evaluate(set, env, depth + 1)?;
                for path in paths {
                    head = self.access(head, path, Access::Presence, env, depth)?;
                }
                Ok(head)
            }
            Expr::Update(terms) => self.update(terms, env, depth),
            Expr::Select {
                set,
                path,
                fallback,
            } => {
                let head = self.evaluate(set, env, depth + 1)?;
                let mode = fallback
                    .as_deref()
                    .map_or(Access::Required, Access::Fallback);
                self.access(head, path, mode, env, depth)
            }
            Expr::Lambda(param, body) => Ok(Head::Closure(param, body, env.clone())),
            Expr::Call(func, args) => {
                let mut head = self.evaluate(func, env, depth + 1)?;
                for arg in args {
                    let id = self.push(Thunk::Pending(arg, env.clone()));
                    head = self.apply(head, id, depth)?;
                }
                Ok(head)
            }
            Expr::List(items) => {
                self.charge(128 * items.len())?;
                let ids = items
                    .iter()
                    .map(|e| self.push(Thunk::Pending(e, env.clone())))
                    .collect();
                Ok(Head::List(Rc::new(ids)))
            }
            Expr::Concat(terms) => {
                let mut ids = Vec::new();
                for term in terms {
                    let Head::List(items) = self.evaluate(term, env, depth + 1)? else {
                        return Err(Error::Type("list operands for ++"));
                    };
                    self.charge(items.len() * size_of::<Id>())?;
                    ids.extend_from_slice(&items);
                }
                Ok(Head::List(Rc::new(ids)))
            }
            Expr::Interpolate(parts) => {
                let mut output = String::new();
                for part in parts {
                    match self.evaluate(part, env, depth + 1)? {
                        Head::String(s) => {
                            self.charge(s.len())?;
                            output.push_str(&s);
                        }
                        Head::Path(_) => return Err(Error::Unsupported("path interpolation")),
                        Head::Set(_) | Head::Recipe(_) => {
                            return Err(Error::Unsupported("attribute set string coercion"));
                        }
                        _ => return Err(Error::Type("string in interpolation")),
                    }
                }
                Ok(Head::String(output.into()))
            }
            Expr::Add(terms) => {
                let mut sum = self.evaluate(&terms[0], env, depth + 1)?;
                for term in &terms[1..] {
                    sum = match (sum, self.evaluate(term, env, depth + 1)?) {
                        (Head::Int(x), Head::Int(y)) => {
                            Head::Int(x.checked_add(y).ok_or(Error::Overflow)?)
                        }
                        (Head::String(x), Head::String(y)) => {
                            self.charge(x.len() + y.len())?;
                            Head::String(format!("{x}{y}").into())
                        }
                        (Head::Path(_), _) | (_, Head::Path(_)) => {
                            return Err(Error::Unsupported("path addition"));
                        }
                        _ => return Err(Error::Type("two integers or two strings")),
                    };
                }
                Ok(sum)
            }
            Expr::Not(value) => Ok(Head::Bool(!self.condition(value, env, depth)?)),
            Expr::And(terms) | Expr::Or(terms) | Expr::Imply(terms) => {
                // In a right-associated implication any false premise makes
                // the whole chain true. Only all-true premises need the tail.
                let (last, prefix) = terms.split_last().expect("infix expressions have operands");
                for term in prefix {
                    let value = self.condition(term, env, depth)?;
                    match expr {
                        Expr::And(_) if !value => return Ok(Head::Bool(false)),
                        Expr::Or(_) if value => return Ok(Head::Bool(true)),
                        Expr::Imply(_) if !value => return Ok(Head::Bool(true)),
                        _ => {}
                    }
                }
                Ok(Head::Bool(self.condition(last, env, depth)?))
            }
            Expr::Assert(test, body) => {
                if !self.condition(test, env, depth)? {
                    return Err(Error::AssertionFailed);
                }
                self.evaluate(body, env, depth + 1)
            }
            Expr::If(test, yes, no) => {
                let test = self.condition(test, env, depth)?;
                self.evaluate(if test { yes } else { no }, env, depth + 1)
            }
        }
    }
}
