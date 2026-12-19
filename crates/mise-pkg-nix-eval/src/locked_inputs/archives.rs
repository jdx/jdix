use super::source::{component, github_owner, nar_hash_sri, revision};
use super::{Error, Forge, Source, wire};

const GH: &str = "https://github.com/";
const HUB: &str = "https://api.flakehub.com/f/pinned/DeterminateSystems/nixpkgs-weekly/";

fn github(path: &str) -> Option<(&str, &str, &str)> {
    let (owner, path) = path.split_once('/')?;
    let (repo, tail) = path.split_once("/archive/")?;
    let rev = tail.strip_suffix(".tar.gz")?;
    (github_owner(owner) && component(repo) && repo.len() <= 100 && revision(rev))
        .then_some((owner, repo, rev))
}

fn hub(path: &str, count: u64, rev: &str) -> bool {
    let Some(key) = path
        .strip_prefix(&format!("0.1.{count}%2Brev-{rev}/"))
        .and_then(|rest| rest.strip_suffix("/source.tar.gz"))
    else {
        return false;
    };
    key.len() == 36
        && key.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit() && !b.is_ascii_uppercase()
            }
        })
}

pub(super) fn source(id: &str, attrs: &wire::Attrs) -> Result<Source, Error> {
    let unsupported = || Error::UnsupportedSource(id.into());
    let invalid = || Error::InvalidSource(id.into());
    let text = |key| {
        attrs
            .get(key)
            .and_then(|x| x.as_str())
            .ok_or_else(unsupported)
    };
    let number = |key| {
        attrs
            .get(key)
            .and_then(|x| x.as_u64())
            .filter(|v| i64::try_from(*v).is_ok())
            .ok_or_else(unsupported)
    };
    let url = text("url")?;
    let (forge, owner, repo, rev, rev_count) = if let Some(path) = url.strip_prefix(GH) {
        let (owner, repo, rev) = github(path).ok_or_else(unsupported)?;
        if attrs.len() != 4 {
            return Err(unsupported());
        }
        (Forge::GithubTarball, owner, repo, rev, None)
    } else if let Some(path) = url.strip_prefix(HUB) {
        let count = number("revCount")?;
        let rev = text("rev")?;
        if attrs.len() != 6 || count == 0 || !revision(rev) || !hub(path, count, rev) {
            return Err(unsupported());
        }
        (
            Forge::FlakeHub,
            "DeterminateSystems",
            path,
            rev,
            Some(count),
        )
    } else {
        return super::release::source(id, attrs);
    };
    let hash = nar_hash_sri(text("narHash")?).ok_or_else(invalid)?;
    if rev.bytes().all(|b| b == b'0') {
        return Err(invalid());
    }
    Ok(Source {
        forge,
        owner: owner.into(),
        repo: repo.into(),
        rev: rev.into(),
        nar_hash: hash,
        last_modified: Some(number("lastModified")?),
        rev_count,
        dir: None,
    })
}

pub(super) fn declaration(
    id: &str,
    source: &Source,
    original: &wire::Attrs,
) -> Result<String, Error> {
    let text = |key| original.get(key).and_then(|x| x.as_str());
    if original.len() == 2 {
        match (source.forge, text("type")) {
            (Forge::GithubTarball, Some("tarball")) => {
                let expected = format!(
                    "{GH}{}/{}/archive/{}.tar.gz",
                    source.owner, source.repo, source.rev
                );
                if text("url") == Some(expected.as_str()) {
                    return Ok(expected);
                }
            }
            (Forge::FlakeHub, Some("indirect")) if text("id") == Some("nixpkgs") => {
                return Ok("nixpkgs".into());
            }
            _ => {}
        }
    }
    Err(Error::InvalidSource(id.into()))
}
