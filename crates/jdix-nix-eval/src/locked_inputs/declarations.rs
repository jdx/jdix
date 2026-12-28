mod direct;
mod registry;
mod structured;

pub(super) use registry::replaced_name as registry_name;
pub(super) use structured::downloadable;

use super::mismatch::InputMismatch;
use super::source::{component, revision, subdirectory};
use super::wire::{Input, Lock};
use super::{Error, Forge, Graph, Source, Unavailable, resolve_lock, wire};
use crate::bundle::Origin;
use crate::parse::{self, Binding, Expr, Param, ParseState};
use std::collections::{BTreeMap, BTreeSet};

/// Resolve a v7 lock and check its root inputs against a literal flake in memory.
///
/// The outer set can be recursive. Its outputs function may reference sibling
/// attributes, but input declarations must still be literal. Their sets can be
/// recursive too, unless one gives `true` or `false` another meaning.
///
/// Accepts static `inputs.NAME.url` strings of the form `github:OWNER/REPO`,
/// `gitlab:OWNER/REPO` or `sourcehut:~OWNER/REPO`, optionally with `/FULL_REV` and then `?dir=SUBDIR`,
/// and an optional boolean `flake`. As in Nix, a lock keeps its own flag if
/// `flake` later changes, and the resulting graph has the locked one.
/// These pins must match their original
/// forge, owner, repository, subdirectory and any explicit revision. Encoded
/// owners and registry lookups are unsupported. A GitHub or GitLab root can
/// instead spell a full revision as `?rev=FULL_REV` or a named ref as
/// `?ref=REF` with no other URL options.
/// GitHub and GitLab inputs may instead spell out literal `type`, `owner`,
/// `repo` and any `ref`, `rev` and `dir` fields exactly as in the original.
/// A GitLab input on another host names it with `?host=HOST`, which may be
/// combined with one `dir` and one `ref` or `rev` option in any order.
/// An indirect input may likewise spell out `type`, `id` and any `ref` or
/// `rev`, or write its shorthand with the `flake:` scheme.
/// Git inputs use a literal `git+https://github.com/OWNER/REPO` URL, optionally
/// with one matching `?shallow=1`, `?ref=REF` or `?rev=FULL_REV` query, and
/// `dir=SUBDIR` when the original and locked records both name that directory.
/// Stable `nixos-YY.MM`, `nixos-unstable` and `nixpkgs-unstable` channels
/// can pin an official nixexprs release tarball. A literal channels.nixos.org
/// URL must match the locked channel and compression. An indirect
/// `nixpkgs/CHANNEL` must match the original ID and channel.
/// The bare names `nixpkgs-unstable`, `nixos-unstable` and `nixos-unstable-small`
/// must match an indirect original with that ID, locked to a release of the
/// channel of the same name.
/// A literal GitHub `/archive/FULL_REV.tar.gz` URL must match the lock
/// byte for byte. Any other plain HTTPS archive URL must equal the original,
/// and the lock records it again or the server's immutable link for it.
/// The bare `nixpkgs` shorthand can also use a pinned
/// FlakeHub nixpkgs-weekly archive or, with `verified-sources`, a source
/// whose logical store path matches its SHA-256 NAR identity. The three
/// unstable channel names above can use such a source too.
/// A FlakeHub release URL must match the original organization, project and
/// version range, with range operators literal or percent-encoded.
/// For GitHub, the shorthand `nixpkgs/REF` requires an indirect original with that
/// exact ID and named ref or matching full revision, locked to GitHub's `NixOS/nixpkgs` root.
/// Every forge URL accepts a named component in place of FULL_REV.
/// Both forges accept a literal structured `ref` matching `original.ref`.
/// Names can be dotted or hyphenated numbers such as `24.05` or `2026-09-23`,
/// or start with an ASCII letter followed by ASCII letters, digits, dots,
/// underscores or hyphens. A name of only capitals, underscores and hyphens,
/// such as `HEAD`, is not accepted.
/// `file:///dev/null` and `file:/dev/null` must be locked as a non-flake with the hash
/// of an empty file. They are always empty and never opened.
/// GitHub raw JSON files require `flake = false`, an identical original and
/// locked URL with a 7–40 digit lowercase hex locator, and a SHA-256 NAR hash.
/// The declaration URL may include the explicit `file+` prefix.
/// GitHub original refs also accept names with slashes such as `release/1.0` or
/// `user/topic`, `pull/N/head`, `pull/N/merge`, `refs/heads/NAME` or
/// `refs/tags/NAME` with one of the names above, or
/// a 12–39 digit hex prefix matching the full locked commit. The full locked
/// commit is accepted only as `?ref=FULL_REV` or a structured `ref`, which Nix
/// keeps apart from a revision.
/// Other pure hex, consecutive dots, trailing dots, a `.lock` suffix and names over
/// 255 bytes are unsupported. This only compares declarations. The caller
/// must authenticate the lock, including the full revision and archive hash.
/// No branch or tag is resolved or checked for current membership.
/// The owner and repository of a GitHub original can differ from the locked
/// ones in ASCII case only. The declaration must use the original's spelling.
/// A direct flake may override an immediate dependency with
/// `inputs.NAME.inputs.DEP.follows` matching the child's raw lock edge.
/// If the child has no such lock edge, a literal `DEP.follows = "DEP"`
/// naming another direct input of the parent is inert. It adds no child
/// input. [super::reconcile_all] still checks every child declaration.
/// [super::reconcile_all] also checks the replaced literal forge URL in the
/// child, including an optional revision, supported GitHub ref or subdirectory.
/// A replaced URL can also be a registry name: `ID`, `ID/REF`, `ID/FULL_REV` or
/// `ID/REF/FULL_REV`, optionally after `flake:`. Only its spelling is checked.
/// Relative paths, queries, fragments, percent-escapes and authorities are refused.
/// A replaced literal `follows` path only needs valid input names, as Nix
/// never resolves it.
/// As in Nix, the child's literal follows overrides of that replaced input's
/// own dependencies are inert, however deep `inputs` nests them.
/// A checked parent override may supply a child output parameter with no input
/// declaration.
/// A `flake-parts`, `flake-utils`, `systems`, `hydra` or `nixpkgs` outputs
/// argument can omit its declaration when the original is exactly the matching
/// indirect ID and the lock pins the root of GitHub's `hercules-ci/flake-parts`,
/// `numtide/flake-utils`, `nix-systems/default`, `NixOS/hydra` or `NixOS/nixpkgs`
/// respectively, or the matching bare nixpkgs archive or cached path described above.
/// An argument named after one of the three unstable channels above works the same way.
/// So does an input declared with nothing but `flake` or `inputs`, argument or not.
/// No registry is consulted.
/// Other implicit inputs are unsupported. The root and relative inputs may declare
/// `inputs.self.submodules`, and it must be a literal boolean. As in Nix, only
/// the root's has an effect. This check
/// never activates Git fetching. Evaluation requires a matching snapshot
/// supplied by the caller. A relative input is declared as `path:./sub`,
/// `./sub` in a string, a literal `type` and `path`, or a path literal. The
/// lock must repeat a string byte for byte, except that it stores a run of
/// slashes in a URL as one. It stores a path literal in normal form,
/// relative to the directory of the declaring flake.
/// Input names start with an ASCII letter followed by ASCII letters, digits,
/// single internal dots, underscores or hyphens. Direct edges require distinct nodes.
/// An explicit `inputs.NAME.follows`
/// must reproduce the exact root-relative input path in the lock. A caller of
/// [crate::verified] can accept one exception, a [super::SeparateInput].
/// Empty components of that path are ignored, so at the root both `""` and
/// `"/"` name the root itself. When a
/// parent replaces an input, the target determines its flake status even
/// if the child declared a different literal `flake` flag.
///
/// Literal strings or lists of strings under `nixConfig.extra-substituters` and
/// `nixConfig.extra-trusted-public-keys` are ignored, as are a literal
/// `commit-lock-file-summary` string and a literal `allow-import-from-derivation`.
/// Flakes cannot enable imports from derivations, change the caller's cache
/// configuration or grant trust to a signing key.
/// The root may otherwise declare only `description`, `inputs` and `outputs`.
/// [super::reconcile_all] ignores every setting in the `nixConfig` of a locked
/// input, and other attributes such as an old `edition`. The latter are never
/// part of the input's value, but in a recursive set its outputs can still
/// refer to them.
///
/// An entry that is locked to another source than its `original` is refused with
/// [Error::ReplacedInput].
///
/// Uses the [graph limits](super::resolve) and the crate's source and parser
/// limits. The outputs body uses the verified source grammar. Path literals
/// are syntax only, including absolute paths in unselected expressions.
/// No expression is evaluated, source opened or bytes authenticated. Only
/// the root's declarations are available here. Verify the lock and sources
/// independently and check child declarations before binding any inputs.
/// The resulting graph contains resolved edges, so retain the original
/// lock for child checks and replay.
pub fn reconcile(source: &str, lock: &str) -> Result<Graph, Error> {
    let raw = wire::parse(lock)?;
    let graph = resolve_lock(&raw)?;
    let urls = direct_urls(&raw, &graph, &Unavailable::new(), Replaced::default())?;
    // Match the grammar used for a verified flake without raising the
    // standalone limits. This check never evaluates the outputs body.
    let state = ParseState::archive(parse::MAX_TOKENS, parse::MAX_SOURCE);
    let expr = parse::parse_file(source, Some(Origin::root()), &state).map_err(Error::Flake)?;
    check_inputs(
        &expr,
        &raw,
        &urls,
        Declaring {
            id: &raw.root,
            prefix: &[],
            loaded: false,
            separate: BTreeMap::new(),
        },
        &BTreeMap::new(),
        false,
        &mut BTreeSet::new(),
    )
    .map_err(|err| match err {
        Error::InputMismatch(mismatch) => Error::DeclarationMismatch(mismatch.name()),
        err => err,
    })?;
    Ok(graph)
}

#[cfg(feature = "verified-sources")]
pub(crate) fn requests_submodules(expr: &Expr) -> Result<bool, Error> {
    let Some(binding) = literal_fields(expr)?.get("inputs") else {
        return Ok(false);
    };
    let options = self_options(nested_fields(value(binding)?)?)?.unwrap_or_default();
    if options.lfs == Some(true) {
        return Err(unsupported("local flake self option"));
    }
    Ok(options.submodules.unwrap_or(false))
}

/// What a flake asks of its own source with `inputs.self`. Nix 2.36 has these
/// two options and applies them only to a flake that it fetches with Git.
#[derive(Clone, Copy, Default)]
pub(super) struct SelfOptions {
    pub submodules: Option<bool>,
    pub lfs: Option<bool>,
}

fn self_options(inputs: &Fields) -> Result<Option<SelfOptions>, Error> {
    let Some(binding) = inputs.get("self") else {
        return Ok(None);
    };
    let mut options = SelfOptions::default();
    for (name, binding) in nested_fields(value(binding)?)? {
        let option = match name.as_str() {
            "submodules" => &mut options.submodules,
            "lfs" => &mut options.lfs,
            _ => return Err(unsupported("local flake self option")),
        };
        *option = match value(binding)? {
            Expr::Var(flag, _) if flag == "true" => Some(true),
            Expr::Var(flag, _) if flag == "false" => Some(false),
            _ => return Err(unsupported("local flake self option")),
        };
    }
    Ok(Some(options))
}

type Arguments = BTreeMap<String, (Option<Expr>, Option<parse::Position>)>;

fn output_arguments(root: &Fields) -> Option<&Arguments> {
    match value(root.get("outputs")?) {
        Ok(Expr::Lambda(lambda)) => match &lambda.param {
            Param::Fields { names, .. } => Some(names),
            _ => None,
        },
        _ => None,
    }
}

/// The flake whose input declarations are checked.
pub(super) struct Declaring<'a> {
    pub id: &'a str,
    /// Input names leading here from the root.
    pub prefix: &'a [&'a str],
    /// Whether `builtins.getFlake` loads the root, so that nothing applies its
    /// settings.
    pub loaded: bool,
    /// Inputs of this flake that another one has follow something, but that the lock
    /// pins. Each is the error unless this flake declares exactly that pin.
    pub separate: BTreeMap<String, Separate>,
}

/// A `follows` for which the lock has a pin of its own.
pub(super) struct Separate {
    pub input: super::SeparateInput,
    /// Why the lock is refused if the pin isn't acceptable.
    pub refused: Error,
}

pub(super) struct CheckedInputs {
    /// What still has to be compared with the declarations of the flake that has these
    /// inputs, by its label and their names.
    pub separate: BTreeMap<String, BTreeMap<String, Separate>>,
    /// The entries of [Declaring::separate], which this flake does declare.
    pub accepted: Vec<super::SeparateInput>,
    pub overrides: BTreeMap<String, BTreeSet<String>>,
    /// The options that apply to the root tree. Only the root flake sets them.
    pub root_options: SelfOptions,
}
pub(super) fn check_inputs(
    expr: &Expr,
    raw: &Lock,
    urls: &BTreeMap<&str, String>,
    flake: Declaring<'_>,
    overridden_by_node: &BTreeMap<String, BTreeSet<String>>,
    accept_separate: bool,
    ignored: &mut BTreeSet<&'static str>,
) -> Result<CheckedInputs, Error> {
    let Declaring {
        id,
        prefix,
        loaded,
        mut separate,
    } = flake;
    let node = &raw.nodes[id];
    let empty_overridden = BTreeSet::new();
    let overridden = overridden_by_node.get(id).unwrap_or(&empty_overridden);
    let edges = &node.inputs;
    let mut children = Overridden::default();
    let mut accepted = Vec::new();
    let empty = Fields::default();
    let root = literal_fields(expr)?;
    let inputs = declared_inputs(root, prefix.is_empty(), loaded, ignored)?.unwrap_or(&empty);
    // The lock already says how to fetch any other flake, and a relative input
    // is part of its parent's tree. Nix ignores the options of both.
    let options = self_options(inputs)?;
    // Only the option can explain a lock with submodules that the URL omits.
    if super::git::submodules_from_flake(node)
        && options.and_then(|options| options.submodules) != Some(true)
    {
        return Err(Error::DeclarationMismatch("self.submodules".into()));
    }
    let root_options = options.filter(|_| prefix.is_empty()).unwrap_or_default();
    let mismatch = |name: &str| InputMismatch::new(prefix, &[name]);
    for (name, binding) in inputs {
        if name == "self" && options.is_some() {
            continue;
        }
        if !edges.contains_key(name) {
            let mut missing = mismatch(name);
            // A declaration that evaluation does not read is no reason to fail otherwise.
            if let Ok(declaration) = value(binding).and_then(nested_fields) {
                missing = missing.compare(declaration, None, raw);
                missing.relock = missing.lockable();
            }
            return Err(Error::InputMismatch(Box::new(missing)));
        }
    }
    for (name, edge) in edges {
        let pinned = separate.remove(name);
        let Some(binding) = inputs.get(name) else {
            if let Some(pinned) = pinned {
                return Err(pinned.refused);
            }
            // Only an outputs argument can introduce a dependency. As in Nix, a
            // default changes nothing: the argument gets the input.
            // A direct edge needs the same bare indirect ID as the argument.
            // The parent already checked the exact replacement for an override.
            root.get("outputs").map(value).transpose()?;
            let argument = output_arguments(root).and_then(|names| names.get(name));
            let implicit = match edge {
                Input::Direct(_) if overridden.contains(name) => true,
                Input::Direct(id) => {
                    raw.nodes[id].flake && urls.get(id.as_str()).is_some_and(|url| url == name)
                }
                Input::Follows(path) => overridden.contains(name) && !path.is_empty(),
            };
            if implicit && name != "self" && argument.is_some() {
                continue;
            }
            // An argument would be locked, too.
            let undeclared = match argument {
                None => mismatch(name).undeclared(edge, raw),
                Some(_) => mismatch(name),
            };
            return Err(Error::InputMismatch(Box::new(undeclared)));
        };
        let declaration = nested_fields(value(binding)?)?;
        if let Some(pinned) = pinned {
            let declared = match edge {
                Input::Direct(id) => {
                    !direct::names_no_source(declaration)?
                        && direct_declaration(declaration, urls, id, &raw.nodes[id], prefix)?
                }
                Input::Follows(_) => false,
            };
            if !declared {
                return Err(pinned.refused);
            }
            accepted.push(pinned.input);
        }
        let matches = match edge {
            Input::Direct(id) => {
                let flake = raw.nodes[id].flake;
                if let Some(binding) = declaration.get("inputs") {
                    let overrides = nested_fields(value(binding)?)?;
                    let ctx = OverrideContext {
                        raw,
                        urls,
                        edges,
                        prefix,
                        root_input: name,
                        ancestor_overrides: overridden_by_node,
                        accept_separate,
                    };
                    if !flake {
                        return Err(ctx.mismatch(&[name]));
                    }
                    check_input_overrides(&ctx, id, overrides, &mut children, &[name])?;
                }
                if overridden.contains(name) {
                    overridden_declaration_valid(declaration)?
                } else if direct::names_no_source(declaration)? {
                    // Nix then takes the input's own name as a registry ID.
                    urls.get(id.as_str()).is_some_and(|url| url == name)
                } else {
                    direct_declaration(declaration, urls, id, &raw.nodes[id], prefix)?
                }
            }
            // The parent already checked this exact edge. Its replacement
            // has a pin, but the child's original URL does not.
            Input::Follows(_) if overridden.contains(name) => replaced_url(declaration)?,
            Input::Follows(path) => follows(declaration, prefix, path)?,
        };
        if !matches {
            let mismatch = mismatch(name).compare(declaration, Some(edge), raw);
            return Err(Error::InputMismatch(Box::new(mismatch)));
        }
    }
    // Only now, because a missing or outdated lock also lacks the arguments, and
    // the errors above say which input a new lock would change.
    if let Some(Expr::Lambda(lambda)) = root.get("outputs").map(value).transpose()? {
        check_params(&lambda.param, edges)?;
    }
    Ok(CheckedInputs {
        separate: children.separate,
        accepted,
        overrides: children.replaced,
        root_options,
    })
}

const MAX_OVERRIDE_DEPTH: usize = 16;

/// What a flake says about the inputs of others, by their label.
#[derive(Default)]
struct Overridden {
    replaced: BTreeMap<String, BTreeSet<String>>,
    separate: BTreeMap<String, BTreeMap<String, Separate>>,
}

struct OverrideContext<'a> {
    raw: &'a Lock,
    urls: &'a BTreeMap<&'a str, String>,
    edges: &'a BTreeMap<String, Input>,
    prefix: &'a [&'a str],
    root_input: &'a str,
    ancestor_overrides: &'a BTreeMap<String, BTreeSet<String>>,
    accept_separate: bool,
}

impl OverrideContext<'_> {
    fn mismatch(&self, path: &[&str]) -> Error {
        Error::InputMismatch(Box::new(InputMismatch::new(self.prefix, path)))
    }

    /// The input at `path` if a flake other than the root only has it follow another
    /// one, but the lock has a complete pin there. It is not accepted yet: the flake
    /// that has this input must declare what the pin's `original` says.
    fn separate(
        &self,
        fields: &Fields,
        id: &str,
        path: &[&str],
    ) -> Result<Option<super::SeparateInput>, Error> {
        let node = &self.raw.nodes[id];
        if !self.accept_separate
            || self.prefix.is_empty()
            || !only(fields, "follows")?
            || !follows_path(literal(fields, "follows")?)
            || node.relative().is_some()
            || super::unhashed(node).is_some()
            || !self.urls.contains_key(id)
        {
            return Ok(None);
        }
        let Some(locked) = &node.locked else {
            return Ok(None);
        };
        let follows = literal(fields, "follows")?;
        Ok(Some(super::SeparateInput::new(
            self.prefix,
            path,
            follows,
            locked,
        )))
    }
}

// `path` leads from the declaring flake to the one with these overridden inputs.
fn check_input_overrides(
    ctx: &OverrideContext<'_>,
    target_id: &str,
    overrides: &Fields,
    children: &mut Overridden,
    path: &[&str],
) -> Result<(), Error> {
    let depth = path.len();
    if depth > MAX_OVERRIDE_DEPTH || overrides.is_empty() {
        return Err(ctx.mismatch(path));
    }
    for (dep, binding) in overrides {
        let path = &[path, &[dep.as_str()]].concat();
        let fields = nested_fields(value(binding)?)?;
        if ctx
            .ancestor_overrides
            .get(target_id)
            .is_some_and(|set| set.contains(dep))
        {
            if !overridden_declaration_valid(fields)? {
                return Err(ctx.mismatch(path));
            }
            continue;
        }
        let edge = ctx.raw.nodes[target_id].inputs.get(dep);
        let differs = || {
            // One without a source only overrides inputs further down.
            if !["url", "type", "follows"]
                .iter()
                .any(|key| fields.contains_key(key))
            {
                return ctx.mismatch(path);
            }
            let mismatch = InputMismatch::new(ctx.prefix, path).compare(fields, edge, ctx.raw);
            Error::InputMismatch(Box::new(mismatch))
        };
        match edge {
            Some(Input::Follows(target)) if follows(fields, ctx.prefix, target)? => {
                children
                    .replaced
                    .entry(target_id.to_owned())
                    .or_default()
                    .insert(dep.clone());
            }
            Some(Input::Direct(dep_id)) => {
                if fields.len() == 1
                    && let Some(nested_binding) = fields.get("inputs")
                {
                    if !ctx.raw.nodes[dep_id].flake {
                        return Err(ctx.mismatch(path));
                    }
                    let nested = nested_fields(value(nested_binding)?)?;
                    check_input_overrides(ctx, dep_id, nested, children, path)?;
                } else {
                    let node = &ctx.raw.nodes[dep_id];
                    if !direct_declaration(fields, ctx.urls, dep_id, node, ctx.prefix)? {
                        let Some(input) = ctx.separate(fields, dep_id, path)? else {
                            return Err(differs());
                        };
                        let refused = differs();
                        let separate = Separate { input, refused };
                        let of = children.separate.entry(target_id.to_owned()).or_default();
                        // Not an override: the target's own declaration has to match.
                        of.insert(dep.clone(), separate);
                        continue;
                    }
                    if let Some(nested_binding) = fields.get("inputs") {
                        if !ctx.raw.nodes[dep_id].flake {
                            return Err(ctx.mismatch(path));
                        }
                        let nested = nested_fields(value(nested_binding)?)?;
                        check_input_overrides(ctx, dep_id, nested, children, path)?;
                    }
                    children
                        .replaced
                        .entry(target_id.to_owned())
                        .or_default()
                        .insert(dep.clone());
                }
            }
            // Nix warns about stale overrides. Ignore only one that follows a
            // direct sibling pin (itself or nested under `inputs`), never
            // invent an edge or grant an override when checking the child.
            // That check fails if the child does declare the input.
            None if override_name(dep) && stale_follows(ctx, fields)? => {}
            None if only(fields, "inputs")?
                && override_name(dep)
                && let Some(nested_binding) = fields.get("inputs")
                && stale_nested_overrides(ctx, nested_fields(value(nested_binding)?)?, depth)? => {}
            _ => return Err(differs()),
        }
    }
    Ok(())
}

fn stale_nested_overrides(
    ctx: &OverrideContext<'_>,
    overrides: &Fields,
    depth: usize,
) -> Result<bool, Error> {
    if depth >= MAX_OVERRIDE_DEPTH || overrides.is_empty() {
        return Ok(false);
    }
    for (dep, binding) in overrides {
        let fields = nested_fields(value(binding)?)?;
        if only(fields, "inputs")?
            && let Some(nested_binding) = fields.get("inputs")
        {
            if !override_name(dep)
                || !stale_nested_overrides(ctx, nested_fields(value(nested_binding)?)?, depth + 1)?
            {
                return Ok(false);
            }
        } else if !override_name(dep) || !stale_follows(ctx, fields)? {
            return Ok(false);
        }
    }
    Ok(true)
}

// The stale override's own name selects nothing, so it can differ from the
// sibling it follows, as when the child renamed or dropped that input. The
// sibling can itself be a `follows`, as when a parent replaces it.
fn stale_follows(ctx: &OverrideContext<'_>, declaration: &Fields) -> Result<bool, Error> {
    if !only(declaration, "follows")? {
        return Ok(false);
    }
    let target = literal(declaration, "follows")?;
    Ok(target != ctx.root_input && ctx.edges.contains_key(target))
}

// The followed input decides whether it is a flake. Nix still requires a
// Boolean `flake` beside `follows`, but its value has no effect. The same goes
// for a stale override's nested `inputs`.
fn only(declaration: &Fields, field: &str) -> Result<bool, Error> {
    let flag = match declaration.get("flake").map(value).transpose()? {
        None => false,
        Some(Expr::Var(flag, _)) if flag == "true" || flag == "false" => true,
        Some(_) => return Ok(false),
    };
    Ok(declaration.len() == 1 + usize::from(flag) && declaration.contains_key(field))
}

// Nix ignores empty path components, so `""` and `"/"` both name the declaring
// flake itself. Every other component must equal the locked path's.
fn follows(declaration: &Fields, prefix: &[&str], path: &[String]) -> Result<bool, Error> {
    if !only(declaration, "follows")? {
        return Ok(false);
    }
    let components = literal(declaration, "follows")?
        .split('/')
        .filter(|component| !component.is_empty());
    let path = path.iter().map(String::as_str);
    Ok(prefix.iter().copied().chain(components).eq(path))
}

// Compare a declaration with the pin it locks. Only an unavailable node can
// lack a URL, because its pin is of a kind this crate does not read. Nothing
// can be evaluated from it, so require a literal reference of its own and no
// more. As in direct_matches, the lock's own `flake` flag decides. The caller
// has checked any overrides of its inputs.
fn direct_declaration(
    declaration: &Fields,
    urls: &BTreeMap<&str, String>,
    id: &str,
    node: &wire::Node,
    prefix: &[&str],
) -> Result<bool, Error> {
    if let Some(url) = urls.get(id) {
        return direct::direct_matches(declaration, url, node, prefix);
    }
    if !declaration.contains_key("url") && !declaration.contains_key("type") {
        return Ok(false);
    }
    let mut declared_flake = true;
    for (key, binding) in declaration {
        match (key.as_str(), value(binding)?) {
            ("inputs", _) => {}
            ("follows", _) => return Ok(false),
            ("flake", Expr::Var(flag, _)) if flag == "true" || flag == "false" => {
                declared_flake = flag == "true";
            }
            ("flake", _) => return Ok(false),
            ("url" | "type", _) => {
                literal(declaration, key)?;
            }
            (_, expr) if literal_scalar(expr) => {}
            _ => return Ok(false),
        }
    }
    // The declared flag selects the type of a plain URL that names no archive.
    if declaration.contains_key("type") {
        return Ok(true);
    }
    let url = literal(declaration, "url")?;
    let plain = ["http://", "https://", "file://"];
    if !plain.iter().any(|scheme| url.starts_with(scheme)) || super::names_archive(url) {
        return Ok(true);
    }
    let original = node.original.as_ref().ok_or(Error::InvalidLock)?;
    Ok(match original.get("type").and_then(|v| v.as_str()) {
        Some("file") => !declared_flake,
        Some("tarball") => declared_flake,
        _ => true,
    })
}

// An input overridden via `--override-input` may originally have been declared
// with `url`, `follows`, or attribute-style fields (`type`/`owner`/`repo`/etc.).
// Validate that every field is a static literal without requiring a specific URL
// shape or matching the replaced lock node.
fn overridden_declaration_valid(declaration: &Fields) -> Result<bool, Error> {
    if declaration.is_empty() {
        return Ok(false);
    }
    for (key, binding) in declaration {
        let expr = value(binding)?;
        match key.as_str() {
            "flake" | "shallow" | "submodules" => match expr {
                Expr::Var(flag, _) if flag == "true" || flag == "false" => {}
                _ => return Ok(false),
            },
            "inputs" => {
                if !replaced_overrides(expr, 0)? {
                    return Ok(false);
                }
            }
            // Only `url` can be a path literal. The override replaces it, so
            // it is never read.
            "url" if let Expr::Path(path) = expr => {
                let options = ["url", "flake", "inputs", "shallow", "submodules"];
                if !wire::relative_path(&path.relative_to_importer())
                    || !declaration
                        .keys()
                        .all(|key| options.contains(&key.as_str()))
                {
                    return Ok(false);
                }
            }
            "url" | "follows" | "type" | "owner" | "repo" | "ref" | "rev" | "dir" | "host"
            | "id" | "path" | "narHash" => {
                let _ = literal(declaration, key)?;
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

// The parent already validated the exact replacement edge. The child's
// original URL has no corresponding pin, so check its syntax alone.
fn replaced_url(declaration: &Fields) -> Result<bool, Error> {
    // A follows edge takes its flake status from the replacement. Still
    // validate the original flag without evaluating a child expression.
    let original_flag = match declaration.get("flake").map(value).transpose()? {
        None => false,
        Some(Expr::Var(flag, _)) if flag == "true" || flag == "false" => true,
        Some(_) => return Ok(false),
    };
    // Nix 2.36 never locks the original input, so it also drops the
    // child's own overrides of that input's dependencies, such as
    // `inputs.dep.inputs.nixpkgs.follows = "nixpkgs"`. Accept only literal
    // follows paths there. They name nothing in this lock.
    let overrides = match declaration.get("inputs").map(value).transpose()? {
        None => false,
        Some(inputs) if replaced_overrides(inputs, 0)? => true,
        Some(_) => return Ok(false),
    };
    let attributes = declaration.len() - usize::from(original_flag) - usize::from(overrides);
    // Nix needs no source here at all, as the parent supplies one.
    if attributes == 0 {
        return Ok(true);
    }
    // A path names nothing in this lock either, and is never read.
    if let Some(path) = direct::declared_path(declaration)? {
        return Ok(wire::relative_path(&path));
    }
    if declaration.contains_key("type") {
        return structured::valid(declaration);
    }
    if attributes != 1 {
        return Ok(false);
    }
    // Nix 2.36 never resolves the replaced path either, even when it names
    // nothing, so it is as inert as a replaced URL.
    if declaration.contains_key("follows") {
        return Ok(follows_path(literal(declaration, "follows")?));
    }
    let url = &*direct::forge_url(literal(declaration, "url")?);
    if let Some(locator) = url.strip_prefix("git+") {
        return Ok(super::git::replaced_url(locator));
    }
    // Nix downloads any HTTPS URL as a file or an archive. The null device is
    // the only `file:` URL accepted.
    let download = ["file+", "tarball+"]
        .iter()
        .find_map(|scheme| url.strip_prefix(scheme))
        .unwrap_or(url);
    if download.starts_with("https://") || download.starts_with("file:") {
        return Ok(structured::downloadable(download));
    }
    if let Some(fields) = direct::hosted_fields(url) {
        return Ok(fields.iter().all(|(key, text)| match *key {
            "owner" | "repo" => component(text),
            "host" => super::fetch::hostname(text),
            "dir" => subdirectory(text),
            "ref" => gitlab_ref(text, None),
            "rev" => revision(text),
            _ => true,
        }));
    }
    let Some((forge @ ("github" | "gitlab" | "sourcehut"), locator)) = url.split_once(':') else {
        return Ok(registry::replaced_name(url));
    };
    let (path, query_pins_ref) = match locator.split_once('?') {
        Some((path, query)) if query.strip_prefix("dir=").is_some_and(subdirectory) => {
            (path, false)
        }
        Some((path, query)) if matches!(forge, "github" | "gitlab") => {
            let Some((owner, repo)) = path.split_once('/') else {
                return Ok(false);
            };
            // poetry2nix and nix-overlays pin nixpkgs with ?rev=FULL_REV.
            let (query, dir) = take_dir(query);
            return Ok(component(owner)
                && component(repo)
                && dir.is_none_or(subdirectory)
                && (direct::pin_option(forge, query).is_some()
                    || forge == "github" && revision_ref(query)));
        }
        Some((path, query)) if forge == "sourcehut" => {
            let Some(pins_ref) = sourcehut_replaced_query(query) else {
                return Ok(false);
            };
            (path, pins_ref)
        }
        Some(_) => return Ok(false),
        None => (locator, false),
    };
    let mut components = path.splitn(3, '/');
    let (Some(owner), Some(repo)) = (components.next(), components.next()) else {
        return Ok(false);
    };
    let valid_owner = if forge == "sourcehut" {
        Forge::Sourcehut.valid_owner(owner)
    } else {
        component(owner)
    };
    Ok(valid_owner
        && component(repo)
        && match components.next() {
            None => true,
            Some(_) if query_pins_ref => false,
            Some(reference) => {
                revision(reference)
                    || (forge == "github" && github_archive_ref(reference, None))
                    || (forge == "gitlab" && gitlab_ref(reference, None))
                    || (forge == "sourcehut" && github_ref(reference))
            }
        })
}

// `ref=REV`, full or abbreviated. A replaced input has no locked revision for an
// abbreviation to begin.
fn revision_ref(query: &str) -> bool {
    query
        .strip_prefix("ref=")
        .is_some_and(|name| revision(name) || github_short_commit(name))
}

// Take the `dir` option out of a query with exactly one other option. Nix
// accepts the two in either order. The rest stays unchecked: a second `dir` or
// a third option is left in it, and is no valid pin.
fn take_dir(query: &str) -> (&str, Option<&str>) {
    match query.split_once('&') {
        Some((first, rest)) => match (first.strip_prefix("dir="), rest.strip_prefix("dir=")) {
            (Some(dir), None) => (rest, Some(dir)),
            (None, Some(dir)) => (first, Some(dir)),
            _ => (query, None),
        },
        None => (query, None),
    }
}

// Validate a replaced `sourcehut:` query string. Returns `Some(true)` when it
// pins a `ref` or `rev`, `Some(false)` when it only sets `host` and/or `dir`,
// and `None` when invalid.
fn sourcehut_replaced_query(query: &str) -> Option<bool> {
    let mut seen_host = false;
    let mut seen_dir = false;
    let mut seen_pin = false;
    for pair in query.split('&') {
        match pair.split_once('=')? {
            ("host", host) if !seen_host && super::fetch::hostname(host) => seen_host = true,
            ("dir", dir) if !seen_dir && subdirectory(dir) => seen_dir = true,
            ("ref", name) if !seen_pin && github_ref(name) => seen_pin = true,
            ("rev", rev) if !seen_pin && revision(rev) => seen_pin = true,
            _ => return None,
        }
    }
    Some(seen_pin)
}

// The overrides of a replaced input: a non-empty set of
// `NAME = { follows = "PATH"; }` where PATH is slash-separated input
// names, possibly with empty components, or of `NAME = { inputs = OVERRIDES; }`
// for the inputs of that dependency. Nix 2.36 ignores them at any depth.
fn replaced_overrides(inputs: &Expr, depth: usize) -> Result<bool, Error> {
    let overrides = nested_fields(inputs)?;
    if depth >= MAX_OVERRIDE_DEPTH || overrides.is_empty() {
        return Ok(false);
    }
    for (name, binding) in overrides {
        let fields = nested_fields(value(binding)?)?;
        if !input_name(name) || fields.len() != 1 {
            return Ok(false);
        }
        if let Some(nested) = fields.get("inputs") {
            if !replaced_overrides(value(nested)?, depth + 1)? {
                return Ok(false);
            }
            continue;
        }
        if !fields.contains_key("follows") {
            return Ok(false);
        }
        if !follows_path(literal(fields, "follows")?) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A follows path is empty, for the root, or slash-separated input names.
// Nix ignores empty components, so "a//b" is "a/b" and "/" is the root.
fn follows_path(path: &str) -> bool {
    path.split('/')
        .all(|name| name.is_empty() || input_name(name))
}

/// `self` names the flake itself. Nix refuses it as an input at any depth, but
/// never looks at the overrides of a replaced input.
fn override_name(name: &str) -> bool {
    name != "self" && input_name(name)
}

/// The documented input names: dots only singly and inside the name.
fn input_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        && !name.ends_with('.')
        && !name.contains("..")
}

fn cache_hint(expr: &Expr) -> bool {
    match expr {
        Expr::String(_) => true,
        Expr::List(items) => items.iter().all(|item| matches!(item, Expr::String(_))),
        _ => false,
    }
}

// Settings for the command line, downloads and builds. None of them can change
// what a flake evaluates to, so a literal value passes through unread, and the
// caller may report it as ignored. No other name is ever reported.
const INERT_SETTINGS: [&str; 24] = [
    // Evaluation never builds by itself. Whoever supplies the outputs that it
    // reads decides, and a flake that turns this on grants itself nothing.
    "allow-import-from-derivation",
    "bash-prompt",
    "bash-prompt-prefix",
    "bash-prompt-suffix",
    "builders-use-substitutes",
    "commit-lock-file-summary",
    "connect-timeout",
    "cores",
    "download-attempts",
    // A caller may offer these and the other caches and keys to the user.
    "extra-substituters",
    "extra-trusted-public-keys",
    "fallback",
    "http-connections",
    "keep-derivations",
    "keep-going",
    "keep-outputs",
    "log-lines",
    "max-jobs",
    "max-silent-time",
    "stalled-download-timeout",
    "substituters",
    "timeout",
    "trusted-public-keys",
    "warn-dirty",
];

/// `name` as [crate::verified::ResolvedInstallable::ignored_nix_config] holds
/// it, if it is the name of a setting that can be reported there.
pub fn ignored_setting(name: &str) -> Option<&'static str> {
    INERT_SETTINGS.iter().find(|inert| **inert == name).copied()
}

// A string, an integer, `true` or `false`: nothing to evaluate.
fn literal_scalar(expr: &Expr) -> bool {
    match expr {
        Expr::String(_) | Expr::Int(_) => true,
        Expr::Var(name, _) => name == "true" || name == "false",
        _ => false,
    }
}

// The name of a setting that has a literal value and cannot change what a flake
// evaluates to. Do not evaluate, store or relay any of these values. Only the
// static names are safe to expose in diagnostics, even for a verified source.
fn inert_setting(name: &str, value: &Expr) -> Option<&'static str> {
    let name = ignored_setting(name)?;
    let literal = match name {
        "extra-substituters"
        | "extra-trusted-public-keys"
        | "substituters"
        | "trusted-public-keys" => cache_hint(value),
        "bash-prompt"
        | "bash-prompt-prefix"
        | "bash-prompt-suffix"
        | "commit-lock-file-summary" => matches!(value, Expr::String(_)),
        "allow-import-from-derivation" => {
            matches!(value, Expr::Var(flag, _) if flag == "true" || flag == "false")
        }
        _ => literal_scalar(value),
    };
    literal.then_some(name)
}

// The root's settings could apply, so refuse one that jdix would have to obey.
// Those of a `loaded` flake never do. As in Nix 2.36, they only need a type that
// a setting can have.
fn ignore_nix_config(
    config: &Expr,
    loaded: bool,
    ignored: &mut BTreeSet<&'static str>,
) -> Result<(), Error> {
    if is_recursive(config) {
        return Err(unsupported("non-literal flake declaration"));
    }
    for (name, binding) in literal_fields(config)? {
        let setting = value(binding)?;
        if loaded && (literal_scalar(setting) || cache_hint(setting)) {
            continue;
        }
        let setting = inert_setting(name, setting);
        ignored.insert(setting.ok_or_else(|| unsupported("nixConfig setting"))?);
    }
    Ok(())
}

// Nix 2.36 never applies the settings of an input or mentions them, and once the
// input is locked it does not even look at their types. So nothing here can fail.
// Only report the names that are also reported for the root.
fn ignore_input_nix_config(config: &Expr, ignored: &mut BTreeSet<&'static str>) {
    let settings = literal_fields(config).into_iter().flatten();
    ignored
        .extend(settings.filter_map(|(name, binding)| inert_setting(name, value(binding).ok()?)));
}

fn declared_inputs<'a>(
    root: &'a Fields,
    is_root: bool,
    loaded: bool,
    ignored: &mut BTreeSet<&'static str>,
) -> Result<Option<&'a Fields>, Error> {
    let mut inputs = None;
    for (key, binding) in root {
        // Nix refuses other attributes only when it reads a flake to lock
        // it. For an input with a lock entry it uses just the outputs, so
        // an old `edition` or `epoch` there matters only if the set is
        // recursive and the outputs refer to it.
        if !is_root && !matches!(key.as_str(), "inputs" | "outputs") {
            if key == "nixConfig"
                && let Ok(config) = value(binding)
            {
                ignore_input_nix_config(config, ignored);
            }
            continue;
        }
        match (key.as_str(), value(binding)?) {
            ("description", Expr::String(_)) => {}
            ("nixConfig", config) => ignore_nix_config(config, loaded, ignored)?,
            ("inputs", expr) => inputs = Some(nested_fields(expr)?),
            ("outputs", Expr::Lambda(_)) => {}
            _ => return Err(unsupported("flake metadata or outputs")),
        }
    }
    if !root.contains_key("outputs") {
        return Err(Error::Flake(crate::Error::Missing("outputs".into())));
    }
    Ok(inputs)
}

fn unsupported(feature: &'static str) -> Error {
    Error::Flake(crate::Error::Unsupported(feature))
}

type Fields = parse::Named;

/// The fields of a set in the input declarations. Those are literals, so `rec`
/// only matters if it changes what `true` and `false` are in the set or below.
fn nested_fields(expr: &Expr) -> Result<&Fields, Error> {
    let fields = literal_fields(expr)?;
    if is_recursive(expr)
        && ["true", "false"]
            .iter()
            .any(|name| fields.contains_key(name))
    {
        return Err(unsupported("non-literal flake declaration"));
    }
    Ok(fields)
}

fn is_recursive(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Set {
            recursive: true,
            ..
        }
    )
}

fn literal_fields(expr: &Expr) -> Result<&Fields, Error> {
    if let Expr::Set { fields, .. } = expr
        && fields.sources.is_empty()
        && fields.dynamic.is_empty()
    {
        return Ok(&fields.named);
    }
    Err(unsupported("non-literal flake declaration"))
}

fn value((binding, _): &(Binding, Option<parse::Position>)) -> Result<&Expr, Error> {
    match binding {
        Binding::Value(expr) => Ok(expr),
        _ => Err(unsupported("inherited flake declaration")),
    }
}

fn literal<'a>(fields: &'a Fields, key: &str) -> Result<&'a str, Error> {
    match fields.get(key).map(value).transpose()? {
        Some(Expr::String(s)) => Ok(s),
        _ => Err(unsupported("expected literal input URL or follows path")),
    }
}

/// The argument names of a literal `outputs` function.
#[cfg(feature = "verified-sources")]
pub(crate) fn output_argument_names(flake: &Expr) -> Vec<String> {
    let arguments = literal_fields(flake).ok().and_then(output_arguments);
    arguments
        .into_iter()
        .flat_map(BTreeMap::keys)
        .cloned()
        .collect()
}

fn check_params(param: &Param, edges: &BTreeMap<String, Input>) -> Result<(), Error> {
    if let Param::Fields { names, open, .. } = param {
        if names.keys().any(|k| k != "self" && !edges.contains_key(k)) {
            return Err(unsupported("implicit flake inputs"));
        }
        if !open && names.len() != edges.len() + 1 {
            return Err(unsupported("incomplete outputs argument pattern"));
        }
    }
    Ok(())
}

// Work with the original edges. Resolving follows loses both the spelling
// of an alias and the distinction between an alias and a shared direct node.
/// Whether evaluation supports the node's source. Report no other problem,
/// as the check of the whole lock does.
#[cfg(feature = "verified-sources")]
pub(super) fn supported(id: &str, node: &wire::Node, replaced: bool) -> Result<(), Error> {
    let usable = if replaced {
        declared_url(id, node).map(drop)
    } else {
        Source::parse(id, node).and_then(|source| canonical_url(id, &source, node).map(drop))
    };
    match usable {
        Err(err) if err.is_unsupported() => Err(err),
        _ => Ok(()),
    }
}

/// The URL that an entry's `original` stands for, in the spelling to compare with a
/// flake.nix.
pub(super) struct DeclaredUrl {
    pub url: String,
    /// The entry is locked to another source.
    pub replaced: bool,
}

pub(super) fn declared_url(id: &str, node: &wire::Node) -> Result<DeclaredUrl, Error> {
    let source = Source::parse(id, node)?;
    match canonical_url(id, &source, node) {
        Ok(url) => Ok(DeclaredUrl {
            url,
            replaced: false,
        }),
        Err(err) => match super::replaced::declaration(id, &source, node) {
            Some(url) => Ok(DeclaredUrl {
                url,
                replaced: true,
            }),
            None => Err(err),
        },
    }
}

/// Which entries can be locked to another source than their `original`.
#[derive(Clone, Copy, Default)]
pub(crate) struct Replaced<'a> {
    /// All of them, because the caller tells the user.
    pub all: bool,
    /// The input paths that the user has just given another source.
    pub overridden: &'a [String],
    /// Whether the caller also shows the user each [super::SeparateInput].
    pub separate: bool,
}

impl Replaced<'_> {
    pub(super) fn accepts(self, raw: &Lock, id: &str) -> bool {
        self.all
            || self
                .overridden
                .iter()
                .any(|path| locked_at(raw, path) == Some(id))
    }
}

// The node of the input at `path`, if the lock has it there and not as a `follows`.
pub(super) fn locked_at<'a>(raw: &'a Lock, path: &str) -> Option<&'a str> {
    path.split('/').try_fold(raw.root.as_str(), |id, name| {
        match raw.nodes.get(id)?.inputs.get(name)? {
            Input::Direct(child) => Some(child.as_str()),
            Input::Follows(_) => None,
        }
    })
}

pub(super) fn direct_urls<'a>(
    raw: &'a Lock,
    graph: &Graph,
    unavailable: &Unavailable,
    replaced: Replaced<'_>,
) -> Result<BTreeMap<&'a str, String>, Error> {
    let mut urls = BTreeMap::new();
    let mut direct = BTreeSet::new();
    for node in raw.nodes.values() {
        for (name, edge) in &node.inputs {
            if name.ends_with('.')
                || name.contains("..")
                || !name.starts_with(|c: char| c.is_ascii_alphabetic())
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
            {
                return Err(unsupported("input name"));
            }
            if let Input::Direct(id) = edge {
                if !direct.insert(id.as_str()) {
                    return Err(Error::SharedNode(id.clone()));
                }
                if let Some(path) = raw.nodes[id].relative() {
                    urls.insert(id.as_str(), format!("path:{path}"));
                    continue;
                }
                let node = &raw.nodes[id];
                let url = match (&graph.nodes[id].source, super::unhashed(node)) {
                    (Some(source), _) => match canonical_url(id, source, node) {
                        Err(err) if unavailable.contains_key(id) && err.is_unsupported() => {
                            Err(err)
                        }
                        Err(err) => match declared_url(id, node) {
                            Ok(declared) if replaced.accepts(raw, id) => Ok(declared.url),
                            Ok(_) => {
                                Err(super::replaced::refusals(raw).remove(&**id).unwrap_or(err))
                            }
                            Err(_) => Err(err),
                        },
                        url => url,
                    },
                    // Compare the declaration even though nothing is fetched.
                    (None, Some(copy)) => {
                        Source::parse(id, &copy).and_then(|source| canonical_url(id, &source, node))
                    }
                    (None, None) => Err(Error::UnsupportedSource(id.clone())),
                };
                match url {
                    Ok(url) => {
                        urls.insert(id.as_str(), url);
                    }
                    Err(err) if unavailable.contains_key(id) && err.is_unsupported() => {}
                    Err(err) => return Err(err),
                }
            }
        }
    }
    Ok(urls)
}

// Direct archive declarations must match the full pin. A replaced
// child has no pin, and a query is checked against the validated URL.
fn github_archive_ref(name: &str, rev: Option<&str>) -> bool {
    // A qualified name stays distinct from its short form, and neither can
    // spell a commit.
    let short = name
        .strip_prefix("refs/heads/")
        .or_else(|| name.strip_prefix("refs/tags/"))
        .unwrap_or(name);
    if name.len() <= 255 && (github_ref(short) || slashed_ref(short)) {
        return true;
    }
    // GitHub shows a commit as its first seven digits. Nix asks GitHub for such
    // a ref as for any branch, so it must begin the locked revision.
    if github_short_commit(name) {
        return rev.is_none_or(|full| full.starts_with(name));
    }
    // `refs/pull/1/head` and `pull/1/head` are two names of one ref to GitHub.
    // To Nix they are different refs, so the lock must have the declared one.
    let pull = name.strip_prefix("refs/").unwrap_or(name);
    let Some((number, kind)) = pull.strip_prefix("pull/").and_then(|s| s.split_once('/')) else {
        return false;
    };
    matches!(kind, "head" | "merge")
        && !number.starts_with('0')
        && number.bytes().all(|b| b.is_ascii_digit())
        && number.parse::<u64>().is_ok()
}

// GitLab shows a commit as its first eight digits. Like a longer prefix, such
// a ref must begin the locked revision when there is one.
fn gitlab_ref(name: &str, rev: Option<&str>) -> bool {
    github_ref(name)
        || name.len() >= 8
            && abbreviated_commit(name)
            && rev.is_none_or(|full| full.starts_with(name))
}

fn github_short_commit(name: &str) -> bool {
    name.len() >= 7 && abbreviated_commit(name)
}

fn abbreviated_commit(name: &str) -> bool {
    name.len() < 40
        && name
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

// A branch or tag such as `release/1.0` or `user/topic`. The slash keeps it
// from spelling a commit. `refs/` and `pull/` names have their own grammar.
fn slashed_ref(name: &str) -> bool {
    name.contains('/')
        && !name.starts_with("refs/")
        && !name.starts_with("pull/")
        && !name.starts_with('-')
        && !name.contains("..")
        && !name.ends_with('.')
        && name
            .split('/')
            .all(|part| component(part) && !part.starts_with('.') && !part.ends_with(".lock"))
}

fn named_ref<'a>(id: &str, source: &Source, original: &'a wire::Attrs) -> Result<&'a str, Error> {
    // Git's null object ID cannot pin a named ref.
    if source.rev.bytes().all(|b| b == b'0') {
        return Err(Error::InvalidSource(id.into()));
    }
    original
        .get("ref")
        .and_then(|value| value.as_str())
        .filter(|name| match original.get("type").and_then(|v| v.as_str()) {
            Some("github") if source.forge == Forge::Github => {
                github_archive_ref(name, Some(&source.rev)) || **name == source.rev
            }
            Some("gitlab") if source.forge == Forge::Gitlab => gitlab_ref(name, Some(&source.rev)),
            _ => github_ref(name),
        })
        .ok_or_else(|| Error::UnsupportedSource(id.into()))
}

/// The URL of an absolute path without anything that a URL would encode.
pub(super) fn absolute_path(path: &str) -> Option<String> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"/-._~+=,@".contains(&b);
    (path.starts_with('/') && path.len() <= 4096 && path.bytes().all(plain))
        .then(|| format!("path:{path}"))
}

// Construct the canonical spelling from validated components. Never
// decode, normalize, follow a redirect or interpret arbitrary URL options.
pub(super) fn canonical_url(id: &str, source: &Source, node: &wire::Node) -> Result<String, Error> {
    let original = node.original.as_ref().ok_or(Error::InvalidLock)?;
    let forge = match source.forge {
        Forge::Github => "github",
        Forge::Gitlab => "gitlab",
        Forge::Sourcehut => "sourcehut",
        Forge::GithubGit | Forge::Git => return super::git::declaration(id, node, original),
        Forge::NixosReleases => return super::release::declaration(id, source, original),
        Forge::GithubFile | Forge::EmptyFile | Forge::File => {
            return super::file::declaration(id, source, original);
        }
        // The registry ID of the original, checked when the lock was read.
        Forge::CachedPath => return Ok(source.owner.clone()),
        Forge::GithubTarball | Forge::FlakeHub | Forge::Tarball => {
            return super::archives::declaration(id, source, original);
        }
    };
    // Recognize a pinned shorthand without resolving a registry entry.
    if original.get("type").and_then(|v| v.as_str()) == Some("indirect") {
        let name = original.get("id").and_then(|v| v.as_str());
        if source.forge != Forge::Github || source.dir.is_some() {
            return Err(Error::UnsupportedSource(id.into()));
        }
        let name = match (name, source.owner.as_str(), source.repo.as_str()) {
            (Some("flake-parts"), "hercules-ci", "flake-parts") => "flake-parts",
            (Some("flake-utils"), "numtide", "flake-utils") => "flake-utils",
            (Some("nixpkgs"), "NixOS", "nixpkgs") => "nixpkgs",
            (Some("hydra"), "NixOS", "hydra") => "hydra",
            (Some("systems"), "nix-systems", "default") => "systems",
            _ => return Err(Error::UnsupportedSource(id.into())),
        };
        // Only type and id are present in a bare indirect reference.
        if original.len() == 2 {
            if source.rev.bytes().all(|b| b == b'0') {
                return Err(Error::InvalidSource(id.into()));
            }
            return Ok(name.into());
        }
        // A ref or a revision, never both. Nix 2.36 cannot lock an indirect
        // input with both to a GitHub source.
        if original.len() != 3 {
            return Err(Error::UnsupportedSource(id.into()));
        }
        if let Some(rev) = original.get("rev") {
            if rev.as_str() != Some(source.rev.as_str()) || source.rev.bytes().all(|b| b == b'0') {
                return Err(Error::InvalidSource(id.into()));
            }
            return Ok(format!("{name}/{}", source.rev));
        }
        return Ok(format!("{name}/{}", named_ref(id, source, original)?));
    }
    if source.owner.contains('%')
        || original.keys().any(|k| {
            !matches!(
                k.as_str(),
                "type" | "host" | "owner" | "repo" | "dir" | "rev" | "ref"
            )
        })
    {
        return Err(Error::UnsupportedSource(id.into()));
    }
    let text = |key| original.get(key).and_then(|v| v.as_str());
    let (Some(owner), Some(repo)) = (text("owner"), text("repo")) else {
        return Err(Error::InvalidSource(id.into()));
    };
    // GitHub ignores ASCII case in account and repository names. Nix keeps
    // a lock whose two halves spell one repository differently.
    let same_name = |declared: &str, locked: &str| match source.forge {
        Forge::Github => declared.eq_ignore_ascii_case(locked),
        _ => declared == locked,
    };
    if text("type") != Some(forge)
        || !same_name(owner, &source.owner)
        || !same_name(repo, &source.repo)
        || original.contains_key("dir") != source.dir.is_some()
        || text("dir") != source.dir.as_deref()
        || (original.contains_key("rev") && text("rev") != Some(&source.rev))
        || original.contains_key("host") != source.host.is_some()
        || text("host") != source.host.as_deref()
    {
        return Err(Error::InvalidSource(id.into()));
    }
    // flake.nix must repeat the original's spelling exactly.
    let mut url = format!("{forge}:{owner}/{repo}");
    if original.contains_key("ref") {
        if original.contains_key("rev") {
            return Err(Error::UnsupportedSource(id.into()));
        }
        let name = named_ref(id, source, original)?;
        // Nix reads `/FULL_REV` as a revision, so only `?ref=FULL_REV` is
        // the declaration of a ref that spells the locked commit.
        if revision(name) {
            url.push_str("?ref=");
            url.push_str(name);
            if let Some(dir) = &source.dir {
                url.push_str("&dir=");
                url.push_str(dir);
            }
            return Ok(url);
        }
        url.push('/');
        url.push_str(name);
    } else if original.contains_key("rev") {
        url.push('/');
        url.push_str(&source.rev);
    }
    if let Some(dir) = &source.dir {
        url.push_str("?dir=");
        url.push_str(dir);
    }
    if let Some(host) = &source.host {
        url.push(if source.dir.is_some() { '&' } else { '?' });
        url.push_str("host=");
        url.push_str(host);
    }
    Ok(url)
}

// Dotted numbers and dates are literal refs, never compared as versions, and
// so are maintenance branches such as `2.36-maintenance`. Keep symbolic names
// like HEAD and FETCH_HEAD, which have no small letter or digit, and even
// abbreviated hexadecimal IDs out.
pub(super) fn github_ref(name: &str) -> bool {
    name.len() <= 255
        && (name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            || name
                .split(['.', '-'])
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            || name.as_bytes().first().is_some_and(u8::is_ascii_digit)
                && name
                    .bytes()
                    .any(|b| b.is_ascii_lowercase() && !b.is_ascii_hexdigit()))
        && component(name)
        && !name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || matches!(b, b'-' | b'_'))
        && !name.contains("..")
        && !name.ends_with('.')
        && !name.ends_with(".lock")
        && !name.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::sourcehut_replaced_query;

    #[test]
    fn replaced_sourcehut_queries_validate_host_dir_and_pin() {
        assert_eq!(sourcehut_replaced_query("host=git.sr.ht"), Some(false));
        assert_eq!(
            sourcehut_replaced_query("host=git.example.org&dir=sub/flake"),
            Some(false)
        );
        assert_eq!(sourcehut_replaced_query("ref=main"), Some(true));
        assert_eq!(
            sourcehut_replaced_query("host=git.example.org&ref=main"),
            Some(true)
        );
        for bad in [
            "",
            "host=evil.com/x",
            "host=git.sr.ht&host=git.example.org",
            "dir=../x",
            "ref=main&rev=0123456789abcdef0123456789abcdef01234567",
            "unknown=1",
        ] {
            assert_eq!(sourcehut_replaced_query(bad), None, "{bad}");
        }
    }
}
