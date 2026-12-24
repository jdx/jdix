use super::source::{component, github_owner, revision, sha256_sri, subdirectory};
use super::{Error, Forge, Source, download, fetch, file, wire};

const GH: &str = "https://github.com/";
const HUB: &str = "https://api.flakehub.com/f/pinned/";
// FlakeHub's own nixpkgs channel, which a bare `nixpkgs` may name.
const WEEKLY: (&str, &str) = ("DeterminateSystems", "nixpkgs-weekly");
const RELEASES: &str = "https://releases.nixos.org/";
// Hosts whose archives have their own, stricter rules.
const OWN_RULES: [&str; 6] = [
    "github.com",
    "flakehub.com",
    "api.flakehub.com",
    "releases.nixos.org",
    "channels.nixos.org",
    "nixos.org",
];

fn github(path: &str) -> Option<(&str, &str, &str)> {
    let (owner, path) = path.split_once('/')?;
    let (repo, tail) = path.split_once("/archive/")?;
    let rev = tail.strip_suffix(".tar.gz")?;
    (github_owner(owner) && component(repo) && repo.len() <= 100 && revision(rev))
        .then_some((owner, repo, rev))
}

/// A pinned FlakeHub release, `ORG/PROJECT/VERSION/UUID/source.tar.gz`,
/// optionally with the `?rev=REV&revCount=N` query Nix adds to some
/// locks. Return the organization and project.
fn hub<'a>(path: &'a str, count: u64, rev: &str) -> Option<(&'a str, &'a str)> {
    let (path, query) = match path.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (path, None),
    };
    if query.is_some_and(|query| query != format!("rev={rev}&revCount={count}")) {
        return None;
    }
    let mut parts = path.split('/');
    let (org, project, version, key) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    if parts.next()? != "source.tar.gz" || parts.next().is_some() {
        return None;
    }
    // Versions are SemVer with an encoded `+`: dot-separated nonempty
    // identifiers led by a numeric major, so no segment is `.` or `..`.
    // A `+rev-` build names the locked commit.
    let (release, build) = match version.split_once("%2B") {
        Some((release, build)) => (release, Some(build)),
        None => (version, None),
    };
    let semver = |part: &str| {
        part.len() <= 128
            && part.starts_with(|c: char| c.is_ascii_digit())
            && part.split('.').all(|identifier| {
                !identifier.is_empty()
                    && identifier
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
    };
    let valid = github_owner(org)
        && component(project)
        && project.len() <= 100
        && semver(release)
        && build.is_none_or(|build| build.strip_prefix("rev-") == Some(rev))
        && key.len() == 36
        && key.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit() && !b.is_ascii_uppercase()
            }
        });
    valid.then_some((org, project))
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
    // Some locks omit it, and Nix then leaves it out of the input's metadata.
    let modified = || {
        let present = attrs.contains_key("lastModified");
        present.then(|| number("lastModified")).transpose()
    };
    let url = text("url")?;
    let (forge, owner, repo, rev, last_modified, rev_count) =
        if let Some((owner, repo, rev)) = url.strip_prefix(GH).and_then(github) {
            let last_modified = modified()?;
            let fields = 3 + usize::from(last_modified.is_some());
            if attrs.len() != fields + usize::from(attrs.contains_key("dir")) {
                return Err(unsupported());
            }
            (Forge::GithubTarball, owner, repo, rev, last_modified, None)
        } else if let Some(path) = url.strip_prefix(HUB) {
            let count = number("revCount")?;
            let rev = text("rev")?;
            let last_modified = modified()?;
            let fields = 5 + usize::from(last_modified.is_some());
            if attrs.len() != fields || count == 0 || !revision(rev) {
                return Err(unsupported());
            }
            let (org, project) = hub(path, count, rev).ok_or_else(unsupported)?;
            // The key omits Nix's query. rev and rev_count record it.
            let release = &path[org.len() + 1..path.find('?').unwrap_or(path.len())];
            // The weekly nixpkgs builds name their revision and count.
            if (org, project) == WEEKLY
                && !release.starts_with(&format!("{project}/0.1.{count}%2Brev-{rev}/"))
            {
                return Err(unsupported());
            }
            (
                Forge::FlakeHub,
                org,
                release,
                rev,
                last_modified,
                Some(count),
            )
        } else if url.starts_with(RELEASES) {
            return super::release::source(id, attrs);
        } else {
            return linked(id, attrs);
        };
    let hash = text("narHash")?;
    if !sha256_sri(hash) || rev.bytes().all(|b| b == b'0') {
        return Err(invalid());
    }
    Ok(Source {
        forge,
        host: None,
        owner: owner.into(),
        repo: repo.into(),
        rev: rev.into(),
        nar_hash: hash.into(),
        last_modified,
        rev_count,
        dir: directory(id, attrs)?,
        submodules: false,
    })
}

/// The directory of the flake below the archive. Only a declaration names one.
fn directory(id: &str, attrs: &wire::Attrs) -> Result<Option<String>, Error> {
    let Some(dir) = attrs.get("dir") else {
        return Ok(None);
    };
    match dir.as_str() {
        Some(dir) if subdirectory(dir) => Ok(Some(dir.into())),
        _ => Err(Error::UnsupportedSource(id.into())),
    }
}

/// A plain HTTPS archive URL on a host without rules of its own. Nix records
/// such a path as it is declared, but re-encodes other characters.
fn plain_archive(url: &str) -> bool {
    // Nix writes these escapes in upper case, as in a Base64 hash, and sends them
    // unchanged. A server can read `%2F` as a separator, so check the path as if it
    // were one. Any other escape stays and is refused. The host is taken from the URL
    // as it is.
    let decoded = |url: &str| {
        let (host, path) = url.strip_prefix("https://")?.split_once('/')?;
        let path = download::without_punctuation(path)
            .replace("%2F", "/")
            .replace(['~', ':', '@'], "x");
        Some(format!("https://{host}/{path}"))
    };
    !OWN_RULES.iter().any(|host| on_host(url, host))
        && decoded(url).is_some_and(|url| plain_https(&url))
}

/// An archive whose lock repeats its declared URL. GitHub offers no immutable
/// link, so its other archives, such as those of a tag, are locked this way.
fn static_archive(url: &str) -> bool {
    plain_archive(url) || url.starts_with(GH) && plain_https(url)
}

fn on_host(url: &str, host: &str) -> bool {
    url.strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        == Some(host)
}

fn plain_https(url: &str) -> bool {
    let Some((host, path)) = url
        .strip_prefix("https://")
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    fetch::https_url(url)
        && fetch::hostname(host)
        && path
            .split('/')
            .all(|part| component(part) || part.strip_prefix('~').is_some_and(component))
}

/// The immutable link that a server gave for a movable archive, from Nix's
/// Lockable HTTP Tarball Protocol, or the declared URL itself when the server
/// gave none. The server chooses the link, so its host and path need not
/// resemble the declared URL. Only `narHash` pins the contents: `rev` and
/// `revCount` are the server's claims, which Nix does not check.
fn linked(id: &str, attrs: &wire::Attrs) -> Result<Source, Error> {
    let unsupported = || Error::UnsupportedSource(id.into());
    let invalid = || Error::InvalidSource(id.into());
    if attrs.keys().any(|key| {
        !matches!(
            key.as_str(),
            "type" | "url" | "narHash" | "lastModified" | "rev" | "revCount" | "dir"
        )
    }) {
        return Err(unsupported());
    }
    let text = |key| attrs.get(key).and_then(|v| v.as_str()).ok_or_else(invalid);
    let number = |key| {
        attrs
            .get(key)
            .map(|v| {
                v.as_u64()
                    .filter(|n| i64::try_from(*n).is_ok())
                    .ok_or_else(invalid)
            })
            .transpose()
    };
    let url = text("url")?;
    let (address, query) = match url.split_once('?') {
        Some((address, query)) => (address, Some(query)),
        None => (url, None),
    };
    if !static_archive(address) || !fetch::https_url(url) {
        return Err(unsupported());
    }
    // GitHub names no revision for these, so a lock that claims one is not
    // Nix's. An archive of a full commit has its own rule in `source`.
    if url.starts_with(GH)
        && (query.is_some() || attrs.contains_key("rev") || attrs.contains_key("revCount"))
    {
        return Err(unsupported());
    }
    if !attrs.contains_key("narHash") {
        return Err(Error::Unlocked(id.into()));
    }
    let hash = text("narHash")?;
    let rev = attrs.get("rev").map(|_| text("rev")).transpose()?;
    if !sha256_sri(hash) || rev.is_some_and(|r| !revision(r) || r.bytes().all(|b| b == b'0')) {
        return Err(invalid());
    }
    let last_modified = number("lastModified")?;
    let rev_count = number("revCount")?;
    // Nix records the link without its query, but locks in use keep it. Nix
    // 2.36 evaluates them when the store has the tree or the server repeats no
    // link, and otherwise asks for the lock to be rewritten. Here the query can
    // only repeat the lock's own attributes, each at most once. Without a link,
    // the query is the declared one, which `declaration` checks.
    if let Some(query) = query
        && !download::sent_query(query, hash)
    {
        let mut seen = Vec::new();
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=').ok_or_else(unsupported)?;
            let repeats = match key {
                "rev" => rev == Some(value),
                "revCount" => rev_count.is_some_and(|n| n.to_string() == value),
                "lastModified" => last_modified.is_some_and(|n| n.to_string() == value),
                "narHash" => file::percent_decoded(value)
                    .is_some_and(|value| download::same_hash(&value, hash)),
                _ => false,
            };
            if !repeats || seen.contains(&key) {
                return Err(unsupported());
            }
            seen.push(key);
        }
    }
    Ok(Source {
        forge: Forge::Tarball,
        host: None,
        owner: String::new(),
        repo: url.into(),
        rev: rev.unwrap_or_default().into(),
        nar_hash: hash.into(),
        last_modified,
        rev_count,
        dir: directory(id, attrs)?,
        submodules: false,
    })
}

pub(super) fn declaration(
    id: &str,
    source: &Source,
    original: &wire::Attrs,
) -> Result<String, Error> {
    let text = |key| original.get(key).and_then(|x| x.as_str());
    let archive = text("type") == Some("tarball");
    if archive {
        download::check_attributes(id, source, original)?;
    }
    if archive || original.len() == 2 {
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
            // Without a link, the lock repeats the declared URL exactly, and
            // only `narHash` pins the contents. Any other locked URL is a link.
            (Forge::Tarball, Some("tarball")) => {
                let (locked, query) = match source.repo.split_once('?') {
                    Some((locked, query)) => (locked, Some(query)),
                    None => (&*source.repo, None),
                };
                if let Some(url) = text("url")
                    && if download::same_download_url(url, &source.repo) {
                        static_archive(locked)
                            && query.is_none_or(|q| download::sent_query(q, &source.nar_hash))
                    } else {
                        // Of the parameters, a link has only the lock's own.
                        let own = |option: &str| {
                            let name = option.split('=').next().unwrap_or_default();
                            download::PINS.contains(&name)
                        };
                        url != locked
                            && plain_archive(url)
                            && plain_archive(locked)
                            && query.is_none_or(|q| q.split('&').all(own))
                    }
                {
                    return Ok(url.into());
                }
                return Err(Error::UnsupportedSource(id.into()));
            }
            (Forge::FlakeHub, Some("indirect"))
                if text("id") == Some("nixpkgs")
                    && source.repo.starts_with(&format!("{}/", WEEKLY.1))
                    && source.owner == WEEKLY.0 =>
            {
                return Ok("nixpkgs".into());
            }
            // The declared version range resolved to the locked release.
            // Only the lock pins it, as in Nix.
            (Forge::FlakeHub, Some("tarball")) => {
                let (project, _) = source.repo.split_once('/').ok_or(Error::InvalidLock)?;
                let prefix = format!("https://flakehub.com/f/{}/{project}/", source.owner);
                if let Some(url) = text("url")
                    && url.strip_prefix(&prefix).is_some_and(version_range)
                {
                    return Ok(url.into());
                }
            }
            _ => {}
        }
    }
    Err(Error::InvalidSource(id.into()))
}

/// A FlakeHub release URL without its scheme,
/// `flakehub.com/f/ORG/PROJECT/RANGE`.
pub(super) fn flakehub_range(locator: &str) -> bool {
    let Some(path) = locator.strip_prefix("flakehub.com/f/") else {
        return false;
    };
    let mut parts = path.splitn(3, '/');
    let (Some(org), Some(project), Some(range)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    github_owner(org) && component(project) && project.len() <= 100 && version_range(range)
}

/// Whether two FlakeHub release URLs spell the same declaration. Nix compares
/// decoded URLs, so `*` and `%2A` are one range. The rest of the URL must be equal.
pub(super) fn same_range(declared: &str, original: &str) -> bool {
    let split = |url: &str| {
        let locator = url.strip_prefix("https://")?;
        if !flakehub_range(locator) {
            return None;
        }
        let (project, range) = locator.rsplit_once('/')?;
        Some((project.to_owned(), decoded_range(range)?))
    };
    split(declared).is_some_and(|declared| Some(declared) == split(original))
}

// A FlakeHub version requirement such as `0`, `0.1`, `*`, `=2.36.0`,
// `~0.2305`, `^1` or `1.tar.gz`.
fn version_range(range: &str) -> bool {
    decoded_range(range).is_some_and(|decoded| {
        let decoded = decoded.strip_suffix(".tar.gz").unwrap_or(&decoded);
        !decoded.is_empty()
            && decoded.len() <= 64
            && decoded
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".*-+=~^%".contains(&b))
    })
}

// Decode the operators of a version range. Nix does not read a literal `^`
// as an encoded one, so `%5E` stays encoded. No other escape is accepted:
// an encoded separator or dot must not pass as part of a range.
fn decoded_range(range: &str) -> Option<String> {
    let mut parts = range.split('%');
    let mut decoded = parts.next()?.to_owned();
    for part in parts {
        let (code, rest) = part.split_at_checked(2)?;
        decoded.push_str(match code.to_ascii_uppercase().as_str() {
            "2A" => "*",
            "2B" => "+",
            "3D" => "=",
            "5E" => "%5E",
            "7E" => "~",
            _ => return None,
        });
        decoded.push_str(rest);
    }
    Some(decoded)
}
