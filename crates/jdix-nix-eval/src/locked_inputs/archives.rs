use super::source::{component, github_owner, revision, sha256_sri};
use super::{Error, Forge, Source, wire};

const GH: &str = "https://github.com/";
const HUB: &str = "https://api.flakehub.com/f/pinned/";
// FlakeHub's own nixpkgs channel, which a bare `nixpkgs` may name.
const WEEKLY: (&str, &str) = ("DeterminateSystems", "nixpkgs-weekly");

// These hosts have release formats of their own, which record what a plain
// archive cannot: the channel, the version and the revision.
const RELEASES: [&str; 5] = [
    "api.flakehub.com",
    "channels.nixos.org",
    "flakehub.com",
    "nixos.org",
    "releases.nixos.org",
];

/// An archive URL that says nothing about its contents. A repository archive
/// on GitHub names a commit or a movable ref, so only release assets count.
/// Nix also unpacks zip and bzip2, but jdix has no decoder for them.
fn plain(url: &str) -> bool {
    let Some(locator) = url.strip_prefix("https://") else {
        return false;
    };
    let Some((host, path)) = locator.split_once('/') else {
        return false;
    };
    // Nix writes these three escapes in upper case and sends them as they
    // are. A server may read `%2F` as a separator, so check the path as if
    // it were one. Any other escape is left in place and refused.
    let decoded = path
        .replace("%2F", "/")
        .replace("%3D", "-")
        .replace("%2B", "-");
    url.len() <= 4096
        && !url.contains('?')
        && super::declarations::archive_locator(&format!("{host}/{decoded}"))
        && !path.ends_with(".zip")
        && !path.ends_with(".tar.bz2")
        && !RELEASES.contains(&host)
        && (host != "github.com" || release_asset(path))
}

/// A server can answer a movable URL with an immutable one for the lock,
/// such as `latest.tar.zst` with `snapshots/HASH.tar.zst`. Nix accepts any
/// URL there. Require one below the declared archive's directory, so that a
/// lock cannot name another project or host. GitHub never sends such a link.
fn immutable_link(declared: &str, locked: &str) -> bool {
    // As in [plain], an escaped slash ends a directory too.
    let end = declared
        .rfind('/')
        .map(|at| at + 1)
        .max(declared.rfind("%2F").map(|at| at + 3));
    plain(declared)
        && !declared.starts_with(GH)
        && end.is_some_and(|end| locked.starts_with(&declared[..end]))
}

fn release_asset(path: &str) -> bool {
    let parts: Vec<_> = path.split('/').collect();
    matches!(parts[..], [owner, repo, "releases", "download", _, _]
        if github_owner(owner) && repo.len() <= 100)
}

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
    let url = text("url")?;
    if plain(url) {
        let hash = text("narHash")?;
        let last_modified = match attrs.get("lastModified") {
            Some(_) => Some(number("lastModified")?),
            None => None,
        };
        // The server may also report the revision it packed. Like the
        // time, it describes the archive and pins nothing.
        let rev = match attrs.get("rev") {
            Some(_) => text("rev")?,
            None => "",
        };
        let rev_count = match attrs.get("revCount") {
            Some(_) if !rev.is_empty() => Some(number("revCount")?),
            _ => None,
        };
        let known = 3
            + usize::from(last_modified.is_some())
            + usize::from(attrs.contains_key("rev"))
            + usize::from(rev_count.is_some());
        if attrs.len() != known || rev_count == Some(0) {
            return Err(unsupported());
        }
        if !sha256_sri(hash)
            || attrs.contains_key("rev") && (!revision(rev) || rev.bytes().all(|b| b == b'0'))
        {
            return Err(invalid());
        }
        return Ok(Source {
            forge: Forge::Tarball,
            host: None,
            owner: String::new(),
            repo: url.into(),
            rev: rev.into(),
            nar_hash: hash.into(),
            last_modified,
            rev_count,
            dir: None,
            submodules: false,
        });
    }
    let (forge, owner, repo, rev, last_modified, rev_count) =
        if let Some(path) = url.strip_prefix(GH) {
            let (owner, repo, rev) = github(path).ok_or_else(unsupported)?;
            let last_modified = match attrs.get("lastModified") {
                Some(_) => Some(number("lastModified")?),
                None => None,
            };
            if attrs.len() != 3 + usize::from(last_modified.is_some()) {
                return Err(unsupported());
            }
            (Forge::GithubTarball, owner, repo, rev, last_modified, None)
        } else if let Some(path) = url.strip_prefix(HUB) {
            let count = number("revCount")?;
            let rev = text("rev")?;
            if attrs.len() != 6 || count == 0 || !revision(rev) {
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
                Some(number("lastModified")?),
                Some(count),
            )
        } else {
            return super::release::source(id, attrs);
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
        dir: None,
        submodules: false,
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
            (Forge::Tarball, Some("tarball")) => {
                if let Some(url) = text("url")
                    && (url == source.repo || immutable_link(url, &source.repo))
                {
                    return Ok(url.into());
                }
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
