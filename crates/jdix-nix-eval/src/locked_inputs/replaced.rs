//! Entries of a lock whose `original` and `locked` name different sources. Nix writes
//! them for `--override-input`, and later evaluates what is `locked`. So does jdix, but
//! it says so, because only `locked` shows where the contents come from.

use super::declarations::{
    absolute_path, canonical_url, declared_url, downloadable, registry_name,
};
use super::source::subdirectory;
use super::{Error, Source, download, mismatch, wire};
use jdix_core::redact;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

/// The most characters of a URL in a message that is not shortened.
const MAX_SHOWN: usize = 240;
/// The most characters of a name, a path or a query in a message.
const MAX_PART: usize = 120;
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
        f.write_str(&self.line(""))
    }
}

impl ReplacedInput {
    fn line(&self, of: &str) -> String {
        format!(
            "input '{}'{of} is locked to '{}', but declared as '{}'",
            shown_name(&self.input.join("/")),
            shown_url(&self.locked),
            shown_url(&self.declared)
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
/// The flake can influence neither. An entry that evaluation always refuses is left out.
/// Listing does not accept them.
pub fn replaced_inputs(lock: &str) -> Result<Vec<ReplacedInput>, Error> {
    let raw = wire::parse(lock)?;
    Ok(list(&raw)
        .into_iter()
        .map(|(_, replaced)| replaced)
        .collect())
}

// Each with the label of its node.
fn list(raw: &wire::Lock) -> Vec<(&str, ReplacedInput)> {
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
            let input = path.iter().map(|name| redact::named(name)).collect();
            let entry = ReplacedInput {
                input,
                declared,
                locked,
            };
            replaced.push((id.as_str(), entry));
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
    replaced
}

/// One line for each of these inputs of `flake`, a reference for the reader, without a
/// `warning: ` prefix. If there is more than one, a last line has their number.
pub fn replaced_input_warnings(flake: &str, replaced: &[ReplacedInput]) -> Vec<String> {
    let flake = shown_url(&redact::url(flake));
    let mut lines: Vec<_> = replaced
        .iter()
        .map(|replaced| replaced.line(&format!(" of '{flake}'")))
        .collect();
    if lines.len() > 1 {
        lines.push(format!(
            "{} inputs of '{flake}' are locked to other sources than declared",
            lines.len()
        ));
    }
    lines
}

/// An input that a flake below the root has follow another one, but for which the lock
/// has a pin of its own: `inputs.DEP.inputs.INPUT.follows` in its `flake.nix`. An
/// override of `DEP` in an earlier `jdix lock` or `nix flake lock` leaves such a pin.
/// It is the one that `DEP` itself declares. The fields are for messages, without
/// credentials. [Display](fmt::Display) also escapes and shortens them.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SeparateInput {
    /// The input's path from the root flake.
    pub input: Vec<String>,
    /// The path of the flake with the `follows`. Updating this input of the root, or of
    /// another flake, locks what it declares.
    pub flake: Vec<String>,
    /// What the input should follow, from the root flake.
    pub follows: Vec<String>,
    /// The source that is used.
    pub locked: String,
}

impl fmt::Display for SeparateInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.line(""))
    }
}

impl SeparateInput {
    pub(super) fn new(prefix: &[&str], path: &[&str], follows: &str, locked: &wire::Attrs) -> Self {
        let names = |names: &[&str]| names.iter().map(|name| redact::named(name)).collect();
        let below: Vec<_> = follows.split('/').filter(|name| !name.is_empty()).collect();
        let text = |key: &str| locked.get(key).and_then(|v| v.as_str());
        Self {
            input: names(&[prefix, path].concat()),
            flake: names(prefix),
            follows: names(&[prefix, &below].concat()),
            locked: mismatch::reference(&text).unwrap_or_else(|| "an unknown source".into()),
        }
    }

    fn line(&self, of: &str) -> String {
        format!(
            "input '{}'{of} is locked to '{}', but the flake.nix of '{}' has it follow '{}'",
            shown_name(&self.input.join("/")),
            shown_url(&self.locked),
            shown_name(&self.flake.join("/")),
            shown_name(&self.follows.join("/"))
        )
    }
}

/// A line about this input of `flake`, a reference for the reader, without a `warning: `
/// prefix.
pub fn separate_input_warning(flake: &str, separate: &SeparateInput) -> String {
    separate.line(&format!(" of '{}'", shown_url(&redact::url(flake))))
}

/// The [SeparateInput]s of one lock that evaluations accepted. Only the declarations of
/// its inputs show them, so they are known once those have been checked.
#[derive(Debug, Default)]
pub struct SeparateInputs(std::sync::Mutex<Vec<SeparateInput>>);

impl SeparateInputs {
    /// What any check of the declarations has accepted so far, once each, also if the
    /// evaluation then failed. A later check that accepts less removes nothing, because
    /// the result of an earlier one can still be in use.
    pub fn list(&self) -> Vec<SeparateInput> {
        self.found().clone()
    }

    #[cfg(feature = "verified-sources")]
    pub(crate) fn add(&self, accepted: Vec<SeparateInput>) {
        let mut found = self.found();
        for input in accepted {
            if !found.contains(&input) {
                found.push(input);
            }
        }
    }

    fn found(&self) -> std::sync::MutexGuard<'_, Vec<SeparateInput>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The error for each entry of [replaced_inputs], by label.
pub(super) fn refusals(raw: &wire::Lock) -> BTreeMap<&str, Error> {
    let error = |(label, replaced)| (label, Error::ReplacedInput(Box::new(replaced)));
    list(raw).into_iter().map(error).collect()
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

// A name or a path of names for a message.
fn shown_name(name: &str) -> String {
    shortened(name)
}

// A URL for a message. Its scheme, user info, host and port stay whole, however long
// they are, so that no cut can make one host look like another. So does the `host` of a
// forge. The rest is shortened if the URL is long.
fn shown_url(url: &str) -> String {
    if url.chars().count() <= MAX_SHOWN {
        return escaped(url);
    }
    // Without `//`, a host can still be before the first slash, as in `git@host:path`.
    let authority = match url.find("://") {
        Some(scheme) => scheme + 3,
        None => match url.split_once(':') {
            Some(("github" | "gitlab" | "sourcehut" | "flake" | "path", _)) | None => 0,
            Some((scheme, _)) => scheme.len() + 1,
        },
    };
    let rest = &url[authority..];
    let end = if authority == 0 {
        0
    } else {
        authority + rest.find(['/', '?', '#']).unwrap_or(rest.len())
    };
    let (start, tail) = url.split_at(end);
    let (path, query) = tail.split_once('?').unwrap_or((tail, ""));
    let (hosts, others): (Vec<_>, Vec<_>) = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .partition(|pair| pair.starts_with("host="));
    let mut out = escaped(start) + &shortened(path);
    let hosts = hosts.into_iter().map(escaped);
    let parts = hosts.chain([shortened(&others.join("&"))]);
    for (at, part) in parts.filter(|part| !part.is_empty()).enumerate() {
        out.push(if at == 0 { '?' } else { '&' });
        out.push_str(&part);
    }
    out
}

// Both ends of a long text, and how much is left out. It is [escaped].
fn shortened(text: &str) -> String {
    let count = text.chars().count();
    if count <= MAX_PART {
        return escaped(text);
    }
    let start: String = text.chars().take(MAX_PART / 2).collect();
    let end: String = text.chars().skip(count - MAX_PART / 2).collect();
    let left = count - MAX_PART / 2 * 2;
    format!(
        "{}[{left} more characters]{}",
        escaped(&start),
        escaped(&end)
    )
}

// Only plain ASCII stays. Other letters can look like those of a well-known host, and a
// quote or a space could end the URL for the reader.
fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii_graphic() && !matches!(c, '\'' | '\\') {
            out.push(c);
        } else {
            out.extend(c.escape_unicode());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(locked: &str) -> String {
        let replaced = ReplacedInput {
            input: vec!["dep".into()],
            declared: "github:o/r".into(),
            locked: redact::url(locked),
        };
        let line = replaced.to_string();
        let end = "', but declared as 'github:o/r'";
        let url = line.strip_prefix("input 'dep' is locked to '").unwrap();
        url.strip_suffix(end).unwrap().to_owned()
    }

    #[test]
    fn a_host_is_never_cut() {
        let long = "a".repeat(400);
        let host = format!("github.com.{}.evil.example", "b".repeat(300));
        for (start, end) in [
            (format!("https://{host}/"), ""),
            (format!("https://{host}:8443/"), ""),
            (format!("tarball+https://{host}/"), ".tar.gz"),
            (format!("git+https://{host}/"), "?ref=main&rev=0123"),
            (format!("git+ssh://git@{host}/"), ".git"),
            (format!("git+ssh://git@{host}:22/"), ".git"),
            (format!("git+git@{host}:o/"), ".git"),
            (format!("git@{host}:o/"), ".git"),
        ] {
            let shown = line(&format!("{start}{long}{end}"));
            // User info is hidden, and nothing else before the path.
            let start = start.replace("git+git@", "").replace("git@", "");
            let shown = shown.replace("***@", "").replace("git@", "");
            assert!(shown.starts_with(&start), "{start} {shown}");
            assert!(shown.ends_with(end), "{shown}");
            assert!(shown.contains("more characters]"), "{shown}");
            assert!(shown.len() < start.len() + 300, "{shown}");
            let whole = line(&start);
            assert!(whole.contains(&host), "{whole}");
        }
        // The host of a forge is a parameter.
        let shown = line(&format!("gitlab:o/{long}/{long}?dir={long}&host={host}"));
        assert!(shown.contains(&format!("?host={host}&dir=aaa")), "{shown}");
    }

    #[test]
    fn nothing_looks_like_another_host() {
        for (url, shown) in [
            // The host is after the last `@` before the path.
            (
                "https://github.com@evil.example/a",
                "https://evil.example/a",
            ),
            (
                "https://github.com:x@evil.example/a",
                "https://evil.example/a",
            ),
            (
                "git+ssh://github.com@evil.example/a",
                "git+ssh://evil.example/a",
            ),
            // Not all programs agree on the host of these, so none is shown.
            ("https://evil.example\\@github.com/a", "https://***"),
            ("https://github.com\\.evil.example/a", "https://***/a"),
            // Such a host is never asked.
            ("https://github.com%2eevil.example/a", "https://***/a"),
            ("https://xn--gthub-mza.com/a", "https://xn--gthub-mza.com/a"),
            ("https://github.com:444/a", "https://github.com:444/a"),
            ("https://[::1]:444/a", "https://[::1]:444/a"),
        ] {
            assert_eq!(line(url).replace("***@", ""), shown, "{url}");
        }
        for url in [
            "https://g\u{456}thub.com/a",
            "https://github.com\u{2215}a.evil.example/b",
            "https://github.com\u{ff0f}.evil.example/b",
            "https://github.com', but declared as 'x/b",
            "https://a.example/', but declared as 'x",
            "git+git@g\u{456}thub.com:a/b",
            "github:N\u{456}xOS/nixpkgs",
        ] {
            let shown = line(url);
            assert!(shown.is_ascii() && !shown.contains(['\'', ' ']), "{shown}");
        }
        assert!(line("https://a.example/g\u{456}t").contains(r"g\u{456}t"));
    }
}
