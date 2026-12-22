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
    // Nix keeps a node locked under the other flag, and the lock's flag then
    // decides how the input is evaluated. The declared flag only matters
    // where it selects the source type of a plain URL, below.
    let declared_flake = match declaration.get("flake").map(value).transpose()? {
        None => true,
        Some(Expr::Var(v, _)) if v == "true" || v == "false" => v == "true",
        _ => return Err(unsupported("non-boolean input flake flag")),
    };
    let original = node.original.as_ref().ok_or(Error::InvalidLock)?;
    if declaration.contains_key("url") {
        // GitLab refs are compared as separate fields only. A canonical
        // spelling used for lock validation does not enable a new URL form.
        if original.get("type").and_then(|v| v.as_str()) == Some("gitlab")
            && original.contains_key("ref")
        {
            return Ok(false);
        }
        if declaration
            .keys()
            .any(|k| !matches!(k.as_str(), "url" | "flake" | "inputs"))
        {
            return Err(unsupported("unsupported direct input option"));
        }
        let declared = literal(declaration, "url")?;
        if original.get("type").and_then(|v| v.as_str()) == Some("file") {
            return Ok(declared.strip_prefix("file+") == Some(url)
                || (declared == url && !declared_flake && !names_archive(url)));
        }
        if original.get("type").and_then(|v| v.as_str()) == Some("tarball") {
            return Ok(declared == url && (declared_flake || names_archive(url)));
        }
        if original.get("type").and_then(|v| v.as_str()) == Some("git") {
            return Ok(super::super::git::url_matches(declared, url));
        }
        return Ok(declared == url
            || github_pin_query(declared, url)
            || sourcehut_pin_query(declared, url));
    }
    forge_fields_match(declaration, original)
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

// Compare the two literal spellings of a GitHub revision or named ref. The
// canonical URL is derived from matching original and locked fields.
// No query decoding, duplicate options or directory suffixes.
fn github_pin_query(declared: &str, canonical: &str) -> bool {
    let Some((base, query)) = declared.split_once('?') else {
        return false;
    };
    let pin = match query.split_once('=') {
        Some(("rev", rev)) if revision(rev) => rev,
        Some(("ref", name)) if github_archive_ref(name, None) => name,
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
        && canonical
            .strip_prefix(base)
            .and_then(|tail| tail.strip_prefix('/'))
            == Some(pin)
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

// Nix reads a plain URL as a tarball if its path names an archive. The
// declared flag decides for any other path: a tarball for a flake, else a file.
// A query or fragment is not part of the path. These are all the extensions Nix
// 2.36 knows, in lower case only. It also decodes escapes such as `.tar%2Egz`,
// but no supported original has an escaped extension.
pub(super) fn names_archive(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    [
        ".zip", ".tar", ".tgz", ".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst",
    ]
    .iter()
    .any(|extension| path.ends_with(extension))
}

#[cfg(test)]
mod tests {
    use super::names_archive;

    #[test]
    fn only_the_url_path_names_an_archive() {
        for name in [
            "x.zip",
            "x.tar",
            "x.tgz",
            "x.tar.gz",
            "x.tar.xz",
            "x.tar.bz2",
            "x.tar.zst",
        ] {
            for suffix in ["", "?dir=sub", "?a=b.json", "#part"] {
                let url = format!("https://example.org/{name}{suffix}");
                assert!(names_archive(&url), "{url}");
            }
        }
        for name in [
            "",
            "x",
            "x.json",
            "x.gz",
            "x.txz",
            "x.tbz2",
            "x.tar.lz4",
            "x.TAR.GZ",
            "tar.gz",
            "x.tar.gz/",
            "x.tar.gz/file",
        ] {
            for suffix in ["", "?dir=a.zip", "?a=b.tar.gz", "#part.tar.gz"] {
                let url = format!("https://example.org/{name}{suffix}");
                assert!(!names_archive(&url), "{url}");
            }
        }
    }
}
