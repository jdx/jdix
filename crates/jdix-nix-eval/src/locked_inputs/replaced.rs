//! Entries of a lock whose `original` and `locked` name different sources. Nix writes
//! them for `--override-input`, and later evaluates what is `locked`. So does jdix, but
//! it says so, because only `locked` shows where the contents come from.

use super::declarations::{
    absolute_path, canonical_url, declared_url, downloadable, registry_name,
};
use super::source::subdirectory;
use super::{Error, Source, download, mismatch, wire};
use jdix_core::{printable::printable_text, redact};
use std::collections::{BTreeSet, VecDeque};
use std::fmt;

/// The most inputs that [warnings] names.
const MAX_NAMED: usize = 20;
/// The most characters of a name or URL in a message.
const MAX_SHOWN: usize = 240;
const HASH: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

/// An input that a lock has from another source than its flake declares. The fields
/// are from the lock, without credentials. For a message, use [Display](fmt::Display),
/// which also escapes and shortens them.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReplacedInput {
    /// The input's path from the root flake.
    pub input: Vec<String>,
    /// The declared source, `original` in the lock. Evaluation checks that the
    /// flake declares it.
    pub declared: String,
    /// The source that is used.
    pub locked: String,
}

impl fmt::Display for ReplacedInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "input '{}' is locked to '{}', but declared as '{}'",
            shown(&self.input.join("/")),
            shown(&self.locked),
            shown(&self.declared)
        )
    }
}

/// List the inputs of a v7 lock that evaluation takes from another source than the
/// declared one, those of the root first. That is a different repository, host,
/// directory, revision or kind of source, as in a lock that Nix or jdix made with
/// `--override-input`. Not listed, because the lock does not show it: a branch or tag
/// that does not have the locked revision, and an archive URL of which the server could
/// have sent the locked one as its immutable link.
///
/// This reads only the lock. So call it for each use of a flake, also if a saved
/// evaluation is used or the evaluation then fails, and show the user what it returns.
/// The flake can influence neither. An entry that evaluation refuses is left out.
pub fn replaced_inputs(lock: &str) -> Result<Vec<ReplacedInput>, Error> {
    let raw = wire::parse(lock)?;
    let mut replaced = Vec::new();
    let mut seen = BTreeSet::from([&raw.root]);
    let mut pending = VecDeque::from([(&raw.root, Vec::<&str>::new())]);
    while let Some((id, path)) = pending.pop_front() {
        let Some(node) = raw.nodes.get(id) else {
            continue;
        };
        if let (Some(original), Some(locked)) = (&node.original, &node.locked)
            && node.relative().is_none()
            && declared_url(id, node).is_ok_and(|declared| declared.replaced)
        {
            let (declared, locked) = urls(original, locked);
            replaced.push(ReplacedInput {
                input: path.iter().map(|name| redact::named(name)).collect(),
                declared,
                locked,
            });
        }
        for (name, edge) in &node.inputs {
            if let wire::Input::Direct(child) = edge
                && seen.insert(child)
            {
                let mut path = path.clone();
                path.push(name.as_str());
                pending.push_back((child, path));
            }
        }
    }
    Ok(replaced)
}

/// One line for each of these inputs, without a `warning: ` prefix. If they are many,
/// the last line says how many it leaves out.
pub fn replaced_input_warnings(replaced: &[ReplacedInput]) -> Vec<String> {
    let named = replaced.iter().take(MAX_NAMED);
    let mut lines: Vec<_> = named.map(ToString::to_string).collect();
    match replaced.len().saturating_sub(MAX_NAMED) {
        0 => {}
        1 => lines.push("1 more input is locked to another source than declared".into()),
        more => lines.push(format!(
            "{more} more inputs are locked to other sources than declared"
        )),
    }
    lines
}

/// The URL that `original` alone stands for, to compare with a flake.nix, if `node` has
/// another valid source. `None` keeps the error of the usual check.
///
/// Every form that the usual check accepts beside a matching `locked` is one here. For
/// that, `original` gets a `locked` of its own, with a made-up revision and hash that
/// never leave this function.
pub(super) fn declaration(id: &str, source: &Source, node: &wire::Node) -> Option<String> {
    let original = node.original.as_ref()?;
    if !source.rev.is_empty() && source.rev.bytes().all(|b| b == b'0') {
        return None;
    }
    // Nix records only options that are set. No message could show another one.
    let unset = |value: &serde_json::Value| value.as_bool() == Some(false);
    if node
        .locked
        .iter()
        .flat_map(|attrs| attrs.values())
        .any(unset)
    {
        return None;
    }
    let text = |key: &str| original.get(key).and_then(|v| v.as_str());
    let only = |keys: &[&str]| original.keys().all(|key| keys.contains(&key.as_str()));
    match text("type")? {
        kind @ ("github" | "gitlab" | "sourcehut" | "git") => {
            let mut locked = original.clone();
            if !original.contains_key("rev") {
                let name = text("ref").unwrap_or_default();
                locked.insert("rev".into(), revision_of(name).into());
            }
            if kind != "git" {
                locked.remove("ref");
            }
            locked.insert("narHash".into(), HASH.into());
            let alone = wire::Node {
                inputs: Default::default(),
                flake: node.flake,
                locked: Some(locked),
                original: Some(original.clone()),
                parent: None,
            };
            let source = Source::parse(id, &alone).ok()?;
            canonical_url(id, &source, &alone).ok()
        }
        "indirect" if only(&["type", "id", "ref", "rev"]) => {
            let pin = match (original.get("ref"), original.get("rev")) {
                (None, None) => None,
                (Some(pin), None) | (None, Some(pin)) => Some(pin.as_str()?),
                (Some(_), Some(_)) => return None,
            };
            let id = text("id")?;
            let url = pin.map_or_else(|| id.to_owned(), |pin| format!("{id}/{pin}"));
            registry_name(&url).then_some(url)
        }
        // Never opened here. Only a flake.nix of the user can have it, or the lock of
        // a downloaded flake is refused.
        "path" if only(&["type", "path"]) => absolute_path(text("path")?),
        "tarball" | "file" if only(&["type", "url", "dir", "narHash"]) => {
            // A flake.nix with a hash accepts only those contents.
            let pinned = original.get("narHash").is_none_or(|hash| {
                hash.as_str()
                    .is_some_and(|hash| download::same_hash(hash, &source.nar_hash))
            });
            let dir = original
                .get("dir")
                .is_none_or(|dir| dir.as_str().is_some_and(subdirectory));
            text("url")
                .filter(|url| pinned && dir && downloadable(url))
                .map(str::to_owned)
        }
        _ => None,
    }
}

// A revision that a ref can stand for: itself, or one that it abbreviates.
fn revision_of(name: &str) -> String {
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    let start = if name.len() <= 40 && name.bytes().all(hex) {
        name
    } else {
        ""
    };
    format!("{start:1<40}")
}

// Both sources as URLs. They differ in some attribute, so show it.
fn urls(original: &wire::Attrs, locked: &wire::Attrs) -> (String, String) {
    let url = |attrs: &wire::Attrs, kind: bool| {
        let text = |key: &str| attrs.get(key).and_then(|v| v.as_str());
        let mut url = mismatch::reference(&text).unwrap_or_else(|| "an unknown source".into());
        for key in ["shallow", "submodules"] {
            if attrs.get(key).and_then(|v| v.as_bool()) == Some(true) {
                url.push(if url.contains('?') { '&' } else { '?' });
                url.push_str(key);
                url.push_str("=1");
            }
        }
        match text("type") {
            Some(name @ ("tarball" | "file")) if kind => format!("{name}+{url}"),
            _ => url,
        }
    };
    let pair = |kind| (url(original, kind), url(locked, kind));
    let short = pair(false);
    if short.0 == short.1 {
        pair(true)
    } else {
        short
    }
}

// Both ends of a long text, as either can show whose it is.
fn shown(text: &str) -> String {
    let count = text.chars().count();
    if count <= MAX_SHOWN {
        return printable_text(text);
    }
    let start: String = text.chars().take(MAX_SHOWN / 2).collect();
    let end: String = text.chars().skip(count - MAX_SHOWN / 2).collect();
    let left = count - MAX_SHOWN / 2 * 2;
    format!(
        "{}[{left} more characters]{}",
        printable_text(&start),
        printable_text(&end)
    )
}
