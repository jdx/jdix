mod arithmetic;
mod attributes;
mod bindings;
#[cfg(feature = "verified-sources")]
mod builtin_fields;
mod builtins;
mod class;
#[cfg(feature = "verified-sources")]
pub(crate) mod closure;
mod context;
#[cfg(feature = "verified-sources")]
pub(crate) use context::FilteredCopy;
#[cfg(feature = "verified-sources")]
mod derivation;
mod equality;
mod expression;
#[cfg(feature = "verified-sources")]
mod fetch_tree;
#[cfg(feature = "verified-sources")]
mod fetch_url;
mod field_name;
mod fields;
mod flakes;
#[cfg(feature = "verified-sources")]
mod get_flake;
mod globals;
mod imports;
mod inspect;
pub(crate) mod json;
mod lists;
mod matching;
mod operators;
mod plain;
mod position;
#[cfg(feature = "verified-sources")]
mod print;
mod replace;
mod sets;
#[cfg(feature = "verified-sources")]
mod similar;
mod split;
mod strings;
mod toml;
mod values;
mod variables;
mod versions;
mod xml;

use crate::bundle::{Bundle, SourcePath, TreeId, source_suffix};
use crate::parse::validate;
use crate::parse::{Arithmetic, Expr, IdentifierOrder};
use crate::{Error, Result, Value};
use builtins::Primitive;
use context::{Context, StringBuffer};
use field_name::FieldName;
use fields::Fields;
pub(crate) use flakes::graph_package;
use imports::Imports;
use inspect::Kind;
use plain::Plain;
use std::collections::BTreeMap;
use std::rc::Rc;

// Environments and attribute sets only hold indices into the evaluation's
// thunk arena. Even mutually recursive closures are released with the arena.
type Id = usize;
const MAX_DATA_DEPTH: usize = 64;
pub(crate) const DEFAULT_TOML_BYTES: usize = 64 * 1024;
pub(crate) const WORK_BUDGET: usize = 8 * 1024 * 1024;
const BULK_STEP: usize = 256;

// An output above this many bytes counts for two copies.
const LONG_OUTPUT: usize = 1 << 20;
// The value of a field that Nix has only if a tarball's server named a
// commit, which fetchers do not report. Even its presence is unknown. See
// `sets::optional` for the rules that every operation on sets follows.
const MAYBE_ABSENT: &str = "rev or revCount of a builtins.getFlake tarball";
/// The only names that such a field can have, in any set.
const MAYBE_ABSENT_FIELDS: [&str; 3] = ["rev", "revCount", "shortRev"];
type Env<'a> = Rc<Scope<'a>>;

struct Scope<'a> {
    parent: Option<Env<'a>>,
    frame: Frame<'a>,
}

enum Frame<'a> {
    Shared(Rc<Fields<'a>>),
    // A let expression always installs its statically sorted bindings in one
    // consecutive range. Only the starting slot differs between invocations.
    Let(&'a crate::parse::Let, Id),
    // A positional argument only belongs to this frame. Store its binding
    // here instead of allocating a shared vector for a single entry.
    Argument(&'a str, Id),
    // A destructured argument lives only in this frame. The parser owns
    // both the names and the alias for the whole evaluation. Borrow each
    // String by a thin pointer to keep each entry to two words.
    Pattern(Box<[(&'a String, Id)]>),
    With(Id),
    // The names a scopedImport adds between a file and the globals.
    Import(Rc<Fields<'a>>),
}

impl<'a> Scope<'a> {
    fn binding(&self, index: usize) -> Option<Id> {
        match &self.frame {
            Frame::Shared(fields) | Frame::Import(fields) => fields.get(index).map(|(_, id)| *id),
            Frame::Let(fields, base) if index < fields.named.len() => Some(base + index),
            Frame::Argument(_, id) if index == 0 => Some(*id),
            Frame::Pattern(fields) => fields.get(index).map(|(_, id)| *id),
            _ => None,
        }
    }

    fn extend(self: &Rc<Self>, frame: Frame<'a>) -> Env<'a> {
        Rc::new(Self {
            parent: Some(self.clone()),
            frame,
        })
    }
}

#[derive(Clone)]
enum Thunk<'a> {
    Pending(&'a Expr, Env<'a>),
    // An arithmetic run up to this many operators, the unevaluated left
    // operand of a replaced operator further along the same run.
    Infix(&'a Expr, usize, Env<'a>),
    #[cfg(feature = "verified-sources")]
    JsonRecord(&'a str),
    Inherited(Id, &'a str),
    // A flake has a single call per lock node. Keep this uncommon payload
    // and the corresponding flake self view out of every arena slot.
    Flake(Rc<flakes::Call<'a>>),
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
    LockedFlake(Rc<closure::Call<'a>>),
    // A locked input without an archive: its label and the reason.
    #[cfg(feature = "verified-sources")]
    Unavailable(Rc<(String, String)>),
    // Two checked indices share one word on 64-bit targets. Even a
    // deferred mapping should fit in the same slot as a forced value.
    MappedField {
        function: u32,
        key: FieldName<'a>,
        argument: u32,
    },
    Generated {
        function: Id,
        index: i64,
    },
    Mapped {
        function: Id,
        argument: Id,
    },
    // A forced variable alias points directly at the memoized target. Nested
    // equality distinguishes a shared value from two equivalent expressions.
    Alias(Id),
    // The identity of a traced tree, such as a root flake's outPath or
    // narHash, or its Git metadata when `metadata` is set. Forcing it
    // records that it was exposed, then aliases the value.
    #[cfg(feature = "verified-sources")]
    Observed {
        tree: TreeId,
        value: Id,
        metadata: bool,
    },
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
    String(Plain),
    ContextString(Rc<str>, Rc<Context>),
    // Bytes produced when substring cuts inside a multibyte character.
    // Rejoining valid UTF-8 normalizes back to String or ContextString.
    ByteString(Rc<[u8]>, Option<Rc<Context>>),
    Path(Rc<SourcePath>),
    // Lexical paths are inert. A verified closure may remember which typed
    // archive root we ascended from, solely to return to that same root.
    #[cfg(feature = "verified-sources")]
    LexicalPath(Rc<str>, Option<Rc<SourcePath>>),
    Set(Rc<Fields<'a>>),
    List(Rc<[Id]>),
    Builtins,
    // Source-only inputs and their opaque outPath never become plain strings.
    Raw(TreeId, Option<Id>),
    RawPath(TreeId, Rc<str>),
    // A partial flake view must not masquerade as an ordinary attribute set.
    FlakeSelf(Rc<flakes::Flake<'a>>),
    Primitive(Primitive),
    Recipe(Id),
    Closure(&'a crate::parse::Lambda, Env<'a>),
}

struct Eval<'a> {
    names: field_name::Names<'a>,
    patterns: matching::Patterns,
    empty_list: Rc<[Id]>,
    heap: Vec<Thunk<'a>>,
    positions: position::Positions<'a>,
    order: &'a IdentifierOrder,
    budget: usize,
    // Limits the bytes that long steps, appends and new texts can copy.
    bulk: usize,
    // How many thunks the arena can hold.
    thunks: usize,
    depth_limit: usize,
    /// What the call of a builtin adds to the depth. It takes about as much stack as
    /// the operation that calls it. Plain expressions are evaluated on the caller's
    /// stack with a small limit, which leaves room for that without counting it.
    builtin_depth: usize,
    toml_bytes: usize,
    json_bytes: usize,
    #[cfg(feature = "verified-sources")]
    manifest: json::Manifest<'a>,
    #[cfg(feature = "verified-sources")]
    identities: derivation::Identities,
    #[cfg(feature = "verified-sources")]
    github_trees: Vec<(crate::locked_inputs::Source, crate::bundle::TreeId, Id)>,
    #[cfg(feature = "verified-sources")]
    git_trees: Vec<fetch_tree::GitTree>,
    #[cfg(feature = "verified-sources")]
    fetched: fetch_tree::Fetched<'a>,
    // Realizes the outputs that evaluation reads, if the caller allows it.
    #[cfg(feature = "verified-sources")]
    realize: Option<crate::verified::Realize<'a>>,
    #[cfg(feature = "verified-sources")]
    builtin_fields: Option<Rc<Fields<'a>>>,
    // `builtins` is the whole pure set without recording derivations.
    #[cfg(feature = "verified-sources")]
    namespace: bool,
    derivations: bool,
    target: Option<crate::CompatibilityTarget>,
    // Variables `builtins.getEnv` may read. Only an impure caller supplies
    // them. Pure evaluation never consults the process environment.
    environment: Option<&'a BTreeMap<String, String>>,
    imports: Option<Imports<'a>>,
    // Whether any set has a field that Nix might omit. Most evaluations
    // have none, and then skip every check for one.
    optional_fields: bool,
    // The `narHash` of each source whose reads are traced, by which
    // `sets::revision` knows the sets that have its Git metadata.
    traced_hashes: Vec<(Id, crate::bundle::TreeId)>,
    // Open builtins.tryEval calls. While any is open, the undo log holds
    // the previous contents of each thunk marked Busy.
    catching: usize,
    unwind: Vec<(Id, Thunk<'a>)>,
    // The innermost binding with a known position whose evaluation failed.
    // Cleared again when tryEval or a fallback catches the error.
    error_at: Option<crate::parse::Position>,
    /// For an error about a name that isn't there. Nothing catches that one.
    #[cfg(feature = "verified-sources")]
    miss: Option<similar::Miss<'a>>,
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

/// Force only `inputs` of a flake. No source tree is attached, so a path
/// literal is inert unless an input declaration uses it.
#[cfg(feature = "verified-sources")]
pub(crate) fn flake_inputs(source: &str) -> Result<Value> {
    use crate::parse;
    // The grammar for a verified flake, as declaration checks use. This origin
    // also leaves `../lib` inert, which is valid in a flake in a subdirectory.
    let state = parse::ParseState::archive(parse::MAX_TOKENS, parse::MAX_SOURCE);
    let origin = crate::bundle::Origin::local_root();
    let expr = parse::parse_file(source, Some(origin), &state)?;
    let (mut eval, globals) = Eval::new(&expr, &state.order, false, None)?;
    let flake = eval.evaluate(&expr, &globals, 0)?;
    match eval.try_select(&flake, "inputs", 0)? {
        Some(inputs) => eval.materialize(inputs, &mut Vec::new()),
        None => Ok(Value::Attrs(BTreeMap::new())),
    }
}

#[cfg(feature = "verified-sources")]
pub(crate) fn archive<'a>(
    expr: &'a Expr,
    bundle: &'a Bundle<'a>,
    target: crate::CompatibilityTarget,
    limits: &crate::archive::Limits,
) -> Result<Value> {
    archive_with_derivations(expr, bundle, target, limits, None).map(|found| found.value)
}

/// Like [archive], and return the derivations that the value names.
#[cfg(feature = "verified-sources")]
pub(crate) fn archive_with_derivations<'a>(
    expr: &'a Expr,
    bundle: &'a Bundle<'a>,
    target: crate::CompatibilityTarget,
    limits: &crate::archive::Limits,
    suggestions: Option<&crate::Suggestions>,
) -> Result<crate::ArchiveEvaluation> {
    let (mut eval, globals) = Eval::new_archive(expr, bundle, target, limits)?;
    let value = eval
        .evaluate(expr, &globals, 0)
        .and_then(|head| eval.materialize(head, &mut Vec::new()))
        .inspect_err(|error| eval.suggest(error, suggestions))?;
    let derivations = eval.identities.named_in(&value);
    Ok(crate::ArchiveEvaluation { value, derivations })
}

/// Evaluate an expression string for display, optionally selecting a
/// path of literal names and applying a function to the result.
#[cfg(feature = "verified-sources")]
pub(crate) struct Printing<'a> {
    pub expression: &'a Expr,
    pub attribute: &'a [&'a str],
    pub apply: Option<&'a Expr>,
    pub environment: Option<&'a BTreeMap<String, String>>,
    pub output: crate::Output,
}

#[cfg(feature = "verified-sources")]
pub(crate) fn print<'a>(
    root: &'a Expr,
    bundle: &'a Bundle<'a>,
    request: Printing<'a>,
    target: crate::CompatibilityTarget,
    limits: &crate::archive::Limits,
) -> Result<crate::Printed> {
    let (mut eval, _) = Eval::new_archive(root, bundle, target, limits)?;
    eval.environment = request.environment;
    eval.namespace = true;
    let result = (|| {
        let id = eval.extra_expression(request.expression)?;
        let mut head = eval.force(id, 0)?;
        for (i, name) in request.attribute.iter().enumerate() {
            head = eval
                .try_select(&head, name, 0)?
                .ok_or_else(|| Error::MissingAttribute(vec![request.attribute[..=i].join(".")]))?;
        }
        eval.print_value(head, request.apply, request.output)
    })();
    result.map_err(|error| eval.located(error))
}

pub(crate) fn package<'a>(
    expr: &'a Expr,
    order: &'a IdentifierOrder,
    bundle: Option<&'a Bundle<'a>>,
    system: &str,
    name: &str,
) -> Result<Value> {
    let (mut eval, globals) = Eval::new(expr, order, true, bundle)?;
    let root = eval.evaluate(expr, &globals, 0)?;
    let outputs = eval.select(root, "outputs", 0)?;
    // The outputs function receives its own result lazily. Demanding self
    // while computing the outer set is a strict cycle.
    let this = eval.push(Thunk::Busy);
    let args = eval.push(Thunk::Done(Head::Set(Rc::new(
        vec![("self".into(), this)].into(),
    ))));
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
    eval.heap[this] = Thunk::Done(eval.flake(fields, Rc::default(), None)?);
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
        eval.builtin_depth = 1;
        eval.budget = limits.work;
        eval.bulk = limits.bulk;
        eval.thunks = limits.thunks;
        eval.toml_bytes = limits.toml_bytes;
        eval.json_bytes = limits.json_bytes;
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
            names: Default::default(),
            patterns: Default::default(),
            empty_list: Rc::default(),
            positions: position::Positions::default(),
            order,
            budget: WORK_BUDGET,
            bulk: usize::MAX,
            thunks: usize::MAX,
            depth_limit: 96,
            builtin_depth: 0,
            toml_bytes: DEFAULT_TOML_BYTES,
            json_bytes: crate::parse::MAX_SOURCE,
            #[cfg(feature = "verified-sources")]
            manifest: Default::default(),
            #[cfg(feature = "verified-sources")]
            identities: Default::default(),
            #[cfg(feature = "verified-sources")]
            github_trees: Vec::new(),
            #[cfg(feature = "verified-sources")]
            git_trees: Vec::new(),
            #[cfg(feature = "verified-sources")]
            fetched: Default::default(),
            #[cfg(feature = "verified-sources")]
            realize: None,
            #[cfg(feature = "verified-sources")]
            builtin_fields: None,
            #[cfg(feature = "verified-sources")]
            namespace: false,
            derivations,
            target: None,
            environment: None,
            imports: None,
            optional_fields: false,
            traced_hashes: Vec::new(),
            catching: 0,
            unwind: Vec::new(),
            error_at: None,
            #[cfg(feature = "verified-sources")]
            miss: None,
        };
        let numeric = |op| Thunk::Done(Head::Primitive(Primitive::Numeric(op, None)));
        let bitwise = |op| Thunk::Done(Head::Primitive(Primitive::Bitwise(op, None)));
        let mut globals = BTreeMap::from([
            (
                "__hashFile",
                Thunk::Done(Head::Primitive(Primitive::HashFile(None))),
            ),
            #[cfg(feature = "verified-sources")]
            (
                "__convertHash",
                Thunk::Done(Head::Primitive(Primitive::ConvertHash)),
            ),
            (
                "__hashString",
                Thunk::Done(Head::Primitive(Primitive::HashString(None))),
            ),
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
            ("__toPath", Thunk::Done(Head::Primitive(Primitive::ToPath))),
            ("__toXML", Thunk::Done(Head::Primitive(Primitive::ToXml))),
            ("__add", numeric(Arithmetic::Add)),
            ("__sub", numeric(Arithmetic::Subtract)),
            ("__mul", numeric(Arithmetic::Multiply)),
            ("__div", numeric(Arithmetic::Divide)),
            ("__bitAnd", bitwise(builtins::BitOp::And)),
            ("__bitOr", bitwise(builtins::BitOp::Or)),
            ("__bitXor", bitwise(builtins::BitOp::Xor)),
            (
                "__parseDrvName",
                Thunk::Done(Head::Primitive(Primitive::ParseDrvName)),
            ),
            ("__seq", Thunk::Done(Head::Primitive(Primitive::Seq(None)))),
            (
                "__trace",
                Thunk::Done(Head::Primitive(Primitive::Seq(None))),
            ),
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
        if bundle.is_some_and(Bundle::has_source_paths) {
            globals.insert(
                "placeholder",
                Thunk::Done(Head::Primitive(Primitive::Placeholder)),
            );
            globals.insert(
                "__warn",
                Thunk::Done(Head::Primitive(Primitive::Warn(None))),
            );
            for (name, op) in [
                ("__getContext", Primitive::GetContext),
                ("__hasContext", Primitive::HasContext),
                ("__appendContext", Primitive::AppendContext(None)),
                (
                    "__addDrvOutputDependencies",
                    Primitive::AddDrvOutputDependencies,
                ),
                (
                    "__unsafeDiscardOutputDependency",
                    Primitive::DiscardOutputDependency,
                ),
                (
                    "__unsafeDiscardStringContext",
                    Primitive::DiscardStringContext,
                ),
                ("__unsafeGetAttrPos", Primitive::UnsafeGetAttrPos(None)),
            ] {
                globals.insert(name, Thunk::Done(Head::Primitive(op)));
            }
        }
        #[cfg(feature = "verified-sources")]
        if bundle.is_some_and(Bundle::is_archive) {
            for (name, op) in [
                ("__pathExists", Primitive::PathExists),
                ("__path", Primitive::Path),
                ("__readFileType", Primitive::ReadFileType),
                ("__filterSource", Primitive::FilterSource(None)),
                ("__readDir", Primitive::ReadDir),
            ] {
                globals.insert(name, Thunk::Done(Head::Primitive(op)));
            }
        }
        // The other builtins are the same values as in `builtins`, looked up only
        // when used, so that one we lack does not reject the whole expression.
        let builtins = eval.push(Thunk::Done(Head::Builtins));
        for &name in globals::GLOBAL_NAMES {
            globals
                .entry(name)
                .or_insert(Thunk::Inherited(builtins, globals::builtin_name(name)));
        }
        validate(expr, &mut vec![globals.keys().copied().collect()])?;
        let fields = globals
            .into_iter()
            .map(|(name, thunk)| (name.into(), eval.push(thunk)))
            .collect();
        let scope = Rc::new(Scope {
            parent: None,
            frame: Frame::Shared(Rc::new(fields)),
        });
        eval.imports = bundle.map(|bundle| Imports::new(bundle, scope.clone()));
        Ok((eval, scope))
    }

    // Bound work, including expansion of shared subtrees and repeated concatenation.
    fn charge(&mut self, cost: usize) -> Result<()> {
        if self.heap.len() > self.thunks {
            return Err(Error::Limit);
        }
        self.budget = self.budget.checked_sub(cost).ok_or(Error::Limit)?;
        // One charge above this is mostly bytes that the step copies or scans.
        if cost > BULK_STEP {
            let bulk = self.bulk.checked_sub(cost - BULK_STEP);
            self.bulk = bulk.ok_or(Error::Limit)?;
        }
        Ok(())
    }

    // Count a new text of this length as bulk work, after `charge` has taken
    // its cost. That leaves out what is within the step.
    fn count_text(&mut self, bytes: usize) -> Result<()> {
        self.count_bulk(bytes.min(BULK_STEP))
    }

    fn count_bulk(&mut self, bytes: usize) -> Result<()> {
        self.bulk = self.bulk.checked_sub(bytes).ok_or(Error::Limit)?;
        Ok(())
    }

    // Append to a string or list of `len` bytes. It can grow by many small
    // pieces, so every byte counts as bulk work, however short the piece is.
    fn charge_append(&mut self, len: usize, bytes: usize) -> Result<()> {
        self.budget = self.budget.checked_sub(bytes).ok_or(Error::Limit)?;
        self.count_bulk(bytes)?;
        self.count_second_copy(len, bytes)
    }

    // Finishing a string or list copies its buffer, and both copies exist for
    // a moment. Count what is appended to a long one twice.
    fn count_second_copy(&mut self, len: usize, bytes: usize) -> Result<()> {
        if len.saturating_add(bytes) > LONG_OUTPUT {
            self.count_bulk(bytes)?;
        }
        Ok(())
    }

    // Account for copying a field and comparing keys along the insertion path.
    fn charge_insert(&mut self, name: impl AsRef<[u8]>, count: usize) -> Result<()> {
        let name = name.as_ref();
        self.charge(128 + name.len() * (2 + (count + 1).ilog2() as usize))
    }

    fn push(&mut self, thunk: Thunk<'a>) -> Id {
        let id = self.heap.len();
        self.heap.push(thunk);
        id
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

    /// Run `f` as `builtins.tryEval` would: `None` for an error Nix documents
    /// as catchable, a throw or failed assertion. A lookup path fails the
    /// same way under pure evaluation. Everything else, including abort,
    /// limits and unsupported features, still propagates.
    fn recover<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<Option<T>> {
        let start = self.unwind.len();
        let located = self.error_at.clone();
        self.catching += 1;
        let result = f(self);
        self.catching -= 1;
        // After success no thunk forced here is still Busy. After an
        // error, put each one back, latest first.
        for (id, previous) in self.unwind.drain(start..).rev() {
            if matches!(self.heap[id], Thunk::Busy) {
                self.heap[id] = previous;
            }
        }
        match result {
            Ok(value) => Ok(Some(value)),
            Err(Error::Throw(_) | Error::AssertionFailed | Error::LookupPath(_)) => {
                self.error_at = located;
                Ok(None)
            }
            Err(other) => Err(other),
        }
    }

    fn force(&mut self, id: Id, depth: usize) -> Result<Head<'a>> {
        // An alias normally points at an evaluated target. Keep the fallback
        // for a lazy internal field so errors keep the innermost location.
        if let Thunk::Done(value) = &self.heap[self.identity(id)] {
            return Ok(value.clone());
        }
        let result = self.force_thunk(id, depth);
        if result.is_err() && self.error_at.is_none() {
            self.locate(id);
        }
        result
    }

    // Remember where the innermost failing binding was defined. Only
    // bindings parsed from archive modules have recorded positions.
    fn locate(&mut self, id: Id) {
        if let Some(pos) = self.positions.get(id) {
            self.error_at = pos.cloned();
        }
    }

    // Name the place in the user's own flake that uses a name which isn't there. An error
    // from inside of the value already has the place of its binding.
    #[cfg(feature = "verified-sources")]
    fn locate_use(&mut self, place: usize) {
        if self.error_at.is_none()
            && let Some(imports) = &self.imports
        {
            self.error_at = imports.bundle.use_position(place);
        }
    }

    // Attach the recorded position to an error leaving the evaluator.
    #[cfg(feature = "verified-sources")]
    fn located(&mut self, error: Error) -> Error {
        match self.error_at.take() {
            Some(pos) if !matches!(error, Error::At { .. }) => Error::At {
                file: pos.file.name.to_string(),
                line: pos.line,
                column: pos.column,
                error: Box::new(error),
            },
            _ => error,
        }
    }

    fn force_mapped(
        &mut self,
        id: Id,
        function: Id,
        argument: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        if depth >= self.depth_limit {
            return Err(Error::Limit);
        }
        self.busy(id);
        let func = self.force(function, depth + 1)?;
        self.apply(func, argument, depth + 1)
    }

    fn force_thunk(&mut self, id: Id, depth: usize) -> Result<Head<'a>> {
        let thunk = self.heap[id].clone();
        // A compact field may be a bare variable. Expand it before dispatch
        // so forwarding an argument keeps the original thunk's identity.
        #[cfg(feature = "verified-sources")]
        let thunk = match thunk {
            Thunk::Pending(Expr::Compact(part), env) => {
                if depth + 1 >= self.depth_limit {
                    return Err(Error::Limit);
                }
                self.charge(128 + part.reparse_cost())?;
                Thunk::Pending(part.get()?, env)
            }
            other => other,
        };
        let result = match thunk {
            #[cfg(feature = "verified-sources")]
            Thunk::JsonRecord(record) => self.json_record(record)?,
            Thunk::Unsupported(feature) => return Err(Error::Unsupported(feature)),
            #[cfg(feature = "verified-sources")]
            Thunk::Unavailable(input) => {
                return Err(Error::UnavailableInput {
                    input: input.0.clone(),
                    reason: jdix_core::redact::text(&input.1).into_owned(),
                });
            }
            Thunk::Alias(target) => return self.force(target, depth),
            #[cfg(feature = "verified-sources")]
            Thunk::Observed {
                tree,
                value,
                metadata,
            } => {
                let source = self.archive_source(tree)?;
                if metadata {
                    source.record_metadata();
                } else {
                    source.record_identity();
                }
                self.heap[id] = Thunk::Alias(self.identity(value));
                return self.force(value, depth);
            }
            Thunk::Busy => return Err(Error::Recursion),
            Thunk::Done(value) => return Ok(value),
            Thunk::Pending(Expr::Var(name, slot), env) => {
                if depth + 1 >= self.depth_limit {
                    return Err(Error::Limit);
                }
                self.charge(128)?;
                self.busy(id);
                if let Some(target) = self.variable(name, &env, slot)? {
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
            Thunk::Infix(run, count, env) => {
                if depth + 1 >= self.depth_limit {
                    return Err(Error::Limit);
                }
                self.charge(128)?;
                self.busy(id);
                self.infix(run, count, &env, depth + 1)?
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
                // A failed callback may be retried. Charge each conversion
                // from the shared field name to a Nix string.
                self.charge(128 + key.len())?;
                let key = self.push(Thunk::Done(key.to_head()));
                let func = self.force(function as usize, depth + 2)?;
                let partial = self.apply(func, key, depth + 2)?;
                self.apply(partial, argument as usize, depth + 1)?
            }
            Thunk::Generated { function, index } => {
                // genList already paid for this argument. Publish the mapping
                // before busy() logs it so tryEval retries reuse the same slot.
                let argument = self.push(Thunk::Done(Head::Int(index)));
                self.heap[id] = Thunk::Mapped { function, argument };
                self.force_mapped(id, function, argument, depth)?
            }
            Thunk::Mapped { function, argument } => {
                self.force_mapped(id, function, argument, depth)?
            }
            Thunk::Flake(node) => {
                self.busy(id);
                self.apply_flake(id, &node, depth)?
            }
            #[cfg(feature = "verified-sources")]
            Thunk::LockedFlake(node) => {
                self.busy(id);
                self.apply_locked_flake(id, &node, depth)?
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
}

#[test]
fn forcing_an_alias_only_skips_evaluation_for_a_cached_target() {
    let order = IdentifierOrder::default();
    let (mut eval, env) = Eval::new(&Expr::Int(0), &order, false, None).unwrap();
    let pending = eval.push(Thunk::Pending(&Expr::Int(42), env));
    let alias = eval.push(Thunk::Alias(pending));
    assert!(matches!(eval.force(alias, 0), Ok(Head::Int(42))));
    eval.budget = 0;
    assert!(matches!(
        eval.force(alias, eval.depth_limit),
        Ok(Head::Int(42))
    ));
    let busy = eval.push(Thunk::Busy);
    let cycle = eval.push(Thunk::Alias(busy));
    assert!(matches!(eval.force(cycle, 0), Err(Error::Recursion)));
}
