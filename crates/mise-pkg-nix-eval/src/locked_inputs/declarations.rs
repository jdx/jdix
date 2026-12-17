use super::source::{component, revision, subdirectory};
use super::wire::{Input, Lock};
use super::{Error, Forge, Graph, Source, resolve_lock, wire};
use crate::bundle::Origin;
use crate::parse::{self, Binding, Expr, Param, ParseState};
use std::collections::{BTreeMap, BTreeSet};

/// Resolve a v7 lock and check its root inputs against a literal flake in memory.
///
/// The outer set can be recursive. Its outputs function may reference sibling
/// attributes, but input declarations must still be literal and non-recursive.
///
/// Accepts static `inputs.NAME.url` strings of the form `github:OWNER/REPO`
/// or `gitlab:OWNER/REPO`, optionally with `/FULL_REV` and then `?dir=SUBDIR`,
/// and an optional boolean `flake`. These pins must match their original
/// forge, owner, repository, subdirectory and any explicit revision. Encoded
/// owners and registry lookups are unsupported. A GitHub root can instead
/// spell a full revision as `?rev=FULL_REV` or a named ref as `?ref=REF`
/// with no other URL options.
/// Git inputs use a literal `git+https://github.com/OWNER/REPO` URL, optionally
/// with one matching `?shallow=1`, `?ref=REF` or `?rev=FULL_REV` query.
/// The unstable channels `nixos-unstable` and `nixpkgs-unstable` may also
/// pin an official nixexprs release tarball. A literal channels.nixos.org
/// URL must match the locked channel and compression. An indirect
/// `nixpkgs/CHANNEL` must match the original ID and channel.
/// For GitHub, the shorthand `nixpkgs/REF` requires an indirect original with that
/// exact ID and named ref, locked to GitHub's `NixOS/nixpkgs` root.
/// GitHub also accepts a single named component in place of FULL_REV when it
/// exactly matches `original.ref`. Names must begin with a lowercase ASCII
/// letter and contain only ASCII letters, digits, dots, underscores or hyphens.
/// Pure hex, consecutive dots, trailing dots, a `.lock` suffix and names over
/// 255 bytes are unsupported. This only compares declarations. The caller
/// must authenticate the lock, including the full revision and archive hash.
/// No branch or tag is resolved or checked for current membership.
/// A direct flake may override an immediate dependency with
/// `inputs.NAME.inputs.DEP.follows` matching the child's raw lock edge.
/// [super::reconcile_all] also checks the replaced literal forge URL in the
/// child, including an optional revision, supported GitHub ref or subdirectory.
/// Only such a checked parent override may supply a required child output
/// parameter with no input declaration. Other implicit inputs are unsupported.
/// Input names start with an ASCII letter followed by ASCII letters, digits,
/// underscores or hyphens. Direct edges require distinct nodes.
/// An explicit `inputs.NAME.follows`
/// must reproduce the exact root-relative input path in the lock.
/// At the root, an empty follows string names the root itself and can
/// replace a source-only dependency with a literal `flake = false` flag.
///
/// Literal strings or lists of strings under `nixConfig.extra-substituters` and
/// `nixConfig.extra-trusted-public-keys` are ignored, as are a literal
/// `commit-lock-file-summary` string and `allow-import-from-derivation = false`.
/// Flakes cannot enable imports from derivations, change the caller's cache
/// configuration or grant trust to a signing key.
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
    let urls = direct_urls(&raw, &graph)?;
    // Match the grammar used for a verified flake without raising the
    // standalone limits. This check never evaluates the outputs body.
    let state = ParseState::archive(parse::MAX_TOKENS, parse::MAX_SOURCE);
    let expr = parse::parse_file(source, Some(Origin::root()), &state).map_err(Error::Flake)?;
    check_inputs(
        &expr,
        &raw,
        &urls,
        &raw.nodes[&raw.root].inputs,
        &[],
        &BTreeSet::new(),
        &mut BTreeSet::new(),
    )?;
    Ok(graph)
}

pub(super) fn check_inputs(
    expr: &Expr,
    raw: &Lock,
    urls: &BTreeMap<&str, String>,
    edges: &BTreeMap<String, Input>,
    prefix: &[&str],
    overridden: &BTreeSet<String>,
    ignored: &mut BTreeSet<&'static str>,
) -> Result<BTreeMap<String, BTreeSet<String>>, Error> {
    let mut children = BTreeMap::new();
    let empty = BTreeMap::new();
    let root = literal_fields(expr)?;
    let inputs = declared_inputs(root, edges, ignored)?.unwrap_or(&empty);
    for name in inputs.keys() {
        if !edges.contains_key(name) {
            return Err(Error::DeclarationMismatch(name.clone()));
        }
    }
    for (name, edge) in edges {
        let mismatch = || Error::DeclarationMismatch(name.clone());
        let Some(binding) = inputs.get(name) else {
            // The parent's literal follows already agrees with this lock
            // edge. Only an explicit, required output argument can introduce
            // an implicit dependency. Never infer one from an open pattern.
            if overridden.contains(name)
                && matches!(edge, Input::Follows(path) if !path.is_empty())
                && name != "self"
                && let Some(Expr::Lambda(lambda)) = root.get("outputs").map(value).transpose()?
                && let Param::Fields { names, .. } = &lambda.param
                && matches!(names.get(name), Some((None, _)))
            {
                continue;
            }
            return Err(mismatch());
        };
        let declaration = nested_fields(value(binding)?)?;
        let matches = match edge {
            Input::Direct(id) => {
                let flake = raw.nodes[id].flake;
                if let Some(binding) = declaration.get("inputs") {
                    let overrides = nested_fields(value(binding)?)?;
                    if !flake || overrides.is_empty() {
                        return Err(mismatch());
                    }
                    for (dep, binding) in overrides {
                        let Some(Input::Follows(path)) = raw.nodes[id].inputs.get(dep) else {
                            return Err(mismatch());
                        };
                        if !follows(nested_fields(value(binding)?)?, prefix, path)? {
                            return Err(mismatch());
                        }
                    }
                    children.insert(id.clone(), overrides.keys().cloned().collect());
                }
                direct_matches(declaration, &urls[id.as_str()], flake)?
            }
            // The parent already checked this exact edge. Its replacement
            // has a pin, but the child's original URL does not.
            Input::Follows(path) if overridden.contains(name) => {
                replaced_url(declaration, path.is_empty())?
            }
            Input::Follows(path) => follows(declaration, prefix, path)?,
        };
        if !matches {
            return Err(mismatch());
        }
    }
    Ok(children)
}

fn follows(declaration: &Fields, prefix: &[&str], path: &[String]) -> Result<bool, Error> {
    if declaration.len() != 1 || !declaration.contains_key("follows") {
        return Ok(false);
    }
    let path = path.iter().map(String::as_str);
    let prefix = prefix.iter().copied();
    let value = literal(declaration, "follows")?;
    Ok(if value.is_empty() {
        prefix.eq(path)
    } else {
        prefix.chain(value.split('/')).eq(path)
    })
}

// The parent already validated the exact replacement edge. The child's
// original URL has no corresponding pin, so check its syntax alone.
fn replaced_url(declaration: &Fields, empty_follows: bool) -> Result<bool, Error> {
    // Nix accepts replacing a source-only dependency with an explicit
    // reference to the root. The original flake flag does not apply to it.
    let original_flag = empty_follows
        && declaration.len() == 2
        && matches!(
            declaration.get("flake").map(value).transpose()?,
            Some(Expr::Var(flag, _)) if flag == "true" || flag == "false"
        );
    if declaration.len() != 1 && !original_flag {
        return Ok(false);
    }
    let url = literal(declaration, "url")?;
    if let Some(locator) = url.strip_prefix("git+") {
        return Ok(super::git::replaced_url(locator));
    }
    if let Some(locator) = url.strip_prefix("https://") {
        return Ok(url.len() <= 4096 && archive_locator(locator));
    }
    let Some((forge @ ("github" | "gitlab"), locator)) = url.split_once(':') else {
        return Ok(false);
    };
    let path = match locator.split_once('?') {
        Some((path, query)) if query.strip_prefix("dir=").is_some_and(subdirectory) => path,
        Some(_) => return Ok(false),
        None => locator,
    };
    let mut components = path.splitn(3, '/');
    let (Some(owner), Some(repo)) = (components.next(), components.next()) else {
        return Ok(false);
    };
    Ok(component(owner)
        && component(repo)
        && components.next().is_none_or(|reference| {
            revision(reference) || (forge == "github" && github_ref(reference))
        }))
}

fn archive_locator(locator: &str) -> bool {
    let address = match locator.split_once('?') {
        Some((path, query)) if query.strip_prefix("dir=").is_some_and(subdirectory) => path,
        Some(_) => return false,
        None => locator,
    };
    let Some((host, path)) = address.split_once('/') else {
        return false;
    };
    super::fetch::hostname(host)
        && subdirectory(path)
        && [
            ".zip", ".tar", ".tgz", ".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst",
        ]
        .iter()
        .any(|extension| path.ends_with(extension))
}

fn cache_hint(expr: &Expr) -> bool {
    match expr {
        Expr::String(_) => true,
        Expr::List(items) => items.iter().all(|item| matches!(item, Expr::String(_))),
        _ => false,
    }
}

// Do not evaluate, store or relay any of these values. Only the static
// names are safe to expose in diagnostics, even for a verified source.
fn ignore_nix_config(config: &Expr, ignored: &mut BTreeSet<&'static str>) -> Result<(), Error> {
    for (name, binding) in nested_fields(config)? {
        let setting = match (name.as_str(), value(binding)?) {
            ("extra-substituters", hint) if cache_hint(hint) => "extra-substituters",
            ("extra-trusted-public-keys", hint) if cache_hint(hint) => "extra-trusted-public-keys",
            ("commit-lock-file-summary", Expr::String(_)) => "commit-lock-file-summary",
            // Native evaluation never builds a derivation to import it.
            ("allow-import-from-derivation", Expr::Var(flag, _)) if flag == "false" => {
                "allow-import-from-derivation"
            }
            _ => return Err(unsupported("nixConfig setting")),
        };
        ignored.insert(setting);
    }
    Ok(())
}

fn declared_inputs<'a>(
    root: &'a Fields,
    edges: &BTreeMap<String, Input>,
    ignored: &mut BTreeSet<&'static str>,
) -> Result<Option<&'a Fields>, Error> {
    let mut inputs = None;
    for (key, binding) in root {
        match (key.as_str(), value(binding)?) {
            ("description", Expr::String(_)) => {}
            ("nixConfig", config) => ignore_nix_config(config, ignored)?,
            ("inputs", expr) => inputs = Some(nested_fields(expr)?),
            ("outputs", Expr::Lambda(lambda)) => check_params(&lambda.param, edges)?,
            _ => return Err(unsupported("flake metadata or outputs")),
        }
    }
    if !root.contains_key("outputs") {
        return Err(Error::Flake(crate::Error::Missing("outputs".into())));
    }
    Ok(inputs)
}

fn direct_matches(declaration: &Fields, url: &str, flake: bool) -> Result<bool, Error> {
    if declaration.contains_key("follows") {
        return Ok(false);
    }
    if declaration
        .keys()
        .any(|k| !matches!(k.as_str(), "url" | "flake" | "inputs"))
    {
        return Err(unsupported("unsupported direct input option"));
    }
    let declared_flake = match declaration.get("flake").map(value).transpose()? {
        None => true,
        Some(Expr::Var(v, _)) if v == "true" || v == "false" => v == "true",
        _ => return Err(unsupported("non-boolean input flake flag")),
    };
    let declared = literal(declaration, "url")?;
    Ok(declared_flake == flake && (declared == url || github_pin_query(declared, url)))
}

// Compare the two literal spellings of a GitHub revision or named ref. The
// canonical URL is derived from matching original and locked fields.
// No query decoding, duplicate options or directory suffixes.
fn github_pin_query(declared: &str, canonical: &str) -> bool {
    let Some((base, query)) = declared.split_once('?') else {
        return false;
    };
    let pin = match query.split_once('=') {
        Some(("rev", rev)) if revision(rev) => rev,
        Some(("ref", name)) if github_ref(name) => name,
        _ => return false,
    };
    // A canonical URL without a revision may itself end in a
    // 40-character hexadecimal repository name. Require OWNER/REPO
    // before comparing the third component.
    let Some((owner, repo)) = base.strip_prefix("github:").and_then(|s| s.split_once('/')) else {
        return false;
    };
    !owner.is_empty()
        && !repo.is_empty()
        && !repo.contains('/')
        && canonical.rsplit_once('/') == Some((base, pin))
}

fn unsupported(feature: &'static str) -> Error {
    Error::Flake(crate::Error::Unsupported(feature))
}

type Fields = BTreeMap<String, (Binding, Option<parse::Position>)>;

fn nested_fields(expr: &Expr) -> Result<&Fields, Error> {
    if matches!(
        expr,
        Expr::Set {
            recursive: true,
            ..
        }
    ) {
        return Err(unsupported("non-literal flake declaration"));
    }
    literal_fields(expr)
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
pub(super) fn direct_urls<'a>(
    raw: &'a Lock,
    graph: &Graph,
) -> Result<BTreeMap<&'a str, String>, Error> {
    let mut urls = BTreeMap::new();
    for node in raw.nodes.values() {
        for (name, edge) in &node.inputs {
            if !name.starts_with(|c: char| c.is_ascii_alphabetic())
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
            {
                return Err(unsupported("input name"));
            }
            if let Input::Direct(id) = edge {
                if urls.contains_key(id.as_str()) {
                    return Err(Error::SharedNode(id.clone()));
                }
                let source = graph.nodes[id].source.as_ref().ok_or(Error::InvalidLock)?;
                urls.insert(id.as_str(), canonical_url(id, source, &raw.nodes[id])?);
            }
        }
    }
    Ok(urls)
}

fn named_ref<'a>(id: &str, source: &Source, original: &'a wire::Attrs) -> Result<&'a str, Error> {
    // Git's null object ID cannot pin a named ref.
    if source.rev.bytes().all(|b| b == b'0') {
        return Err(Error::InvalidSource(id.into()));
    }
    original
        .get("ref")
        .and_then(|value| value.as_str())
        .filter(|name| github_ref(name))
        .ok_or_else(|| Error::UnsupportedSource(id.into()))
}

// Construct the canonical spelling from validated components. Never
// decode, normalize, follow a redirect or interpret arbitrary URL options.
fn canonical_url(id: &str, source: &Source, node: &wire::Node) -> Result<String, Error> {
    let original = node.original.as_ref().ok_or(Error::InvalidLock)?;
    let forge = match source.forge {
        Forge::Github => "github",
        Forge::Gitlab => "gitlab",
        Forge::GithubGit => return super::git::declaration(id, node, original),
        Forge::NixosReleases => return super::release::declaration(id, source, original),
    };
    // Recognize a pinned shorthand without resolving a registry entry.
    if original.get("type").and_then(|v| v.as_str()) == Some("indirect") {
        if original
            .keys()
            .any(|key| !matches!(key.as_str(), "type" | "id" | "ref"))
            || original.get("id").and_then(|v| v.as_str()) != Some("nixpkgs")
            || source.forge != Forge::Github
            || source.owner != "NixOS"
            || source.repo != "nixpkgs"
            || source.dir.is_some()
        {
            return Err(Error::UnsupportedSource(id.into()));
        }
        return Ok(format!("nixpkgs/{}", named_ref(id, source, original)?));
    }
    if source.owner.contains('%')
        || original.keys().any(|k| {
            !matches!(
                k.as_str(),
                "type" | "owner" | "repo" | "dir" | "rev" | "ref"
            )
        })
    {
        return Err(Error::UnsupportedSource(id.into()));
    }
    let text = |key| original.get(key).and_then(|v| v.as_str());
    if text("type") != Some(forge)
        || text("owner") != Some(&source.owner)
        || text("repo") != Some(&source.repo)
        || original.contains_key("dir") != source.dir.is_some()
        || text("dir") != source.dir.as_deref()
        || (original.contains_key("rev") && text("rev") != Some(&source.rev))
    {
        return Err(Error::InvalidSource(id.into()));
    }
    let mut url = format!("{forge}:{}/{}", source.owner, source.repo);
    if original.contains_key("ref") {
        if source.forge != Forge::Github || original.contains_key("rev") {
            return Err(Error::UnsupportedSource(id.into()));
        }
        let name = named_ref(id, source, original)?;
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
    Ok(url)
}

// Keep a narrow subset of Git names. A lowercase initial excludes symbolic
// names like HEAD. Reject even abbreviated hexadecimal revision spellings.
pub(super) fn github_ref(name: &str) -> bool {
    name.len() <= 255
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && component(name)
        && !name.contains("..")
        && !name.ends_with('.')
        && !name.ends_with(".lock")
        && !name.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::archive_locator;

    #[test]
    fn overwritten_https_archives_allow_only_simple_locators() {
        assert!(archive_locator(
            "example.org/archives/lib.tar.gz?dir=flakes/library"
        ));
        for locator in [
            "user@example.org/lib.tar.gz",
            "example.org/../lib.tar.gz",
            "example.org/lib.tar.gz?dir=../library",
            "example.org/lib.tar.gz?token=secret",
            "example.org/lib.tar.gz#fragment",
            "example.org/lib.git",
        ] {
            assert!(!archive_locator(locator), "{locator}");
        }
    }
}
