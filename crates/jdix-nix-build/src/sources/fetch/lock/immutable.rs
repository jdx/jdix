//! The immutable link that a server gives for a movable archive, from Nix's
//! Lockable HTTP Tarball Protocol. The published protocol names the header and
//! its attributes. The rest follows black-box runs of Nix 2.36.1: the last link
//! on the way to the archive counts, and the lock has its URL without the
//! attributes.

use super::super::notice::printable_text;
use super::reference::{Attrs, Parameter, decode, parameters};
use super::{link, optional, same_nar_hash};
use crate::BuildError;
use jdix_core::redact;
use jdix_nix_eval::locked_inputs::{canonical_download_url, reconcile};
use jdix_store::source::canonical_nar_hash;
use serde_json::{Value, json};

/// Replace the declared URL and the archive's time in `locked` with what the
/// server's link says, and return a warning if it sent one that cannot be used.
///
/// `links` holds the `Link` headers, one per line, in the order they came. A link is only used
/// if evaluation accepts the resulting entry for this `original`. Otherwise
/// the entry keeps the declared URL, as if the server had sent none, and
/// `narHash` pins the same contents. A link with another `narHash` than the
/// archive's is an error.
pub(super) fn apply(
    original: &Attrs,
    locked: &mut Attrs,
    links: Option<&String>,
    label: &str,
) -> Result<Option<String>, BuildError> {
    let Some(link) = links.and_then(|links| link::recorded(links)) else {
        return Ok(None);
    };
    // Also if the rest of the link cannot be used.
    let actual = optional(locked, "narHash").unwrap_or_default();
    if let Some(claimed) = claimed_hashes(link).find(|claimed| !same_nar_hash(claimed, actual)) {
        return Err(BuildError::Invalid(format!(
            "input '{label}': NAR hash mismatch: the server's immutable link has {}, \
             got {actual}",
            printable_text(&claimed)
        )));
    }
    if let Some(mut linked) = attributes(link) {
        // The entry keeps the hash of the archive, however the server spells its own.
        linked.remove("narHash");
        let mut entry = locked.clone();
        entry.extend(linked);
        if evaluates(original, &entry) {
            *locked = entry;
            return Ok(None);
        }
    }
    let named = shown(link).map_or(String::new(), |link| {
        format!(" '{}'", printable_text(&link))
    });
    Ok(Some(format!(
        "input '{label}': the lock has the declared URL, because jdix cannot evaluate this \
         input with the immutable link{named} that the server sent"
    )))
}

// A link for a message, without its query and fragment. `None` if it can have user
// info, which can end anywhere in a malformed link.
fn shown(link: &str) -> Option<String> {
    if ["@", "%40", "%2540"].iter().any(|at| link.contains(at)) {
        return None;
    }
    let base = link.split(['?', '#']).next().unwrap_or(link);
    Some(redact::url(base))
}

// The valid hashes in the query of a link, whatever else it has.
fn claimed_hashes(link: &str) -> impl Iterator<Item = String> {
    let link = link.split('#').next().unwrap_or(link);
    let query = link.split_once('?').map_or("", |(_, query)| query);
    query.split('&').filter_map(|part| {
        let (name, value) = part.split_once('=')?;
        // No error is shown, so it need not quote the link.
        decode("", name).ok().filter(|name| name == "narHash")?;
        let hash = decode("", value).ok()?;
        canonical_nar_hash(&hash).map(|_| hash)
    })
}

// The attributes that a link sets. `None` if one of them is malformed. The
// evaluator checks the rest.
fn attributes(link: &str) -> Option<Attrs> {
    let link = link.strip_prefix("tarball+").unwrap_or(link);
    let (base, query) = link.split_once('?').unwrap_or((link, ""));
    let mut attrs = Attrs::new();
    let mut kept = Vec::new();
    for Parameter { name, value, part } in parameters(link, query).ok()? {
        let value: Value = match name.as_str() {
            "rev" => decode(link, value).ok()?.into(),
            "narHash" => {
                let hash = decode(link, value).ok()?;
                canonical_nar_hash(&hash)?;
                hash.into()
            }
            "revCount" | "lastModified" => value.parse::<u64>().ok()?.into(),
            _ => {
                kept.push(part);
                continue;
            }
        };
        if attrs.insert(name, value).is_some() {
            return None;
        }
    }
    let url = if kept.is_empty() {
        base.to_owned()
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    // As for a declared URL. FlakeHub sends `+` as it is, for example.
    attrs.insert("url".into(), canonical_download_url(&url)?.into());
    Some(attrs)
}

// Whether a flake with this declaration can be evaluated with this entry. The
// evaluator has its own rules for the NixOS channels and for FlakeHub, and they
// depend on both.
fn evaluates(original: &Attrs, locked: &Attrs) -> bool {
    let mut declared = String::new();
    for (name, value) in original {
        let value = match value {
            Value::String(text) => nix_string(text),
            value => value.to_string(),
        };
        declared += &format!("{name} = {value}; ");
    }
    let flake =
        format!("{{ inputs.source = {{ {declared}flake = false; }}; outputs = _: {{ }}; }}");
    let lock = json!({ "version": 7, "root": "root", "nodes": {
        "root": { "inputs": { "source": "source" } },
        "source": { "original": original, "locked": locked, "flake": false },
    }});
    reconcile(&flake, &lock.to_string()).is_ok()
}

fn nix_string(text: &str) -> String {
    let text = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace("${", "\\${");
    format!("\"{text}\"")
}
