//! What to say about a lock that disagrees with a flake.nix.

use super::file::percent_decoded;
use super::wire::{Attrs, Input, Lock};
use crate::parse::{Binding, Expr, Named as Fields};
use jdix_core::redact;
use std::fmt;

/// An input that a flake's `flake.nix` and the lock describe differently.
/// The paths are input names from the root flake. All of it is for messages:
/// credentials are hidden, also in the names.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct InputMismatch {
    /// The flake that declares the input. Empty for the root.
    pub flake: Vec<String>,
    /// The input, which can be further below `flake` if that overrides it.
    pub input: Vec<String>,
    /// `None` if the flake.nix does not declare the input.
    pub declared: Option<InputSource>,
    /// `None` if the lock does not have the input.
    pub locked: Option<InputSource>,
    /// Whether an entry made from the declarations of `flake` replaces the
    /// one in the lock. Not so if both are the same source, spelled
    /// differently, if jdix cannot lock the declared one, or if a new lock
    /// would lack the input as well.
    pub relock: bool,
    // The flake.nix declares the input. If `declared` is `None`, it lacks a part.
    declares: bool,
}

/// Where an input comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum InputSource {
    Reference(String),
    /// The path of another input, from the root flake.
    Follows(Vec<String>),
}

impl fmt::Display for InputSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reference(url) => write!(f, "{url:?}"),
            Self::Follows(path) => write!(f, "follows {:?}", path.join("/")),
        }
    }
}

impl fmt::Display for InputMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "input {:?} does not match its lock declaration",
            self.input.join("/")
        )?;
        let owner = match self.flake.as_slice() {
            [] => "flake.nix".to_owned(),
            path => format!("the flake.nix of {:?}", path.join("/")),
        };
        match (&self.declared, &self.locked) {
            (Some(declared), Some(locked)) if !same(declared, locked) => {
                write!(f, ": {owner} has {declared}, but flake.lock has {locked}")
            }
            (Some(_), Some(_)) | (None, None) => Ok(()),
            (Some(declared), None) => {
                write!(
                    f,
                    ": {owner} has {declared}, but flake.lock does not have it"
                )
            }
            (None, Some(locked)) => {
                let lacks = match self.declares {
                    true => "fully say where it comes from",
                    false => "declare it",
                };
                write!(f, ": {owner} does not {lacks}, but flake.lock has {locked}")
            }
        }
    }
}

impl InputMismatch {
    /// `path` is the input's, from the flake at `prefix`.
    pub(super) fn new(prefix: &[&str], path: &[&str]) -> Self {
        let owned = |names: &[&str]| names.iter().map(|name| redact::named(name)).collect();
        Self {
            flake: owned(prefix),
            input: owned(&[prefix, path].concat()),
            declared: None,
            locked: None,
            relock: false,
            declares: false,
        }
    }

    /// Say what `declaration` and `edge` have.
    pub(super) fn compare(
        mut self,
        declaration: &Fields,
        edge: Option<&Input>,
        raw: &Lock,
    ) -> Self {
        let name = self.input.last().map_or("", String::as_str);
        self.declares = true;
        self.declared = declared(declaration, &self.flake, name);
        self.locked = edge.and_then(|edge| locked(edge, raw));
        self.relock = match (&self.declared, &self.locked) {
            (Some(declared), Some(locked)) => self.lockable() && !same(declared, locked),
            _ => false,
        };
        self
    }

    /// The flake.nix does not have the input at all.
    pub(super) fn undeclared(mut self, edge: &Input, raw: &Lock) -> Self {
        self.locked = locked(edge, raw);
        self.relock = true;
        self
    }

    /// Whether jdix may be able to lock what is declared. It does not look up
    /// the names of a registry, and only a mistake makes a URL, which can be
    /// hidden here, the name of an input or something to follow.
    pub(super) fn lockable(&self) -> bool {
        let names = |path: &[String]| !path.iter().any(|name| name.contains([':', '@', '*']));
        names(&self.input)
            && match &self.declared {
                Some(InputSource::Reference(url)) => {
                    let base = url.split(['?', '#']).next().unwrap_or(url);
                    match base.split_once(':') {
                        Some((scheme, _)) => !scheme.eq_ignore_ascii_case("flake"),
                        None => base.starts_with(['/', '.']),
                    }
                }
                Some(InputSource::Follows(path)) => names(path),
                None => false,
            }
    }

    /// The input that the flake itself declares, as in [super::Error::DeclarationMismatch].
    pub(super) fn name(&self) -> String {
        self.input[self.flake.len()].clone()
    }
}

// `text` without its credentials, if it has any.
fn shown(text: &str) -> Option<String> {
    let hidden = redact::url(text);
    (hidden != text).then_some(hidden)
}

fn locked(edge: &Input, raw: &Lock) -> Option<InputSource> {
    Some(match edge {
        Input::Follows(path) => match shown(&path.join("/")) {
            Some(hidden) => InputSource::Follows(vec![hidden]),
            None => InputSource::Follows(path.clone()),
        },
        Input::Direct(id) => {
            let original: &Attrs = raw.nodes.get(id)?.original.as_ref()?;
            InputSource::Reference(reference(&|key| original.get(key)?.as_str())?)
        }
    })
}

// None for anything but literals, which have no meaning here.
fn declared(declaration: &Fields, flake: &[String], name: &str) -> Option<InputSource> {
    let expr = |key: &str| match declaration.get(key) {
        Some((Binding::Value(expr), _)) => Some(expr),
        _ => None,
    };
    let text = |key: &str| match expr(key)? {
        Expr::String(text) => Some(&**text),
        _ => None,
    };
    if declaration.contains_key("follows") {
        let text = text("follows")?;
        // A URL here is a mistake. Its parts would not look like one.
        let below = shown(text).map_or_else(
            || {
                let parts = text.split('/').filter(|part| !part.is_empty());
                parts.map(str::to_owned).collect()
            },
            |hidden| vec![hidden],
        );
        return Some(InputSource::Follows([flake, &below].concat()));
    }
    let url = if let Some(Expr::Path(path)) = expr("url") {
        format!("path:{}", path.relative_to_importer())
    } else if declaration.contains_key("url") || declaration.contains_key("type") {
        reference(&text)?
    } else {
        format!("flake:{name}")
    };
    Some(InputSource::Reference(url))
}

// The attributes of a reference as a URL, without credentials.
pub(super) fn reference<'a>(get: &dyn Fn(&str) -> Option<&'a str>) -> Option<String> {
    let mut url = match (get("type"), get("url")) {
        (None | Some("tarball" | "file"), Some(url)) => url.to_owned(),
        (Some(kind), Some(url)) => format!("{kind}+{url}"),
        (Some("indirect"), None) => format!("flake:{}", get("id")?),
        (Some("path"), None) => format!("path:{}", get("path")?),
        (Some(forge), None) => format!("{forge}:{}/{}", get("owner")?, get("repo")?),
        (None, None) => return None,
    };
    let in_path = get("url").is_none();
    for key in ["ref", "rev"] {
        if in_path && let Some(pin) = get(key) {
            url.push('/');
            url.push_str(pin);
        }
    }
    for key in ["ref", "rev", "dir", "host"] {
        if let Some(value) = get(key).filter(|_| !in_path || matches!(key, "dir" | "host")) {
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str(&format!("{key}={value}"));
        }
    }
    Some(redact::url(&url))
}

// Whether both may name one source. It is better to call two sources the same
// than to promise that a new lock differs.
fn same(a: &InputSource, b: &InputSource) -> bool {
    match (a, b) {
        (InputSource::Reference(a), InputSource::Reference(b)) => plain(a) == plain(b),
        _ => a == b,
    }
}

// Without case, slashes and the places where a pin and options can stand.
fn plain(url: &str) -> Vec<String> {
    let url = percent_decoded(url).unwrap_or_else(|| url.to_owned());
    let url = url.to_ascii_lowercase();
    let mut parts: Vec<String> = url
        .split(['/', '?', '&', '#', ':', '+'])
        .map(|part| {
            let pin = ["ref=", "rev="]
                .iter()
                .find_map(|key| part.strip_prefix(key));
            pin.unwrap_or(part).to_owned()
        })
        .filter(|part| {
            !matches!(
                part.as_str(),
                "" | "." | "flake" | "path" | "tarball" | "file"
            )
        })
        .collect();
    parts.sort();
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_field_has_a_credential() {
        let url = "https://user:hunter2@h.example/x";
        let raw: Lock = serde_json::from_value(serde_json::json!({
            "version": 7, "root": "root", "nodes": {"root": {}},
        }))
        .unwrap();
        for path in [
            url.split('/').map(str::to_owned).collect(),
            vec![url.to_owned()],
            vec!["user:hunter2@h.example".to_owned(), "x".to_owned()],
        ] {
            let mismatch = InputMismatch::new(&[url], &[url]);
            let mismatch = mismatch.undeclared(&Input::Follows(path), &raw);
            for shown in [format!("{mismatch:?}"), mismatch.to_string()] {
                assert!(!shown.contains("hunter2"), "{shown}");
                assert!(shown.contains("***"), "{shown}");
            }
        }
        let kept = Input::Follows(vec!["a".into(), "b".into()]);
        let kept = InputMismatch::new(&[], &["pkg@1"]).undeclared(&kept, &raw);
        assert_eq!(kept.input, ["pkg@1"]);
        let path = ["a", "b"].map(str::to_owned).to_vec();
        assert_eq!(kept.locked, Some(InputSource::Follows(path)));
    }
}
