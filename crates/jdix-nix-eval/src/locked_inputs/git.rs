//! A GitHub Git tree and a github: archive can differ at the same revision.
//! Preserve the fetcher and compare literal URLs, including any .git suffix.
use super::source::{component, subdirectory};
use super::{Error, Forge, Location, Source, fetch, wire};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn source(id: &str, locked: &wire::Attrs) -> Result<Source, Error> {
    let unsupported = || Error::UnsupportedSource(id.into());
    let pin = fetch::parse_git(id, locked)?;
    let Location::Git {
        url,
        rev,
        submodules,
        last_modified,
        rev_count,
        ..
    } = pin.location
    else {
        return Err(unsupported());
    };
    let (forge, owner, repo) = if let Some((owner, repo)) = repository(&url) {
        (Forge::GithubGit, owner.into(), repo.into())
    } else {
        (Forge::Git, String::new(), url)
    };
    if locked.contains_key("allRefs") {
        return Err(unsupported());
    }
    // parse_git has checked every component of a present directory.
    let dir = locked.get("dir").and_then(|v| v.as_str()).map(String::from);
    if rev.bytes().all(|b| b == b'0') {
        return Err(Error::InvalidSource(id.into()));
    }
    Ok(Source {
        forge,
        host: None,
        owner,
        repo,
        rev,
        nar_hash: pin.nar_hash,
        dir,
        last_modified,
        rev_count,
        submodules,
    })
}

pub(super) fn declaration(
    id: &str,
    node: &wire::Node,
    original: &wire::Attrs,
) -> Result<String, Error> {
    let locked = node.locked.as_ref().ok_or(Error::InvalidLock)?;
    let invalid = || Error::InvalidSource(id.into());
    let url = original
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or_else(invalid)?;
    // Git can record the resolved HEAD ref even when no ref was requested.
    // Explicit options must agree with the lock. No ref is resolved here.
    if original
        .iter()
        .any(|(k, v)| k != "url" && locked.get(k) != Some(v))
        || original.get("shallow") != locked.get("shallow")
        || (original.get("submodules") != locked.get("submodules") && !submodules_from_flake(node))
        || original.get("dir") != locked.get("dir")
    {
        return Err(invalid());
    }
    // Compare both records and the declaration in the current spelling, which
    // gives the directory once, as an option. Either record can have the older
    // one.
    let dir = original.get("dir").and_then(|v| v.as_str());
    let url = without_directory(url, dir).ok_or_else(invalid)?;
    let pinned = locked
        .get("url")
        .and_then(|v| v.as_str())
        .and_then(|pinned| without_directory(pinned, dir));
    if pinned != Some(url) {
        return Err(invalid());
    }
    let mut result = format!("git+{url}");
    let mut first = true;
    let unsupported = || Error::UnsupportedSource(id.into());
    for (key, value) in original
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "type" | "url"))
    {
        let text = match key.as_str() {
            "rev" => value.as_str().ok_or_else(invalid)?,
            "ref" => value
                .as_str()
                .filter(|s| valid_ref(s))
                .ok_or_else(unsupported)?,
            "dir" => value
                .as_str()
                .filter(|dir| subdirectory(dir))
                .ok_or_else(invalid)?,
            "shallow" | "submodules" if value.as_bool() == Some(true) => "1",
            _ => return Err(unsupported()),
        };
        result.push(if first { '?' } else { '&' });
        first = false;
        result.push_str(key);
        result.push('=');
        result.push_str(text);
    }
    Ok(result)
}

// Older Nix releases repeat the directory in the locked URL, as in
// `"dir": "sub", "url": "https://example.org/r?dir=sub"`. Nix 2.36 keeps such a
// lock, reads the directory from the attribute and requests the URL without
// this option. A URL that names another directory, or one that the attributes
// lack, has no single meaning, so return None.
pub(super) fn without_directory<'a>(url: &'a str, dir: Option<&str>) -> Option<&'a str> {
    match url.split_once("?dir=") {
        None => Some(url),
        Some((base, named)) => (Some(named) == dir).then_some(base),
    }
}

/// Whether the lock includes submodules that the input's URL does not ask for.
/// Nix locks them so for a flake that sets `inputs.self.submodules = true`,
/// which the caller must check in the fetched flake.
pub(super) fn submodules_from_flake(node: &wire::Node) -> bool {
    let flag = |attrs: &Option<wire::Attrs>| {
        let attrs = attrs.as_ref()?;
        attrs.get("submodules").and_then(|v| v.as_bool())
    };
    let git = |attrs: &wire::Attrs| attrs.get("type").and_then(|v| v.as_str()) == Some("git");
    node.flake
        && node.locked.as_ref().is_some_and(git)
        && flag(&node.locked) == Some(true)
        && node
            .original
            .as_ref()
            .is_some_and(|original| !original.contains_key("submodules"))
}

// Compare a declared git URL against the canonical declaration URL, allowing
// query options in any order while requiring exact option names and values
// without duplicates.
pub(super) fn url_matches(declared: &str, canonical: &str) -> bool {
    if declared == canonical {
        return true;
    }
    let (Some((d_base, d_query)), Some((c_base, c_query))) =
        (declared.split_once('?'), canonical.split_once('?'))
    else {
        return false;
    };
    if d_base != c_base {
        return false;
    }
    fn parse_query(query: &str) -> Option<BTreeMap<&str, &str>> {
        let mut params = BTreeMap::new();
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=')?;
            if params.insert(key, value).is_some() {
                return None;
            }
        }
        Some(params)
    }
    let (Some(d_params), Some(c_params)) = (parse_query(d_query), parse_query(c_query)) else {
        return false;
    };
    d_params == c_params
}

fn repository(url: &str) -> Option<(&str, &str)> {
    let (owner, repo) = url.strip_prefix("https://github.com/")?.split_once('/')?;
    let name = repo.strip_suffix(".git").unwrap_or(repo);
    (Forge::GithubGit.valid_owner(owner) && component(name) && name.len() <= 100)
        .then_some((owner, repo))
}

fn supported_url(url: &str) -> bool {
    (fetch::https_url(url) && !url.contains('?')) || fetch::file_url(url)
}

// A parent follows edge replaces this URL entirely. Check the same literal
// grammar without requiring a lock record for the discarded source.
pub(super) fn replaced_url(url: &str) -> bool {
    let Some((url, query)) = url.split_once('?') else {
        return supported_url(url);
    };
    if !supported_url(url) || query.is_empty() {
        return false;
    }
    let mut seen = BTreeSet::new();
    let mut has_submodules = false;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            return false;
        };
        if !seen.insert(key) {
            return false;
        }
        let ok = match key {
            "shallow" => value == "1",
            "submodules" => {
                has_submodules = true;
                value == "1"
            }
            "ref" => valid_ref(value),
            "dir" => subdirectory(value),
            "rev" => super::source::revision(value) && !value.bytes().all(|b| b == b'0'),
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    !(has_submodules && fetch::file_url(url))
}

// Accept ordinary Git ref names including slashes, while rejecting malformed
// names and URL query/fragment delimiters.
pub(super) fn valid_ref(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "@"
        && !name.starts_with('-')
        && !name.ends_with('.')
        && !name.contains("..")
        && !name.contains("@{")
        && name.bytes().all(|b| {
            b >= 0x20
                && b != 0x7f
                && !b.is_ascii_whitespace()
                && !matches!(
                    b,
                    b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\' | b'#' | b'&'
                )
        })
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

#[cfg(test)]
mod tests {
    use super::{replaced_url, valid_ref};

    #[test]
    fn generic_git_refs_allow_slashes_and_reject_invalid_names() {
        for name in [
            "main",
            "refs/heads/main",
            "release/v1.0",
            "feature/a-b_c",
            "Main",
            "V3",
        ] {
            assert!(valid_ref(name), "{name}");
            assert!(
                replaced_url(&format!("https://example.org/tools/helpers.git?ref={name}")),
                "{name}"
            );
        }
        for name in [
            "",
            "@",
            "-",
            "-main",
            "/main",
            "main/",
            "refs//heads/main",
            "refs/heads/a..b",
            "refs/heads/a b",
            "refs/heads/a\x01b",
            "refs/heads/a\x7fb",
            "refs/heads/a~1",
            "refs/heads/a^1",
            "refs/heads/a:b",
            "refs/heads/a?b",
            "refs/heads/a*b",
            "refs/heads/a[b",
            "refs/heads/a\\b",
            "refs/heads/a@{0}",
            "refs/heads/main.lock",
            "refs/heads/main.lock/sub",
            "refs/heads/main.",
            "refs/.hidden/main",
            "refs/heads/a#frag",
            "refs/heads/a&b",
        ] {
            assert!(!valid_ref(name), "{name:?}");
            assert!(
                !replaced_url(&format!("https://example.org/tools/helpers.git?ref={name}")),
                "{name:?}"
            );
        }
    }
}
