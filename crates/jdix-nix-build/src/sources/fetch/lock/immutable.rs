//! The immutable link that a server gives for a movable archive, from Nix's
//! Lockable HTTP Tarball Protocol. The published protocol names the header and
//! its attributes. The rest follows black-box runs of Nix 2.36.1: the last link
//! on the way to the archive counts, and the lock has its URL without the
//! attributes.

use super::super::notice::printable_text;
use super::reference::{Attrs, Parameter, decode, parameters, redact_url};
use super::{optional, same_nar_hash};
use crate::BuildError;
use jdix_nix_eval::locked_inputs::reconcile;
use jdix_store::source::canonical_nar_hash;
use serde_json::{Value, json};

/// Replace the declared URL and the archive's time in `locked` with what the
/// server's link says, and return a warning if it sent one that cannot be used.
///
/// `links` holds the `Link` headers in the order they came. A link is only used
/// if evaluation accepts the resulting entry for this `original`. Otherwise
/// the entry keeps the declared URL, as if the server had sent none, and
/// `narHash` pins the same contents. A link with another `narHash` than the
/// archive's is an error.
pub(super) fn apply(
    original: &Attrs,
    locked: &mut Attrs,
    links: &[(String, String)],
    label: &str,
) -> Result<Option<String>, BuildError> {
    let Some(link) = links.iter().rev().find_map(|(_, value)| target(value)) else {
        return Ok(None);
    };
    let mut linked = attributes(link);
    // The entry keeps the hash of the archive, however the server spells its own.
    if let Some(claimed) = linked.as_mut().and_then(|attrs| attrs.remove("narHash")) {
        let claimed = claimed.as_str().unwrap_or_default();
        let actual = optional(locked, "narHash").unwrap_or_default();
        if !same_nar_hash(claimed, actual) {
            return Err(BuildError::Invalid(format!(
                "input '{label}': NAR hash mismatch: the server's immutable link has {}, \
                 got {actual}",
                printable_text(claimed)
            )));
        }
    }
    if let Some(linked) = linked {
        let mut entry = locked.clone();
        entry.extend(linked);
        if evaluates(original, &entry) {
            *locked = entry;
            return Ok(None);
        }
    }
    Ok(Some(format!(
        "input '{label}': the lock has the declared URL, because jdix cannot evaluate this \
         input with the immutable link '{}' that the server sent",
        printable_text(&redact_url(link))
    )))
}

// The URL of a header value in the protocol's only form, `<URL>; rel="immutable"`.
// Nix ignores a value with other links or parameters.
fn target(value: &str) -> Option<&str> {
    let (url, parameter) = value.trim().strip_prefix('<')?.split_once('>')?;
    parameter
        .eq_ignore_ascii_case("; rel=\"immutable\"")
        .then_some(url)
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
    // Nix writes these characters as escapes. FlakeHub sends `+` as it is.
    let base = base
        .replace('+', "%2B")
        .replace('=', "%3D")
        .replace("%2b", "%2B")
        .replace("%2f", "%2F")
        .replace("%3d", "%3D");
    let url = if kept.is_empty() {
        base
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    attrs.insert("url".into(), url.into());
    Some(attrs)
}

// Whether a flake with this declaration can be evaluated with this entry. The
// evaluator has its own rules for the NixOS channels and for FlakeHub, and they
// depend on both.
fn evaluates(original: &Attrs, locked: &Attrs) -> bool {
    let Some(url) = original.get("url").and_then(Value::as_str) else {
        return false;
    };
    let url = url
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace("${", "\\${");
    let flake = format!(
        r#"{{ inputs.source = {{ type = "tarball"; url = "{url}"; flake = false; }}; outputs = _: {{ }}; }}"#
    );
    let lock = json!({ "version": 7, "root": "root", "nodes": {
        "root": { "inputs": { "source": "source" } },
        "source": { "original": original, "locked": locked, "flake": false },
    }});
    reconcile(&flake, &lock.to_string()).is_ok()
}
