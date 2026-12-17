//! Recognize Nix's locked unstable-channel archives without following the
//! channel URL or consulting a registry. The full lock and NAR remain required.

use super::source::{revision, sha256_sri};
use super::{Error, Forge, Source, wire};

// A release name ends in the first twelve digits of its full revision.
// Only accept the two channel layouts and exact archive filenames.
fn channel(path: &str, rev: &str) -> Option<&'static str> {
    let (channel, suffix) = if let Some(name) = path.strip_prefix("nixos/unstable/nixos-") {
        ("nixos-unstable", name)
    } else {
        ("nixpkgs-unstable", path.strip_prefix("nixpkgs/nixpkgs-")?)
    };
    let (release, file) = suffix.split_once('/')?;
    let (version, short) = release.rsplit_once('.')?;
    let (series, number) = version.split_once("pre")?;
    let (year, month) = series.split_once('.')?;
    (matches!(file, "nixexprs.tar.xz" | "nixexprs.tar.zst")
        && year.len() == 2
        && year.bytes().all(|b| b.is_ascii_digit())
        && matches!(month, "05" | "11")
        && !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit())
        && short.len() == 12
        && rev.starts_with(short))
    .then_some(channel)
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
    let url = text("url")?;
    if !super::fetch::https_url(url) {
        return Err(unsupported());
    }
    let path = url
        .strip_prefix("https://releases.nixos.org/")
        .ok_or_else(unsupported)?;
    let rev = text("rev")?;
    let nar_hash = text("narHash")?;
    if !revision(rev) || rev.bytes().all(|b| b == b'0') || !sha256_sri(nar_hash) {
        return Err(Error::InvalidSource(id.into()));
    }
    let name = channel(path, rev).ok_or_else(unsupported)?;
    let modified = attrs
        .get("lastModified")
        .and_then(|v| v.as_u64())
        .filter(|time| i64::try_from(*time).is_ok())
        .ok_or_else(unsupported)?;
    Ok(Source {
        forge: Forge::NixosReleases,
        owner: name.into(),
        repo: path.into(),
        rev: rev.into(),
        nar_hash: nar_hash.into(),
        last_modified: Some(modified),
        rev_count: None,
        dir: None,
    })
}

pub(super) fn declaration(
    id: &str,
    source: &Source,
    original: &wire::Attrs,
) -> Result<String, Error> {
    let text = |key| original.get(key).and_then(|v| v.as_str());
    let channel = source.owner.as_str();
    match text("type") {
        Some("tarball") if original.len() == 2 => {
            let (_, file) = source.repo.rsplit_once('/').ok_or(Error::InvalidLock)?;
            let url = format!("https://channels.nixos.org/{channel}/{file}");
            if text("url") != Some(url.as_str()) {
                return Err(Error::InvalidSource(id.into()));
            }
            Ok(url)
        }
        Some("indirect")
            if original.len() == 3
                && text("id") == Some("nixpkgs")
                && text("ref") == Some(channel) =>
        {
            Ok(format!("nixpkgs/{channel}"))
        }
        _ => Err(Error::UnsupportedSource(id.into())),
    }
}
