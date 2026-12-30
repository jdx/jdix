//! Evaluate a small, pure subset of Nix in memory.
//!
//! Supports recursive let bindings, plain and recursive attribute sets, static
//! and computed paths, both forms of `inherit`, updates (`//`), fallbacks (`or`),
//! attribute tests (`?`), functions with name or set parameters (including
//! `@` aliases, defaults and `...`), `with`, conditionals, `throw`, `assert`,
//! boolean operators (`!`, `&&`, `||`, `->`), arithmetic, string addition,
//! equality (`==` and `!=`), double-quoted and indented strings, interpolation, lists and `++`.
//! An `or` that directly follows a simple expression without an attribute
//! path is an argument, the variable of that name: `f g or x` is `f (g or) x`.
//! Ordering operators (`<`, `<=`, `>`, `>=`) compare numbers, strings, paths and lists.
//! `builtins.lessThan` is the curried form of `<`.
//! Paths compare by the bytes of their absolute text, and never with strings.
//! List comparison stops at the first unequal pair.
//!
//! Arithmetic uses checked signed 64-bit integers. Multiplication and division
//! bind more tightly than addition and subtraction. Integer division truncates
//! toward zero. `builtins.add`, `builtins.sub`, `builtins.mul` and
//! `builtins.div` are curried numeric operations. The `+` operator also
//! joins strings. Use spaces around
//! `/` to distinguish it from a path literal.
//!
//! When planning a verified flake closure, `/. + text` can construct a
//! lexical path from a plain absolute string of up to 512 bytes. This
//! supports option validation with `dirOf`, `baseNameOf`, `isPath` and
//! `toString`. The path cannot authorize imports, copies or reads. The
//! exception is text that `toString` or `unsafeDiscardStringContext` returned
//! for a verified source, or for a build output this evaluation has read.
//! `/. + text` then names that source entry, and interpolation copies it.
//!
//! Calling an ordinary set `f` with `f x` applies `f.__functor f x`.
//! Callable sets retain their set type. `builtins.isFunction` returns false
//! and `builtins.functionArgs` requires an actual function.
//!
//! `builtins.fromJSON` decodes a complete string into plain data. It accepts
//! null, booleans, signed 64-bit integers, strings, lists and objects. Later
//! duplicate keys win after all values are checked. Finite binary64 values
//! can be used internally for comparisons, arithmetic, explicit `toString` and
//! derivation argument lists. `builtins.floor` and `builtins.ceil` round to
//! signed 64-bit integers and reject integer inputs inexact in binary64.
//! Returning floats as plain data, embedded NULs, the reserved key
//! `$serde_json::private::Number` and non-finite values are unsupported. Input text is
//! limited to 1 MiB. Verified flake closures admit 3 MiB documents plus
//! up to 8 MiB of verified catalogs containing tables of small records.
//! Decoded values are limited to 64 levels including the root.
//!
//! `builtins.toJSON` and `__toJSON` encode nulls, booleans, integers, strings,
//! lists and sets as compact JSON in attribute name order. A set's
//! `__toString` hook takes precedence over its `outPath` value. Verified archive
//! paths use their copied store identities unless returned from a hook,
//! where they keep their lexical path. The resulting string retains
//! dependencies from nested values. Floats in JSON and structured
//! derivation attributes must round-trip exactly through hundredths below
//! magnitude 10^13, tenths below 10^14 or whole units below 10^15. Other
//! spellings can change derivation identities and remain unsupported.
//!
//! `builtins.toXML` and `__toXML` encode data values, including nested lists
//! and ordinary sets, in Nix XML format. Floats use six significant digits.
//! Strings retain their dependency context. Verified paths display their
//! lexical names without copying files. Functions and derivation sets are
//! unsupported. Encoding observes the data depth and work limits and caps
//! each document at 16 MiB.
//!
//! `builtins.fromTOML` parses a supplied manifest string. Tables, arrays,
//! strings, booleans and signed 64-bit integers become plain values. Finite
//! floats have the same restrictions as JSON numbers. Dates, times, embedded
//! NULs, non-finite numbers, TOML 1.1 escapes, multiline inline tables and
//! trailing commas in inline tables are unsupported. Each document is limited
//! to 64 KiB and 262,144 TOML tokens including whitespace and comments. The
//! Nixpkgs archive profile and the standard closure profile allow 512 KiB,
//! and the Nixpkgs closure profile allows 2 MiB and 524,288 tokens. Other
//! limits include 24 nested delimiters, 32 unquoted dots along one nested
//! path (including decimal points), 64 decoded levels including the root and
//! the shared work budget.
//!
//! `builtins.match` and `__match` match a whole string using literal bytes
//! (a multibyte character such as `λ` matches byte by byte), escaped
//! metacharacters, single-byte dots, bracket sets of ASCII members
//! (ranges, negation and POSIX named classes), greedy `*`, `+`, `?`, positive
//! exact counts `{n}`, bounded counts `{min,max}` with a positive maximum and
//! open counts `{min,}`. Nonempty alternatives use declaration order. Anchors
//! `^` and `$` are assertions anywhere in a branch, as in Nix: `a$$` matches
//! `a`, and `a$b` matches nothing. They take no quantifier. Captures nest up to 16 levels
//! and support the same quantifiers. A body repeated without a maximum must
//! consume at least one byte. Each capture returns its last participating match, including the
//! empty string, or null when skipped throughout.
//! The 1024-byte pattern limit counts each additional copy of an atom or
//! capture that a count asks for. Matching charges the shared work budget for the
//! record of its visits before allocating it, then for every attempt to visit
//! a pattern step at a subject offset. Each pair is expanded at most once; a
//! repeated attempt is charged and goes no further. Whatever the budget, the
//! record takes at most 64 MiB, and a match holds at most 16,777,216 untried
//! edges and capture positions at once.
//!
//! `builtins.hashString` and `__hashString` accept context-free algorithm
//! names `md5`, `sha1`, `sha256` and `sha512` and a string. They return
//! lowercase hexadecimal without retaining the input string context.
//! `builtins.hashFile` and `__hashFile` use the same algorithms on raw
//! bytes from a caller-supplied source, including NUL and non-UTF-8 data.
//! The file shares the path checks and budgets of `builtins.readFile`.
//! With `verified-sources`, `builtins.convertHash` and `__convertHash` convert
//! canonical SHA-256 and SHA-512 digests between `base16`, `nix32` (also
//! `base32`), `base64` and `sri`. Bare digests require `hashAlgo`.
//! `builtins.substring` and `__substring` use byte offsets. Negative lengths
//! take the remaining bytes. Slices that break UTF-8 are unsupported.
//! `builtins.split` accepts the patterns `builtins.match` accepts and
//! returns the fields between leftmost matches, each followed by the list
//! of its captures. A pattern that matches the empty string, such as `x*`,
//! splits there too; after an empty match the search resumes one byte
//! later, as in Nix. Fields and captures must be valid UTF-8. A literal
//! delimiter, or one ASCII byte or bracket set of ASCII members with an
//! optional `+`, either optionally in one capture, is searched directly
//! in linear time and has no pattern length limit. Other patterns charge
//! the work budget for the whole search table before searching.
//!
//! `builtins.parseDrvName` splits a context-free string into `name` and `version`
//! at the first hyphen followed by a byte other than an ASCII letter.
//! Without such a hyphen the version is empty.
//! `builtins.splitVersion` splits a string at dots, hyphens and transitions
//! between ASCII digits and other characters. It preserves leading zeros
//! and omits empty components. [`builtins.compareVersions`](https://nix.dev/manual/nix/2.36/language/builtins.html#builtins-compareVersions)
//! returns -1, 0 or 1 using Nix component order. The optional [CompatibilityTarget]
//! enables version and pure environment queries. Other unsupported built-ins still fail closed.
//! `abort` and `builtins.abort` return [Error::Abort] when demanded.
//! `builtins.tryEval` evaluates its argument to the outer value. It returns
//! `{ success = true; value = ...; }` or, for `throw`, a failed `assert` and
//! [Error::LookupPath], `{ success = false; value = false; }`. Any other
//! error propagates, including `abort`, evaluator limits and unsupported
//! features. A lookup path such as `<nixpkgs>` parses, but no search path is
//! ever configured and `NIX_PATH` is never read. Names under `nix/` stay
//! unsupported because Nix resolves them from files built into the evaluator.
//! A lexical binding of `__sub`, `__mul`, `__div` or `__lessThan` replaces the
//! operators it is behind, including unary minus and all four orderings, and
//! `__findFile` replaces `<name>`. As in Nix, `with`, an importing file and
//! builtins have no effect, and operands are passed unevaluated. Lookup
//! paths under a binding of `__nixPath` alone are unsupported.
//! `builtins.addErrorContext` preserves the primary error. Error traces
//! are not rendered, so the context expression remains unevaluated.
//! `builtins.trace` and `__trace` evaluate the message to its outer value and
//! return the second argument. Nix prints the message to stderr. This library
//! prints nothing and drops it. `builtins.traceVerbose` never evaluates its
//! message, as in Nix without `trace-verbose`.
//! Verified archives support the value semantics of `builtins.warn` and
//! `__warn`. They evaluate the warning string without printing it. The
//! archive evaluator can discard context from plain strings and coercible
//! sets, and tracks store dependencies for ordinary derivations.
//!
//! `builtins.head` forces only the first element. `builtins.tail` returns the
//! remaining elements without forcing any of them. Both require nonempty lists.
//! Supported list and attribute operations include `builtins.length`, `elemAt`,
//! `map`, `filter`, `foldl'`, `genList`, `concatMap`, `concatLists`, `concatStringsSep`,
//! `attrNames`, `attrValues`, `catAttrs`, `zipAttrsWith`, `hasAttr`, `getAttr`,
//! `listToAttrs`, `intersectAttrs`, `mapAttrs`
//! and `removeAttrs`. `genList` delays each application to a zero-based index.
//! `foldl'` applies a curried function from left to right, forcing each step's
//! result only to its outer value. The initial value and items stay lazy.
//! `sort` is stable. Nonempty lists demand a comparator and force the outer
//! value of each item before comparing any pair.
//! `any` and `all` stop at the first decisive result. `partition` visits
//! each item before applying the predicate, collecting matches under
//! `right` and the remaining items under `wrong`. `groupBy` groups items
//! by string key in input order without forcing unused elements.
//! `concatMap` evaluates each returned list but leaves its elements lazy.
//! `attrValues` returns values in attribute name order. `catAttrs` collects a
//! named field from a list of sets, skipping missing fields. `zipAttrsWith`
//! groups values by name in input order and applies a function to each
//! name and list on demand. These operations require ordinary sets.
//! `mapAttrs` delays the callback until a field is demanded. `removeAttrs`
//! checks every name and keeps the remaining values lazy. These transforms
//! and `intersectAttrs` operate on ordinary attribute sets.
//! `builtins.functionArgs` reports named parameters and whether each has a
//! default, without evaluating the defaults. `builtins.typeOf` and the `isAttrs`, `isBool`,
//! `isFloat`, `isFunction`, `isInt`, `isList`, `isNull`, `isPath` and `isString`
//! predicates inspect only the outer type. Float literals remain unsupported.
//! `map`, `isNull`, `fromTOML`, `removeAttrs` and `toString` are available without
//! the `builtins.` prefix. These globals take precedence over helpers from
//! `with helpers;`. Select `helpers.removeAttrs` or `helpers.isNull` explicitly
//! to use a helper of the same name.
//! Explicit `toString` accepts plain values and sets
//! with `__toString` or `outPath`.
//! Interpolation requires strings. Verified archive evaluation also accepts
//! sets whose `__toString` or `outPath` resolves to a string.
//! A computed null name omits the field in a
//! definition. A pattern alias retains the original set without filling in defaults.
//! Only static names introduce variables in a recursive set.
//! A `with` expression consults sets lazily after lexical lookup. Opening
//! `builtins` as a scope only exposes supported names. For an unsupported name
//! the evaluator reports an unsupported built-in before probing outer sets.
//!
//! Set equality visits ordinary identifiers in order of first use across
//! parsed files, including imports as they are demanded. For names
//! known to Nix before parsing, quoted keys, or computed keys, evaluation order
//! can differ when one field fails and another would decide the comparison.
//! Nested comparisons treat lexical variable aliases as shared values. Nix
//! can give forward references distinct identities during recursive binding.
//!
//! [plan_locked_package_bundle] and [plan_locked_package_graph] support
//! imports and `builtins.readFile` using relative literals and caller-supplied sources. The graph
//! planner also supports imports and `builtins.readFile` using opaque paths
//! from `flake = false` inputs. Enable `verified-sources` for the `verified`
//! module, which additionally checks full NAR bindings and exposes the
//! verified `narHash` on non-root inputs. File maps alone cannot supply it.
//! Its planner can also read derivation outputs that the caller realized.
//! `builtins.readFile` on one returns text whose context has the output's
//! references that the file mentions, from the list the caller supplies
//! with `ImportedOutput::with_references`.
//! The same feature enables `CompatibilityTarget::evaluate_archive` for
//! plain expressions with a single verified tree. [evaluate] and
//! [plan_locked_package] reject paths. No API consults host
//! state or performs store operations.
//!
//! Sources are limited to 1 MiB and 131,072 tokens. Parsing, evaluation and
//! conversion enforce nesting limits. Evaluation charges work per invocation,
//! including list expansion and string copies. Evaluation limits return
//! [Error::Limit]. The graph planner wraps declaration and admission failures
//! in [Error::Inputs]. These checks do not enforce a deadline or isolation.
//!
//! Semantics follow the published Nix language reference on
//! [syntax](https://nix.dev/manual/nix/2.35/language/syntax.html),
//! [operators](https://nix.dev/manual/nix/2.35/language/operators.html) and
//! [evaluation](https://nix.dev/manual/nix/2.35/language/evaluation.html).

#[cfg(feature = "verified-sources")]
mod archive;
#[cfg(feature = "verified-sources")]
pub use archive::{ArchiveDerivation, ArchiveEvaluation, ArchiveProfile};
mod bundle;
mod eval;
#[cfg(feature = "verified-sources")]
mod expression;
#[cfg(feature = "verified-sources")]
pub use expression::Expression;
pub mod locked_inputs;
mod parse;
mod plan;
mod print;
#[cfg(feature = "verified-sources")]
mod suggestions;
#[cfg(feature = "verified-sources")]
pub use suggestions::{Suggestion, Suggestions};
#[cfg(feature = "verified-sources")]
pub mod verified;

pub use locked_inputs::FlakeInput;
pub use plan::{
    PackagePlan, plan_locked_package, plan_locked_package_bundle, plan_locked_package_graph,
};
pub use print::{Output, Printed, RenderError};

use jdix_core::printable::{printable_lines, printable_text, shell_quoted};
use std::collections::BTreeMap;
use std::fmt;

/// Fully evaluated data at the boundary. Functions stay inside the evaluator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    String(String),
    List(Vec<Value>),
    Attrs(BTreeMap<String, Value>),
}

/// An untrusted shallow Git request. Match against independent grants
/// before any I/O. An expression can never authorize a Git download.
#[cfg(feature = "verified-sources")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShallowGitRequest {
    pub url: Box<str>,
    pub rev: Box<str>,
    pub nar_hash: Option<Box<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    Syntax {
        offset: usize,
        expected: &'static str,
    },
    Unsupported(&'static str),
    /// Evaluation needs a locked flake input that was not fetched.
    UnavailableInput {
        /// The input's lock label.
        input: String,
        reason: String,
    },
    Duplicate(String),
    Undefined(String),
    Missing(String),
    /// None of these attribute paths exists, in the order they were tried.
    MissingAttribute(Vec<String>),
    Unexpected(String),
    Type(&'static str),
    Index(i64),
    InvalidLock,
    Inputs(Box<locked_inputs::Error>),
    /// Evaluation tried to read a derivation output it was not given.
    /// The evaluator never runs a builder or looks in the host store.
    /// The message is Nix's for `allow-import-from-derivation = false`.
    UnrealizedOutput {
        drv_path: String,
        output: String,
    },
    /// A supported shallow Git request was demanded without a binding.
    #[cfg(feature = "verified-sources")]
    // Keep recursive evaluation frames small even on the success path.
    MissingShallowGit(Box<ShallowGitRequest>),
    InvalidSourcePath,
    MissingSource(String),
    /// The flake's own Git worktree has this file, but its source does not,
    /// because Git does not track it. The evaluator never looks outside of a
    /// source: a caller that can puts this in place of [Self::MissingSource],
    /// or of [Self::Inputs] for a `flake.lock`. The message is Nix's.
    UntrackedSource {
        /// Relative to `repository`, slash-separated.
        path: String,
        /// The root of the worktree.
        repository: std::path::PathBuf,
        /// Whether an ignore rule covers it, so `git add` needs `-f`.
        ignored: bool,
    },
    /// A verified source file could not be read again, for example because
    /// its cache file changed after verification.
    SourceRead(String),
    InvalidPackage(&'static str),
    /// nixpkgs has `null` where the requested package would be. It does that for a
    /// package that it doesn't have on this system. The evaluator never raises this
    /// itself, only a caller that selects a package.
    #[non_exhaustive]
    NoPackage {
        attr: String,
        system: String,
    },
    Overflow,
    DivisionByZero,
    Throw(String),
    /// Nix refuses this in pure evaluation mode, for example an unlocked
    /// fetch. The message is Nix's own.
    PureEval(String),
    /// A locked fetch during evaluation failed or did not match its hash.
    Fetch(String),
    /// Evaluation needs a locked fetch of a source that is not a flake lock
    /// input, and the caller gave no fetcher. Nix would fetch it.
    FetchUnavailable(String),
    /// A lookup path such as `<nixpkgs>` with no search path configured.
    /// Pure evaluation has none, and `NIX_PATH` is never consulted.
    LookupPath(String),
    Abort(String),
    AssertionFailed,
    Recursion,
    Limit,
    /// Archive mount or copy-index capacity is exhausted, distinct from the
    /// evaluator work budget ([Self::Limit]).
    Capacity,
    /// The thread that evaluates could not start, for example because a limit
    /// on address space leaves no room for its stack.
    #[non_exhaustive]
    Worker {
        stack_bytes: usize,
        reason: String,
    },
    /// A `builtins` attribute this evaluator does not implement, by name.
    UnsupportedBuiltin(String),
    /// An error raised while evaluating the code at a source position: a
    /// binding, or the use of a name that isn't there, in the user's own flake
    /// or in an [Expression]. `file` is the module's logical store path.
    At {
        file: String,
        line: u32,
        column: u32,
        error: Box<Error>,
    },
}

impl Error {
    /// [Self::NoPackage] for the attribute path `attr` of nixpkgs.
    pub fn no_package(attr: impl Into<String>, system: impl Into<String>) -> Self {
        Self::NoPackage {
            attr: attr.into(),
            system: system.into(),
        }
    }

    pub(crate) fn worker(stack_bytes: usize, err: &std::io::Error) -> Self {
        Self::Worker {
            stack_bytes,
            reason: err.to_string(),
        }
    }

    /// The underlying error, without any source position.
    pub fn root(&self) -> &Error {
        match self {
            Self::At { error, .. } => error.root(),
            other => other,
        }
    }
}

// Shown text is safe to print: names and other text from outside are on one line, with
// `{:?}` or [printable_text]. Only a `throw` or an `abort` keeps its lines.
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax { offset, expected } => write!(f, "expected {expected} at byte {offset}"),
            Self::Unsupported(feature) => write!(f, "unsupported Nix feature: {feature}"),
            Self::UnavailableInput { input, reason } => {
                write!(
                    f,
                    "flake input {input:?} is needed but unavailable: {}",
                    printable_text(reason)
                )
            }
            Self::Duplicate(name) => write!(f, "duplicate binding {name:?}"),
            Self::Undefined(name) => write!(f, "undefined variable {name:?}"),
            Self::Missing(name) => write!(f, "missing attribute {name:?}"),
            Self::MissingAttribute(paths) => {
                f.write_str("does not provide attribute ")?;
                for (i, path) in paths.iter().enumerate() {
                    if i > 0 {
                        f.write_str(if i + 1 == paths.len() { " or " } else { ", " })?;
                    }
                    write!(f, "'{}'", printable_text(path))?;
                }
                Ok(())
            }
            Self::Unexpected(name) => write!(f, "unexpected argument {name:?}"),
            Self::Type(expected) => write!(f, "expected {expected}"),
            Self::Index(n) => write!(f, "list index {n} out of bounds"),
            #[cfg(feature = "verified-sources")]
            Self::MissingShallowGit(_) => f.write_str(
                "unsupported Nix feature: builtins.fetchTree without a matching verified Git input",
            ),
            Self::InvalidSourcePath => f.write_str("invalid virtual source path"),
            Self::MissingSource(path) => write!(f, "missing source file {path:?}"),
            Self::UntrackedSource {
                path,
                repository,
                ignored,
            } => {
                let root = repository.to_string_lossy();
                // Git would read these as an option or as a pattern.
                let special = path.starts_with(['-', ':']) || path.contains(['*', '?', '[', '\\']);
                let (literal, end) = match special {
                    true => ("--literal-pathspecs ", "-- "),
                    false => ("", ""),
                };
                write!(
                    f,
                    "Path '{}' in the repository \"{}\" is not tracked by Git.\n\
                     To make it visible to Nix, run:\n\n\
                     git -C {} {literal}add {}-N {end}{}",
                    printable_text(path),
                    printable_text(&root),
                    shell_quoted(&root),
                    if *ignored { "-f " } else { "" },
                    shell_quoted(path),
                )
            }
            Self::SourceRead(reason) => {
                write!(f, "reading a verified source: {}", printable_text(reason))
            }
            Self::Inputs(error) => write!(f, "checking flake inputs: {error}"),
            Self::InvalidLock => {
                f.write_str("expected a version 7 flake lock with only the root node")
            }
            Self::InvalidPackage(reason) => write!(f, "invalid package: {reason}"),
            Self::NoPackage { attr, system } => write!(
                f,
                "nixpkgs has no package '{}' for {}",
                printable_text(attr),
                printable_text(system)
            ),
            Self::DivisionByZero => f.write_str("division by zero"),
            Self::Overflow => f.write_str("integer overflow"),
            Self::Throw(message) => f.write_str(&printable_lines(message)),
            Self::PureEval(message) => f.write_str(&printable_text(message)),
            Self::Fetch(message) => write!(f, "fetching {}", printable_text(message)),
            Self::FetchUnavailable(request) => write!(
                f,
                "fetching {} during evaluation is not enabled, and the flake lock does not provide it",
                printable_text(request)
            ),
            Self::LookupPath(name) => {
                write!(
                    f,
                    "lookup path <{}> not found: no search path is configured",
                    printable_text(name)
                )
            }
            Self::Abort(message) => write!(f, "evaluation aborted: {}", printable_lines(message)),
            Self::AssertionFailed => f.write_str("assertion failed"),
            Self::Recursion => f.write_str("infinite recursion"),
            Self::Limit => f.write_str("Nix expression exceeds evaluator limits"),
            Self::Capacity => f.write_str("Nix archive capacity exceeds evaluator limits"),
            Self::Worker {
                stack_bytes,
                reason,
            } => write!(
                f,
                "cannot start a thread for evaluation, which needs {} MiB of address space for \
                 its stack: {} (is there a limit on address space or threads, such as ulimit -v?)",
                stack_bytes >> 20,
                printable_text(reason)
            ),
            // Nix 2.36's message with `allow-import-from-derivation = false`.
            Self::UnrealizedOutput { drv_path, output } => write!(
                f,
                "cannot build '{drv_path}^{output}' during evaluation because the option \
                 'allow-import-from-derivation' is disabled",
                drv_path = printable_text(drv_path),
                output = printable_text(output)
            ),
            Self::UnsupportedBuiltin(name) => write!(
                f,
                "unsupported Nix built-in builtins.{}",
                printable_text(name)
            ),
            Self::At {
                file,
                line,
                column,
                error,
            } => write!(
                f,
                "{error}\n  while evaluating the code at {}:{line}:{column}",
                printable_text(file)
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Inputs(error) => Some(error.as_ref()),
            Self::At { error, .. } => Some(error.as_ref()),
            _ => None,
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

/// Evaluate an expression and force the entire result to plain data.
///
/// ```
/// use jdix_nix_eval::{Value, evaluate};
/// assert_eq!(evaluate("let id = x: x; in id { n = 42; }.n"), Ok(Value::Int(42)));
/// ```
pub fn evaluate(source: &str) -> Result<Value> {
    eval::run(source, None, &[], None)
}

/// Evaluate only the `inputs` attribute of a `flake.nix` to plain data, for
/// creating a lock. A flake without the attribute yields an empty set.
///
/// The whole file must parse, but the outputs function is never called. Path
/// literals and lookup paths parse anywhere. The result is plain data, so a
/// path as an input's value is an error, and so is an unresolved lookup path.
/// Nothing is fetched or read from disk.
///
/// ```
/// use jdix_nix_eval::{Value, evaluate_flake_inputs};
/// let flake = "{ inputs = { }; outputs = { self }: import ./lib; }";
/// assert_eq!(evaluate_flake_inputs(flake), Ok(Value::Attrs([].into())));
/// let is_path = "{ inputs.a.flake = builtins.isPath ./sub; }";
/// assert!(evaluate_flake_inputs(is_path).is_ok());
/// assert!(evaluate_flake_inputs("{ inputs.a.url = ./sub; }").is_err());
/// ```
#[cfg(feature = "verified-sources")]
pub fn evaluate_flake_inputs(source: &str) -> Result<Value> {
    eval::flake_inputs(source)
}

/// The names in the argument pattern of a `flake.nix`'s outputs function, also
/// `self` and those with a default. Nix makes an input of each other one that
/// `inputs` does not declare, and looks its name up in a registry.
///
/// The whole file must parse, but nothing is evaluated. There are no names if
/// `outputs` is not literally a function with such a pattern.
///
/// ```
/// use jdix_nix_eval::flake_output_arguments;
/// let flake = "{ outputs = { self, nixpkgs, ... }@inputs: { }; }";
/// assert_eq!(flake_output_arguments(flake).unwrap(), ["nixpkgs", "self"]);
/// assert!(flake_output_arguments("{ outputs = inputs: { }; }").unwrap().is_empty());
/// ```
#[cfg(feature = "verified-sources")]
pub fn flake_output_arguments(source: &str) -> Result<Vec<String>> {
    let state = parse::ParseState::archive(parse::MAX_TOKENS, parse::MAX_SOURCE);
    let expr = parse::parse_file(source, Some(bundle::Origin::local_root()), &state)?;
    Ok(locked_inputs::output_argument_names(&expr))
}

/// An explicit target for pure expressions that probe the evaluator.
/// Selecting a target does not provide all of that Nix version's features.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CompatibilityTarget {
    /// Report Nix 2.36.0 and `builtins.langVersion` 6.
    /// `builtins.getEnv` returns an empty string, unless the caller of a
    /// printing entry point supplies variables as `--impure` would, and
    /// `builtins.currentTime` and `builtins.currentSystem` are absent.
    /// No host environment, clock or platform information is read.
    Nix2_36,
}

impl CompatibilityTarget {
    /// Evaluate an expression at the root of a caller-verified archive.
    /// `derivation` and `builtins.derivation` expose lazy attributes and
    /// named outputs. Asking for `drvPath`, `outPath` or direct derivation
    /// equality computes logical paths for ordinary input-addressed recipes
    /// and single fixed SHA-256 outputs.
    /// This includes named dependencies and structured attributes containing
    /// integers, strings, booleans, nulls, sets and lists. Structured metadata
    /// may include user keys starting with `__`. Builder restrictions still
    /// apply separately when planning local builds. Only flake closure
    /// evaluation records the graph needed for deep dependencies such as
    /// a raw `.drvPath` in another recipe. Derivations and string
    /// interpolation use a path's copied store identity. Explicit `toString`
    /// keeps the original source path. Neither operation accesses the host
    /// store or runs a builder.
    /// `placeholder` and `builtins.placeholder` return a deferred output
    /// token as plain text. This grants no access to a store or host path.
    /// `hasContext` and `getContext` inspect dependencies carried by a string.
    /// `appendContext` accepts only the complete verified archive's logical
    /// store identity with a path flag. This grants no file or import access.
    /// Interpolation, addition and `toString` retain dependencies. Explicit
    /// `unsafeDiscardStringContext` removes them.
    /// `unsafeDiscardOutputDependency` converts deep `.drvPath` references
    /// into source dependencies on the recipes, retaining explicit output
    /// selections. `addDrvOutputDependencies` restores a deep reference
    /// for a single known recipe. Neither operation grants store access.
    /// Public [Value] strings contain only the rendered text.
    /// Unsupported consumers reject strings
    /// with dependencies instead of treating them as plain text.
    /// `builtins.toFile` calculates a logical path for text with plain source
    /// references. It never writes a file or authorizes reads from the store.
    /// `builtins.path` computes a recursive source identity for an archive
    /// path, optionally with a new name or a predicate over child paths and
    /// types. Hash assertions and flat copies are unsupported. Its result
    /// cannot be used to open a file. `builtins.filterSource predicate path`
    /// uses the same archive filter and takes its name from the input path,
    /// including the store hash when filtering a whole archive.
    /// Direct `import <nix/fetchurl.nix>` uses a native metadata helper for
    /// pure recipes only. It never downloads the URL, consults `NIX_PATH`,
    /// or opens a file. Other `<nix/...>` lookup paths are unsupported.
    /// The literal `/.` equals the lexical filesystem root obtained by walking
    /// up with `dirOf` or with `path + "/.."`. Neither it nor any other path
    /// above an archive grants access to files or directories.
    /// Relative path literals can be extended by canonical suffixes such as
    /// `./pkgs + "/by-name"` or `./patch- + version + ".diff"`. A suffix
    /// cannot rename the root of the verified archive.
    /// `import`, `builtins.readFile`, `builtins.readDir`, `builtins.readFileType` and
    /// `builtins.pathExists` accept archive paths. They also accept a string,
    /// or a set's `outPath`, made from the verified root's interpolation
    /// `"${./.}"` and an optional canonical suffix, such as
    /// `import nixpkgs { … }` or `"${./.}/sub"`. Sets with custom
    /// `__toString` hooks are unsupported. Plain strings, reconstructed
    /// contexts and copies of subpaths grant no access, except that
    /// `pathExists` answers for an absolute string as pure evaluation does,
    /// without checking the host: true for `/` and `/nix/store`, false for
    /// other paths outside the store and for store entries whose names have
    /// no store hash. The string can have a context of plain paths, such as
    /// `"${dirOf (builtins.toFile "a" "")}/url"`, but not of derivation
    /// outputs. Strings for other store paths fail.
    /// `builtins.scopedImport` takes the same archive paths as `import`, but not
    /// `<nix/fetchurl.nix>`. Its set adds names over the globals for that file
    /// alone, and each call evaluates the file again. Names such as `__sub` in the
    /// set replace operators in the file, as a `let` around it would.
    /// `pathExists` checks the final entry without following its link. `readDir`
    /// follows confined links to the directory and reports child links as symlinks.
    /// `readFileType` reports `regular`, `directory` or `symlink` for the final entry.
    /// Missing entries and paths through symlink ancestors fail.
    /// `./dir/${name}` and `/${base}/${name}` can extend a verified path
    /// with plain strings. An absolute literal or string cannot supply a base,
    /// even if it spells a store path. Unused interpolations still parse.
    /// Adding an exact verified archive name to the lexical filesystem root,
    /// optionally with a leading `/.`, reconstructs a path for comparison only.
    /// It grants no authority to import, read or copy archive entries.
    /// Explicit `toString` uses the logical `fetchTree` path for the complete
    /// archive named `source`. Rendering a path grants no filesystem access.
    /// Only `builtins.path` without a filter takes such a string, if it names
    /// a regular file exactly, and computes the store path of its copy.
    /// A module uses its resolved archive path as its origin, even when
    /// imported via a link. The calling expression is separate from the tree.
    /// `__curPos` and `builtins.unsafeGetAttrPos` report the resolved logical source filename
    /// and one-based line and byte column. Expression-only bindings and fields
    /// without positions yield null. Internal derivation positions are unsupported.
    /// The filename is plain text and cannot be opened here. In a flake
    /// closure, the filename and strings that extend it or its `dirOf` can be
    /// read within the source tree they name, like those from `toString ./x`.
    /// The expression and demanded files share 1 MiB, 128 files and the
    /// usual token and work budgets. Up to 256 lookup paths are cached.
    ///
    /// Each call starts one scoped worker with a 16 MiB stack and waits for
    /// it to finish. Callers should bound concurrent calls. The evaluation
    /// depth limit is 384. Failure to start the worker returns [Error::Worker].
    #[cfg(feature = "verified-sources")]
    pub fn evaluate_archive(
        self,
        expression: &str,
        source: &jdix_store::source::LargeSource<'_>,
    ) -> Result<Value> {
        self.evaluate_archive_with_profile(expression, source, ArchiveProfile::Standard)
    }

    /// Evaluate plain data with an explicit language target. [evaluate] and
    /// package planning leave these target-specific queries unsupported.
    pub fn evaluate(self, source: &str) -> Result<Value> {
        eval::run(source, None, &[], Some(self))
    }
}

/// Apply a flake's `outputs` function to explicit data, then force only the
/// selected subtree. Each path component is a literal attribute name. The caller
/// supplies all inputs (including `self` if needed). No fetching, locking, or
/// construction of the recursive flake graph takes place here.
///
/// ```
/// use jdix_nix_eval::{Value, evaluate_output};
/// let source = r#"{
///   outputs = { release, ... }: {
///     packages.x86_64-linux.default = { name = "jq-" + release; };
///     checks = throw "unrequested";
///   };
/// }"#;
/// let inputs = [("release".into(), Value::String("1.8".into()))].into();
/// let path = ["packages", "x86_64-linux", "default", "name"];
/// assert_eq!(evaluate_output(source, &inputs, &path), Ok(Value::String("jq-1.8".into())));
/// ```
pub fn evaluate_output(
    source: &str,
    inputs: &BTreeMap<String, Value>,
    path: &[&str],
) -> Result<Value> {
    eval::run(source, Some(inputs), path, None)
}
