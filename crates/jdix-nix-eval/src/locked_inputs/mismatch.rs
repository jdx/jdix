//! What to say about a lock that disagrees with a flake.nix.

use super::file::percent_decoded;
use super::wire::{Attrs, Input, Lock};
use crate::parse::{Binding, Expr, Named as Fields};
use std::fmt;

/// An input that a flake's `flake.nix` and the lock describe differently.
/// The paths are input names from the root flake. The sources are for messages:
/// credentials in them are hidden.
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
    /// differently, or if a new lock would lack the input as well.
    pub relock: bool,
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
            (Some(declared), Some(locked)) if self.relock => {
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
                write!(
                    f,
                    ": {owner} does not declare it, but flake.lock has {locked}"
                )
            }
        }
    }
}

impl InputMismatch {
    /// `path` is the input's, from the flake at `prefix`.
    pub(super) fn new(prefix: &[&str], path: &[&str]) -> Self {
        let owned = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
        Self {
            flake: owned(prefix),
            input: owned(&[prefix, path].concat()),
            declared: None,
            locked: None,
            relock: false,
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
        self.declared = declared(declaration, &self.flake, name);
        self.locked = edge.and_then(|edge| locked(edge, raw));
        self.relock = match (&self.declared, &self.locked) {
            (Some(declared), Some(locked)) => !same(declared, locked),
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

    /// The input that the flake itself declares, as in [super::Error::DeclarationMismatch].
    pub(super) fn name(&self) -> String {
        self.input[self.flake.len()].clone()
    }
}

fn locked(edge: &Input, raw: &Lock) -> Option<InputSource> {
    Some(match edge {
        Input::Follows(path) => InputSource::Follows(path.clone()),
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
        let below = text("follows")?.split('/').filter(|part| !part.is_empty());
        let path = flake.iter().cloned().chain(below.map(str::to_owned));
        return Some(InputSource::Follows(path.collect()));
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
fn reference<'a>(get: &dyn Fn(&str) -> Option<&'a str>) -> Option<String> {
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
    Some(jdix_core::redact::url(&url))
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
