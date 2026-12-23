//! An indirect lock of `nixpkgs`, or of a nixpkgs channel name, can designate
//! an immutable source in the logical Nix store. Validate the identity without
//! opening that path. The lock doesn't show which channel the source came from.
//! Its `narHash` alone fixes the contents, for either kind of name.
use super::release::unstable_channel;
use super::source::{revision, sha256_sri};
use super::{Error, Forge, Source, wire};
use jdix_store::{derivation::FixedHash, identity};

pub(super) fn source(id: &str, node: &wire::Node) -> Result<Source, Error> {
    let unsupported = || Error::UnsupportedSource(id.into());
    let invalid = || Error::InvalidSource(id.into());
    let original = node.original.as_ref().ok_or_else(unsupported)?;
    if !node.flake
        || original.len() != 2
        || original.get("type").and_then(|x| x.as_str()) != Some("indirect")
    {
        return Err(unsupported());
    }
    let name = original
        .get("id")
        .and_then(|x| x.as_str())
        .filter(|name| *name == "nixpkgs" || unstable_channel(name))
        .ok_or_else(unsupported)?;
    let attrs = node.locked.as_ref().ok_or_else(unsupported)?;
    if attrs.keys().any(|k| {
        !matches!(
            k.as_str(),
            "type" | "path" | "rev" | "narHash" | "lastModified"
        )
    }) {
        return Err(unsupported());
    }
    let text = |key| attrs.get(key).and_then(|x| x.as_str()).ok_or_else(invalid);
    let hash = text("narHash")?;
    if !sha256_sri(hash) {
        return Err(invalid());
    }
    let Ok(FixedHash::Nar(bytes)) = FixedHash::parse_sha256(hash, None, Some("recursive")) else {
        return Err(invalid());
    };
    let path = identity::nar("source", bytes, &[]).map_err(|_| invalid())?;
    if text("path")? != path {
        return Err(invalid());
    }
    let rev = if attrs.contains_key("rev") {
        let rev = text("rev")?;
        if !revision(rev) || rev.bytes().all(|b| b == b'0') {
            return Err(invalid());
        }
        rev.to_owned()
    } else {
        String::new()
    };
    let time = attrs
        .get("lastModified")
        .and_then(|x| x.as_u64())
        .filter(|t| i64::try_from(*t).is_ok())
        .ok_or_else(invalid)?;
    Ok(Source {
        forge: Forge::CachedPath,
        host: None,
        owner: name.into(),
        repo: path,
        rev,
        nar_hash: hash.into(),
        dir: None,
        last_modified: Some(time),
        rev_count: None,
        submodules: false,
    })
}
