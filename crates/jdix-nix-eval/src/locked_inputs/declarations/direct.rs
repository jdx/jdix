use super::{
    Error, Expr, Fields, Forge, github_archive_ref, github_ref, gitlab_ref, literal, revision,
    take_dir, unsupported, value, wire,
};
use crate::locked_inputs::download::{self, names_archive};
use crate::locked_inputs::{forge_host, forge_path};
use std::borrow::Cow;

pub(super) fn direct_matches(
    declaration: &Fields,
    url: &str,
    node: &wire::Node,
    prefix: &[&str],
) -> Result<bool, Error> {
    if declaration.contains_key("follows") {
        return Ok(false);
    }
    // Nix keeps a node locked under the other flag, and the lock's flag then
    // decides how the input is evaluated. The declared flag only matters
    // where it selects the source type of a plain URL, below.
    let declared_flake = flake_flag(declaration)?;
    let original = node.original.as_ref().ok_or(Error::InvalidLock)?;
    if let Some(parent) = &node.parent {
        let declared_here = parent.iter().map(String::as_str).eq(prefix.iter().copied());
        return Ok(declared_here && relative_matches(declaration, node)?);
    }
    if original.contains_key("host") && declaration.contains_key("url") {
        return hosted_url_matches(declaration, original);
    }
    if declaration.contains_key("url") {
        if super::super::file::is_null_device(original) {
            return null_device_matches(declaration, declared_flake, original);
        }
        if declaration.contains_key("type") {
            return typed_url_matches(declaration, original);
        }
        let kind = original.get("type").and_then(|v| v.as_str());
        if let Some(kind @ ("tarball" | "file")) = kind {
            return download_matches(declaration, declared_flake, kind, url, original);
        }
        if declaration
            .keys()
            .any(|k| !matches!(k.as_str(), "url" | "flake" | "inputs"))
        {
            return Err(unsupported("unsupported direct input option"));
        }
        let declared = &*forge_url(literal(declaration, "url")?);
        if kind == Some("git") {
            return Ok(super::super::git::url_matches(declared, url));
        }
        // `flake:nixpkgs` is the full spelling of `nixpkgs`.
        if kind == Some("indirect") {
            return Ok(declared.strip_prefix("flake:").unwrap_or(declared) == url);
        }
        return Ok(declared == url
            || forge_pin_query(declared, url)
            || github_ref_directory(declared, url)
            || sourcehut_pin_query(declared, url));
    }
    fields_match(declaration, original)
}

fn flake_flag(declaration: &Fields) -> Result<bool, Error> {
    match declaration.get("flake").map(value).transpose()? {
        None => Ok(true),
        Some(Expr::Var(v, _)) if v == "true" || v == "false" => Ok(v == "true"),
        _ => Err(unsupported("non-boolean input flake flag")),
    }
}

// Whether a declaration only sets the flag or overrides the input's own inputs.
pub(super) fn names_no_source(declaration: &Fields) -> Result<bool, Error> {
    flake_flag(declaration)?;
    Ok(declaration
        .keys()
        .all(|key| matches!(key.as_str(), "flake" | "inputs")))
}

// Compare a plain URL of a tarball or a file with the lock. Nix records it
// without the prefix that names its type.
fn download_matches(
    declaration: &Fields,
    declared_flake: bool,
    kind: &str,
    url: &str,
    original: &wire::Attrs,
) -> Result<bool, Error> {
    let beside = attributes(declaration, &["url", "flake", "inputs"])?;
    let declared = literal(declaration, "url")?;
    let prefixed = declared
        .strip_prefix(kind)
        .and_then(|rest| rest.strip_prefix('+'));
    let named = match (kind, prefixed) {
        (_, Some(_)) => true,
        ("file", None) => !declared_flake && !names_archive(declared),
        _ => declared_flake || names_archive(declared),
    };
    let declared = prefixed.unwrap_or(declared);
    let Some((address, mut attrs)) = download::recorded(declared).filter(|_| named) else {
        return Ok(false);
    };
    for (key, value) in beside {
        // Neither of two pins may be dropped, nor one of two directories.
        if let Some(named) = attrs.get(&key)
            && *named != value
            && !(key == "narHash"
                && named
                    .as_str()
                    .zip(value.as_str())
                    .is_some_and(|(named, value)| download::same_hash(named, value)))
        {
            return Ok(false);
        }
        attrs.insert(key, value);
    }
    download::drop_empty_dir(&mut attrs);
    // Read an equal FlakeHub range in the lock's own spelling.
    Ok((download::same_download_url(&address, url)
        || super::super::archives::same_range(&address, url))
        && download::attributes_match(&attrs, original))
}

// The pins and the directory that a declaration has beside its URL.
fn attributes(declaration: &Fields, others: &[&str]) -> Result<wire::Attrs, Error> {
    let mut attrs = wire::Attrs::new();
    for (key, binding) in declaration {
        if others.contains(&key.as_str()) {
            continue;
        }
        let attribute = match (key.as_str(), value(binding)?) {
            ("narHash" | "rev" | "dir", Expr::String(text)) => text.to_string().into(),
            ("revCount" | "lastModified", Expr::Int(number)) => (*number).into(),
            _ => return Err(unsupported("unsupported direct input option")),
        };
        attrs.insert(key.clone(), attribute);
    }
    Ok(attrs)
}

// The caller checked that this flake is the one recorded as the parent.
fn relative_matches(declaration: &Fields, node: &wire::Node) -> Result<bool, Error> {
    let path = node.relative().ok_or(Error::InvalidLock)?;
    Ok(declared_path(declaration)?.is_some_and(|declared| declared == path))
}

// The path of an input inside its declaring flake's source tree, spelled as
// Nix locks it. Any other kind of input has none.
pub(super) fn declared_path(declaration: &Fields) -> Result<Option<String>, Error> {
    let url = declaration.get("url").map(value).transpose()?;
    let kind = declaration.get("type").map(value).transpose()?;
    let (path, fields) = match (url, kind) {
        (Some(Expr::Path(literal)), None) => (literal.relative_to_importer(), 1),
        (Some(Expr::String(url)), None) => {
            // Without a scheme, any other first component is a registry name.
            let bare = matches!(url.split('/').next(), Some("." | ".."));
            let Some(declared) = url.strip_prefix("path:").or(bare.then_some(url)) else {
                return Ok(None);
            };
            // Nix locks a run of slashes in a URL as one, but keeps it in `path`.
            let mut path = declared.to_owned();
            while path.contains("//") {
                path = path.replace("//", "/");
            }
            (path, 1)
        }
        (None, Some(Expr::String(kind))) if &**kind == "path" => {
            (literal(declaration, "path")?.to_owned(), 2)
        }
        _ => return Ok(None),
    };
    let common = ["flake", "inputs"].map(|key| usize::from(declaration.contains_key(key)));
    if declaration.len() != fields + common[0] + common[1] {
        return Err(unsupported("unsupported direct input option"));
    }
    Ok(Some(path))
}

fn null_device_matches(
    declaration: &Fields,
    declared_flake: bool,
    original: &wire::Attrs,
) -> Result<bool, Error> {
    if declaration
        .keys()
        .any(|k| !matches!(k.as_str(), "type" | "url" | "narHash" | "flake" | "inputs"))
    {
        return Err(unsupported("unsupported direct input option"));
    }
    let optional = |key: &str| {
        declaration
            .contains_key(key)
            .then(|| literal(declaration, key))
            .transpose()
    };
    let url = literal(declaration, "url")?;
    // As for any plain URL, only `flake = false` makes this a file.
    if declared_flake && !declaration.contains_key("type") && !url.starts_with("file+") {
        return Ok(false);
    }
    Ok(super::super::file::null_device_matches(
        optional("type")?,
        url,
        optional("narHash")?,
        original,
    ))
}

// Spell a forge URL's path as Nix locks it (see [forge_path]). The query stays as it
// is. So does a URL with a host that is not accepted. Its empty owner matches nothing.
pub(super) fn forge_url(url: &str) -> Cow<'_, str> {
    let (base, query) = url.split_at(url.find('?').unwrap_or(url.len()));
    match base.split_once(':') {
        Some((forge, path)) if forge_host(forge).is_some() => match forge_path(forge, path) {
            Ok(components) => format!("{forge}:{}{query}", components.join("/")).into(),
            Err(_) => url.into(),
        },
        _ => url.into(),
    }
}

// Nix records `type = "file"; url = URL;` as those two attributes, unlike a URL
// alone, whose scheme and extension choose the type. So compare both with the
// original as they are, without a `file+` or `tarball+` prefix.
fn typed_url_matches(declaration: &Fields, original: &wire::Attrs) -> Result<bool, Error> {
    let kind = literal(declaration, "type")?;
    if !matches!(kind, "file" | "tarball") {
        return Err(unsupported("unsupported direct input option"));
    }
    let mut attrs = attributes(declaration, &["type", "url", "flake", "inputs"])?;
    download::drop_empty_dir(&mut attrs);
    let declared = literal(declaration, "url")?;
    let recorded = |key: &str| original.get(key).and_then(|v| v.as_str());
    if recorded("type") != Some(kind) {
        return Ok(false);
    }
    if recorded("url").is_some_and(|url| download::same_typed_url(url, declared)) {
        return Ok(download::attributes_match(&attrs, original));
    }
    // An older jdix recorded a hash in the URL as an attribute here too.
    let Some((url, hash)) = download::without_hash(declared) else {
        return Ok(false);
    };
    if let Some(other) = attrs.get("narHash").and_then(|v| v.as_str())
        && !download::same_hash(other, &hash)
    {
        return Ok(false);
    }
    attrs.entry("narHash".into()).or_insert(hash.into());
    Ok(recorded("url") == Some(&url) && download::attributes_match(&attrs, original))
}

// direct_urls already validated the original against the resolved source.
// Check the declaration against that original, so a branch cannot silently
// become a revision or acquire an extra directory or fetch option.
fn fields_match(declaration: &Fields, original: &wire::Attrs) -> Result<bool, Error> {
    if !matches!(
        original.get("type").and_then(|v| v.as_str()),
        Some("github" | "gitlab" | "sourcehut" | "indirect")
    ) {
        return Ok(false);
    }
    if original.keys().any(|key| !declaration.contains_key(key)) {
        return Ok(false);
    }
    for (key, binding) in declaration {
        match key.as_str() {
            "flake" | "inputs" => continue,
            "type" | "host" | "id" | "owner" | "repo" | "dir" | "rev" | "ref" => {}
            _ => return Err(unsupported("unsupported direct input option")),
        }
        let Expr::String(text) = value(binding)? else {
            return Err(unsupported("non-literal input field"));
        };
        if original.get(key).and_then(|v| v.as_str()) != Some(text.as_ref()) {
            return Ok(false);
        }
    }
    Ok(true)
}

// Compare the two literal spellings of a GitHub or GitLab pin or ref. The
// canonical URL is derived from matching original and locked fields.
// No query decoding or duplicate options.
fn forge_pin_query(declared: &str, canonical: &str) -> bool {
    let Some((base, query, canonical)) = without_dir(declared, canonical) else {
        return false;
    };
    let Some((forge @ ("github" | "gitlab"), path)) = base.split_once(':') else {
        return false;
    };
    let Some(pin) = pin_option(forge, query) else {
        return false;
    };
    // A canonical URL without a revision may itself end in a
    // 40-character hexadecimal repository name. Require OWNER/REPO
    // before comparing the third component.
    let Some((owner, repo)) = path.split_once('/') else {
        return false;
    };
    !owner.is_empty()
        && !repo.is_empty()
        && !repo.contains('/')
        && canonical
            .strip_prefix(base)
            .and_then(|tail| tail.strip_prefix('/'))
            == Some(pin)
}

// The canonical URL of a ref that spells a full revision keeps it in the
// query. With a directory, the two options can be in either order.
fn github_ref_directory(declared: &str, canonical: &str) -> bool {
    let options = |url: &str| {
        let (base, query) = url.strip_prefix("github:")?.split_once('?')?;
        let (first, second) = query.split_once('&')?;
        Some([base, first, second].map(str::to_owned))
    };
    let (Some([base, dir, name]), Some([path, first, second])) =
        (options(declared), options(canonical))
    else {
        return false;
    };
    (base, name, dir) == (path, first, second)
}

// Split a declared URL into its base and pin option. A `dir` option beside the
// pin must equal the canonical URL's, and is removed from both. Without one,
// the caller compares the canonical URL's `?dir=` as part of the pin, so a
// directory that only the lock names never matches.
fn without_dir<'a>(declared: &'a str, canonical: &'a str) -> Option<(&'a str, &'a str, &'a str)> {
    let (base, query) = declared.split_once('?')?;
    let (pin, dir) = take_dir(query);
    let canonical = match dir {
        None => canonical,
        Some(dir) => canonical.strip_suffix(dir)?.strip_suffix("?dir=")?,
    };
    Some((base, pin, canonical))
}

// Compare each field of a GitLab URL with a `host` option with the original,
// which direct_urls validated.
fn hosted_url_matches(declaration: &Fields, original: &wire::Attrs) -> Result<bool, Error> {
    if declaration
        .keys()
        .any(|k| !matches!(k.as_str(), "url" | "flake" | "inputs"))
    {
        return Err(unsupported("unsupported direct input option"));
    }
    let url = forge_url(literal(declaration, "url")?);
    let Some(fields) = hosted_fields(&url) else {
        return Ok(false);
    };
    Ok(fields.len() == original.len()
        && fields
            .iter()
            .all(|(key, text)| original.get(*key).and_then(|v| v.as_str()) == Some(*text)))
}

// Split a GitLab URL with a `host` option into its fields. Nix accepts the
// options in any order. Escapes, repeated options and a second pin are not
// accepted. The caller validates each value.
pub(super) fn hosted_fields(url: &str) -> Option<Vec<(&str, &str)>> {
    let (path, query) = url.strip_prefix("gitlab:")?.split_once('?')?;
    let mut parts = path.split('/');
    let mut fields = vec![
        ("type", "gitlab"),
        ("owner", parts.next()?),
        ("repo", parts.next()?),
    ];
    if let Some(pin) = parts.next() {
        fields.push((if revision(pin) { "rev" } else { "ref" }, pin));
    }
    if parts.next().is_some() {
        return None;
    }
    for option in query.split('&') {
        let (key, text) = option.split_once('=')?;
        let conflicts: &[&str] = match key {
            "host" => &["host"],
            "dir" => &["dir"],
            "ref" | "rev" => &["ref", "rev"],
            _ => return None,
        };
        if fields.iter().any(|(known, _)| conflicts.contains(known)) {
            return None;
        }
        fields.push((key, text));
    }
    fields
        .iter()
        .any(|(key, _)| *key == "host")
        .then_some(fields)
}

// The one query option that can pin a GitHub or GitLab URL. A URL that a parent
// replaces has no lock record to compare with, but must have the same form.
pub(super) fn pin_option<'a>(forge: &str, query: &'a str) -> Option<&'a str> {
    match query.split_once('=')? {
        ("rev", rev) if revision(rev) => Some(rev),
        ("ref", name) if forge == "github" && github_archive_ref(name, None) => Some(name),
        ("ref", name) if forge == "gitlab" && gitlab_ref(name, None) => Some(name),
        _ => None,
    }
}

fn sourcehut_pin_query(declared: &str, canonical: &str) -> bool {
    let Some((base, query, canonical)) = without_dir(declared, canonical) else {
        return false;
    };
    let pin = match query.split_once('=') {
        Some(("rev", rev)) if revision(rev) => rev,
        Some(("ref", name)) if github_ref(name) => name,
        _ => return false,
    };
    let Some((owner, repo)) = base
        .strip_prefix("sourcehut:")
        .and_then(|s| s.split_once('/'))
    else {
        return false;
    };
    Forge::Sourcehut.valid_owner(owner)
        && !repo.is_empty()
        && !repo.contains('/')
        && canonical
            .strip_prefix(base)
            .and_then(|tail| tail.strip_prefix('/'))
            == Some(pin)
}
