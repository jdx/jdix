use super::source::{component, sha256_sri};
use super::{Error, Forge, at_node, wire};
use std::collections::BTreeMap;

/// Where a locked input's archive can be downloaded. This is a claim made by
/// the lock, never proof of contents. Check the result against
/// [FetchPin::nar_hash].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Location {
    /// A full commit on a forge. `host` is `None` for github.com or gitlab.com.
    Forge {
        forge: Forge,
        host: Option<String>,
        /// GitLab subgroup separators stay percent-encoded as in the lock.
        owner: String,
        repo: String,
        rev: String,
    },
    /// An HTTPS tarball URL, exactly as locked.
    Tarball { url: String },
}

/// The download location and expected NAR hash of one locked node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchPin {
    pub location: Location,
    /// Canonical SHA-256 SRI of the entire unpacked archive, including
    /// files outside a selected `dir`.
    pub nar_hash: String,
}

/// List the fetchable pin of every non-root node in a v7 lock, keyed by node
/// label. Unlike [super::resolve], this accepts `github` and `gitlab` nodes on
/// any host and `tarball` nodes with an HTTPS URL. Every other input type,
/// such as `git`, `path`, `indirect` or `mercurial`, fails with
/// [Error::UnsupportedType]. It does not resolve or check edges.
///
/// The same size and label limits apply as for [super::resolve]. Fetcher
/// attributes that could change the unpacked tree are rejected.
///
/// ```
/// use mise_pkg_nix_eval::locked_inputs::{fetch_pins, Location};
/// let lock = r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{"src":"src"}},
///   "src":{"flake":false,"locked":{"type":"tarball","url":"https://example.com/src.tar.gz",
///   "narHash":"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}}}"#;
/// let pins = fetch_pins(lock).unwrap();
/// assert!(matches!(&pins["src"].location, Location::Tarball { url } if url.ends_with(".tar.gz")));
/// ```
pub fn fetch_pins(lock: &str) -> Result<BTreeMap<String, FetchPin>, Error> {
    let raw = wire::parse(lock)?;
    raw.nodes
        .iter()
        .filter(|(id, _)| **id != raw.root)
        .map(|(id, node)| {
            let pin = parse(id, node)?;
            Ok((id.clone(), pin))
        })
        .collect()
}

fn parse(id: &str, node: &wire::Node) -> Result<FetchPin, Error> {
    let invalid = || Error::InvalidSource(id.into());
    let unlocked = || Error::Unlocked(id.into());
    let attrs = node.locked.as_ref().ok_or_else(unlocked)?;
    let text = |key| attrs.get(key).and_then(|v| v.as_str()).ok_or_else(invalid);
    let kind = text("type")?;
    let allowed: &[&str] = match kind {
        "github" | "gitlab" => &["host", "owner", "repo", "rev"],
        "tarball" => &["url", "rev"],
        _ => return Err(at_node(id, Error::UnsupportedType(kind.into()))),
    };
    // Descriptive fields never change the downloaded tree. Anything else,
    // such as submodules or a narrower export, could.
    if attrs.keys().any(|key| {
        !allowed.contains(&key.as_str())
            && !matches!(
                key.as_str(),
                "type" | "narHash" | "dir" | "lastModified" | "revCount"
            )
    }) {
        return Err(Error::UnsupportedSource(id.into()));
    }
    if !attrs.contains_key("narHash") {
        return Err(unlocked());
    }
    let nar_hash = text("narHash")?;
    if !sha256_sri(nar_hash)
        || attrs
            .get("dir")
            .is_some_and(|dir| !dir.as_str().is_some_and(|d| d.split('/').all(component)))
        || ["lastModified", "revCount"]
            .iter()
            .any(|key| attrs.get(*key).is_some_and(|v| !v.is_u64()))
    {
        return Err(invalid());
    }
    let location = if kind == "tarball" {
        let url = text("url")?;
        if !https_url(url) {
            return Err(Error::UnsupportedSource(id.into()));
        }
        if attrs.get("rev").is_some_and(|rev| !rev.is_string()) {
            return Err(invalid());
        }
        Location::Tarball { url: url.into() }
    } else {
        let forge = if kind == "github" {
            Forge::Github
        } else {
            Forge::Gitlab
        };
        if !attrs.contains_key("rev") {
            return Err(unlocked());
        }
        let owner = text("owner")?;
        let repo = text("repo")?;
        let rev = text("rev")?;
        let host = attrs.get("host").map(|_| text("host")).transpose()?;
        let valid_owner = match forge {
            Forge::Github => component(owner),
            Forge::Gitlab => owner
                .split("%2F")
                .flat_map(|s| s.split("%2f"))
                .all(component),
        };
        if !valid_owner
            || !component(repo)
            || rev.len() != 40
            || !rev
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || host.is_some_and(|host| !hostname(host))
        {
            return Err(invalid());
        }
        let default = match forge {
            Forge::Github => "github.com",
            Forge::Gitlab => "gitlab.com",
        };
        Location::Forge {
            forge,
            host: host.filter(|host| *host != default).map(String::from),
            owner: owner.into(),
            repo: repo.into(),
            rev: rev.into(),
        }
    };
    Ok(FetchPin {
        location,
        nar_hash: nar_hash.into(),
    })
}

pub(super) fn hostname(host: &str) -> bool {
    host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

// Require an explicit HTTPS authority without credentials. The caller's
// transport remains responsible for redirects and certificate checks.
fn https_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    url.len() <= 4096
        && !authority.is_empty()
        && !authority.contains('@')
        && !url.contains('#')
        && url.bytes().all(|b| b.is_ascii_graphic())
}
