//! Flake references and installables, as typed on the command line.
use crate::{Error, Result};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Where a flake comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlakeRef {
    /// A local directory. `git` is None to detect a Git worktree, Some(false)
    /// for `path:` and Some(true) for `git+file:`.
    Local { path: PathBuf, git: Option<bool> },
    /// `github:owner/repo[/ref-or-rev]`.
    GitHub {
        owner: String,
        repo: String,
        reference: Option<String>,
        params: BTreeMap<String, String>,
    },
    /// A registry name such as `nixpkgs`.
    Indirect {
        id: String,
        reference: Option<String>,
    },
    /// Any other scheme, kept verbatim for the error message.
    Other(String),
}

/// Which outputs of a derivation to use: `^out,dev` or `^*`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outputs {
    Default,
    All,
    Names(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Installable {
    Flake {
        flake: FlakeRef,
        attr: String,
        outputs: Outputs,
    },
    /// A store path, `/nix/store/<hash>-<name>`.
    StorePath(String),
}

pub fn parse_flake(text: &str) -> Result<FlakeRef> {
    if let Some(rest) = text.strip_prefix("path:") {
        return Ok(FlakeRef::Local {
            path: PathBuf::from(strip_query(rest)),
            git: Some(false),
        });
    }
    if let Some(rest) = text.strip_prefix("git+file://") {
        return Ok(FlakeRef::Local {
            path: PathBuf::from(strip_query(rest)),
            git: Some(true),
        });
    }
    if let Some(rest) = text.strip_prefix("github:") {
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        let mut parts = path.splitn(3, '/');
        let owner = parts.next().unwrap_or_default();
        let repo = parts.next().unwrap_or_default();
        if owner.is_empty() || repo.is_empty() {
            return Err(Error::msg(format!(
                "'{text}' is not a valid flake reference"
            )));
        }
        return Ok(FlakeRef::GitHub {
            owner: owner.into(),
            repo: repo.into(),
            reference: parts.next().map(str::to_owned),
            params: params(query),
        });
    }
    if text.starts_with('.') || text.starts_with('/') || text.starts_with('~') {
        let path = if let Some(rest) = text.strip_prefix("~/") {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rest)
        } else {
            PathBuf::from(text)
        };
        return Ok(FlakeRef::Local { path, git: None });
    }
    if text.contains(':') {
        return Ok(FlakeRef::Other(text.to_owned()));
    }
    let (id, reference) = match text.split_once('/') {
        Some((id, r)) => (id, Some(r.to_owned())),
        None => (text, None),
    };
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(Error::msg(format!(
            "'{text}' is not a valid flake reference"
        )));
    }
    Ok(FlakeRef::Indirect {
        id: id.to_owned(),
        reference,
    })
}

fn strip_query(text: &str) -> &str {
    text.split_once('?').map_or(text, |(path, _)| path)
}

fn params(query: &str) -> BTreeMap<String, String> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

/// Parse `flake#attr^outputs` or a store path. A bare path or flake
/// reference without `#` selects the default attribute.
pub fn parse_installable(text: &str) -> Result<Installable> {
    if text.starts_with("/nix/store/") && !text.contains('#') {
        return Ok(Installable::StorePath(text.to_owned()));
    }
    let (flake, fragment) = match text.split_once('#') {
        Some((flake, fragment)) => (flake, fragment),
        None => (text, ""),
    };
    let flake = if flake.is_empty() { "." } else { flake };
    let (attr, outputs) = match fragment.rsplit_once('^') {
        Some((attr, "*")) => (attr, Outputs::All),
        Some((attr, names)) => (
            attr,
            Outputs::Names(names.split(',').map(str::to_owned).collect()),
        ),
        None => (fragment, Outputs::Default),
    };
    Ok(Installable::Flake {
        flake: parse_flake(flake)?,
        attr: percent_decode(attr),
        outputs,
    })
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(&[hi, lo]) = bytes.get(i + 1..i + 3)
            && hi.is_ascii_hexdigit()
            && lo.is_ascii_hexdigit()
        {
            let digit = |b: u8| (b as char).to_digit(16).unwrap_or(0) as u8;
            out.push(digit(hi) << 4 | digit(lo));
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installables() {
        assert_eq!(
            parse_installable(".#hello").unwrap(),
            Installable::Flake {
                flake: FlakeRef::Local {
                    path: ".".into(),
                    git: None
                },
                attr: "hello".into(),
                outputs: Outputs::Default
            }
        );
        let Installable::Flake { outputs, attr, .. } = parse_installable(".#multi^*").unwrap()
        else {
            panic!()
        };
        assert_eq!((attr.as_str(), outputs), ("multi", Outputs::All));
        let Installable::Flake { outputs, .. } = parse_installable("#x^out,dev").unwrap() else {
            panic!()
        };
        assert_eq!(outputs, Outputs::Names(vec!["out".into(), "dev".into()]));
        assert_eq!(
            parse_installable("/nix/store/abc-x").unwrap(),
            Installable::StorePath("/nix/store/abc-x".into())
        );
    }

    #[test]
    fn flake_refs() {
        assert_eq!(
            parse_flake("nixpkgs").unwrap(),
            FlakeRef::Indirect {
                id: "nixpkgs".into(),
                reference: None
            }
        );
        assert!(matches!(
            parse_flake("github:NixOS/nixpkgs/nixos-unstable").unwrap(),
            FlakeRef::GitHub { reference: Some(r), .. } if r == "nixos-unstable"
        ));
        assert!(matches!(
            parse_flake("git+file:///work/dep?ref=main").unwrap(),
            FlakeRef::Local { git: Some(true), path } if path == *"/work/dep"
        ));
        assert!(matches!(
            parse_flake("gitlab:a/b").unwrap(),
            FlakeRef::Other(_)
        ));
    }
}
