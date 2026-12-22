use super::{
    Error, Expr, Fields, Forge, github_archive_ref, github_ref, literal, revision, unsupported,
    value, wire,
};

pub(super) fn direct_matches(
    declaration: &Fields,
    url: &str,
    node: &wire::Node,
    prefix: &[&str],
) -> Result<bool, Error> {
    if declaration.contains_key("follows") {
        return Ok(false);
    }
    let declared_flake = match declaration.get("flake").map(value).transpose()? {
        None => true,
        Some(Expr::Var(v, _)) if v == "true" || v == "false" => v == "true",
        _ => return Err(unsupported("non-boolean input flake flag")),
    };
    if declared_flake != node.flake {
        return Ok(false);
    }
    let original = node.original.as_ref().ok_or(Error::InvalidLock)?;
    if let Some(parent) = &node.parent {
        let declared_here = parent.iter().map(String::as_str).eq(prefix.iter().copied());
        return Ok(declared_here && relative_matches(declaration, node)?);
    }
    if declaration.contains_key("url") {
        if declaration
            .keys()
            .any(|k| !matches!(k.as_str(), "url" | "flake" | "inputs"))
        {
            return Err(unsupported("unsupported direct input option"));
        }
        let declared = literal(declaration, "url")?;
        if original.get("type").and_then(|v| v.as_str()) == Some("file") {
            return Ok(declared == url || declared.strip_prefix("file+") == Some(url));
        }
        if original.get("type").and_then(|v| v.as_str()) == Some("git") {
            return Ok(super::super::git::url_matches(declared, url));
        }
        return Ok(declared == url
            || forge_pin_query(declared, url)
            || sourcehut_pin_query(declared, url));
    }
    forge_fields_match(declaration, original)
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

// direct_urls already validated the original against the resolved source.
// Check the declaration against that original, so a branch cannot silently
// become a revision or acquire an extra directory or fetch option.
fn forge_fields_match(declaration: &Fields, original: &wire::Attrs) -> Result<bool, Error> {
    if !matches!(
        original.get("type").and_then(|v| v.as_str()),
        Some("github" | "gitlab" | "sourcehut")
    ) {
        return Ok(false);
    }
    if original.keys().any(|key| !declaration.contains_key(key)) {
        return Ok(false);
    }
    for (key, binding) in declaration {
        match key.as_str() {
            "flake" | "inputs" => continue,
            "type" | "owner" | "repo" | "dir" | "rev" | "ref" => {}
            _ => return Err(unsupported("unsupported direct input option")),
        }
        let Expr::String(text) = value(binding)? else {
            return Err(unsupported("non-literal forge input field"));
        };
        if original.get(key).and_then(|v| v.as_str()) != Some(text.as_ref()) {
            return Ok(false);
        }
    }
    Ok(true)
}

// Compare the two literal spellings of a GitHub or GitLab pin or ref. The
// canonical URL is derived from matching original and locked fields.
// No query decoding, duplicate options or directory suffixes.
fn forge_pin_query(declared: &str, canonical: &str) -> bool {
    let Some((base, query)) = declared.split_once('?') else {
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

// The one query option that can pin a GitHub or GitLab URL. A URL that a parent
// replaces has no lock record to compare with, but must have the same form.
pub(super) fn pin_option<'a>(forge: &str, query: &'a str) -> Option<&'a str> {
    match query.split_once('=')? {
        ("rev", rev) if revision(rev) => Some(rev),
        ("ref", name) if forge == "github" && github_archive_ref(name, None) => Some(name),
        ("ref", name) if forge == "gitlab" && github_ref(name) => Some(name),
        _ => None,
    }
}

fn sourcehut_pin_query(declared: &str, canonical: &str) -> bool {
    let Some((base, query)) = declared.split_once('?') else {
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
