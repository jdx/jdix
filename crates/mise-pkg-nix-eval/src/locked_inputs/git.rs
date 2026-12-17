//! A GitHub Git tree and a github: archive can differ at the same revision.
//! Preserve the fetcher and compare literal URLs, including any .git suffix.
use super::source::component;
use super::{Error, Forge, Location, Source, declarations, fetch, wire};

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
    let (owner, repo) = url
        .strip_prefix("https://github.com/")
        .and_then(|path| path.split_once('/'))
        .ok_or_else(unsupported)?;
    let name = repo.strip_suffix(".git").unwrap_or(repo);
    if !Forge::GithubGit.valid_owner(owner)
        || !component(name)
        || name.len() > 100
        || locked.contains_key("dir")
        || locked.contains_key("allRefs")
    {
        return Err(unsupported());
    }
    if rev.bytes().all(|b| b == b'0') {
        return Err(Error::InvalidSource(id.into()));
    }
    Ok(Source {
        forge: Forge::GithubGit,
        owner: owner.into(),
        repo: repo.into(),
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
                .filter(|s| declarations::github_ref(s))
                .ok_or_else(unsupported)?,
            "shallow" if value.as_bool() == Some(true) => "1",
            _ => return Err(unsupported()),
        };
        result.push_str(&format!("?{key}={text}"));
    }
    Ok(result)
}
