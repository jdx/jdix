use super::{
    Error, Expr, Fields, Forge, github_archive_ref, github_ref, literal, revision, unsupported,
    value, wire,
};

pub(super) fn direct_matches(
    declaration: &Fields,
    url: &str,
    node: &wire::Node,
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
    if declaration.contains_key("url") {
        if declaration.contains_key("type") {
            return typed_url_matches(declaration, original);
        }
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

// Nix records `type = "file"; url = URL;` as those two attributes, unlike a URL
// alone, whose scheme and extension choose the type. So compare both with the
// original as they are, without a `file+` or `tarball+` prefix.
fn typed_url_matches(declaration: &Fields, original: &wire::Attrs) -> Result<bool, Error> {
    if declaration
        .keys()
        .any(|k| !matches!(k.as_str(), "type" | "url" | "flake" | "inputs"))
        || !matches!(literal(declaration, "type")?, "file" | "tarball")
    {
        return Err(unsupported("unsupported direct input option"));
    }
    for key in ["type", "url"] {
        let recorded = original.get(key).and_then(|v| v.as_str());
        if recorded != Some(literal(declaration, key)?) {
            return Ok(false);
        }
    }
    Ok(original.len() == 2)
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
