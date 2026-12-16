use crate::parse::{Bindings, Expr, Param};
use crate::{Error, Result, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

// Check lexical scope before evaluation. Even a dead branch must bind its names.
fn validate<'a>(expr: &'a Expr, scopes: &mut Vec<BTreeSet<&'a str>>) -> Result<()> {
    match expr {
        Expr::Var(name) => {
            if !scopes.iter().rev().any(|s| s.contains(name.as_str())) {
                match name.as_str() {
                    "true" | "false" | "null" | "throw" | "builtins" | "import" | "derivation" => {}
                    _ => return Err(Error::Undefined(name.clone())),
                }
            }
        }
        Expr::Let(fields, _)
        | Expr::Set {
            fields,
            recursive: true,
        } => {
            scopes.push(fields.keys().map(String::as_str).collect());
            for field in fields.values() {
                validate(field, scopes)?;
            }
            if let Expr::Let(_, body) = expr {
                validate(body, scopes)?;
            }
            scopes.pop();
        }
        Expr::Set { fields, .. } => {
            for field in fields.values() {
                validate(field, scopes)?;
            }
        }
        Expr::Lambda(param, body) => {
            scopes.push(match param {
                Param::Name(name) => [name.as_str()].into(),
                Param::Fields { names, .. } => names.iter().map(String::as_str).collect(),
            });
            validate(body, scopes)?;
            scopes.pop();
        }
        Expr::Select(set, _) => validate(set, scopes)?,
        Expr::Call(_, terms) | Expr::Add(terms) => {
            if let Expr::Call(func, _) = expr {
                validate(func, scopes)?;
            }
            for term in terms {
                validate(term, scopes)?;
            }
        }
        Expr::If(test, yes, no) => {
            validate(test, scopes)?;
            validate(yes, scopes)?;
            validate(no, scopes)?;
        }
        Expr::Int(_) | Expr::String(_) => {}
    }
    Ok(())
}

// Environments and attribute sets only hold indices into the evaluation's
// thunk arena. Even mutually recursive closures are released with the arena.
type Id = usize;
// Inputs, bindings, and pattern names come from ordered maps or sets.
// Preserve that order to support metered binary search without sorting again.
type Fields<'a> = Vec<(&'a str, Id)>;
type Env<'a> = Rc<Scope<'a>>;

#[derive(Default)]
struct Scope<'a> {
    parent: Option<Env<'a>>,
    fields: Rc<Fields<'a>>,
}

impl<'a> Scope<'a> {
    fn extend(self: &Rc<Self>, fields: Rc<Fields<'a>>) -> Env<'a> {
        Rc::new(Self {
            parent: Some(self.clone()),
            fields,
        })
    }
}

enum Thunk<'a> {
    Pending(&'a Expr, Env<'a>),
    Busy,
    Done(Head<'a>),
}

#[derive(Clone)]
enum Head<'a> {
    Null,
    Bool(bool),
    Int(i64),
    String(Rc<str>),
    Set(Rc<Fields<'a>>),
    Closure(&'a Param, &'a Expr, Env<'a>),
    Throw,
}

struct Eval<'a> {
    heap: Vec<Thunk<'a>>,
    budget: usize,
}

pub(crate) fn run(
    expr: &Expr,
    inputs: Option<&BTreeMap<String, Value>>,
    path: &[&str],
) -> Result<Value> {
    validate(expr, &mut Vec::new())?;
    let mut eval = Eval {
        heap: Vec::new(),
        budget: 8 * 1024 * 1024,
    };
    let mut head = eval.evaluate(expr, &Env::default(), 0)?;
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

impl<'a> Eval<'a> {
    // Bound work, including expansion of shared subtrees and repeated concatenation.
    fn charge(&mut self, cost: usize) -> Result<()> {
        self.budget = self.budget.checked_sub(cost).ok_or(Error::Limit)?;
        Ok(())
    }

    // Charge before each comparison, including repeated long common prefixes.
    fn lookup(&mut self, mut fields: &[(&str, Id)], name: &str) -> Result<Option<Id>> {
        while !fields.is_empty() {
            let mid = fields.len() / 2;
            let (key, id) = fields[mid];
            self.charge(1 + key.len().min(name.len()))?;
            match name.cmp(key) {
                Ordering::Equal => return Ok(Some(id)),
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

    fn force(&mut self, id: Id, depth: usize) -> Result<Head<'a>> {
        match &self.heap[id] {
            Thunk::Busy => Err(Error::Recursion),
            Thunk::Done(value) => Ok(value.clone()),
            Thunk::Pending(expr, env) => {
                let (expr, env) = (*expr, env.clone());
                self.heap[id] = Thunk::Busy;
                let result = self.evaluate(expr, &env, depth + 1)?;
                self.heap[id] = Thunk::Done(result.clone());
                Ok(result)
            }
        }
    }

    fn bind(
        &mut self,
        fields: &'a Bindings,
        env: &Env<'a>,
        recursive: bool,
    ) -> Result<Rc<Fields<'a>>> {
        let mut ids = Fields::new();
        for (name, id) in fields.keys().zip(self.heap.len()..) {
            self.charge(128 + name.len())?;
            ids.push((name.as_str(), id));
        }
        let ids = Rc::new(ids);
        let scope = if recursive {
            env.extend(ids.clone())
        } else {
            env.clone()
        };
        self.heap.extend(
            fields
                .values()
                .map(|expr| Thunk::Pending(expr, scope.clone())),
        );
        Ok(ids)
    }

    fn select(&mut self, set: Head<'a>, name: &str, depth: usize) -> Result<Head<'a>> {
        self.charge(1 + name.len())?;
        let Head::Set(fields) = set else {
            return Err(Error::Type("attribute set"));
        };
        let id = self
            .lookup(&fields, name)?
            .ok_or_else(|| Error::Missing(name.to_owned()))?;
        self.force(id, depth)
    }

    fn apply(&mut self, func: Head<'a>, arg: Id, depth: usize) -> Result<Head<'a>> {
        let (param, body, env) = match func {
            Head::Closure(param, body, env) => (param, body, env),
            Head::Throw => {
                return match self.force(arg, depth)? {
                    Head::String(message) => Err(Error::Throw(message.to_string())),
                    _ => Err(Error::Type("string argument to throw")),
                };
            }
            Head::Set(fields) if self.lookup(&fields, "__functor")?.is_some() => {
                return Err(Error::Unsupported("callable attribute sets"));
            }
            _ => return Err(Error::Type("function")),
        };
        let bindings = match param {
            Param::Name(name) => [(name.as_str(), arg)].into(),
            Param::Fields { names, open } => {
                let Head::Set(fields) = self.force(arg, depth)? else {
                    return Err(Error::Type("attribute set argument"));
                };
                let mut bindings = Fields::new();
                for name in names {
                    self.charge(64 + name.len())?;
                    let id = self
                        .lookup(&fields, name)?
                        .ok_or_else(|| Error::Missing(name.clone()))?;
                    bindings.push((name.as_str(), id));
                }
                if !open && fields.len() != names.len() {
                    for &(name, _) in fields.iter() {
                        if self.lookup(&bindings, name)?.is_none() {
                            return Err(Error::Unexpected(name.to_owned()));
                        }
                    }
                }
                bindings
            }
        };
        self.evaluate(body, &env.extend(Rc::new(bindings)), depth + 1)
    }

    fn evaluate(&mut self, expr: &'a Expr, env: &Env<'a>, depth: usize) -> Result<Head<'a>> {
        if depth >= 96 {
            return Err(Error::Limit);
        }
        self.charge(128)?;
        match expr {
            Expr::Int(n) => Ok(Head::Int(*n)),
            Expr::String(s) => {
                self.charge(s.len())?;
                Ok(Head::String(s.as_str().into()))
            }
            Expr::Var(name) => {
                // A memoized value still requires a name lookup in each scope.
                let mut scope = Some(env.as_ref());
                while let Some(frame) = scope {
                    if let Some(id) = self.lookup(&frame.fields, name)? {
                        return self.force(id, depth);
                    }
                    scope = frame.parent.as_deref();
                }
                match name.as_str() {
                    "true" => Ok(Head::Bool(true)),
                    "false" => Ok(Head::Bool(false)),
                    "null" => Ok(Head::Null),
                    "throw" => Ok(Head::Throw),
                    "builtins" | "import" | "derivation" => Err(Error::Unsupported("built-in")),
                    _ => Err(Error::Undefined(name.clone())),
                }
            }
            Expr::Let(fields, body) => {
                let bindings = self.bind(fields, env, true)?;
                self.evaluate(body, &env.extend(bindings), depth + 1)
            }
            Expr::Set { recursive, fields } => Ok(Head::Set(self.bind(fields, env, *recursive)?)),
            Expr::Select(set, path) => {
                let mut head = self.evaluate(set, env, depth + 1)?;
                for name in path {
                    head = self.select(head, name, depth)?;
                }
                Ok(head)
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
                        _ => return Err(Error::Type("two integers or two strings")),
                    };
                }
                Ok(sum)
            }
            Expr::If(test, yes, no) => {
                let Head::Bool(test) = self.evaluate(test, env, depth + 1)? else {
                    return Err(Error::Type("boolean condition"));
                };
                self.evaluate(if test { yes } else { no }, env, depth + 1)
            }
        }
    }

    fn input_set(&mut self, input: &'a BTreeMap<String, Value>, depth: usize) -> Result<Head<'a>> {
        if depth >= 64 {
            return Err(Error::Limit);
        }
        let mut fields = Fields::new();
        for (name, value) in input {
            self.charge(128 + name.len())?;
            let head = match value {
                Value::Int(n) => Head::Int(*n),
                Value::Bool(b) => Head::Bool(*b),
                Value::Null => Head::Null,
                Value::String(s) => {
                    self.charge(s.len())?;
                    Head::String(s.as_str().into())
                }
                Value::Attrs(set) => self.input_set(set, depth + 1)?,
            };
            fields.push((name.as_str(), self.push(Thunk::Done(head))));
        }
        Ok(Head::Set(Rc::new(fields)))
    }

    fn materialize(
        &mut self,
        head: Head<'a>,
        ancestors: &mut Vec<Rc<Fields<'a>>>,
    ) -> Result<Value> {
        let depth = ancestors.len();
        if depth >= 64 {
            return Err(Error::Limit);
        }
        match head {
            Head::Null => Ok(Value::Null),
            Head::Bool(b) => Ok(Value::Bool(b)),
            Head::Int(n) => Ok(Value::Int(n)),
            Head::String(s) => {
                self.charge(s.len())?;
                Ok(Value::String(s.to_string()))
            }
            Head::Set(fields) => {
                // A productive cycle can be selected through, but cannot be
                // represented by a finite Value. Sharing across siblings is fine.
                if ancestors.iter().any(|set| Rc::ptr_eq(set, &fields)) {
                    return Err(Error::Recursion);
                }
                ancestors.push(fields.clone());
                let mut result = BTreeMap::new();
                for &(name, id) in fields.iter() {
                    self.charge(128 + name.len())?;
                    let value = self.force(id, depth)?;
                    result.insert(name.to_owned(), self.materialize(value, ancestors)?);
                }
                ancestors.pop();
                Ok(Value::Attrs(result))
            }
            Head::Closure(..) | Head::Throw => Err(Error::Type("plain data, found function")),
        }
    }
}
