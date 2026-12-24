//! A non-flake file input. The URL, with any branch or commit in it, is only a
//! locator. The full SHA-256 pin authenticates the file NAR.
//! The null device is the one local file accepted. It is always empty, so
//! its contents are known without opening it.
use super::fetch::hostname;
use super::source::{commit, component, github_owner, revision, sha256_sri};
use super::{Error, Forge, Source, download, wire};

const GITHUB_PREFIX: &str = "https://github.com/";
const RAW_GITHUB_PREFIX: &str = "https://raw.githubusercontent.com/";
/// The two spellings Nix 2.36 locks unchanged. Match them literally.
const NULL_DEVICE: [&str; 2] = ["file:///dev/null", "file:/dev/null"];
/// The NAR of one empty, non-executable regular file.
const EMPTY_FILE_NAR: &str = "sha256-d6xi4mKdjkX2JFicDIv5niSzpyI0m/Hnm8GGAIU04kY=";

pub(super) fn source(id: &str, node: &wire::Node) -> Result<Source, Error> {
    let unsupported = || Error::UnsupportedSource(id.into());
    let original = node.original.as_ref().ok_or_else(unsupported)?;
    let locked = node.locked.as_ref().ok_or_else(unsupported)?;
    // A declaration may pin the file itself. Nix then records the pin in
    // `original` too. The other attributes are in both, and Nix locks no time of
    // its own.
    let pin = original.get("narHash");
    let named = ["rev", "revCount", "lastModified"]
        .iter()
        .filter(|key| original.contains_key(**key))
        .count();
    if node.flake
        || original.len() != 2 + usize::from(pin.is_some()) + named
        || locked.len() != 3 + named
        || original.iter().any(|(key, value)| {
            key != "narHash" && locked.get(key) != Some(value) && {
                // Beside a type, only the locked query is as Nix writes it.
                let query = |url: &&str| url.contains('?');
                !(key == "url"
                    && value.as_str().filter(query).is_some_and(|value| {
                        let locked = locked.get(key).and_then(|url| url.as_str());
                        locked.is_some_and(|url| download::same_download_url(url, value))
                    }))
            }
        })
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
    if NULL_DEVICE.contains(&url) {
        if named > 0 {
            return Err(unsupported());
        }
        if text("narHash")? != EMPTY_FILE_NAR
            || pin.is_some_and(|hash| !{
                hash.as_str()
                    .is_some_and(|hash| download::same_hash(hash, EMPTY_FILE_NAR))
            })
        {
            return Err(Error::InvalidSource(id.into()));
        }
        return Ok(Source {
            forge: Forge::EmptyFile,
            host: None,
            owner: String::new(),
            repo: url.into(),
            rev: String::new(),
            nar_hash: EMPTY_FILE_NAR.into(),
            last_modified: None,
            rev_count: None,
            dir: None,
            submodules: false,
        });
    }
    let (forge, owner, repo_path) = match github_commit(url) {
        Some((owner, path)) => (Forge::GithubFile, owner, path),
        None => (Forge::File, "", url),
    };
    let hash = text("narHash")?;
    if !sha256_sri(hash)
        || pin.is_some_and(|pin| {
            !pin.as_str()
                .is_some_and(|pin| download::same_hash(pin, hash))
        })
    {
        return Err(Error::InvalidSource(id.into()));
    }
    if !valid_url(url, hash) {
        return Err(unsupported());
    }
    let number = |key| {
        let value = locked.get(key);
        value
            .map(|v| v.as_u64().filter(|n| i64::try_from(*n).is_ok()))
            .map(|n| n.ok_or_else(unsupported))
            .transpose()
    };
    let rev = locked.get("rev").map(|_| text("rev")).transpose()?;
    if rev.is_some_and(|rev| !commit(rev)) {
        return Err(unsupported());
    }
    Ok(Source {
        forge,
        host: None,
        owner: owner.into(),
        repo: repo_path.into(),
        rev: rev.unwrap_or_default().into(),
        nar_hash: hash.into(),
        last_modified: number("lastModified")?,
        rev_count: number("revCount")?,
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
    if matches!(source.forge, Forge::EmptyFile | Forge::File) {
        return if download::same_download_url(url, &source.repo) {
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

/// Whether a declaration is the null device that `original` records, in the
/// `url = …` or the `type = "file"; url = …` form. A URL alone may have a
/// `file+` prefix and its pin as the only parameter. Beside a type, Nix takes
/// the URL as it is, and the pin is an attribute. A pin must be the recorded one.
pub(super) fn null_device_matches(
    kind: Option<&str>,
    url: &str,
    pin: Option<&str>,
    original: &wire::Attrs,
) -> bool {
    if !is_null_device(original) {
        return false;
    }
    let recorded = |key: &str| original.get(key).and_then(|v| v.as_str());
    match (kind, pin) {
        (Some("file"), pin) => recorded("url") == Some(url) && recorded("narHash") == pin,
        (None, None) => {
            let url = url.strip_prefix("file+").unwrap_or(url);
            download::recorded(url).is_some_and(|(url, attrs)| {
                recorded("url") == Some(&url) && download::attributes_match(&attrs, original)
            })
        }
        _ => false,
    }
}

pub(super) fn is_null_device(original: &wire::Attrs) -> bool {
    let text = |key: &str| original.get(key).and_then(|v| v.as_str());
    text("type") == Some("file") && text("url").is_some_and(|url| NULL_DEVICE.contains(&url))
}

pub(super) fn percent_decoded(text: &str) -> Option<String> {
    String::from_utf8(download::decoded(text)?).ok()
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
fn valid_url(url: &str, hash: &str) -> bool {
    let (locator, query) = match url.split_once('?') {
        Some((locator, query)) => (locator, Some(query)),
        None => (url, None),
    };
    url.len() <= 4096
        && locator
            .strip_prefix("https://")
            .and_then(|locator| locator.split_once('/'))
            .is_some_and(|(host, path)| {
                // A server can read `%2F` as a separator.
                let path = download::without_punctuation(path).replace("%2F", "/");
                hostname(host) && valid_path(&path)
            })
        && query.is_none_or(|query| ordered(query) && download::sent_query(query, hash))
}

// Nix locks the names of a query in byte order.
fn ordered(query: &str) -> bool {
    query
        .split('&')
        .map(|option| option.split('=').next())
        .is_sorted()
}

/// An option in the spelling that Nix sends and locks. Values with other escapes than
/// those of punctuation are left out. So are the options that it reads itself instead of sending them,
/// and those that may hold a secret.
pub(super) fn valid_option(name: &str, value: &str) -> bool {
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
    let lower = name.to_ascii_lowercase();
    !name.is_empty()
        && !NIX.contains(&name)
        && !SECRET.iter().any(|secret| lower.contains(secret))
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
        && download::without_punctuation(value)
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~:@/".contains(&b))
}

// The characters Nix locks unchanged. It rewrites the others, such as `+` to `%2B`, so
// they never appear in a lock. The caller has replaced the escapes that are accepted. Dot and empty segments are left out:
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
