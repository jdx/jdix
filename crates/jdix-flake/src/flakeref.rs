//! Flake references and installables, as typed on the command line.
use crate::{Error, Result};
use jdix_core::redact;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A reference for a message, without what may be a secret in its URL. An `@`
/// alone does not make a URL of a word like `nixpkgs@24.05`.
pub(crate) fn shown(reference: &str) -> String {
    if reference.contains(':') {
        redact::url(reference)
    } else {
        redact::query(reference)
    }
}

/// Where a flake comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlakeRef {
    /// A local directory. `git` is None to detect a Git worktree, Some(false)
    /// for `path:` and Some(true) for `git+file:`. `params` is the query of
    /// a `path:` or `git+file:` URL, such as `ref` and `rev`, as written, or
    /// that of a plain path, such as `.?dir=sub`. Names are decoded.
    Local {
        path: PathBuf,
        git: Option<bool>,
        params: BTreeMap<String, String>,
    },
    /// `github:owner/repo[/ref-or-rev]`.
    GitHub {
        owner: String,
        repo: String,
        reference: Option<String>,
        params: BTreeMap<String, String>,
        raw_query: Option<String>,
    },
    /// A registry name such as `nixpkgs`.
    Indirect {
        id: String,
        reference: Option<String>,
    },
    /// A remote URL (`git+https://`, `https://`, `tarball+https://`, etc.).
    Remote(String),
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

/// Parse a flake reference. `~/` at the start of a path expands to `home`;
/// without one, such a reference is an error. The environment is not read.
pub fn parse_flake(text: &str, home: Option<&Path>) -> Result<FlakeRef> {
    for (prefix, git) in [("path:", false), ("git+file://", true)] {
        if let Some(rest) = text.strip_prefix(prefix) {
            let path = rest.split('?').next().unwrap_or(rest);
            return Ok(FlakeRef::Local {
                path: PathBuf::from(path),
                git: Some(git),
                params: jdix_nix_build::reference_parameters(text)?,
            });
        }
    }
    if let Some(rest) = text.strip_prefix("github:") {
        let (path, raw_query) = match rest.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (rest, None),
        };
        let parts = jdix_nix_eval::locked_inputs::forge_path("github", path).map_err(|err| {
            Error::msg(format!(
                "'{}' is not a valid flake reference: {err}",
                shown(text)
            ))
        })?;
        let [owner, repo, named @ ..] = parts.as_slice() else {
            return Err(Error::msg(format!(
                "'{}' is not a valid flake reference",
                shown(text)
            )));
        };
        return Ok(FlakeRef::GitHub {
            owner: (*owner).into(),
            repo: (*repo).into(),
            reference: (!named.is_empty()).then(|| named.join("/")),
            // Resolving the reference checks them.
            params: params(raw_query.unwrap_or_default()),
            raw_query: raw_query.map(str::to_owned),
        });
    }
    if text.starts_with(['.', '/', '~']) || text.starts_with("?dir=") {
        // Without a value it is part of a file name.
        let (text, params) = match text.split_once('?') {
            Some((path, query)) if query.contains('=') => {
                (path, jdix_nix_build::reference_parameters(text)?)
            }
            _ => (text, BTreeMap::new()),
        };
        let text = if text.is_empty() { "." } else { text };
        let path = match text.strip_prefix('~') {
            Some(rest) => {
                let rest = match rest.strip_prefix('/') {
                    Some(rest) => rest,
                    None if rest.is_empty() => "",
                    None => {
                        return Err(Error::msg(format!(
                            "cannot expand '{text}': only '~/' names a home directory"
                        )));
                    }
                };
                let home = home.ok_or_else(|| {
                    Error::msg(format!(
                        "cannot expand '~' in '{text}': no home directory is known"
                    ))
                })?;
                home.join(rest)
            }
            None => PathBuf::from(text),
        };
        return Ok(FlakeRef::Local {
            path,
            git: None,
            params,
        });
    }
    if [
        "git+https://",
        "git+http://",
        "https://",
        "http://",
        "tarball+https://",
        "tarball+http://",
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix))
    {
        return Ok(FlakeRef::Remote(text.to_owned()));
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
            "'{}' is not a valid flake reference",
            shown(text)
        )));
    }
    Ok(FlakeRef::Indirect {
        id: id.to_owned(),
        reference,
    })
}

/// The built-in `nixpkgs` registry target when no ref or rev is given.
pub const BUILTIN_NIXPKGS_REF: &str = "nixpkgs-unstable";

impl FlakeRef {
    /// Resolve a remote flake reference (including the built-in `nixpkgs`
    /// registry alias) to the URL `jdix_nix_build::fetch_flake` accepts.
    /// Returns `Ok(None)` for local references, and `Err(Error::Unsupported)`
    /// for unsupported schemes or non-built-in registry names.
    pub fn remote_url(&self) -> Result<Option<String>> {
        match self {
            FlakeRef::Local { .. } => Ok(None),
            FlakeRef::GitHub {
                owner,
                repo,
                reference,
                raw_query,
                ..
            } => {
                let mut url = format!("github:{owner}/{repo}");
                if let Some(reference) = reference {
                    url.push('/');
                    url.push_str(reference);
                }
                if let Some(query) = raw_query {
                    url.push('?');
                    url.push_str(query);
                }
                Ok(Some(url))
            }
            FlakeRef::Indirect { id, reference } if id == "nixpkgs" => {
                let target = reference.as_deref().unwrap_or(BUILTIN_NIXPKGS_REF);
                Ok(Some(format!("github:NixOS/nixpkgs/{target}")))
            }
            FlakeRef::Indirect { id, .. } => Err(Error::Unsupported(format!(
                "flake registry lookups yet: '{id}'"
            ))),
            FlakeRef::Remote(url) => Ok(Some(url.clone())),
            FlakeRef::Other(text) => Err(Error::Unsupported(format!(
                "the flake reference '{}'",
                shown(text)
            ))),
        }
    }

    /// The `original` JSON object for an indirect registry reference (such as
    /// `nixpkgs`), or `None` for non-indirect references.
    pub fn indirect_original_json(&self) -> Option<serde_json::Value> {
        let FlakeRef::Indirect { id, reference } = self else {
            return None;
        };
        let mut m = serde_json::Map::new();
        m.insert("id".into(), id.clone().into());
        if let Some(r) = reference {
            let r = r.split('?').next().unwrap_or(r);
            let params = jdix_nix_build::reference_parameters(reference.as_deref().unwrap_or(r));
            for (name, value) in params.unwrap_or_default() {
                m.insert(name, percent_decode(&value).into());
            }
            let is_rev = r.len() == 40
                && r.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            m.insert(if is_rev { "rev" } else { "ref" }.into(), r.into());
        }
        m.insert("type".into(), "indirect".into());
        Some(serde_json::Value::Object(m))
    }
}

fn params(query: &str) -> BTreeMap<String, String> {
    query
        .split('&')
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

/// Parse `flake#attr^outputs` or a store path. A bare path or flake
/// reference without `#` selects the default attribute. `home` is as for
/// [parse_flake].
pub fn parse_installable(text: &str, home: Option<&Path>) -> Result<Installable> {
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
    // The `#` can be in a password. Then the text before it ends too early to tell,
    // and `shown` needs the whole of it.
    let in_user =
        flake.contains("://") && ["@", "%40", "%2540"].iter().any(|at| fragment.contains(at));
    if in_user && !valid_port(flake) {
        return Err(Error::msg(format!(
            "'{}' is not a valid flake reference",
            shown(text)
        )));
    }
    let flake = match parse_flake(flake, home) {
        Err(_) if in_user => {
            return Err(Error::msg(format!(
                "'{}' is not a valid flake reference",
                shown(text)
            )));
        }
        Ok(FlakeRef::Other(_)) if in_user => FlakeRef::Other(text.into()),
        other => other?,
    };
    Ok(Installable::Flake {
        flake,
        attr: percent_decode(attr),
        outputs,
    })
}

/// Whether a `scheme://` URL can be requested as far as its port goes. In
/// `https://user:pass`, the port is the begin of a password.
fn valid_port(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return true;
    };
    // The `://` in `path:./a://b:c` or `./a://b:c` is a part of a local path.
    if scheme == "path" || scheme.contains([':', '/']) {
        return true;
    }
    let authority = rest.split(['/', '?']).next().unwrap_or(rest);
    let place = authority.rsplit('@').next().unwrap_or(authority);
    // The colons of an IPv6 address are in brackets.
    match place.rsplit(']').next().and_then(|end| end.split_once(':')) {
        Some((_, port)) => !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()),
        None => true,
    }
}

/// `text` with its percent-encoding decoded, as in a flake reference.
pub fn percent_decode(text: &str) -> String {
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
            parse_installable(".#hello", None).unwrap(),
            Installable::Flake {
                flake: FlakeRef::Local {
                    path: ".".into(),
                    git: None,
                    params: BTreeMap::new(),
                },
                attr: "hello".into(),
                outputs: Outputs::Default
            }
        );
        let Installable::Flake { outputs, attr, .. } =
            parse_installable(".#multi^*", None).unwrap()
        else {
            panic!()
        };
        assert_eq!((attr.as_str(), outputs), ("multi", Outputs::All));
        let Installable::Flake { outputs, .. } = parse_installable("#x^out,dev", None).unwrap()
        else {
            panic!()
        };
        assert_eq!(outputs, Outputs::Names(vec!["out".into(), "dev".into()]));
        assert_eq!(
            parse_installable("/nix/store/abc-x", None).unwrap(),
            Installable::StorePath("/nix/store/abc-x".into())
        );
    }

    #[test]
    fn flake_refs() {
        assert_eq!(
            parse_flake("nixpkgs", None).unwrap(),
            FlakeRef::Indirect {
                id: "nixpkgs".into(),
                reference: None
            }
        );
        assert!(matches!(
            parse_flake("github:NixOS/nixpkgs/nixos-unstable", None).unwrap(),
            FlakeRef::GitHub { reference: Some(r), .. } if r == "nixos-unstable"
        ));
        let rev = "26a6c301df7e4765e0bc4fbf2124c8b63fe7addf";
        assert_eq!(
            parse_flake(&format!("git+file:///work/dep?ref=main&rev={rev}"), None).unwrap(),
            FlakeRef::Local {
                path: "/work/dep".into(),
                git: Some(true),
                params: [("ref".into(), "main".into()), ("rev".into(), rev.into())].into(),
            }
        );
        assert!(matches!(
            parse_flake("gitlab:a/b", None).unwrap(),
            FlakeRef::Other(_)
        ));
    }

    #[test]
    fn a_password_with_a_hash_is_no_attribute() {
        for scheme in [
            "https",
            "git+https",
            "tarball+https",
            "HTTPS",
            "GitHub",
            "gitlab",
        ] {
            for at in ["@", "%40", "%2540"] {
                for part in [
                    "12#SECRET",
                    "#SECRET",
                    "SECRET#x",
                    "a/SECRET#b/SECRET",
                    "a?b#SECRET",
                ] {
                    let text = format!("{scheme}://user:{part}{at}h.example/x.tar.gz");
                    if part.starts_with("12") && scheme.to_lowercase().contains("http") {
                        // `user:12` can be a host with a port.
                        continue;
                    }
                    let shown = match parse_installable(&text, None) {
                        Err(err) => format!("{err} {err:?}"),
                        Ok(Installable::Flake { flake, attr, .. }) => {
                            let err = flake.remote_url().unwrap_err();
                            assert!(matches!(flake, FlakeRef::Other(_)), "{text} {attr}");
                            format!("{err} {err:?}")
                        }
                        other => panic!("{other:?}"),
                    };
                    assert!(!shown.contains("SECRET"), "{text}: {shown}");
                }
            }
        }
        // An ordinary attribute can have an `@`.
        for flake in [
            "https://h.example/x.tar.gz",
            "https://h.example:8443/x.tar.gz",
            "https://[::1]:8443/x.tar.gz",
            "https://h.example",
            "git+https://u@h.example/x",
            "git+file:///a:b/c",
            "github:o/r",
            "path:/a:b",
            "path:./a://b:src",
            "./a://b:src",
        ] {
            let text = format!("{flake}#\"pkg@1:2\"");
            match parse_installable(&text, None).unwrap() {
                Installable::Flake { attr, .. } => assert_eq!(attr, "\"pkg@1:2\"", "{flake}"),
                other => panic!("{other:?}"),
            }
        }
    }

    // As Nix 2.36.0 reads them.
    #[test]
    fn empty_components_of_a_github_path_are_ignored() {
        let url = |text: &str| parse_flake(text, None).unwrap().remote_url().unwrap();
        for (text, plain) in [
            ("github:/o/r/main", "github:o/r/main"),
            ("github:o//r//main/", "github:o/r/main"),
            ("github:///o/r", "github:o/r"),
            ("github://github.com/o/r/a//b?dir=x", "github:o/r/a/b?dir=x"),
            ("github:o/r/?ref=main", "github:o/r?ref=main"),
        ] {
            assert_eq!(url(text).as_deref(), Some(plain), "{text}");
        }
        for text in ["github:", "github:o", "github:o/", "github://github.com/o"] {
            assert!(parse_flake(text, None).is_err(), "{text}");
        }
        for text in [
            "github://o/r",
            "github://example.org/o/r",
            "github://github.com:443/o/r",
        ] {
            let err = parse_flake(text, None).unwrap_err().to_string();
            let expected = format!("'{text}' is not a valid flake reference: a host follows '//'");
            assert!(err.starts_with(&expected), "{err}");
        }
        for user in [
            "SECRET@",
            "SECRET/x@",
            "SECRET?x@",
            "SECRET#x@",
            "SECRET/x%40",
            "user:SECRET@",
            "user:SECRET/x@",
            "user:12/SECRET@",
            "[SECRET]/x@",
            "[::1]/SECRET@",
        ] {
            for text in [
                format!("github://{user}github.com/o/r"),
                format!("github://{user}[::1]/o/r#x"),
            ] {
                let err = parse_installable(&text, None).unwrap_err();
                let shown = format!("{err} {err:?}");
                assert!(!shown.contains("SECRET"), "{text}: {shown}");
                assert!(shown.contains("not a valid flake reference"), "{shown}");
            }
        }
    }

    #[test]
    fn local_paths_can_have_a_query() {
        let parse = |text| match parse_flake(text, Some(Path::new("/home/u"))).unwrap() {
            FlakeRef::Local { path, git, params } => {
                (path, git, params.get("dir").cloned().unwrap_or_default())
            }
            other => panic!("{other:?}"),
        };
        for (text, path, git, dir) in [
            (".?dir=sub", ".", None, "sub"),
            ("?dir=sub", ".", None, "sub"),
            ("./a?dir=sub", "./a", None, "sub"),
            ("~/a?dir=sub", "/home/u/a", None, "sub"),
            ("path:/a?dir=sub", "/a", Some(false), "sub"),
            ("git+file:///a?dir=sub", "/a", Some(true), "sub"),
            // Not a query: such a directory can exist.
            ("./a?b", "./a?b", None, ""),
        ] {
            assert_eq!(parse(text), (path.into(), git, dir.into()), "{text}");
        }
        for text in ["/a?dir=sub&dir=sub", "path:/a?dir", "git+file:///a?dir=a&x"] {
            assert!(parse_flake(text, None).is_err(), "{text}");
        }
    }

    #[test]
    fn remote_urls_and_builtin_nixpkgs() {
        assert_eq!(
            parse_flake("nixpkgs", None)
                .unwrap()
                .remote_url()
                .unwrap()
                .as_deref(),
            Some("github:NixOS/nixpkgs/nixpkgs-unstable")
        );
        assert_eq!(
            parse_flake("nixpkgs/nixos-24.11", None)
                .unwrap()
                .remote_url()
                .unwrap()
                .as_deref(),
            Some("github:NixOS/nixpkgs/nixos-24.11")
        );
        assert_eq!(
            parse_flake("github:o/r/main?dir=sub", None)
                .unwrap()
                .remote_url()
                .unwrap()
                .as_deref(),
            Some("github:o/r/main?dir=sub")
        );
        assert_eq!(
            parse_flake("github:o/r?dir=a&dir=b&flag", None)
                .unwrap()
                .remote_url()
                .unwrap()
                .as_deref(),
            Some("github:o/r?dir=a&dir=b&flag")
        );
        assert_eq!(
            parse_flake("nixpkgs", None)
                .unwrap()
                .indirect_original_json(),
            Some(serde_json::json!({"id": "nixpkgs", "type": "indirect"}))
        );
        assert_eq!(
            parse_flake("nixpkgs/nixos-24.11", None)
                .unwrap()
                .indirect_original_json(),
            Some(serde_json::json!({
                "id": "nixpkgs",
                "ref": "nixos-24.11",
                "type": "indirect"
            }))
        );
        assert_eq!(
            parse_flake("git+https://example.com/repo.git?ref=main", None)
                .unwrap()
                .remote_url()
                .unwrap()
                .as_deref(),
            Some("git+https://example.com/repo.git?ref=main")
        );
        assert_eq!(
            parse_flake("https://example.com/src.tar.gz", None)
                .unwrap()
                .remote_url()
                .unwrap()
                .as_deref(),
            Some("https://example.com/src.tar.gz")
        );
        assert_eq!(
            parse_flake("tarball+https://example.com/src", None)
                .unwrap()
                .remote_url()
                .unwrap()
                .as_deref(),
            Some("tarball+https://example.com/src")
        );
        assert_eq!(parse_flake(".", None).unwrap().remote_url().unwrap(), None);
        assert!(matches!(
            parse_flake("other", None).unwrap().remote_url(),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            parse_flake("gitlab:a/b", None).unwrap().remote_url(),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn home_is_given_not_read() {
        let home = Path::new("/home/u");
        for (text, path) in [("~/project", "/home/u/project"), ("~", "/home/u")] {
            assert!(matches!(
                parse_flake(text, Some(home)).unwrap(),
                FlakeRef::Local { path: p, git: None, .. } if p == *path
            ));
            assert!(parse_flake(text, None).is_err(), "{text}");
        }
        assert!(parse_flake("~other/project", Some(home)).is_err());
        assert!(parse_installable("~/project#hello", None).is_err());
    }
}
