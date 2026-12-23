//! Recognize Nix's locked channel archives without following the
//! channel URL or consulting a registry. The full lock and NAR remain required.

use super::source::{revision, sha256_sri};
use super::{Error, Forge, Source, wire};

/// Return the exact relative archive key of an official NixOS stable,
/// NixOS unstable, nixpkgs unstable or Darwin release URL. Moving channel URLs,
/// queries, fragments, encoded paths and other origins are rejected.
///
/// This checks syntax only. Use a fixed HTTPS origin with no redirects,
/// authenticate the lock independently and verify the unpacked NAR.
///
/// A lock can also record a release URL with a query that repeats its own
/// `lastModified` and `rev`. Only the whole lock can show that they agree, so
/// take that key from [resolve](super::resolve): it is the `repo` of a source
/// whose `forge` is [Forge::NixosReleases].
pub fn nixos_release_path(url: &str) -> Option<&str> {
    release(url).map(|release| release.path)
}

struct Release<'a> {
    path: &'a str,
    channel: String,
    short_rev: &'a str,
}

fn release(url: &str) -> Option<Release<'_>> {
    let path = url.strip_prefix("https://releases.nixos.org/")?;
    if !super::fetch::https_url(url) {
        return None;
    }
    let (name, file) = path.rsplit_once('/')?;
    let (stem, short_rev) = name.rsplit_once('.')?;
    // Unstable channels use YY.MMpreBUILD. Stable NixOS releases repeat
    // the series in the directory and in the archive name before .BUILD
    // or betaBUILD. Only the directory says that a channel is a small one.
    let (channel, (series, build)) = if let Some(v) = stem.strip_prefix("nixos/unstable/nixos-") {
        ("nixos-unstable".to_owned(), v.split_once("pre")?)
    } else if let Some(v) = stem.strip_prefix("nixos/unstable-small/nixos-") {
        ("nixos-unstable-small".to_owned(), v.split_once("pre")?)
    } else if let Some(v) = stem.strip_prefix("nixpkgs/nixpkgs-") {
        ("nixpkgs-unstable".to_owned(), v.split_once("pre")?)
    } else if let Some(v) = stem.strip_prefix("nixpkgs/") {
        // The Darwin channel of a stable series, which uses preBUILD too.
        let (dir, release) = v.split_once('/')?;
        let release = release.strip_prefix("nixpkgs-darwin-")?;
        let (series, build) = release.split_once("pre")?;
        if dir.strip_suffix("-darwin")? != series {
            return None;
        }
        (format!("nixpkgs-{dir}"), (series, build))
    } else {
        let (dir, release) = stem.strip_prefix("nixos/")?.split_once('/')?;
        let series = dir.strip_suffix("-small").unwrap_or(dir);
        let (name, build) = release
            .rsplit_once("beta")
            .or_else(|| release.rsplit_once('.'))?;
        if name.strip_prefix("nixos-")? != series {
            return None;
        }
        (format!("nixos-{dir}"), (series, build))
    };
    let (year, month) = series.split_once('.')?;
    (matches!(file, "nixexprs.tar.xz" | "nixexprs.tar.zst")
        && year.len() == 2
        && year.bytes().all(|b| b.is_ascii_digit())
        && matches!(month, "03" | "04" | "05" | "09" | "10" | "11" | "12")
        && !build.is_empty()
        && build.bytes().all(|b| b.is_ascii_digit())
        && (11..=12).contains(&short_rev.len())
        && short_rev
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
    .then_some(Release {
        path,
        channel,
        short_rev,
    })
}

pub(super) fn source(id: &str, attrs: &wire::Attrs) -> Result<Source, Error> {
    let unsupported = || Error::UnsupportedSource(id.into());
    if attrs.keys().any(|k| {
        !matches!(
            k.as_str(),
            "type" | "url" | "narHash" | "lastModified" | "rev"
        )
    }) {
        return Err(unsupported());
    }
    let text = |key| {
        attrs
            .get(key)
            .and_then(|v| v.as_str())
            .ok_or_else(unsupported)
    };
    // Some Nix versions keep the query of the channel's immutable link.
    let url = text("url")?;
    let (url, query) = match url.split_once('?') {
        Some((url, query)) => (url, Some(query)),
        None => (url, None),
    };
    let release = release(url).ok_or_else(unsupported)?;
    let nar_hash = text("narHash")?;
    if !sha256_sri(nar_hash) {
        return Err(Error::InvalidSource(id.into()));
    }
    let rev = match attrs.get("rev") {
        Some(value) => {
            let rev = value.as_str().ok_or_else(unsupported)?;
            if !revision(rev) || rev.bytes().all(|b| b == b'0') {
                return Err(Error::InvalidSource(id.into()));
            }
            if !rev.starts_with(release.short_rev) {
                return Err(unsupported());
            }
            rev
        }
        None => "",
    };
    let modified = attrs
        .get("lastModified")
        .and_then(|v| v.as_u64())
        .filter(|time| i64::try_from(*time).is_ok())
        .ok_or_else(unsupported)?;
    // It can only repeat the lock's own attributes, and the whole URL has
    // to be one that can be fetched.
    if query.is_some_and(|q| {
        rev.is_empty()
            || q != format!("lastModified={modified}&rev={rev}")
            || url.len() + 1 + q.len() > 4096
    }) {
        return Err(unsupported());
    }
    Ok(Source {
        forge: Forge::NixosReleases,
        host: None,
        owner: release.channel,
        repo: release.path.into(),
        rev: rev.into(),
        nar_hash: nar_hash.into(),
        last_modified: Some(modified),
        rev_count: None,
        dir: None,
        submodules: false,
    })
}

/// The channels whose names can also be registry IDs.
pub(super) fn unstable_channel(name: &str) -> bool {
    matches!(
        name,
        "nixpkgs-unstable" | "nixos-unstable" | "nixos-unstable-small"
    )
}

pub(super) fn declaration(
    id: &str,
    source: &Source,
    original: &wire::Attrs,
) -> Result<String, Error> {
    let text = |key| original.get(key).and_then(|v| v.as_str());
    let channel = source.owner.as_str();
    match text("type") {
        Some("tarball") => {
            super::download::check_attributes(id, source, original)?;
            let exact = format!("https://releases.nixos.org/{}", source.repo);
            if text("url") == Some(exact.as_str()) {
                return Ok(exact);
            }
            let (_, file) = source.repo.rsplit_once('/').ok_or(Error::InvalidLock)?;
            // nixos.org/channels redirects to the same channel.
            ["https://channels.nixos.org", "https://nixos.org/channels"]
                .into_iter()
                .map(|origin| format!("{origin}/{channel}/{file}"))
                .find(|url| text("url") == Some(url.as_str()))
                .ok_or_else(|| Error::InvalidSource(id.into()))
        }
        Some("indirect")
            if original.len() == 2
                && text("id") == Some("nixpkgs")
                && channel == "nixpkgs-unstable" =>
        {
            Ok("nixpkgs".into())
        }
        Some("indirect")
            if original.len() == 3
                && text("id") == Some("nixpkgs")
                && text("ref") == Some(channel) =>
        {
            Ok(format!("nixpkgs/{channel}"))
        }
        // A registry entry named after its channel. The public registry has
        // none, so a user registry decided what the name meant. The locked URL
        // shows that it was this channel. An ID has no dots, so it cannot be
        // the name of a stable channel.
        Some("indirect")
            if original.len() == 2 && text("id") == Some(channel) && unstable_channel(channel) =>
        {
            Ok(channel.into())
        }
        _ => Err(Error::UnsupportedSource(id.into())),
    }
}
