//! A non-flake GitHub raw JSON input. A short object name in the URL
//! is only a locator. The full SHA-256 pin authenticates the file NAR.
//! The null device is the one local file accepted. It is always empty, so
//! its contents are known without opening it.
use super::source::{component, github_owner, revision, sha256_sri};
use super::{Error, Forge, Source, wire};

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
    // `original` too.
    let pin = original.get("narHash");
    if node.flake
        || original.len() != 2 + usize::from(pin.is_some())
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
    if NULL_DEVICE.contains(&url) {
        if text("narHash")? != EMPTY_FILE_NAR
            || pin.is_some_and(|hash| hash.as_str() != Some(EMPTY_FILE_NAR))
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
    if pin.is_some() {
        return Err(unsupported());
    }
    let (owner, repo_path) = if let Some(rest) = url.strip_prefix(GITHUB_PREFIX) {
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
            || !valid_json_path(path)
        {
            return Err(unsupported());
        }
        (owner, format!("{repo}/raw/{rev}/{path}"))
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
            || !valid_json_path(path)
        {
            return Err(unsupported());
        }
        (owner, format!("{repo}/{rev}/{path}"))
    } else {
        return Err(unsupported());
    };
    let hash = text("narHash")?;
    if !sha256_sri(hash) {
        return Err(Error::InvalidSource(id.into()));
    }
    Ok(Source {
        forge: Forge::GithubFile,
        host: None,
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
    if source.forge == Forge::EmptyFile {
        // source() accepts only the two literal spellings.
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
    let (base, pin) = match (kind, pin) {
        (Some("file"), pin) => (url, pin.map(str::to_owned)),
        (None, None) => {
            let url = url.strip_prefix("file+").unwrap_or(url);
            match url.split_once('?') {
                None => (url, None),
                Some((base, query)) => {
                    match query.strip_prefix("narHash=").and_then(percent_decoded) {
                        Some(hash) => (base, Some(hash)),
                        None => return false,
                    }
                }
            }
        }
        _ => return false,
    };
    let recorded = |key: &str| original.get(key).and_then(|v| v.as_str());
    is_null_device(original)
        && recorded("url") == Some(base)
        && recorded("narHash") == pin.as_deref()
}

pub(super) fn is_null_device(original: &wire::Attrs) -> bool {
    let text = |key: &str| original.get(key).and_then(|v| v.as_str());
    text("type") == Some("file") && text("url").is_some_and(|url| NULL_DEVICE.contains(&url))
}

fn percent_decoded(text: &str) -> Option<String> {
    let mut parts = text.split('%');
    let mut out = parts.next()?.to_owned();
    for part in parts {
        let byte = u8::from_str_radix(part.get(..2)?, 16).ok()?;
        out.push(char::from(byte));
        out.push_str(&part[2..]);
    }
    Some(out)
}

fn valid_json_path(path: &str) -> bool {
    path.len() <= 4096
        && path.ends_with(".json")
        && path
            .split('/')
            .all(|part| part.len() <= 255 && component(part))
}
