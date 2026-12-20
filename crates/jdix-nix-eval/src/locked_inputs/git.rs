//! A GitHub Git tree and a github: archive can differ at the same revision.
//! Preserve the fetcher and compare literal URLs, including any .git suffix.
use super::source::component;
use super::{Error, Forge, Location, Source, fetch, wire};

pub(super) fn source(id: &str, locked: &wire::Attrs) -> Result<Source, Error> {
    let unsupported = || Error::UnsupportedSource(id.into());
    let pin = fetch::parse_git(id, locked)?;
    let Location::Git {
        url,
        rev,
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
    if locked.contains_key("dir") || locked.contains_key("allRefs") {
        return Err(unsupported());
    }
    if rev.bytes().all(|b| b == b'0') {
        return Err(Error::InvalidSource(id.into()));
    }
    Ok(Source {
        forge,
        owner,
        repo,
        rev,
        nar_hash: pin.nar_hash,
        dir: None,
        last_modified,
        rev_count,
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
    if original.iter().any(|(k, v)| locked.get(k) != Some(v))
        || original.get("shallow") != locked.get("shallow")
    {
        return Err(invalid());
    }
    let mut result = format!("git+{url}");
    let mut options = original
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "type" | "url"));
    let unsupported = || Error::UnsupportedSource(id.into());
    if let Some((key, value)) = options.next() {
        if options.next().is_some() {
            return Err(unsupported());
        }
        let text = match key.as_str() {
            "rev" => value.as_str().ok_or_else(invalid)?,
            "ref" => value
                .as_str()
                .filter(|s| valid_ref(s))
                .ok_or_else(unsupported)?,
            "shallow" if value.as_bool() == Some(true) => "1",
            _ => return Err(unsupported()),
        };
        result.push_str(&format!("?{key}={text}"));
    }
    Ok(result)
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
    supported_url(url)
        && match query.split_once('=') {
            Some(("shallow", "1")) => true,
            Some(("ref", name)) => valid_ref(name),
            Some(("rev", rev)) => super::source::revision(rev) && !rev.bytes().all(|b| b == b'0'),
            _ => false,
        }
}

// Accept ordinary Git ref names including slashes, while rejecting malformed
// names and URL query/fragment delimiters.
fn valid_ref(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "@"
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
        for name in ["main", "refs/heads/main", "release/v1.0", "feature/a-b_c"] {
            assert!(valid_ref(name), "{name}");
            assert!(
                replaced_url(&format!("https://example.org/tools/helpers.git?ref={name}")),
                "{name}"
            );
        }
        for name in [
            "",
            "@",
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
