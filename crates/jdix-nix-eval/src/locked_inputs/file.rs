//! A non-flake GitHub raw JSON input. A short object name in the URL
//! is only a locator. The full SHA-256 pin authenticates the file NAR.
use super::source::{component, github_owner, sha256_sri};
use super::{Error, Forge, Source, wire};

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
    let mut parts = url
        .strip_prefix("https://github.com/")
        .ok_or_else(unsupported)?
        .splitn(5, '/');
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
        || path.len() > 4096
        || !path.ends_with(".json")
        || !path
            .split('/')
            .all(|part| part.len() <= 255 && component(part))
    {
        return Err(unsupported());
    }
    let hash = text("narHash")?;
    if !sha256_sri(hash) {
        return Err(Error::InvalidSource(id.into()));
    }
    Ok(Source {
        forge: Forge::GithubFile,
        owner: owner.into(),
        repo: format!("{repo}/raw/{rev}/{path}"),
        rev: String::new(),
        nar_hash: hash.into(),
        last_modified: None,
        rev_count: None,
        dir: None,
        submodules: false,
    })
}
