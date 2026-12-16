use crate::parse::{Binding, Bindings, Expr, Name, Param};
use crate::{Error, Result, Value};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

// Check lexical scope before evaluation. Even a dead branch must bind its names.
fn validate<'a>(expr: &'a Expr, scopes: &mut Vec<BTreeSet<&'a str>>) -> Result<()> {
    match expr {
        Expr::Var(name) => {
            if !scopes.iter().rev().any(|s| s.contains(name.as_str())) {
                match name.as_str() {
                    "true" | "false" | "null" | "throw" | "builtins" | "import" | "derivation"
                    | "map" | "toString" => {}
                    _ => return Err(Error::Undefined(name.clone())),
                }
            }
        }
        Expr::Let(fields, _) | Expr::Set { fields, .. } => {
            for field in fields.named.values() {
                if let Binding::Outer(var) = field {
                    validate(var, scopes)?;
                }
            }
            let recursive = !matches!(
                expr,
                Expr::Set {
                    recursive: false,
                    ..
                }
            );
            if recursive {
                scopes.push(fields.named.keys().map(String::as_str).collect());
            }
            for source in &fields.sources {
                validate(source, scopes)?;
            }
            for field in fields.named.values() {
                if let Binding::Value(value) = field {
                    validate(value, scopes)?;
                }
            }
            for (key, value) in &fields.dynamic {
                validate(key, scopes)?;
                validate(value, scopes)?;
            }
            if let Expr::Let(_, body) = expr {
                validate(body, scopes)?;
            }
            if recursive {
                scopes.pop();
            }
        }
        Expr::Lambda(param, body) => {
            scopes.push(match param {
                Param::Name(name) => [name.as_str()].into(),
                Param::Fields { names, .. } => names.keys().map(String::as_str).collect(),
            });
            if let Param::Fields { names, .. } = param {
                for default in names.values().flatten() {
                    validate(default, scopes)?;
                }
            }
            validate(body, scopes)?;
            scopes.pop();
        }
        Expr::Select {
            set,
            path,
            fallback,
        } => {
            validate(set, scopes)?;
            for name in path {
                if let Name::Dynamic(key) = name {
                    validate(key, scopes)?;
                }
            }
            if let Some(default) = fallback {
                validate(default, scopes)?;
            }
        }
        Expr::Call(_, terms)
        | Expr::Update(terms)
        | Expr::Add(terms)
        | Expr::List(terms)
        | Expr::Concat(terms)
        | Expr::Interpolate(terms) => {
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
const MAX_EVAL_DEPTH: usize = 96;
// Sorted for metered binary search. Only computed names need owned storage.
type Fields<'a> = Vec<(Cow<'a, str>, Id)>;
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

#[derive(Clone)]
enum Thunk<'a> {
    Pending(&'a Expr, Env<'a>),
    Inherited(Id, &'a str),
    Mapped { function: Id, argument: Id },
    UnavailableSelf,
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
    List(Rc<Vec<Id>>),
    Builtins,
    Primitive(Primitive),
    Recipe(Id),
    Closure(&'a Param, &'a Expr, Env<'a>),
}

#[derive(Clone, Copy)]
enum Primitive {
    Length,
    ElemAt(Option<Id>),
    Map(Option<Id>),
    ToString,
    Derivation,
    Throw,
    Filter(Option<Id>),
    ConcatStringsSep(Option<Id>),
    AttrNames,
    ListToAttrs,
}

#[derive(Clone, Copy, PartialEq)]
enum Coercion {
    Explicit,
    StringOnly,
}

struct Eval<'a> {
    heap: Vec<Thunk<'a>>,
    budget: usize,
    planning: bool,
}

pub(crate) fn run(
    expr: &Expr,
    inputs: Option<&BTreeMap<String, Value>>,
    path: &[&str],
) -> Result<Value> {
    let mut eval = Eval::new(expr, false)?;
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

pub(crate) fn package(expr: &Expr, system: &str, name: &str) -> Result<Value> {
    let mut eval = Eval::new(expr, true)?;
    let root = eval.evaluate(expr, &Env::default(), 0)?;
    let outputs = eval.select(root, "outputs", 0)?;
    // Root-only flakes can bind self, but reading it needs the recursive graph.
    let this = eval.push(Thunk::UnavailableSelf);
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
    fn new(expr: &Expr, planning: bool) -> Result<Self> {
        validate(expr, &mut Vec::new())?;
        Ok(Self {
            heap: Vec::new(),
            budget: 8 * 1024 * 1024,
            planning,
        })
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

    fn force(&mut self, id: Id, depth: usize) -> Result<Head<'a>> {
        let result = match self.heap[id].clone() {
            Thunk::UnavailableSelf => return Err(Error::Unsupported("recursive flake self")),
            Thunk::Busy => return Err(Error::Recursion),
            Thunk::Done(value) => return Ok(value),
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

    fn select(&mut self, set: Head<'a>, name: &str, depth: usize) -> Result<Head<'a>> {
        self.try_select(&set, name, depth)?
            .ok_or_else(|| match set {
                Head::Set(_) => Error::Missing(name.to_owned()),
                _ => Error::Type("attribute set"),
            })
    }

    // Only failure to traverse the path permits a fallback. Forcing an existing
    // field can itself fail with Missing or Type, which must propagate.
    fn try_select(&mut self, set: &Head<'a>, name: &str, depth: usize) -> Result<Option<Head<'a>>> {
        self.charge(1 + name.len())?;
        match set {
            Head::Builtins => Ok(Some(Head::Primitive(match name {
                "length" => Primitive::Length,
                "elemAt" => Primitive::ElemAt(None),
                "map" => Primitive::Map(None),
                "toString" => Primitive::ToString,
                "filter" => Primitive::Filter(None),
                "concatStringsSep" => Primitive::ConcatStringsSep(None),
                "attrNames" => Primitive::AttrNames,
                "listToAttrs" => Primitive::ListToAttrs,
                "derivation" if self.planning => Primitive::Derivation,
                _ => return Err(Error::Unsupported("built-in")),
            }))),
            Head::Recipe(_) => Err(Error::Unsupported("derivation attribute selection")),
            Head::Set(fields) => self
                .lookup(fields, name)?
                .map(|id| self.force(id, depth))
                .transpose(),
            _ => Ok(None),
        }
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

    fn apply_primitive(&mut self, op: Primitive, arg: Id, depth: usize) -> Result<Head<'a>> {
        match op {
            Primitive::Derivation => Ok(Head::Recipe(arg)),
            Primitive::Map(None) => Ok(Head::Primitive(Primitive::Map(Some(arg)))),
            Primitive::Map(Some(function)) => self.map(function, arg, depth),
            Primitive::Filter(None) => Ok(Head::Primitive(Primitive::Filter(Some(arg)))),
            Primitive::Filter(Some(predicate)) => self.filter(predicate, arg, depth),
            Primitive::ConcatStringsSep(None) => {
                Ok(Head::Primitive(Primitive::ConcatStringsSep(Some(arg))))
            }
            Primitive::ConcatStringsSep(Some(sep)) => self.join(sep, arg, depth),
            Primitive::AttrNames => self.attr_names(arg, depth),
            Primitive::ListToAttrs => self.list_to_attrs(arg, depth),
            Primitive::ToString => {
                let value = self.force(arg, depth)?;
                let mut output = String::new();
                self.stringify(
                    value,
                    &mut output,
                    &mut Vec::new(),
                    depth + 1,
                    Coercion::Explicit,
                )?;
                Ok(Head::String(output.into()))
            }
            Primitive::Length => {
                let Head::List(items) = self.force(arg, depth)? else {
                    return Err(Error::Type("list argument to length"));
                };
                Ok(Head::Int(items.len() as i64))
            }
            Primitive::ElemAt(None) => Ok(Head::Primitive(Primitive::ElemAt(Some(arg)))),
            Primitive::ElemAt(Some(list)) => {
                let Head::List(items) = self.force(list, depth)? else {
                    return Err(Error::Type("list argument to elemAt"));
                };
                let Head::Int(index) = self.force(arg, depth)? else {
                    return Err(Error::Type("integer list index"));
                };
                let id = usize::try_from(index)
                    .ok()
                    .and_then(|i| items.get(i))
                    .ok_or(Error::Index(index))?;
                self.force(*id, depth)
            }
            Primitive::Throw => match self.force(arg, depth)? {
                Head::String(message) => Err(Error::Throw(message.to_string())),
                _ => Err(Error::Type("string argument to throw")),
            },
        }
    }

    fn filter(&mut self, predicate: Id, list: Id, depth: usize) -> Result<Head<'a>> {
        let Head::List(items) = self.force(list, depth)? else {
            return Err(Error::Type("list argument to filter"));
        };
        if items.is_empty() {
            return Ok(Head::List(items));
        }
        let func = self.force(predicate, depth)?;
        let mut kept = Vec::new();
        for &id in items.iter() {
            self.charge(128)?;
            let Head::Bool(keep) = self.apply(func.clone(), id, depth + 1)? else {
                return Err(Error::Type("boolean filter predicate result"));
            };
            if keep {
                kept.push(id);
            }
        }
        Ok(Head::List(Rc::new(kept)))
    }

    fn join(&mut self, separator: Id, list: Id, depth: usize) -> Result<Head<'a>> {
        let Head::String(sep) = self.force(separator, depth)? else {
            return Err(Error::Type("string separator"));
        };
        let Head::List(items) = self.force(list, depth)? else {
            return Err(Error::Type("list argument to concatStringsSep"));
        };
        let mut output = String::new();
        let mut ancestors = Vec::new();
        for (index, &id) in items.iter().enumerate() {
            if index > 0 {
                self.charge(sep.len())?;
                output.push_str(&sep);
            }
            let item = self.force(id, depth)?;
            self.stringify(
                item,
                &mut output,
                &mut ancestors,
                depth + 1,
                Coercion::StringOnly,
            )?;
        }
        Ok(Head::String(output.into()))
    }

    fn ordinary_fields(&mut self, arg: Id, depth: usize) -> Result<Rc<Fields<'a>>> {
        match self.force(arg, depth)? {
            Head::Set(fields) => Ok(fields),
            Head::Recipe(_) | Head::Builtins => {
                Err(Error::Unsupported("enumerating derivations or builtins"))
            }
            _ => Err(Error::Type("attribute set")),
        }
    }

    fn attr_names(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let fields = self.ordinary_fields(arg, depth)?;
        let mut names = Vec::new();
        for (name, _) in fields.iter() {
            self.charge(128 + name.len())?;
            names.push(self.push(Thunk::Done(Head::String(name.as_ref().into()))));
        }
        Ok(Head::List(Rc::new(names)))
    }

    fn list_to_attrs(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::List(items) = self.force(arg, depth)? else {
            return Err(Error::Type("list argument to listToAttrs"));
        };
        let mut result = BTreeMap::new();
        for &id in items.iter() {
            let fields = self.ordinary_fields(id, depth)?;
            let name_id = self
                .lookup(&fields, "name")?
                .ok_or_else(|| Error::Missing("name".into()))?;
            let Head::String(name) = self.force(name_id, depth)? else {
                return Err(Error::Type("string name in listToAttrs"));
            };
            self.charge_insert(&name, result.len())?;
            result.entry(Cow::Owned(name.to_string())).or_insert(fields);
        }
        // Nix demands all names before checking that each winning record
        // contains a value. A later duplicate need not even provide one.
        let mut fields = Fields::new();
        for (name, record) in result {
            let value = self
                .lookup(&record, "value")?
                .ok_or_else(|| Error::Missing("value".into()))?;
            fields.push((name, value));
        }
        Ok(Head::Set(Rc::new(fields)))
    }

    fn map(&mut self, function: Id, list: Id, depth: usize) -> Result<Head<'a>> {
        let Head::List(items) = self.force(list, depth)? else {
            return Err(Error::Type("list argument to map"));
        };
        // An empty list does not demand the function. Otherwise check it now,
        // but defer each application until the corresponding result is forced.
        if items.is_empty() {
            return Ok(Head::List(items));
        }
        match self.force(function, depth)? {
            Head::Closure(..) | Head::Primitive(_) => {}
            Head::Set(fields) if self.lookup(&fields, "__functor")?.is_some() => {
                return Err(Error::Unsupported("callable attribute sets"));
            }
            _ => return Err(Error::Type("function argument to map")),
        }
        self.charge(128 * items.len())?;
        let mapped = items
            .iter()
            .map(|&argument| self.push(Thunk::Mapped { function, argument }))
            .collect();
        Ok(Head::List(Rc::new(mapped)))
    }

    // Explicit toString permits more conversions than string interpolation.
    // Append directly into one bounded buffer, even for deeply nested lists.
    fn stringify(
        &mut self,
        value: Head<'a>,
        output: &mut String,
        ancestors: &mut Vec<Head<'a>>,
        depth: usize,
        mode: Coercion,
    ) -> Result<()> {
        if depth >= MAX_EVAL_DEPTH {
            return Err(Error::Limit);
        }
        // Covers a scalar (including any decimal i64), separators and new thunks.
        self.charge(128)?;
        match value {
            Head::Null | Head::Bool(_) | Head::Int(_) | Head::List(_)
                if mode == Coercion::StringOnly =>
            {
                return Err(Error::Type("string element in concatStringsSep"));
            }
            Head::Null | Head::Bool(false) => {}
            Head::Bool(true) => output.push('1'),
            Head::Int(n) => output.push_str(&n.to_string()),
            Head::String(text) => {
                self.charge(text.len())?;
                output.push_str(&text);
            }
            Head::List(items) => {
                if ancestors
                    .iter()
                    .any(|v| matches!(v, Head::List(xs) if Rc::ptr_eq(xs, &items)))
                {
                    return Err(Error::Recursion);
                }
                ancestors.push(Head::List(items.clone()));
                for (i, id) in items.iter().enumerate() {
                    let item = self.force(*id, depth)?;
                    // Nix skips the separator after a literal empty list, but
                    // retains it after other values that render as empty strings.
                    let empty = matches!(&item, Head::List(xs) if xs.is_empty());
                    self.stringify(item, output, ancestors, depth + 1, mode)?;
                    if !empty && i + 1 < items.len() {
                        output.push(' ');
                    }
                }
                ancestors.pop();
            }
            Head::Set(fields) => {
                if ancestors
                    .iter()
                    .any(|v| matches!(v, Head::Set(xs) if Rc::ptr_eq(xs, &fields)))
                {
                    return Err(Error::Recursion);
                }
                ancestors.push(Head::Set(fields.clone()));
                let result = if let Some(id) = self.lookup(&fields, "__toString")? {
                    let function = self.force(id, depth)?;
                    let this = self.push(Thunk::Done(Head::Set(fields)));
                    self.apply(function, this, depth + 1)?
                } else if let Some(id) = self.lookup(&fields, "outPath")? {
                    self.force(id, depth)?
                } else {
                    return Err(Error::Type("set with __toString or outPath"));
                };
                self.stringify(result, output, ancestors, depth + 1, mode)?;
                ancestors.pop();
            }
            Head::Recipe(_) => return Err(Error::Unsupported("derivation string coercion")),
            Head::Builtins => return Err(Error::Unsupported("builtins attribute set")),
            _ => return Err(Error::Type("string-coercible value")),
        }
        Ok(())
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
            Param::Fields { names, open } => {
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

    fn evaluate(&mut self, expr: &'a Expr, env: &Env<'a>, depth: usize) -> Result<Head<'a>> {
        if depth >= MAX_EVAL_DEPTH {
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
                    "throw" => Ok(Head::Primitive(Primitive::Throw)),
                    "builtins" => Ok(Head::Builtins),
                    "map" => Ok(Head::Primitive(Primitive::Map(None))),
                    "toString" => Ok(Head::Primitive(Primitive::ToString)),
                    "derivation" if self.planning => Ok(Head::Primitive(Primitive::Derivation)),
                    "import" | "derivation" => Err(Error::Unsupported("built-in")),
                    _ => Err(Error::Undefined(name.clone())),
                }
            }
            Expr::Let(fields, body) => {
                let bindings = self.bind(fields, env, true, depth)?;
                self.evaluate(body, &env.extend(bindings), depth + 1)
            }
            Expr::Set { recursive, fields } => {
                Ok(Head::Set(self.bind(fields, env, *recursive, depth)?))
            }
            Expr::Update(terms) => self.update(terms, env, depth),
            Expr::Select {
                set,
                path,
                fallback,
            } => {
                let mut head = self.evaluate(set, env, depth + 1)?;
                for name in path {
                    let computed;
                    let key = match name {
                        Name::Static(key) => key.as_str(),
                        Name::Dynamic(expr) => {
                            let Head::String(key) = self.evaluate(expr, env, depth + 1)? else {
                                return Err(Error::Type("string attribute name"));
                            };
                            computed = key;
                            &computed
                        }
                    };
                    head = if let Some(default) = fallback {
                        let Some(value) = self.try_select(&head, key, depth)? else {
                            return self.evaluate(default, env, depth + 1);
                        };
                        value
                    } else {
                        self.select(head, key, depth)?
                    };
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
            let head = self.input(value, depth + 1)?;
            fields.push((name.as_str().into(), self.push(Thunk::Done(head))));
        }
        Ok(Head::Set(Rc::new(fields)))
    }

    fn input(&mut self, value: &'a Value, depth: usize) -> Result<Head<'a>> {
        if depth >= 64 {
            return Err(Error::Limit);
        }
        Ok(match value {
            Value::Int(n) => Head::Int(*n),
            Value::Bool(b) => Head::Bool(*b),
            Value::Null => Head::Null,
            Value::String(s) => {
                self.charge(s.len())?;
                Head::String(s.as_str().into())
            }
            Value::Attrs(set) => self.input_set(set, depth)?,
            Value::List(items) => {
                let mut ids = Vec::new();
                for item in items {
                    self.charge(128)?;
                    let head = self.input(item, depth + 1)?;
                    ids.push(self.push(Thunk::Done(head)));
                }
                Head::List(Rc::new(ids))
            }
        })
    }

    fn materialize(&mut self, head: Head<'a>, ancestors: &mut Vec<Head<'a>>) -> Result<Value> {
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
            Head::List(items) => {
                if ancestors
                    .iter()
                    .any(|value| matches!(value, Head::List(parent) if Rc::ptr_eq(parent, &items)))
                {
                    return Err(Error::Recursion);
                }
                ancestors.push(Head::List(items.clone()));
                let mut result = Vec::new();
                for &id in items.iter() {
                    self.charge(128)?;
                    let value = self.force(id, depth)?;
                    result.push(self.materialize(value, ancestors)?);
                }
                ancestors.pop();
                Ok(Value::List(result))
            }
            Head::Set(fields) => {
                // A productive cycle can be selected through, but cannot be
                // represented by a finite Value. Sharing across siblings is fine.
                if ancestors
                    .iter()
                    .any(|value| matches!(value, Head::Set(parent) if Rc::ptr_eq(parent, &fields)))
                {
                    return Err(Error::Recursion);
                }
                ancestors.push(Head::Set(fields.clone()));
                let mut result = BTreeMap::new();
                for (name, id) in fields.iter() {
                    self.charge(128 + name.len())?;
                    let value = self.force(*id, depth)?;
                    result.insert(name.to_string(), self.materialize(value, ancestors)?);
                }
                ancestors.pop();
                Ok(Value::Attrs(result))
            }
            Head::Builtins => Err(Error::Unsupported("builtins attribute set")),
            Head::Recipe(_) => Err(Error::Unsupported("nested derivation")),
            Head::Closure(..) | Head::Primitive(_) => {
                Err(Error::Type("plain data, found function"))
            }
        }
    }
}
