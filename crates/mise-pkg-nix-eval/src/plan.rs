use crate::bundle::Bundle;
use crate::locked_inputs::{FlakeInput, Prepared};
use crate::parse::{Binding, Expr, Param};
use crate::{Error, Result, Value, eval, parse};
use serde::Deserialize;
use std::collections::BTreeMap;

/// Evaluated input attributes for a single ordinary derivation. These are
/// untrusted data. No builder has been run, store identity computed, or
/// source, output or executable verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackagePlan {
    pub name: String,
    pub system: String,
    pub builder: String,
    /// One string per outer argument. Nested lists stay within that argument.
    pub args: Vec<String>,
}

/// Inspect `packages.<system>.<package>` of a self-contained locked flake.
///
/// Accepts a [version 7 lock](https://nix.dev/manual/nix/2.35/command-ref/new-cli/nix3-flake.html)
/// with only an empty `root` node. The lock does not pin the root source itself.
/// The caller owns the source identity. `self.outputs` refers to the lazy set
/// returned by the outputs function. `self.outputs.packages` and `self.packages`
/// select the same field, so either can alias a named package as the default.
/// Ordinary output fields are also available directly on `self`. The root's
/// `self.inputs` is empty, and `self._type` is `"flake"`. These fields and
/// `outputs` take precedence over identically named user outputs. Source
/// metadata remains unsupported, including presence checks and fallbacks.
/// Open argument patterns may select known fields without enumerating
/// `self`. Comparison with an ordinary set can prove inequality when it
/// has fewer fields than the known flake keys and derivation identity
/// does not apply. Enumeration and string coercion remain unsupported.
/// External inputs and derivation attributes beyond name, system, builder
/// and args are unsupported. Argument list items may be strings, integers,
/// booleans, null or nested lists of those values. Required attributes remain strings.
/// No lock generation, fetching, build or fallback occurs.
pub fn plan_locked_package(
    source: &str,
    lock: &str,
    system: &str,
    package: &str,
) -> Result<PackagePlan> {
    on_stack(|| {
        check_lock(lock)?;
        let (expr, order) = parse::parse(source)?;
        plan(&expr, &order, None, system, package)
    })
}

/// Plan a package from an in-memory bundle rooted at `flake.nix`.
///
/// The [single-source planner](plan_locked_package) restrictions still apply
/// except that imports and `builtins.readFile` can read from the supplied
/// map. Importing a directory resolves to its `default.nix`. Reading text
/// requires an exact file and rejects embedded NULs.
/// Paths resolve relative to the containing file. Each `.` or `..`
/// component is normalized before lookup, staying inside the virtual root
/// at every step. Relative literals such as `lib/pkg.nix` can pass through
/// variables, functions and lists to `import`. Their origin stays fixed.
/// Literals are checked when parsing, even in unused branches. Equality
/// compares normalized relative paths in the same source tree without
/// opening files. A path and a string are unequal. Cross-tree comparisons,
/// constructing paths from strings, coercion and path results are unsupported.
/// Absolute paths are unsupported. A lookup path such as `<nixpkgs>` fails
/// with [crate::Error::LookupPath], since no search path is configured.
/// There is no filesystem fallback.
///
/// Use at most 128 files with canonical slash-separated names up to 512
/// bytes each. Components contain ASCII letters, digits, `+`, `-`, `.` or `_`
/// and must not be `.` or `..`. The 1 MiB source limit covers the entire map.
/// Only demanded files are parsed, sharing the token and evaluation limits.
///
/// The map is unverified input. The caller must authenticate **all** files
/// independently. The root-only lock does not establish their identity and
/// a returned [PackagePlan] does not authorize execution.
pub fn plan_locked_package_bundle(
    sources: &BTreeMap<String, String>,
    lock: &str,
    system: &str,
    package: &str,
) -> Result<PackagePlan> {
    on_stack(|| {
        check_lock(lock)?;
        let bundle = Bundle::new(sources)?;
        plan(
            bundle.root()?,
            bundle.order(),
            Some(&bundle),
            system,
            package,
        )
    })
}

/// Plan a package from a caller-authenticated root and locked input graph.
///
/// Supply one [FlakeInput] per non-root label, under the same constraints
/// as [crate::locked_inputs::reconcile_all]. Every declaration is checked
/// before evaluation. Each flake receives its direct inputs and recursive
/// `self`. Its `inputs` field excludes itself. The `outputs` field exposes
/// its declared outputs. Aliases share one lazy flake per label.
///
/// Paths remain inside their defining tree, including the selected subdirectory
/// of a pinned input. An unused field in an input may refer outside
/// the tree. Evaluating the literal fails before lookup. The root still
/// rejects such paths at parse time, even in unused branches.
/// All sources share parsing, import and evaluation limits.
/// For `flake = false`, use `import (data + "/module.nix")` or
/// `builtins.readFile (data.outPath + "/version")`. Only one canonical suffix
/// is supported. The opaque path cannot be used as plain text or in a plan.
/// Other source metadata and implicit dependencies are unsupported.
/// The package restrictions of [plan_locked_package] apply.
///
/// The caller must authenticate the root, lock and every input, including
/// unused files. Matching descriptors do not prove the contents of the supplied
/// files. The resulting plan is untrusted data and grants no execution authority.
pub fn plan_locked_package_graph(
    root: &BTreeMap<String, String>,
    lock: &str,
    inputs: &BTreeMap<String, FlakeInput<'_>>,
    system: &str,
    package: &str,
) -> Result<PackagePlan> {
    on_stack(|| {
        let sources = Prepared::new(root, lock, inputs).map_err(|e| Error::Inputs(Box::new(e)))?;
        recipe(eval::graph_package(&sources, system, package)?, system)
    })
}

// The planners' depth cap bounds recursion, not stack bytes, and
// unoptimized frames are large. Run each plan on a scoped worker so the
// cap is reached before the stack runs out on any caller's thread.
const PLAN_STACK_BYTES: usize = 16 << 20;

fn on_stack<T: Send>(run: impl FnOnce() -> Result<T> + Send) -> Result<T> {
    let progress = mise_pkg_core::progress::context();
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(PLAN_STACK_BYTES)
            .spawn_scoped(scope, || {
                mise_pkg_core::progress::enter(progress.as_ref(), run)
            })
            .map_err(|_| Error::Limit)?
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

fn plan<'a>(
    expr: &'a Expr,
    order: &'a parse::IdentifierOrder,
    bundle: Option<&'a Bundle<'a>>,
    system: &str,
    package: &str,
) -> Result<PackagePlan> {
    check_flake(expr)?;
    recipe(eval::package(expr, order, bundle, system, package)?, system)
}

pub(crate) fn recipe(value: Value, system: &str) -> Result<PackagePlan> {
    let Value::Attrs(mut attrs) = value else {
        return Err(Error::Type("derivation attribute set"));
    };
    let mut required = |key: &str| {
        let value = attrs
            .remove(key)
            .ok_or_else(|| Error::Missing(key.into()))?;
        let text = string(value)?;
        if text.is_empty() {
            return Err(Error::InvalidPackage("empty required attribute"));
        }
        Ok(text)
    };
    let name = required("name")?;
    // Leave room for the .drv suffix in a 211-byte store object name.
    if name.len() > 207
        || matches!(name.split('-').next(), Some("." | ".."))
        || name.ends_with(".drv")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
    {
        return Err(Error::InvalidPackage("invalid ordinary derivation name"));
    }
    let target = required("system")?;
    let builder = required("builder")?;
    if builder.starts_with("builtin:") {
        return Err(Error::Unsupported("internal Nix builder"));
    }
    if target != system {
        return Err(Error::InvalidPackage(
            "system differs from requested package system",
        ));
    }
    let args = match attrs.remove("args") {
        None => Vec::new(),
        Some(Value::List(items)) => items.into_iter().map(argument).collect::<Result<_>>()?,
        Some(_) => return Err(Error::Type("derivation argument list")),
    };
    if !attrs.is_empty() {
        return Err(Error::Unsupported("extra derivation attributes"));
    }
    Ok(PackagePlan {
        name,
        system: target,
        builder,
        args,
    })
}

fn string(value: Value) -> Result<String> {
    match value {
        Value::String(text) if text.contains('\0') => {
            Err(Error::InvalidPackage("NUL in derivation string"))
        }
        Value::String(text) => Ok(text),
        _ => Err(Error::Type("string derivation attribute or argument")),
    }
}

fn argument(value: Value) -> Result<String> {
    if matches!(value, Value::String(_)) {
        return string(value);
    }
    let mut text = String::new();
    append_argument(value, &mut text)?;
    Ok(text)
}

// Materialization already bounds depth, charges for all string bytes and
// reserves 128 units per list item (more than a decimal i64 and separator).
// Write into one buffer per argument so nesting never recopies entire sublists.
fn append_argument(value: Value, text: &mut String) -> Result<()> {
    match value {
        Value::String(_) => text.push_str(&string(value)?),
        Value::Int(n) => text.push_str(&n.to_string()),
        Value::Bool(true) => text.push('1'),
        Value::Bool(false) | Value::Null => {}
        Value::List(items) => {
            let mut separate = false;
            for item in items {
                if separate {
                    text.push(' ');
                }
                // Only an empty list omits its following separator. Even a
                // nonempty list that renders as "" keeps the separator.
                separate = !matches!(&item, Value::List(inner) if inner.is_empty());
                append_argument(item, text)?;
            }
        }
        Value::Attrs(_) => return Err(Error::Type("plain derivation argument")),
    }
    Ok(())
}

fn check_flake(expr: &Expr) -> Result<()> {
    let Expr::Set { fields, .. } = expr else {
        return Err(Error::Unsupported("non-literal flake root"));
    };
    if !fields.dynamic.is_empty() || !fields.sources.is_empty() {
        return Err(Error::Unsupported("non-literal flake root"));
    }
    for (name, (binding, _)) in &fields.named {
        let Binding::Value(value) = binding else {
            return Err(Error::Unsupported("inherited flake metadata"));
        };
        match (name.as_str(), value) {
            ("description", Expr::String(_)) => {}
            ("inputs", Expr::Set { fields, .. })
                if fields.named.is_empty()
                    && fields.dynamic.is_empty()
                    && fields.sources.is_empty() => {}
            ("inputs", _) => return Err(Error::Unsupported("external flake inputs")),
            ("outputs", Expr::Lambda(lambda))
                if matches!(
                    &lambda.param,
                    Param::Fields { names, .. } if names.keys().any(|n| n != "self")
                ) =>
            {
                return Err(Error::Unsupported("implicit flake inputs"));
            }
            ("outputs", Expr::Lambda(..)) => {}
            ("outputs", _) => return Err(Error::Type("flake outputs function")),
            _ => return Err(Error::Unsupported("flake metadata")),
        }
    }
    Ok(())
}

fn check_lock(lock: &str) -> Result<()> {
    // Use typed fields to reject duplicate JSON keys even for the root node.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Lock {
        version: u64,
        root: String,
        #[serde(rename = "nodes")]
        _nodes: Nodes,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Nodes {
        #[serde(rename = "root")]
        _root: Root,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Root {
        #[serde(default, rename = "inputs")]
        _inputs: Empty,
    }
    #[derive(Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Empty {}

    if lock.len() > 16 * 1024 {
        return Err(Error::Limit);
    }
    // Serde also accepts positional arrays for structs. This lock subset
    // consists solely of objects and fixed scalar values.
    if lock.contains('[') {
        return Err(Error::InvalidLock);
    }
    let lock: Lock = serde_json::from_str(lock).map_err(|_| Error::InvalidLock)?;
    if lock.version != 7 || lock.root != "root" {
        return Err(Error::InvalidLock);
    }
    Ok(())
}
