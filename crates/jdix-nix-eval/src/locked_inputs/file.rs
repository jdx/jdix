//! A non-flake file input. The URL, with any short object name in it, is only
//! a locator. The full SHA-256 pin authenticates the file NAR.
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
    let (forge, owner, repo_path) = if let Some(rest) = url.strip_prefix(GITHUB_PREFIX) {
        let mut parts = rest.splitn(5, '/');
        let owner = parts.next().ok_or_else(unsupported)?;
        let repo = parts.next().ok_or_else(unsupported)?;
        let raw = parts.next().ok_or_else(unsupported)?;
        let rev = parts.next().ok_or_else(unsupported)?;
        let path = parts.next().ok_or_else(unsupported)?;
        if !github_owner(owner)
            || repo.len() > 100
            || !component(repo)
            || raw != "raw"
            || !(7..=40).contains(&rev.len())
            || !rev
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || rev.bytes().all(|b| b == b'0')
            || !valid_path(path)
        {
            return Err(unsupported());
        }
        (Forge::GithubFile, owner, format!("{repo}/raw/{rev}/{path}"))
    } else if let Some(rest) = url.strip_prefix(RAW_GITHUB_PREFIX) {
        let mut parts = rest.splitn(4, '/');
        let owner = parts.next().ok_or_else(unsupported)?;
        let repo = parts.next().ok_or_else(unsupported)?;
        let rev = parts.next().ok_or_else(unsupported)?;
        let path = parts.next().ok_or_else(unsupported)?;
        if !github_owner(owner)
            || repo.len() > 100
            || !component(repo)
            || !revision(rev)
            || rev.bytes().all(|b| b == b'0')
            || !valid_path(path)
        {
            return Err(unsupported());
        }
        (Forge::GithubFile, owner, format!("{repo}/{rev}/{path}"))
    } else if plain(url) {
        (Forge::File, "", url.into())
    } else {
        return Err(unsupported());
    };
    let hash = text("narHash")?;
    if !sha256_sri(hash) {
        return Err(Error::InvalidSource(id.into()));
    }
    Ok(Source {
        forge,
        owner: owner.into(),
        repo: repo_path,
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

// Any other host, with no port, credentials, query or fragment. Nix reads some
// query options itself, such as `narHash`, instead of sending them.
fn plain(url: &str) -> bool {
    url.len() <= 4096
        && url
            .strip_prefix("https://")
            .and_then(|locator| locator.split_once('/'))
            .is_some_and(|(host, path)| {
                hostname(host)
                    && host != "github.com"
                    && host != "raw.githubusercontent.com"
                    && valid_path(path)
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
