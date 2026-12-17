mod arithmetic;
mod attributes;
mod bindings;
mod builtins;
mod class;
#[cfg(feature = "verified-sources")]
pub(crate) mod closure;
mod context;
#[cfg(feature = "verified-sources")]
mod derivation;
mod equality;
#[cfg(feature = "verified-sources")]
mod fetch_url;
mod flakes;
mod imports;
mod inspect;
mod json;
mod lists;
mod matching;
mod position;
mod replace;
mod sets;
mod split;
mod strings;
mod toml;
mod validate;
mod values;
mod versions;

use crate::bundle::{Bundle, SourcePath, TreeId, source_suffix};
use crate::parse::{Comparison, Expr, IdentifierOrder, Param};
use crate::{Error, Result, Value};
use attributes::Access;
use builtins::Primitive;
use context::{Context, StringBuffer};
pub(crate) use flakes::graph_package;
use imports::Imports;
use inspect::Kind;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::rc::Rc;
use validate::validate;

// Environments and attribute sets only hold indices into the evaluation's
// thunk arena. Even mutually recursive closures are released with the arena.
type Id = usize;
const MAX_DATA_DEPTH: usize = 64;
pub(crate) const DEFAULT_TOML_BYTES: usize = 64 * 1024;
pub(crate) const WORK_BUDGET: usize = 8 * 1024 * 1024;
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
    Flake {
        entry: Id,
        inputs: Rc<Fields<'a>>,
        nar_hash: Option<Id>,
    },
    #[cfg(feature = "verified-sources")]
    Output {
        fields: Rc<Fields<'a>>,
        name: Id,
        path: Id,
    },
    #[cfg(feature = "verified-sources")]
    StorePath {
        args: Id,
        output: Option<Id>,
    },
    // A locked flake from a verified archive, called on first use.
    #[cfg(feature = "verified-sources")]
    LockedFlake {
        tree: TreeId,
        path: Rc<str>,
        inputs: Rc<Fields<'a>>,
        overlay: Rc<Fields<'a>>,
    },
    MappedField {
        function: Id,
        key: Rc<str>,
        argument: Id,
    },
    Mapped {
        function: Id,
        argument: Id,
    },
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
    Float(f64),
    String(Rc<str>),
    ContextString(Rc<str>, Rc<Context>),
    Path(Rc<SourcePath>),
    Set(Rc<Fields<'a>>),
    List(Rc<Vec<Id>>),
    Builtins,
    // Source-only inputs and their opaque outPath never become plain strings.
    Raw(TreeId, Option<Id>),
    RawPath(TreeId, Rc<str>),
    // A partial flake view must not masquerade as an ordinary attribute set.
    FlakeSelf(flakes::Flake<'a>),
    Primitive(Primitive),
    Recipe(Id),
    Closure(&'a Param, &'a Expr, Env<'a>),
}

struct Eval<'a> {
    heap: Vec<Thunk<'a>>,
    positions: Vec<(Id, Option<&'a crate::parse::Position>)>,
    order: &'a IdentifierOrder,
    budget: usize,
    depth_limit: usize,
    toml_bytes: usize,
    #[cfg(feature = "verified-sources")]
    identities: derivation::Identities,
    derivations: bool,
    target: Option<crate::CompatibilityTarget>,
    imports: Option<Imports<'a>>,
    // Open builtins.tryEval calls. While any is open, the undo log holds
    // the previous contents of each thunk marked Busy.
    catching: usize,
    unwind: Vec<(Id, Thunk<'a>)>,
    // The innermost binding with a known position whose evaluation failed.
    // Cleared again when tryEval or a fallback catches the error.
    error_at: Option<&'a crate::parse::Position>,
}

const GLOBAL_FETCHERS: [&str; 4] = ["fetchGit", "fetchTarball", "fetchTree", "fetchMercurial"];

pub(crate) fn run(
    source: &str,
    inputs: Option<&BTreeMap<String, Value>>,
    path: &[&str],
    target: Option<crate::CompatibilityTarget>,
) -> Result<Value> {
    let (expr, order) = crate::parse::parse(source)?;
    let (mut eval, globals) = Eval::new(&expr, &order, false, None)?;
    eval.target = target;
    let mut head = eval.evaluate(&expr, &globals, 0)?;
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

#[cfg(feature = "verified-sources")]
pub(crate) fn archive(
    expr: &Expr,
    bundle: &Bundle<'_>,
    target: crate::CompatibilityTarget,
    limits: &crate::archive::Limits,
) -> Result<Value> {
    let (mut eval, globals) = Eval::new_archive(expr, bundle, target, limits)?;
    let head = eval.evaluate(expr, &globals, 0)?;
    eval.materialize(head, &mut Vec::new())
}

pub(crate) fn package(
    expr: &Expr,
    order: &IdentifierOrder,
    bundle: Option<&Bundle<'_>>,
    system: &str,
    name: &str,
) -> Result<Value> {
    let (mut eval, globals) = Eval::new(expr, order, true, bundle)?;
    let root = eval.evaluate(expr, &globals, 0)?;
    let outputs = eval.select(root, "outputs", 0)?;
    // The outputs function receives its own result lazily. Demanding self
    // while computing the outer set is a strict cycle.
    let this = eval.push(Thunk::Busy);
    let args = eval.push(Thunk::Done(Head::Set(Rc::new(vec![("self".into(), this)]))));
    let Head::Set(fields) = eval.apply(outputs, args, 0)? else {
        return Err(Error::Type("flake outputs attribute set"));
    };
    let packages = eval
        .lookup(&fields, "packages")?
        .ok_or_else(|| Error::Missing("packages".into()))?;
    // Publish the outputs before forcing packages. Both self.packages and
    // self.outputs.packages share the original thunks and cycle detection.
    // The root-only planner has checked both the declarations and lock
    // for external inputs. The self argument is not a declared input.
    eval.heap[this] = Thunk::Done(eval.flake(fields, Rc::new(Fields::new()), None)?);
    let packages = eval.force(packages, 0)?;
    eval.recipe(packages, system, name)
}

impl<'a> Eval<'a> {
    // Both archive entry points supply a dedicated stack for deeper imports.
    #[cfg(feature = "verified-sources")]
    fn new_archive(
        expr: &Expr,
        bundle: &'a Bundle<'a>,
        target: crate::CompatibilityTarget,
        limits: &crate::archive::Limits,
    ) -> Result<(Self, Env<'a>)> {
        let (mut eval, globals) = Self::new(expr, bundle.order(), true, Some(bundle))?;
        eval.target = Some(target);
        eval.depth_limit = limits.depth;
        eval.budget = limits.work;
        eval.toml_bytes = limits.toml_bytes;
        Ok((eval, globals))
    }

    fn new(
        expr: &Expr,
        order: &'a IdentifierOrder,
        derivations: bool,
        bundle: Option<&'a Bundle<'a>>,
    ) -> Result<(Self, Env<'a>)> {
        // Globals are lexical bindings too. They take precedence over with.
        let mut eval = Self {
            heap: Vec::new(),
            positions: Vec::new(),
            order,
            budget: WORK_BUDGET,
            depth_limit: 96,
            toml_bytes: DEFAULT_TOML_BYTES,
            #[cfg(feature = "verified-sources")]
            identities: Default::default(),
            derivations,
            target: None,
            imports: None,
            catching: 0,
            unwind: Vec::new(),
            error_at: None,
        };
        let mut globals = BTreeMap::from([
            (
                "__elem",
                Thunk::Done(Head::Primitive(Primitive::Elem(None))),
            ),
            (
                "__match",
                Thunk::Done(Head::Primitive(Primitive::Match(None))),
            ),
            (
                "__genericClosure",
                Thunk::Done(Head::Primitive(Primitive::GenericClosure)),
            ),
            (
                "__addErrorContext",
                Thunk::Done(Head::Primitive(Primitive::AddErrorContext)),
            ),
            ("__toJSON", Thunk::Done(Head::Primitive(Primitive::ToJson))),
            ("__div", Thunk::Done(Head::Primitive(Primitive::Div(None)))),
            (
                "__parseDrvName",
                Thunk::Done(Head::Primitive(Primitive::ParseDrvName)),
            ),
            ("__seq", Thunk::Done(Head::Primitive(Primitive::Seq(None)))),
            (
                "__deepSeq",
                Thunk::Done(Head::Primitive(Primitive::DeepSeq(None))),
            ),
            ("abort", Thunk::Done(Head::Primitive(Primitive::Abort))),
            (
                "__substring",
                Thunk::Done(Head::Primitive(Primitive::Substring(None))),
            ),
            (
                "baseNameOf",
                Thunk::Done(Head::Primitive(Primitive::BaseNameOf)),
            ),
            ("builtins", Thunk::Done(Head::Builtins)),
            (
                "derivation",
                if derivations {
                    Thunk::Done(Head::Primitive(Primitive::Derivation))
                } else {
                    Thunk::Unsupported("built-in")
                },
            ),
            ("dirOf", Thunk::Done(Head::Primitive(Primitive::DirOf))),
            ("false", Thunk::Done(Head::Bool(false))),
            (
                "fromTOML",
                Thunk::Done(Head::Primitive(Primitive::FromToml)),
            ),
            (
                "import",
                if bundle.is_some() {
                    Thunk::Done(Head::Primitive(Primitive::Import))
                } else {
                    Thunk::Unsupported("built-in")
                },
            ),
            (
                "isNull",
                Thunk::Done(Head::Primitive(Primitive::Is(Kind::Null))),
            ),
            ("map", Thunk::Done(Head::Primitive(Primitive::Map(None)))),
            ("null", Thunk::Done(Head::Null)),
            (
                "removeAttrs",
                Thunk::Done(Head::Primitive(Primitive::RemoveAttrs(None))),
            ),
            ("throw", Thunk::Done(Head::Primitive(Primitive::Throw))),
            (
                "toString",
                Thunk::Done(Head::Primitive(Primitive::ToString)),
            ),
            ("true", Thunk::Done(Head::Bool(true))),
        ]);
        // Nix binds these names even in pure mode. Validating a module may
        // encounter a fetch in a branch the selected package never forces.
        for name in GLOBAL_FETCHERS {
            globals.insert(
                name,
                Thunk::Done(Head::Primitive(Primitive::SourceFetcher(name))),
            );
        }
        #[cfg(feature = "verified-sources")]
        if bundle.is_some_and(Bundle::is_archive) {
            globals.insert(
                "placeholder",
                Thunk::Done(Head::Primitive(Primitive::Placeholder)),
            );
            globals.insert(
                "__pathExists",
                Thunk::Done(Head::Primitive(Primitive::PathExists)),
            );
            globals.insert(
                "__warn",
                Thunk::Done(Head::Primitive(Primitive::Warn(None))),
            );
            for (name, op) in [
                ("__path", Primitive::Path),
                ("__getContext", Primitive::GetContext),
                ("__hasContext", Primitive::HasContext),
                ("__appendContext", Primitive::AppendContext(None)),
            ] {
                globals.insert(name, Thunk::Done(Head::Primitive(op)));
            }
            globals.insert(
                "__unsafeDiscardStringContext",
                Thunk::Done(Head::Primitive(Primitive::DiscardStringContext)),
            );
            globals.insert(
                "__unsafeGetAttrPos",
                Thunk::Done(Head::Primitive(Primitive::UnsafeGetAttrPos(None))),
            );
            globals.insert(
                "__readDir",
                Thunk::Done(Head::Primitive(Primitive::ReadDir)),
            );
        }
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
                Head::FlakeSelf(flake) => {
                    self.charge(1 + name.len())?;
                    if let Some(id) = self.flake_field(&flake, name)? {
                        return self.force(id, depth);
                    }
                }
                Head::Builtins => {
                    if let Some(value) = self.try_select(&set, name, depth)? {
                        return Ok(value);
                    }
                }
                Head::Recipe(_) => {
                    return Err(Error::Unsupported("derivation attribute selection"));
                }
                _ => return Err(Error::Type("attribute set in with")),
            }
        }
        Err(Error::Undefined(name.into()))
    }

    fn raw_path(&mut self, tree: TreeId, suffix: &str) -> Result<Head<'a>> {
        self.charge(128 + suffix.len())?;
        Ok(Head::RawPath(tree, source_suffix(suffix)?.into()))
    }

    fn identity(&self, id: Id) -> Id {
        match self.heap[id] {
            Thunk::Alias(target) => target,
            _ => id,
        }
    }

    // Inside tryEval, remember what a thunk held before it became Busy.
    // A caught error puts it back, so forcing it again repeats the
    // evaluation instead of reporting a cycle.
    fn busy(&mut self, id: Id) {
        let previous = std::mem::replace(&mut self.heap[id], Thunk::Busy);
        if self.catching > 0 {
            self.unwind.push((id, previous));
        }
    }

    fn force(&mut self, id: Id, depth: usize) -> Result<Head<'a>> {
        let result = self.force_thunk(id, depth);
        if result.is_err() && self.error_at.is_none() {
            self.locate(id);
        }
        result
    }

    // Remember where the innermost failing binding was defined. Only
    // bindings parsed from archive modules have recorded positions.
    fn locate(&mut self, id: Id) {
        if let Ok(index) = self.positions.binary_search_by_key(&id, |(id, _)| *id) {
            self.error_at = self.positions[index].1;
        }
    }

    // Attach the recorded position to an error leaving the evaluator.
    #[cfg(feature = "verified-sources")]
    fn located(&mut self, error: Error) -> Error {
        match self.error_at.take() {
            Some(pos) if !matches!(error, Error::At { .. }) => Error::At {
                file: pos.file.to_string(),
                line: pos.line,
                column: pos.column,
                error: Box::new(error),
            },
            _ => error,
        }
    }

    fn force_thunk(&mut self, id: Id, depth: usize) -> Result<Head<'a>> {
        let result = match self.heap[id].clone() {
            Thunk::Unsupported(feature) => return Err(Error::Unsupported(feature)),
            Thunk::Alias(target) => return self.force(target, depth),
            Thunk::Busy => return Err(Error::Recursion),
            Thunk::Done(value) => return Ok(value),
            Thunk::Pending(Expr::Var(name), env) => {
                if depth + 1 >= self.depth_limit {
                    return Err(Error::Limit);
                }
                self.charge(128)?;
                self.busy(id);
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
                self.busy(id);
                self.evaluate(expr, &env, depth + 1)?
            }
            #[cfg(feature = "verified-sources")]
            Thunk::Output { fields, name, path } => self.output_metadata(&fields, name, path)?,
            #[cfg(feature = "verified-sources")]
            Thunk::StorePath { args, output } => {
                self.busy(id);
                self.logical_path(args, output, depth + 1)?
            }
            Thunk::MappedField {
                function,
                key,
                argument,
            } => {
                // Preserve the depth of (function key) argument. Only the outer
                // application can be shared, so the partial needs no heap slot.
                if depth + 1 >= self.depth_limit {
                    return Err(Error::Limit);
                }
                self.busy(id);
                self.charge(128)?;
                let key = self.push(Thunk::Done(Head::String(key)));
                let func = self.force(function, depth + 2)?;
                let partial = self.apply(func, key, depth + 2)?;
                self.apply(partial, argument, depth + 1)?
            }
            Thunk::Mapped { function, argument } => {
                if depth >= self.depth_limit {
                    return Err(Error::Limit);
                }
                self.busy(id);
                let func = self.force(function, depth + 1)?;
                self.apply(func, argument, depth + 1)?
            }
            Thunk::Flake {
                entry,
                inputs,
                nar_hash,
            } => {
                self.busy(id);
                self.apply_flake(id, entry, inputs, nar_hash, depth)?
            }
            #[cfg(feature = "verified-sources")]
            Thunk::LockedFlake {
                tree,
                path,
                inputs,
                overlay,
            } => {
                self.busy(id);
                self.apply_locked_flake(id, (tree, &path), &inputs, &overlay, depth)?
            }
            Thunk::Inherited(source, name) => {
                if depth >= self.depth_limit {
                    return Err(Error::Limit);
                }
                self.busy(id);
                let set = self.force(source, depth + 1)?;
                self.select(set, name, depth + 1)?
            }
        };
        self.heap[id] = Thunk::Done(result.clone());
        Ok(result)
    }

    fn condition(&mut self, expr: &'a Expr, env: &Env<'a>, depth: usize) -> Result<bool> {
        let Head::Bool(value) = self.evaluate(expr, env, depth + 1)? else {
            return Err(Error::Type("boolean condition"));
        };
        Ok(value)
    }

    fn evaluate(&mut self, expr: &'a Expr, env: &Env<'a>, depth: usize) -> Result<Head<'a>> {
        if depth >= self.depth_limit {
            return Err(Error::Limit);
        }
        self.charge(128)?;
        match expr {
            Expr::Path(path) => Ok(Head::Path(path.clone())),
            Expr::BlockedPath | Expr::FetchUrlPath => Err(Error::InvalidSourcePath),
            // Nix serves <nix/...> from files built into the evaluator, so
            // those names would resolve. Every other name fails catchably,
            // because pure evaluation has no search path.
            Expr::LookupPath(name) if name == "nix" || name.starts_with("nix/") => {
                Err(Error::Unsupported("search paths"))
            }
            Expr::LookupPath(name) => Err(Error::LookupPath(name.clone())),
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
            Expr::Compare {
                left,
                right,
                comparison,
            } => {
                let lhs = self.evaluate(left, env, depth + 1)?;
                let rhs = self.evaluate(right, env, depth + 1)?;
                let result = match comparison {
                    Comparison::Equal | Comparison::NotEqual => self.equal(lhs, rhs, depth)?,
                    Comparison::Less | Comparison::NotLess => self.less(lhs, rhs, depth)?,
                };
                Ok(Head::Bool(
                    result != matches!(comparison, Comparison::NotEqual | Comparison::NotLess),
                ))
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
            Expr::Concat(terms) => self.concat(terms, env, depth),
            Expr::Interpolate(parts) => {
                let mut output = StringBuffer::default();
                for part in parts {
                    match self.evaluate(part, env, depth + 1)? {
                        value @ (Head::String(_) | Head::ContextString(..)) => {
                            self.append_string(&mut output, value)?;
                        }
                        Head::FlakeSelf(_) => {
                            return Err(Error::Unsupported("flake self interpolation"));
                        }
                        #[cfg(feature = "verified-sources")]
                        value @ (Head::Set(_) | Head::Path(_)) if self.archive_mode() => {
                            self.stringify(
                                value,
                                &mut output,
                                &mut Vec::new(),
                                depth + 1,
                                builtins::Coercion::StringOnly,
                            )?;
                        }
                        Head::Path(_) => return Err(Error::Unsupported("path interpolation")),
                        Head::Set(_) | Head::Recipe(_) => {
                            return Err(Error::Unsupported("attribute set string coercion"));
                        }
                        _ => return Err(Error::Type("string in interpolation")),
                    }
                }
                Ok(output.finish())
            }
            Expr::Arithmetic(first, rest) => {
                let mut value = self.evaluate(first, env, depth + 1)?;
                for (op, term) in rest {
                    let right = self.evaluate(term, env, depth + 1)?;
                    value = self.arithmetic(value, op, right, depth)?;
                }
                Ok(value)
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
