//! Flake references as the attribute sets a lock stores, parsed from and
//! rendered to the URL syntax of the published flake reference format.

use crate::BuildError;
use jdix_nix_eval::locked_inputs::{canonical_download_url, forge_host, forge_path, names_archive};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// The attributes of a flake reference, keyed as in a lock's `original`
/// and `locked` sets. Sort the keys before they get into a text: with serde_json's
/// `preserve_order`, which any crate of a program can enable, they are not.
pub(super) type Attrs = Map<String, Value>;

/// The null device as a file input: the two spellings Nix 2.36 keeps as they
/// are. Match them literally. The input is always one empty file, so nothing
/// opens the path.
const NULL_DEVICE: [&str; 2] = ["file:///dev/null", "file:/dev/null"];

pub(super) fn is_null_device(url: &str) -> bool {
    NULL_DEVICE.contains(&url)
}

fn invalid(reference: &str, reason: &str) -> BuildError {
    BuildError::Invalid(format!(
        "flake reference '{}': {}",
        shown(reference),
        reason
    ))
}

fn unsupported(reference: &str, reason: &str) -> BuildError {
    BuildError::Unsupported(format!(
        "flake reference '{}': {}",
        shown(reference),
        reason
    ))
}

/// A reference, or the name of an input, for a message.
fn shown(reference: &str) -> String {
    if reference.contains(':') {
        jdix_core::redact::url(reference)
    } else {
        jdix_core::redact::query(reference)
    }
}

/// `url` with its userinfo replaced by `***`, for messages. The userinfo is
/// what precedes the last `@` of the authority. A password with an
/// unescaped `/`, `?` or `#` ends the authority early, so when the text
/// before such a character is not a plain `host[:port]`, everything up to
/// the last `@` is replaced. Text without `://` has no userinfo.
pub(in crate::sources::fetch) fn redact_url(url: &str) -> String {
    // A forge URL can have the user info in its `host` parameter too.
    let scheme = url.split(':').next().unwrap_or(url).to_ascii_lowercase();
    if forge_host(&scheme).is_some() || scheme == "flake" {
        return jdix_core::redact::url(url);
    }
    let Some(start) = url.find("://").map(|i| i + 3) else {
        return url.to_owned();
    };
    let rest = &url[start..];
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let at = match rest[..end].rfind('@') {
        Some(at) => at,
        None if !plain_authority(&rest[..end]) => match rest.rfind('@') {
            Some(at) => at,
            None => return url.to_owned(),
        },
        None => return url.to_owned(),
    };
    format!("{}***{}", &url[..start], &rest[at..])
}

fn plain_authority(text: &str) -> bool {
    let host_end = if text.starts_with('[') {
        text.find(']').map_or(text.len(), |i| i + 1)
    } else {
        text.find(':').unwrap_or(text.len())
    };
    match text[host_end..].strip_prefix(':') {
        Some(port) => port.bytes().all(|b| b.is_ascii_digit()),
        None => host_end == text.len(),
    }
}

/// Who names a reference, which decides what the parameters of a download mean.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum NamedBy {
    /// The user, on the command line.
    Command,
    /// A flake, as the URL of an input.
    Input,
    /// A flake, as an input's URL beside a `type`. Nix reads no parameter there.
    TypedInput {
        /// Whether the type is a tarball or a file, whose URL stays as it is.
        download: bool,
    },
}

/// The parameters of a download that Nix reads from the URL of an input, besides
/// `narHash` and `dir`. On the command line, jdix refuses them.
const UNREAD: [&str; 6] = ["rev", "revCount", "lastModified", "name", "unpack", "url"];

/// Those of [UNREAD] in the URL of a tarball or file input, among them a `rev`
/// that is no commit. They are in the lock and sent to the server, and
/// evaluation refuses the input.
pub(super) fn unread_parameters(original: &Attrs) -> Vec<String> {
    let text = |key| original.get(key).and_then(Value::as_str);
    let Some(url) = text("url").filter(|_| matches!(text("type"), Some("tarball" | "file"))) else {
        return Vec::new();
    };
    let query = url.split_once('?').map_or("", |(_, query)| query);
    let mut names: Vec<_> = parameters(url, query)
        .unwrap_or_default()
        .into_iter()
        .map(|param| param.name)
        .filter(|name| UNREAD.contains(&name.as_str()))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Parse a flake reference URL into its `original` attributes.
pub(super) fn parse(reference: &str) -> Result<Attrs, BuildError> {
    let mut attrs = parse_named(reference, NamedBy::Command)?;
    if attrs.get("dir").and_then(Value::as_str) == Some("") {
        attrs.remove("dir");
    }
    Ok(attrs)
}

/// As in Nix, an empty `dir` of a download is the same as none. The evaluator
/// refuses a lock that records it.
pub(super) fn drop_empty_dir(attrs: &mut Attrs) {
    let text = |key| attrs.get(key).and_then(Value::as_str);
    if matches!(text("type"), Some("tarball" | "file")) && text("dir") == Some("") {
        attrs.remove("dir");
    }
}

pub(super) fn parse_named(reference: &str, named_by: NamedBy) -> Result<Attrs, BuildError> {
    if reference.contains('#') {
        return Err(invalid(reference, "a fragment is not allowed here"));
    }
    let (base, query) = match reference.split_once('?') {
        Some((base, query)) => (base, Some(query)),
        None => (reference, None),
    };
    let params = match query {
        Some(query) => params(reference, query)?,
        None => Vec::new(),
    };
    let mut attrs = Attrs::new();
    if let Some((forge, path)) = base.split_once(':')
        && forge_host(forge).is_some()
    {
        let parts = forge_path(forge, path).map_err(|err| invalid(reference, &err.to_string()))?;
        // The segments after the repository name one ref, as in
        // `github:NixOS/nixpkgs/pull/357207/head`.
        let mut parts = parts.into_iter();
        let (Some(owner), Some(repo)) = (parts.next(), parts.next()) else {
            return Err(invalid(reference, "expected OWNER/REPO[/REF-OR-REV]"));
        };
        let named = parts.collect::<Vec<_>>().join("/");
        let named = (!named.is_empty()).then_some(named);
        attrs.insert("type".into(), forge.into());
        attrs.insert("owner".into(), decode(reference, owner)?.into());
        attrs.insert("repo".into(), decode(reference, repo)?.into());
        if let Some(named) = &named {
            let named = decode(reference, named)?;
            let key = if is_rev(&named) { "rev" } else { "ref" };
            attrs.insert(key.into(), named.into());
        }
        for (key, value) in params {
            match key.as_str() {
                "ref" | "rev" if named.is_some() => {
                    return Err(invalid(reference, "a ref or rev is given twice"));
                }
                "ref" | "rev" | "dir" | "host" | "narHash" => {
                    insert_once(reference, &mut attrs, key, value.into())?;
                }
                _ => return Err(unsupported(reference, &format!("parameter '{key}'"))),
            }
        }
        if attrs.contains_key("ref") && attrs.contains_key("rev") {
            return Err(invalid(reference, "a ref or rev is given twice"));
        }
        check_names(reference, &attrs)?;
        check_rev(reference, &attrs)?;
        return Ok(attrs);
    }
    if let Some(url) = base.strip_prefix("git+") {
        if !["https://", "http://", "ssh://", "file://"]
            .iter()
            .any(|scheme| url.starts_with(scheme))
        {
            return Err(unsupported(reference, "Git URL scheme"));
        }
        attrs.insert("type".into(), "git".into());
        attrs.insert("url".into(), url.into());
        for (key, value) in params {
            let value: Value = match key.as_str() {
                "ref" | "rev" | "dir" | "narHash" => value.into(),
                "shallow" | "submodules" | "allRefs" | "lfs" | "exportIgnore" => {
                    boolean(reference, &key, &value)?.into()
                }
                "lastModified" | "revCount" => integer(reference, &key, &value)?.into(),
                _ => return Err(unsupported(reference, &format!("parameter '{key}'"))),
            };
            insert_once(reference, &mut attrs, key, value)?;
        }
        check_names(reference, &attrs)?;
        check_rev(reference, &attrs)?;
        return Ok(attrs);
    }
    if let Some(path) = base.strip_prefix("path:") {
        let path = decode(reference, path)?;
        if !path.starts_with('/') {
            return Err(unsupported(
                reference,
                "a relative path can only be an input of a flake, without options",
            ));
        }
        attrs.insert("type".into(), "path".into());
        attrs.insert("path".into(), path.into());
        for (key, value) in params {
            let value: Value = match key.as_str() {
                "narHash" | "dir" => value.into(),
                "lastModified" => integer(reference, &key, &value)?.into(),
                _ => return Err(unsupported(reference, &format!("parameter '{key}'"))),
            };
            insert_once(reference, &mut attrs, key, value)?;
        }
        return Ok(attrs);
    }
    if is_null_device(base.strip_prefix("file+").unwrap_or(base)) {
        let url = reference.strip_prefix("file+").unwrap_or(reference);
        attrs.insert("type".into(), "file".into());
        pinned_url(reference, url, named_by, &mut attrs)?;
        // Only the pin may follow the path.
        if !attrs["url"].as_str().is_some_and(is_null_device) || attrs.contains_key("dir") {
            return Err(unsupported(reference, "null device parameters"));
        }
        return Ok(attrs);
    }
    for (prefix, kind) in [("tarball+", "tarball"), ("file+", "file")] {
        if let Some(url) = reference.strip_prefix(prefix) {
            if !url.starts_with("https://") && !url.starts_with("http://") {
                return Err(unsupported(reference, "URL scheme"));
            }
            attrs.insert("type".into(), kind.into());
            pinned_url(reference, url, named_by, &mut attrs)?;
            return Ok(attrs);
        }
    }
    if reference.starts_with("https://") || reference.starts_with("http://") {
        let kind = if names_archive(base) {
            "tarball"
        } else {
            "file"
        };
        attrs.insert("type".into(), kind.into());
        pinned_url(reference, reference, named_by, &mut attrs)?;
        return Ok(attrs);
    }
    let id = base.strip_prefix("flake:").unwrap_or(base);
    let mut parts = id.splitn(3, '/');
    let name = parts.next().unwrap_or_default();
    if !name.is_empty()
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        attrs.insert("type".into(), "indirect".into());
        attrs.insert("id".into(), name.into());
        if let Some(named) = parts.next() {
            let key = if is_rev(named) { "rev" } else { "ref" };
            attrs.insert(key.into(), named.into());
        }
        if let Some(rev) = parts.next() {
            attrs.insert("rev".into(), rev.into());
        }
        for (key, value) in params {
            match key.as_str() {
                "ref" | "rev" | "dir" => insert_once(reference, &mut attrs, key, value.into())?,
                _ => return Err(unsupported(reference, &format!("parameter '{key}'"))),
            }
        }
        return Ok(attrs);
    }
    if base.starts_with('/') || base.starts_with('.') {
        return Err(unsupported(
            reference,
            "bare path references; use 'path:' or 'git+file://' with an absolute path",
        ));
    }
    Err(unsupported(reference, "unknown reference type"))
}

/// Store a tarball or file URL. `dir`, the pins `narHash` and `rev`, `revCount`
/// and `lastModified` are attributes, as in Nix. So Nix also ignores a count or a
/// time that is no number, and the parameters `name`, `unpack` and `url`. The rest
/// stay in the URL, in the order and the encoding of Nix, for the server. The path has
/// that encoding too. So does a `rev` that is no commit,
/// which Nix refuses: a flake can work without that input, so it is locked with a
/// warning. Beside a `type`, the whole URL stays, as in Nix.
fn pinned_url(
    reference: &str,
    url: &str,
    named_by: NamedBy,
    attrs: &mut Attrs,
) -> Result<(), BuildError> {
    let Some((base, query)) = url.split_once('?') else {
        let canonical =
            canonical_download_url(url).filter(|_| !matches!(named_by, NamedBy::TypedInput { .. }));
        attrs.insert("url".into(), canonical.unwrap_or_else(|| url.into()).into());
        return Ok(());
    };
    let mut kept = Vec::new();
    let mut seen = BTreeMap::new();
    for Parameter { name, value, part } in parameters(reference, query)? {
        // Nix takes the first of a repeated parameter, also if it then ignores it.
        // Of two different pins, neither may be dropped.
        if named_by == NamedBy::Input {
            let value = decode(reference, value)?;
            match seen.get(&name) {
                None => drop(seen.insert(name.clone(), value)),
                Some(first) if matches!(&*name, "narHash" | "rev") && *first != value => {
                    let reason = format!("parameter '{name}' is repeated with another value");
                    return Err(invalid(reference, &reason));
                }
                Some(_) => continue,
            }
        }
        let value = match (name.as_str(), named_by) {
            ("narHash" | "dir", NamedBy::TypedInput { download: true })
            | ("dir", NamedBy::TypedInput { .. }) => None,
            ("narHash" | "dir", _) => Some(decode(reference, value)?.into()),
            (name, NamedBy::Command) if UNREAD.contains(&name) => {
                return Err(unsupported(reference, &format!("parameter '{name}'")));
            }
            ("rev", NamedBy::Input) => {
                let rev = decode(reference, value)?;
                is_commit(&rev).then(|| rev.into())
            }
            (name, NamedBy::Input) if ignored(name, &decode(reference, value)?) => continue,
            ("revCount" | "lastModified", NamedBy::Input) => decode(reference, value)?
                .parse::<i64>()
                .ok()
                .map(Value::from),
            _ => None,
        };
        match value {
            Some(value) => insert_once(reference, attrs, name, value)?,
            None => kept.push(part),
        }
    }
    let written = matches!(named_by, NamedBy::TypedInput { .. }) && !attrs.contains_key("narHash");
    let url = if written {
        url.to_owned()
    } else if kept.is_empty() {
        base.to_owned()
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    // Nix writes and sends the query in its own form. Of a repeated parameter, it takes
    // the first. [ignored_parameters] names one of an input. Nothing would name another
    // one, so such a URL stays.
    let as_nix = match named_by {
        NamedBy::Input => true,
        NamedBy::Command => repeated_parameters(&url).is_empty(),
        NamedBy::TypedInput { .. } => false,
    };
    let url = match canonical_download_url(&url) {
        Some(canonical) if as_nix => canonical,
        _ => url,
    };
    attrs.insert("url".into(), url.into());
    Ok(())
}

/// The commit in the query of a server's immutable link.
pub(super) fn link_commit(url: &str) -> Option<String> {
    let url = url.split('#').next().unwrap_or(url);
    let (_, query) = url.split_once('?')?;
    query
        .split('&')
        .filter_map(|part| part.split_once('='))
        .find(|(name, _)| decode(url, name).is_ok_and(|name| name == "rev"))
        .and_then(|(_, rev)| decode(url, rev).ok())
}

/// Whether Nix reads this parameter of a download and then ignores it: a count or
/// a time that is no number, and names that have no meaning there.
fn ignored(name: &str, value: &str) -> bool {
    match name {
        "revCount" | "lastModified" => {
            value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit())
        }
        "name" | "unpack" | "url" => true,
        _ => false,
    }
}

/// The parameters in the URL of a tarball or file input that [pinned_url] leaves
/// out, for a warning.
pub(super) fn ignored_parameters(url: &str) -> Vec<String> {
    let query = url.split_once('?').map_or("", |(_, query)| query);
    let mut seen = BTreeSet::new();
    let mut names: Vec<_> = parameters(url, query)
        .unwrap_or_default()
        .into_iter()
        .filter(|param| seen.insert(param.name.clone()))
        .filter(|param| decode(url, param.value).is_ok_and(|value| ignored(&param.name, &value)))
        .map(|param| param.name)
        .collect();
    names.sort();
    let names = names.into_iter().map(|name| format!("'{name}'"));
    let repeated = repeated_parameters(url).into_iter();
    names
        .chain(repeated.map(|name| format!("a repeated '{name}'")))
        .collect()
}

/// The parameters that a URL has more than once. Nix reads only the first. Those that
/// it ignores anyway are left out.
pub(super) fn repeated_parameters(url: &str) -> Vec<String> {
    let query = url.split_once('?').map_or("", |(_, query)| query);
    let mut names: Vec<_> = parameters(url, query)
        .unwrap_or_default()
        .into_iter()
        .map(|param| param.name)
        .filter(|name| !matches!(name.as_str(), "name" | "unpack" | "url"))
        .collect();
    names.sort();
    let mut repeated: Vec<_> = names
        .windows(2)
        .filter(|pair| pair[0] == pair[1])
        .map(|pair| pair[0].clone())
        .collect();
    repeated.dedup();
    repeated
}

/// The hashes that a reference pins: its attribute, and for a download also
/// those in its URL. Nix sends the latter to the server and does not check them.
pub(super) fn pins(original: &Attrs) -> Result<Vec<String>, BuildError> {
    let text = |key| original.get(key).and_then(Value::as_str);
    let mut pins: Vec<_> = text("narHash").map(str::to_owned).into_iter().collect();
    if matches!(text("type"), Some("tarball" | "file"))
        && let Some(url) = text("url")
        && let Some((_, query)) = url.split_once('?')
    {
        for param in parameters(url, query)? {
            if param.name == "narHash" {
                pins.push(decode(url, param.value)?);
            }
        }
    }
    Ok(pins)
}

/// Check how a declaration spells the null device. `beside` holds the
/// attributes next to its URL. With a type, Nix takes the URL as it is, so a
/// `file+` prefix or a parameter would be part of it. Without one, Nix refuses
/// other attributes.
pub(super) fn check_null_device(
    name: &str,
    url: &str,
    parsed: &Attrs,
    beside: &Attrs,
) -> Result<(), BuildError> {
    let null = parsed
        .get("url")
        .and_then(Value::as_str)
        .is_some_and(is_null_device);
    if !null || beside.is_empty() || (beside.contains_key("type") && is_null_device(url)) {
        return Ok(());
    }
    Err(BuildError::Unsupported(format!(
        "input '{name}': these attributes beside the null device's URL"
    )))
}

/// Check the attribute-set form of an input declaration.
pub(super) fn check_attrs(name: &str, attrs: &Attrs) -> Result<(), BuildError> {
    let kind = attrs
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| BuildError::Invalid(format!("input '{name}': missing 'type'")))?;
    let required: &[&str] = match kind {
        "github" | "gitlab" | "sourcehut" => &["owner", "repo"],
        "git" | "tarball" | "file" => &["url"],
        "path" => &["path"],
        "indirect" => &["id"],
        other => {
            return Err(BuildError::Unsupported(format!(
                "input '{name}': input type '{other}'"
            )));
        }
    };
    // An explicit type replaces the one its URL implies. The null device is
    // never opened, so no fetcher that would read it may take it.
    if kind != "file"
        && attrs
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(is_null_device)
    {
        return Err(BuildError::Unsupported(format!(
            "input '{name}': the null device as input type '{kind}'"
        )));
    }
    // A pin of another type would read as no pin at all.
    let present = attrs.contains_key("narHash").then_some("narHash");
    for key in required.iter().copied().chain(present) {
        if !attrs.get(key).is_some_and(Value::is_string) {
            return Err(BuildError::Invalid(format!(
                "input '{name}': '{key}' must be a string"
            )));
        }
    }
    // The lock of a directory records the time as it is given.
    if kind == "path" && attrs.get("lastModified").is_some_and(|time| !time.is_u64()) {
        return Err(BuildError::Invalid(format!(
            "input '{name}': 'lastModified' must be an integer that is not negative"
        )));
    }
    if matches!(kind, "tarball" | "file") {
        // The evaluator reads no other numbers.
        for key in ["revCount", "lastModified"] {
            let number = |value: &Value| value.as_i64().is_some_and(|number| number >= 0);
            if attrs.get(key).is_some_and(|value| !number(value)) {
                return Err(BuildError::Invalid(format!(
                    "input '{name}': '{key}' must be an integer that is not negative"
                )));
            }
        }
        if attrs
            .get("rev")
            .and_then(Value::as_str)
            .is_some_and(|rev| is_rev(rev) && !is_commit(rev))
        {
            return Err(invalid(name, "a rev must name a commit"));
        }
    }
    // Nix drops it, but the evaluator would refuse the lock.
    if forge_host(kind).is_some() && attrs.get("dir").and_then(Value::as_str) == Some("") {
        return Err(BuildError::Unsupported(format!(
            "input '{name}': an empty 'dir'; leave it out"
        )));
    }
    if matches!(kind, "github" | "gitlab" | "sourcehut" | "git") {
        check_names(name, attrs)?;
    }
    check_rev(name, attrs)
}

/// Refuse a branch, tag or host that Nix refuses, before anything is requested.
fn check_names(reference: &str, attrs: &Attrs) -> Result<(), BuildError> {
    let text = |key| attrs.get(key).and_then(Value::as_str);
    if let Some(name) = text("ref").filter(|name| !is_ref(name)) {
        let reason = format!("'{}' is not a valid branch or tag name", shown_name(name));
        return Err(invalid(&source(reference, attrs), &reason));
    }
    let host = |c: char| c.is_ascii_alphanumeric() || "-._".contains(c);
    if text("host").is_some_and(|name| name.is_empty() || !name.chars().all(host)) {
        // It can have a password, and the query repeats it. So neither is shown.
        let reason = "'host' is not a valid host name; it can have no user, port or path";
        return Err(invalid(&source(reference, attrs), reason));
    }
    Ok(())
}

/// A branch or tag name for a message. One with these characters can be a URL's
/// user info that was put there by mistake.
pub(in crate::sources::fetch) fn shown_name(name: &str) -> &str {
    if name.contains('%') || !jdix_core::redact::shows_parameter("ref", name) {
        "***"
    } else {
        name
    }
}

/// The part of a reference that names a repository, without its query, branch or
/// tag. The name of an input stays as it is. Without the branch, nothing shows that
/// an `@` in the repository can be the end of a user part, so that is hidden here.
fn source(reference: &str, attrs: &Attrs) -> String {
    let text = |key| attrs.get(key).and_then(Value::as_str);
    let base = reference.split('?').next().unwrap_or(reference);
    match (base.split_once(':'), text("owner"), text("repo")) {
        (Some((forge, _)), Some(owner), Some(repo)) if text("type") == Some(forge) => {
            format!("{forge}:{}/{}", shown_name(owner), shown_name(repo))
        }
        _ => base.to_owned(),
    }
}

/// The rules of `git check-ref-format --allow-onelevel`. As in Nix, a name also does
/// not start with `-`.
fn is_ref(name: &str) -> bool {
    !name.starts_with('-')
        && !name.ends_with('.')
        && name != "@"
        && !["..", "@{"].iter().any(|part| name.contains(part))
        && !name.contains(|c: char| c.is_ascii_control() || " ~^:?*[\\".contains(c))
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

fn check_rev(reference: &str, attrs: &Attrs) -> Result<(), BuildError> {
    match attrs.get("rev") {
        Some(Value::String(rev)) if is_rev(rev) => Ok(()),
        Some(_) => Err(invalid(reference, "a rev must be a full commit hash")),
        None => Ok(()),
    }
}

fn insert_once(
    reference: &str,
    attrs: &mut Attrs,
    key: String,
    value: Value,
) -> Result<(), BuildError> {
    if attrs.insert(key.clone(), value).is_some() {
        return Err(invalid(
            reference,
            &format!("parameter '{key}' is repeated"),
        ));
    }
    Ok(())
}

fn boolean(reference: &str, key: &str, value: &str) -> Result<bool, BuildError> {
    match value {
        "1" | "true" => Ok(true),
        "0" | "false" => Ok(false),
        _ => Err(invalid(reference, &format!("'{key}' must be 0 or 1"))),
    }
}

fn integer(reference: &str, key: &str, value: &str) -> Result<u64, BuildError> {
    value
        .parse()
        .map_err(|_| invalid(reference, &format!("'{key}' must be an integer")))
}

/// A full 40-digit lowercase SHA-1 commit ID.
pub(super) fn is_rev(text: &str) -> bool {
    text.len() == 40
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A revision that can name a commit. No object has the ID zero.
fn is_commit(text: &str) -> bool {
    is_rev(text) && !text.bytes().all(|b| b == b'0')
}

/// Whether the evaluator can read the options of a declared Git URL. It compares
/// them with the lock entry as written, while [parse] decodes them. True for
/// other references, and for options that locking refuses by name.
pub(super) fn plain_git_options(reference: &str) -> bool {
    let Some((base, query)) = reference.split_once('?') else {
        return true;
    };
    !base.starts_with("git+")
        || query.split('&').all(|option| match option.split_once('=') {
            None | Some(("narHash", _)) => false,
            Some(("shallow" | "submodules", value)) => value == "1",
            Some(_) => !option.contains('%'),
        })
}

pub(super) struct Parameter<'a> {
    /// Decoded.
    pub name: String,
    /// As written.
    pub value: &'a str,
    /// The whole parameter as written.
    pub part: &'a str,
}

/// Split a query. Names are decoded here and nowhere else, so that a parameter
/// is the same one however it is written.
pub(super) fn parameters<'a>(
    reference: &str,
    query: &'a str,
) -> Result<Vec<Parameter<'a>>, BuildError> {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (name, value) = part
                .split_once('=')
                .ok_or_else(|| invalid(reference, "a query parameter has no value"))?;
            let name = decode(reference, name)?;
            Ok(Parameter { name, value, part })
        })
        .collect()
}

fn params(reference: &str, query: &str) -> Result<Vec<(String, String)>, BuildError> {
    parameters(reference, query)?
        .into_iter()
        .map(|param| Ok((param.name, decode(reference, param.value)?)))
        .collect()
}

/// The parameters in the query of a flake reference, by decoded name. The
/// values stay as written. One without a value, one that is given twice and
/// invalid percent-encoding are errors. The names are not checked otherwise.
pub fn reference_parameters(reference: &str) -> Result<BTreeMap<String, String>, BuildError> {
    let Some((_, query)) = reference.split_once('?') else {
        return Ok(BTreeMap::new());
    };
    let mut params = BTreeMap::new();
    for Parameter { name, value, .. } in parameters(reference, query)? {
        decode(reference, value)?;
        if params.insert(name.clone(), value.to_owned()).is_some() {
            return Err(invalid(
                reference,
                &format!("parameter '{name}' is repeated"),
            ));
        }
    }
    Ok(params)
}

pub(super) fn decode(reference: &str, text: &str) -> Result<String, BuildError> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes
                .get(i + 1..i + 3)
                .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                .ok_or_else(|| invalid(reference, "invalid percent encoding"))?;
            out.push(hex);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| invalid(reference, "invalid percent encoding"))
}

fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/:@".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn query_value(value: &Value) -> String {
    match value {
        Value::String(text) => encode(text),
        Value::Bool(flag) => if *flag { "1" } else { "0" }.to_owned(),
        other => other.to_string(),
    }
}

/// Render attributes as a flake reference URL, as messages show a locked
/// input. Query parameters are sorted. A forge's `lastModified`, and a Git
/// input's `lastModified`, `narHash` and `revCount`, are left out, as the
/// recorded upstream messages show.
pub(super) fn to_url(attrs: &Attrs) -> String {
    let text = |key: &str| attrs.get(key).and_then(Value::as_str).unwrap_or_default();
    let kind = text("type");
    let (base, skip): (String, &[&str]) = match kind {
        "github" | "gitlab" | "sourcehut" => {
            let mut base = format!("{kind}:{}/{}", encode(text("owner")), encode(text("repo")));
            let skip: &[&str] = if let Some(rev) = attrs.get("rev").and_then(Value::as_str) {
                base += &format!("/{rev}");
                &["type", "owner", "repo", "rev", "lastModified"]
            } else if let Some(name) = attrs.get("ref").and_then(Value::as_str) {
                base += &format!("/{}", encode(name));
                &["type", "owner", "repo", "ref", "lastModified"]
            } else {
                &["type", "owner", "repo", "lastModified"]
            };
            (base, skip)
        }
        "git" => (
            format!("git+{}", redact_url(text("url"))),
            &["type", "url", "lastModified", "narHash", "revCount"],
        ),
        "path" => (format!("path:{}", encode(text("path"))), &["type", "path"]),
        "tarball" | "file" => {
            let url = redact_url(text("url"));
            let url = url.as_str();
            let prefix = match (kind, names_archive(url)) {
                ("tarball", false) => "tarball+",
                ("file", true) => "file+",
                _ => "",
            };
            // Nix 2.36.1 does not show what an immutable link says about its commit.
            (
                format!("{prefix}{url}"),
                &["type", "url", "lastModified", "rev", "revCount"],
            )
        }
        "indirect" => {
            let mut base = format!("flake:{}", text("id"));
            for key in ["ref", "rev"] {
                if let Some(value) = attrs.get(key).and_then(Value::as_str) {
                    base += &format!("/{value}");
                }
            }
            (base, &["type", "id", "ref", "rev"])
        }
        other => (format!("{other}:"), &["type"]),
    };
    let shown = attrs
        .iter()
        .filter(|(key, _)| !skip.contains(&key.as_str()));
    let query: Vec<String> = shown
        .collect::<BTreeMap<_, _>>()
        .into_iter()
        .map(|(key, value)| format!("{}={}", encode(key), query_value(value)))
        .collect();
    if query.is_empty() {
        base
    } else {
        let separator = if base.contains('?') { '&' } else { '?' };
        format!("{base}{separator}{}", query.join("&"))
    }
}

/// [to_url] for a message, without a value that may be a secret.
pub(super) fn shown_url(attrs: &Attrs) -> String {
    let url = to_url(attrs);
    // A path has no user info or parameters, whatever is in its name.
    if attrs.get("type").and_then(Value::as_str) == Some("path") {
        return url;
    }
    jdix_core::redact::url(&url)
}

/// Whether these attributes have a text that [shown_url] hides.
pub(super) fn has_hidden(attrs: &Attrs) -> bool {
    shown_url(attrs) != to_url(attrs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn attrs(value: Value) -> Attrs {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn parses_reference_types() {
        let rev = "dd3cfcafd3168dacca0c76edcb40f60247041ade";
        for (url, expected) in [
            (
                format!("github:NixOS/nixpkgs/{rev}"),
                json!({"owner": "NixOS", "repo": "nixpkgs", "rev": rev, "type": "github"}),
            ),
            (
                "github:NixOS/nixpkgs/nixos-unstable".into(),
                json!({"owner": "NixOS", "ref": "nixos-unstable", "repo": "nixpkgs", "type": "github"}),
            ),
            (
                "github:o/r?ref=release/1.0&dir=sub".into(),
                json!({"dir": "sub", "owner": "o", "ref": "release/1.0", "repo": "r", "type": "github"}),
            ),
            (
                "git+file:///work/dep".into(),
                json!({"type": "git", "url": "file:///work/dep"}),
            ),
            (
                "git+https://example.com/a.git?ref=main&shallow=1".into(),
                json!({"ref": "main", "shallow": true, "type": "git", "url": "https://example.com/a.git"}),
            ),
            (
                "path:/work/dep".into(),
                json!({"path": "/work/dep", "type": "path"}),
            ),
            (
                "https://example.com/a.tar.gz".into(),
                json!({"type": "tarball", "url": "https://example.com/a.tar.gz"}),
            ),
            (
                "tarball+https://example.com/a".into(),
                json!({"type": "tarball", "url": "https://example.com/a"}),
            ),
            (
                "https://example.com/data.json".into(),
                json!({"type": "file", "url": "https://example.com/data.json"}),
            ),
            (
                "nixpkgs".into(),
                json!({"id": "nixpkgs", "type": "indirect"}),
            ),
            (
                "flake:nixpkgs/nixos-24.05".into(),
                json!({"id": "nixpkgs", "ref": "nixos-24.05", "type": "indirect"}),
            ),
        ] {
            assert_eq!(parse(&url).unwrap(), attrs(expected), "{url}");
        }
    }

    #[test]
    fn rejects_malformed_references() {
        for url in [
            "github:o",
            "github:/r",
            "github:/r/",
            "github:o/r/main?ref=x",
            "github:o/r?rev=abc",
            "git+ftp://x",
            "path:./rel",
            "./rel",
            "github:o/r?foo=1",
            "git+https://x?shallow=yes",
            "github:o/r#x",
        ] {
            assert!(parse(url).is_err(), "{url}");
        }
    }

    #[test]
    fn github_refs_may_contain_slashes() {
        let expected =
            attrs(json!({"owner": "o", "ref": "release/1.0", "repo": "r", "type": "github"}));
        assert_eq!(parse("github:o/r/release/1.0").unwrap(), expected);
        assert_eq!(parse("github:o/r?ref=release/1.0").unwrap(), expected);
        assert_eq!(to_url(&expected), "github:o/r/release/1.0");
        assert!(parse("github:o/r/release/1.0?ref=x").is_err());
    }

    #[test]
    fn forge_urls_can_name_only_the_default_host() {
        for (url, plain) in [
            ("github://github.com/o/r/main", "github:o/r/main"),
            ("gitlab://gitlab.com/o/r?ref=main", "gitlab:o/r?ref=main"),
            ("sourcehut://git.sr.ht/~o/r", "sourcehut:~o/r"),
        ] {
            assert_eq!(parse(url).unwrap(), parse(plain).unwrap(), "{url}");
        }
        for url in [
            "github://example.org/o/r",
            "github://user@github.com/o/r",
            "github://github.com:443/o/r",
            "github://github.com",
            "github://github.com/o",
            "github://o/r",
            "github://o/r/main",
            "gitlab://github.com/o/r",
            "sourcehut://hg.sr.ht/~o/r",
        ] {
            assert!(parse(url).is_err(), "{url}");
        }
        let err = parse("github://o/r").unwrap_err().to_string();
        assert!(err.contains("'github://o/r': a host follows '//'"), "{err}");
        assert!(err.contains("'github:OWNER/REPO'") && err.contains("'github.com'"));
    }

    #[test]
    fn no_error_for_a_host_shows_a_secret() {
        for (forge, host) in [
            ("github", "github.com"),
            ("gitlab", "gitlab.com"),
            ("sourcehut", "git.sr.ht"),
        ] {
            for user in [
                "SECRET@",
                "SECRET/x@",
                "SECRET?x@",
                "SECRET#x@",
                "SECRET/x%40",
                "user:SECRET@",
                "user:SECRET/x@",
                "user:SECRET/x/y@z@",
                "user:12/SECRET@",
                "[SECRET]/x@",
                "[::1]/SECRET@",
            ] {
                for reference in [
                    format!("{forge}://{user}{host}/o/r"),
                    format!("{forge}://{user}[::1]/o/r"),
                    format!("{forge}:o/r?host=user:SECRET/x@{host}"),
                    format!("{forge}:o/r?ref=a..b&host=user:SECRET@{host}"),
                    format!("{forge}:o/r?ref=main&host=SECRET/x%40[::1]"),
                    format!("{forge}:o/r?ref=user%3ASECRET%40{host}"),
                    format!("{forge}:o/r?ref=user:SECRET"),
                    format!("{forge}:o/r/user:SECRET@{host}"),
                    format!("{forge}:o/r/user:SECRET"),
                    format!("{forge}:o/r/user%3ASECRET%40{host}"),
                    format!("{forge}:o/r/SECRET@{host}/..?host=x:1"),
                    format!("{forge}:o/r?rev=user%3ASECRET%40{host}"),
                    format!("{forge}:o/r?dir=user%3ASECRET%40{host}&rev=x"),
                    format!("git+https://{host}/o?ref=user%3ASECRET%40{host}"),
                    format!("git+https://{host}/o?rev=user%3ASECRET%40{host}"),
                    format!("git+https://{host}/o?ref=a..b&dir=user%3ASECRET%40h"),
                ] {
                    let err = parse(&reference).unwrap_err();
                    let shown = format!("{err} {err:?}");
                    assert!(!shown.contains("SECRET"), "{reference}: {shown}");
                }
            }
        }
    }

    /// Nix 2.36.0 refuses each of these names before it requests anything.
    #[test]
    fn names_that_nix_refuses_are_refused() {
        let refs = [
            "main/",
            "a//b",
            "/main",
            "..",
            "a..b",
            "main.lock",
            ".a",
            "a/.b",
            "-a",
            "@",
            "a@%7Bb",
            "a.",
            "a%20b",
            "a:b",
            "",
        ];
        for name in refs {
            for url in ["github:o/r", "gitlab:o/r", "git+https://example.org/r"] {
                let err = parse(&format!("{url}?ref={name}")).unwrap_err().to_string();
                assert!(err.contains("not a valid branch or tag name"), "{err}");
                // An ordinary name is quoted.
                let quoted = if name.contains(['@', ':']) {
                    "'***'".to_owned()
                } else {
                    format!("'{}'", name.replace("%20", " "))
                };
                assert!(err.contains(&quoted), "{err}");
            }
        }
        for name in [
            "main",
            "HEAD",
            "refs/pull/1/head",
            "a_b",
            "a+b",
            "a%23b",
            "v1.0",
            "a@b",
            "a-",
        ] {
            parse(&format!("github:o/r?ref={name}")).unwrap();
        }
        for host in ["", "//x", "x:443", "u@x", "x%2Fy"] {
            let url = format!("github:o/r?host={host}");
            let err = parse(&url).unwrap_err().to_string();
            assert!(err.contains("not a valid host"), "{err}");
            let mut given = attrs(json!({"type": "github", "owner": "o", "repo": "r"}));
            given.insert("host".into(), host.replace("%2F", "/").into());
            assert!(check_attrs("t", &given).is_err());
        }
        parse("github:o/r?host=git.example.org").unwrap();
        // Nix drops an empty directory. In a flake, evaluation could not read the lock.
        assert_eq!(
            parse("github:o/r?dir=").unwrap(),
            parse("github:o/r").unwrap()
        );
        let empty = attrs(json!({"type": "github", "owner": "o", "repo": "r", "dir": ""}));
        assert!(check_attrs("t", &empty).is_err());
    }

    /// Each pair has the same `original` in a lock by Nix 2.36.0.
    #[test]
    fn empty_segments_of_a_forge_path_are_ignored() {
        for (forge, owner, host) in [
            ("github", "o", "github.com"),
            ("gitlab", "o", "gitlab.com"),
            ("sourcehut", "~o", "git.sr.ht"),
        ] {
            for path in [
                format!("/{owner}/r"),
                format!("///{owner}/r"),
                format!("////{owner}/r"),
                format!("{owner}//r"),
                format!("{owner}/r/"),
                format!("/{owner}//r//"),
                format!("//{host}//{owner}/r"),
            ] {
                for (rest, plain) in [
                    ("", ""),
                    ("/main", "/main"),
                    ("//main/", "/main"),
                    ("/a//b", "/a/b"),
                    ("?ref=main", "/main"),
                    ("?dir=sub", "?dir=sub"),
                    ("?dir=sub&ref=main", "/main?dir=sub"),
                ] {
                    let url = format!("{forge}:{path}{rest}");
                    let plain = format!("{forge}:{owner}/r{plain}");
                    assert_eq!(parse(&url).unwrap(), parse(&plain).unwrap(), "{url}");
                }
                let rev = "0123456789abcdef0123456789abcdef01234567";
                let pinned = parse(&format!("{forge}:{path}//{rev}/")).unwrap();
                assert_eq!(pinned["rev"], rev);
                assert!(!pinned.contains_key("ref"));
                assert!(parse(&format!("{forge}:{path}/main?ref=main")).is_err());
            }
            // Without `//` before it, the host would be the owner.
            assert_eq!(
                parse(&format!("{forge}:/{host}/{owner}/r")).unwrap(),
                attrs(json!({"owner": host, "ref": "r", "repo": owner, "type": forge}))
            );
        }
    }

    #[test]
    fn parameters_are_read_by_their_decoded_name() {
        let encode = |name: &str| {
            let (first, rest) = name.split_at(1);
            format!("%{:02x}{rest}", first.as_bytes()[0])
        };
        for base in [
            "github:o/r",
            "git+https://example.com/r",
            "git+file:///r",
            "path:/r",
            "https://example.com/a.tar.gz",
            "tarball+https://example.com/a",
            "https://example.com/a",
            "file+https://example.com/a",
        ] {
            for (name, value) in [("narHash", "sha256-AAAA"), ("dir", "sub")] {
                let other = encode(name);
                let plain = parse(&format!("{base}?{name}={value}")).unwrap();
                assert_eq!(plain[name], value, "{base}");
                assert_eq!(parse(&format!("{base}?{other}={value}")).unwrap(), plain);
                for query in [
                    format!("{name}={value}&{other}={value}"),
                    format!("{other}={value}&{name}=x"),
                    format!("{name}={value}&{name}={value}"),
                ] {
                    let text = format!("{base}?{query}");
                    for err in [
                        parse(&text).unwrap_err(),
                        reference_parameters(&text).unwrap_err(),
                    ] {
                        assert!(err.to_string().contains("repeated"), "{text}: {err}");
                    }
                }
            }
            assert!(parse(&format!("{base}?narHash")).is_err());
        }
    }

    // Any other parameter of a download is the server's, in the form that Nix sends.
    #[test]
    fn a_download_keeps_only_the_parameters_of_the_server() {
        for base in ["https://example.com/a.tar.gz", "https://example.com/a"] {
            let kept = parse(&format!("{base}?b=1&dir=sub&a=%2F")).unwrap();
            assert_eq!(kept["url"], format!("{base}?a=/&b=1"));
            assert_eq!(kept["dir"], "sub");
            // No warning says that one is ignored on the command line.
            let twice = format!("{base}?b=1&a=%2F&b=2");
            assert_eq!(parse(&twice).unwrap()["url"], twice);
            for name in ["rev", "revCount", "lastModified", "name", "unpack", "url"] {
                let err = parse(&format!("{base}?{name}=1")).unwrap_err().to_string();
                assert!(err.contains(&format!("parameter '{name}'")), "{err}");
            }
        }
    }

    #[test]
    fn a_url_nar_hash_pins_tarballs_and_files() {
        let hash = "sha256-AAAA+A==";
        for (url, expected) in [
            (
                "https://example.com/a.tar.gz?narHash=sha256-AAAA%2BA%3D%3D",
                json!({"narHash": hash, "type": "tarball", "url": "https://example.com/a.tar.gz"}),
            ),
            (
                "tarball+https://example.com/a?x=1&narHash=sha256-AAAA%2BA%3D%3D&y=2",
                json!({"narHash": hash, "type": "tarball", "url": "https://example.com/a?x=1&y=2"}),
            ),
            (
                "file+https://example.com/a.tar.gz?narHash=sha256-AAAA%2BA%3D%3D",
                json!({"narHash": hash, "type": "file", "url": "https://example.com/a.tar.gz"}),
            ),
            (
                "https://example.com/data.json?v=2&narHash=sha256-AAAA%2BA%3D%3D",
                json!({"narHash": hash, "type": "file", "url": "https://example.com/data.json?v=2"}),
            ),
        ] {
            let parsed = parse(url).unwrap();
            assert_eq!(parsed, attrs(expected), "{url}");
            assert_eq!(parse(&to_url(&parsed)).unwrap(), parsed, "{url}");
        }
        assert!(parse("https://example.com/a.tar.gz?narHash=x&narHash=y").is_err());
    }

    #[test]
    fn the_null_device_is_the_only_local_file() {
        for url in ["file:///dev/null", "file:/dev/null"] {
            for (query, expected) in [
                ("", json!({"type": "file", "url": url})),
                (
                    "?narHash=sha256-AAAA%2BA%3D%3D",
                    json!({"narHash": "sha256-AAAA+A==", "type": "file", "url": url}),
                ),
            ] {
                for prefix in ["", "file+"] {
                    let reference = format!("{prefix}{url}{query}");
                    let parsed = parse(&reference).unwrap();
                    assert_eq!(parsed, attrs(expected.clone()), "{reference}");
                    assert_eq!(parse(&to_url(&parsed)).unwrap(), parsed, "{reference}");
                }
            }
        }
        for url in [
            "file:///dev/null?x=1",
            "file:///dev/null/",
            "file:///dev/./null",
            "file://localhost/dev/null",
            "file:///etc/hostname",
            "file:dev/null",
            "tarball+file:///dev/null",
        ] {
            for prefix in ["", "file+"] {
                assert!(parse(&format!("{prefix}{url}")).is_err(), "{prefix}{url}");
            }
        }
    }

    #[test]
    fn messages_hide_url_credentials() {
        for (url, expected) in [
            ("https://example.com/a@b", "https://example.com/a@b"),
            ("git+https://user:secret@h/r", "git+https://***@h/r"),
            (
                "git+https://tok@h:1/r?ref=a@b",
                "git+https://***@h:1/r?ref=a@b",
            ),
            ("git+https://user:pass/secret@h/r", "git+https://***@h/r"),
            ("github:o/r", "github:o/r"),
        ] {
            assert_eq!(redact_url(url), expected, "{url}");
        }
        let err = parse("git+https://user:secret@example.com/r?rev=abc").unwrap_err();
        assert!(!err.to_string().contains("secret"), "{err}");
        let locked = attrs(json!({"type": "git", "url": "https://user:secret@example.com/r"}));
        assert_eq!(to_url(&locked), "git+https://***@example.com/r");
        let locked = attrs(json!({"type": "tarball", "url": "https://user:secret@example.com/a"}));
        assert_eq!(to_url(&locked), "tarball+https://***@example.com/a");
    }

    #[test]
    fn a_url_and_json_have_sorted_attributes_whatever_the_map_has() {
        // With serde_json's `preserve_order`, `test:json-order` in mise.toml, the
        // map keeps this order.
        let locked = attrs(json!({
            "url": "https://example.com/r", "type": "git", "shallow": true, "rev": "26a6", "dir": "a",
        }));
        let url = "git+https://example.com/r?dir=a&rev=26a6&shallow=1";
        assert_eq!(to_url(&locked), url);
        let fetched = super::super::Prefetched {
            locked: Value::Object(locked),
            original: json!({ "type": "indirect", "id": "x" }),
            nar_hash: "h".into(),
            store_path: "p".into(),
        };
        assert_eq!(
            fetched.json(),
            r#"{"hash":"h","locked":{"dir":"a","rev":"26a6","shallow":true,"type":"git","url":"https://example.com/r"},"original":{"id":"x","type":"indirect"},"storePath":"p"}"#
        );
    }

    #[test]
    fn renders_locked_urls_as_upstream_messages_do() {
        // Recorded from Nix 2.36.1 lock messages.
        let github = attrs(json!({
            "lastModified": 1796288735,
            "narHash": "sha256-T8KUB70oTLD9fjeCP0yS2gNVD4FiVTParnFUtZy42oI=",
            "owner": "NixOS",
            "repo": "nixpkgs",
            "rev": "dd3cfcafd3168dacca0c76edcb40f60247041ade",
            "type": "github"
        }));
        assert_eq!(
            to_url(&github),
            "github:NixOS/nixpkgs/dd3cfcafd3168dacca0c76edcb40f60247041ade?narHash=sha256-T8KUB70oTLD9fjeCP0yS2gNVD4FiVTParnFUtZy42oI%3D"
        );
        let git = attrs(json!({
            "lastModified": 1797707685,
            "narHash": "sha256-8nlXeX5WBkeew456O4lP0fADc3HMg1rKCe7dK3UFwe0=",
            "ref": "refs/heads/main",
            "rev": "26a6c301df7e4765e0bc4fbf2124c8b63fe7addf",
            "revCount": 1,
            "type": "git",
            "url": "file:///work/dep"
        }));
        assert_eq!(
            to_url(&git),
            "git+file:///work/dep?ref=refs/heads/main&rev=26a6c301df7e4765e0bc4fbf2124c8b63fe7addf"
        );
        let path = attrs(json!({
            "lastModified": 1797707732,
            "narHash": "sha256-MCwoPIZg8moR7ULi149Izm/YwaR6RTo6HYy0dLu/8R0=",
            "path": "/work/dep",
            "type": "path"
        }));
        assert_eq!(
            to_url(&path),
            "path:/work/dep?lastModified=1797707732&narHash=sha256-MCwoPIZg8moR7ULi149Izm/YwaR6RTo6HYy0dLu/8R0%3D"
        );
        let tarball = attrs(json!({
            "lastModified": 1,
            "narHash": "sha256-AAAA+A==",
            "rev": "0123456789abcdef0123456789abcdef01234567",
            "revCount": 9,
            "type": "tarball",
            "url": "https://example.com/a.tar.gz"
        }));
        assert_eq!(
            to_url(&tarball),
            "https://example.com/a.tar.gz?narHash=sha256-AAAA%2BA%3D%3D"
        );
    }
}
