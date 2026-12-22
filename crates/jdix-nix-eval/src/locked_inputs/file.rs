//! A non-flake file input. The URL, with any branch or commit in it, is only a
//! locator. The full SHA-256 pin authenticates the file NAR.
use super::fetch::hostname;
use super::source::{component, github_owner, revision, sha256_sri};
use super::{Error, Forge, Source, wire};

const GITHUB_PREFIX: &str = "https://github.com/";
const RAW_GITHUB_PREFIX: &str = "https://raw.githubusercontent.com/";

pub(super) fn source(id: &str, node: &wire::Node) -> Result<Source, Error> {
    let unsupported = || Error::UnsupportedSource(id.into());
    let original = node.original.as_ref().ok_or_else(unsupported)?;
    let locked = node.locked.as_ref().ok_or_else(unsupported)?;
    if node.flake
        || original.len() != 2
        || locked.len() != 3
        || original.get("type") != locked.get("type")
        || original.get("url") != locked.get("url")
    {
        return Err(unsupported());
    }
    let text = |key| {
        locked
            .get(key)
            .and_then(|v| v.as_str())
            .ok_or_else(unsupported)
    };
    let url = text("url")?;
    if !valid_url(url) {
        return Err(unsupported());
    }
    let (forge, owner, repo_path) = match github_commit(url) {
        Some((owner, path)) => (Forge::GithubFile, owner, path),
        None => (Forge::File, "", url),
    };
    let hash = text("narHash")?;
    if !sha256_sri(hash) {
        return Err(Error::InvalidSource(id.into()));
    }
    Ok(Source {
        forge,
        host: None,
        owner: owner.into(),
        repo: repo_path.into(),
        rev: String::new(),
        nar_hash: hash.into(),
        last_modified: None,
        rev_count: None,
        dir: None,
        submodules: false,
    })
}

pub(super) fn declaration(
    id: &str,
    source: &Source,
    original: &wire::Attrs,
) -> Result<String, Error> {
    let url = original
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::InvalidSource(id.into()))?;
    if source.forge == Forge::File {
        return if url == source.repo {
            Ok(url.into())
        } else {
            Err(Error::InvalidSource(id.into()))
        };
    }
    let prefix = if url.starts_with(RAW_GITHUB_PREFIX) {
        RAW_GITHUB_PREFIX
    } else {
        GITHUB_PREFIX
    };
    let expected = format!("{prefix}{}/{}", source.owner, source.repo);
    if url != expected {
        return Err(Error::InvalidSource(id.into()));
    }
    Ok(expected)
}

// The owner and the rest of a GitHub URL that names a commit. Any other one,
// such as one with a branch, is only a location whose contents can change. So
// is one with a query, which the server interprets.
fn github_commit(url: &str) -> Option<(&str, &str)> {
    if url.contains('?') {
        return None;
    }
    let (rest, raw) = match url.strip_prefix(RAW_GITHUB_PREFIX) {
        Some(rest) => (rest, true),
        None => (url.strip_prefix(GITHUB_PREFIX)?, false),
    };
    let (owner, path) = rest.split_once('/')?;
    let (repo, file) = path.split_once('/')?;
    let file = if raw {
        file
    } else {
        file.strip_prefix("raw/")?
    };
    let (rev, _) = file.split_once('/')?;
    let commit = if raw {
        revision(rev)
    } else {
        (7..=40).contains(&rev.len())
            && rev
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    };
    (github_owner(owner)
        && repo.len() <= 100
        && component(repo)
        && commit
        && !rev.bytes().all(|b| b == b'0'))
    .then_some((owner, path))
}

// HTTPS with no port, credentials or fragment.
fn valid_url(url: &str) -> bool {
    let (locator, query) = match url.split_once('?') {
        Some((locator, query)) => (locator, Some(query)),
        None => (url, None),
    };
    url.len() <= 4096
        && locator
            .strip_prefix("https://")
            .and_then(|locator| locator.split_once('/'))
            .is_some_and(|(host, path)| hostname(host) && valid_path(path))
        && query.is_none_or(valid_query)
}

// A query as Nix locks it: every option has a value, and the names are unique
// and in byte order. Values Nix would encode are left out. So are the options
// that it reads itself instead of sending them, and those that may hold a
// secret.
fn valid_query(query: &str) -> bool {
    const NIX: [&str; 8] = [
        "dir",
        "lastModified",
        "name",
        "narHash",
        "rev",
        "revCount",
        "unpack",
        "url",
    ];
    const SECRET: [&str; 7] = [
        "auth",
        "credential",
        "key",
        "password",
        "secret",
        "sig",
        "token",
    ];
    let mut last = "";
    query.split('&').all(|option| {
        let Some((name, value)) = option.split_once('=') else {
            return false;
        };
        let lower = name.to_ascii_lowercase();
        // The empty start also refuses an empty name.
        std::mem::replace(&mut last, name) < name
            && !NIX.contains(&name)
            && !SECRET.iter().any(|secret| lower.contains(secret))
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~:@/".contains(&b))
    })
}

// The characters Nix locks unchanged. It rewrites the others, such as `+` to
// `%2B`, so they never appear in a lock. Dot and empty segments are left out:
// a server or a transport may resolve them to another path.
fn valid_path(path: &str) -> bool {
    path.len() <= 4096
        && path.split('/').all(|part| {
            part.len() <= 255
                && !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~:@".contains(&b))
        })
}
