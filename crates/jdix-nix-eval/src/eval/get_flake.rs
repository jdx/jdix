//! `builtins.getFlake` of a full GitHub commit, of an HTTPS tarball with a
//! `narHash`, or of a source tree that the evaluation already holds, named by
//! its store path and `narHash`. A commit's tree is the root lock's or comes
//! from the caller's fetcher, exactly as for `builtins.fetchTree`. A tarball
//! is always fetched, and a store path never is.
//! The flake is then called like a locked input of the root, with its own
//! `flake.lock` and declarations checked first.

use super::closure::{LockedNode, Meta};
use super::fetch_tree::{full_rev, https, sri, valid_name};
use super::{Eval, Head, Id, MAYBE_ABSENT, MAYBE_ABSENT_FIELDS};
use crate::bundle::TreeId;
use crate::locked_inputs::{self, Forge, KeptSource, Location, RootTree, Spelling};
use crate::verified::LockedFetch;
use crate::{Error, Result};
use jdix_core::redact;
use std::collections::BTreeMap;
use std::fmt;

const REFERENCE: Error = Error::Unsupported(
    "builtins.getFlake expects a pinned github:OWNER/REPO/REV, or an HTTPS tarball or path:/nix/store/ source with ?narHash=",
);
const HOST: Error = Error::Unsupported(
    "builtins.getFlake of github://HOST/OWNER/REPO/REV with a host other than github.com",
);
const NOT_HELD: Error = Error::Unsupported(
    "builtins.getFlake of a store path that is not the root of a source this evaluation holds",
);
const NAR_HASH: Error = Error::Unsupported("getFlake narHash");
const MISMATCH: Error = Error::Unsupported("builtins.getFlake narHash mismatch");
const UNLOCKED_INPUTS: Error =
    Error::Unsupported("builtins.getFlake of a flake with inputs but no flake.lock");
const INPUT: Error = Error::Unsupported(
    "builtins.getFlake of a flake with locked inputs other than GitHub commits and HTTPS files",
);
// A tarball's server can name a commit and a time in a `Link` header, which
// Nix reports in place of what the archive says. Fetchers do not pass that
// header on, so code that reads one of these fields must fail.
const LINK_TIME: &str = "lastModified of a builtins.getFlake tarball";
const NO_INPUTS: &str = r#"{"version":7,"root":"root","nodes":{"root":{}}}"#;

/// A flake reference that names one immutable tree.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Reference {
    source: Source,
    /// The flake's directory inside the tree, or empty.
    dir: String,
}

#[derive(Clone, PartialEq, Eq)]
enum Source {
    GitHub {
        owner: String,
        repo: String,
        rev: String,
        nar_hash: Option<String>,
    },
    Tarball {
        url: String,
        nar_hash: String,
    },
    /// A tree that the evaluation already holds.
    Path {
        store_path: String,
        nar_hash: String,
    },
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GitHub {
                owner, repo, rev, ..
            } => write!(f, "github:{owner}/{repo}/{rev}"),
            Self::Tarball { url, .. } => f.write_str(&redact::url(url)),
            Self::Path { store_path, .. } => write!(f, "path:{store_path}"),
        }
    }
}

type Info = Vec<(&'static str, Meta)>;

impl<'a> Eval<'a> {
    pub(super) fn get_flake(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let head = self.force(arg, depth)?;
        let Head::String(text) = head else {
            // Nix refuses a reference that depends on a store path.
            return Err(match head.without_context() {
                Head::String(_) => {
                    Error::Unsupported("builtins.getFlake of a string that refers to a store path")
                }
                _ => Error::Type("flake reference string"),
            });
        };
        self.charge(256 + text.len())?;
        let reference = Reference::parse(&text)?;
        // One value per reference, so repeated calls share their work.
        self.charge(256 * self.fetched.flakes.len())?;
        let known = self.fetched.flakes.iter().find(|(r, _)| *r == reference);
        let id = match known {
            Some((_, id)) => *id,
            None => {
                let id = self.pinned_flake(&reference)?;
                self.fetched.flakes.push((reference, id));
                id
            }
        };
        self.force(id, depth)
    }

    // Bind the flake and its locked inputs to verified trees. Nothing is
    // evaluated until the returned thunk is forced.
    fn pinned_flake(&mut self, reference: &Reference) -> Result<Id> {
        // Name the flake: its lock is not the one of the flake that is evaluated.
        let invalid = |err| {
            let named = locked_inputs::at_node(&reference.source.to_string(), err);
            Error::Inputs(Box::new(named))
        };
        let dir = reference.dir.as_str();
        let (tree, info) = match &reference.source {
            Source::GitHub {
                owner,
                repo,
                rev,
                nar_hash,
            } => {
                let (tree, info, _) =
                    self.github_source(owner, repo, rev, nar_hash.clone(), MISMATCH)?;
                (tree, info)
            }
            Source::Tarball { url, nar_hash } => {
                let request = LockedFetch::Tarball {
                    url: url.clone(),
                    nar_hash: nar_hash.clone(),
                };
                let (tree, _) = self.locked_fetch(request, "source")?;
                (tree, tarball_fields(nar_hash))
            }
            Source::Path {
                store_path,
                nar_hash,
            } => {
                let bundle = self
                    .imports
                    .as_ref()
                    .ok_or(Error::InvalidSourcePath)?
                    .bundle;
                let tree = bundle.held_source(store_path).ok_or(NOT_HELD)?;
                // The result depends on the identity of the whole tree. Nix
                // uses the store path without comparing the hash.
                if self.archive(tree)?.0.nar_hash() != nar_hash {
                    return Err(MISMATCH);
                }
                // In Nix this sourceInfo has only an outPath. Even the
                // narHash is absent.
                (tree, Vec::new())
            }
        };
        let file = |name: &str| match dir {
            "" => name.to_owned(),
            dir => format!("{dir}/{name}"),
        };
        let entry = file("flake.nix");
        let source = self.archive_source(tree)?;
        if source.file_contents(&entry).is_err()
            || source.resolve(dir).ok().is_none_or(|(at, _)| at != dir)
        {
            return Err(Error::Fetch(format!(
                "{}: '{entry}' is not a file in the tree",
                reference.source
            )));
        }
        let text = match source.file_contents(&file("flake.lock")) {
            Ok(contents) => {
                self.charge(contents.len())?;
                // Before the file is read.
                if contents.len() > locked_inputs::MAX_LOCK_BYTES {
                    return Err(invalid(locked_inputs::Error::Limit));
                }
                let bytes = contents.bytes().map_err(|_| Error::InvalidSourcePath)?;
                Some(
                    std::str::from_utf8(bytes)
                        .map_err(|_| invalid(locked_inputs::Error::InvalidLock))?,
                )
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return Err(Error::InvalidSourcePath),
        };
        let lock = text.unwrap_or(NO_INPUTS);
        let graph = locked_inputs::resolve(lock).map_err(invalid)?;
        let pins = locked_inputs::fetch_pins(lock).map_err(invalid)?;
        // An ancestor input shares its flake's tree and has no pin.
        if pins.len() + 1 != graph.nodes.len() {
            return Err(INPUT);
        }
        // Refuse the whole lock before any input is fetched.
        let mut requests = BTreeMap::new();
        for (label, pin) in &pins {
            requests.insert(label, input_request(pin)?);
        }
        let mut root = Some(info);
        let mut trees = BTreeMap::new();
        let mut bound = BTreeMap::new();
        for (label, node) in &graph.nodes {
            let (tree, dir, info) = match &node.source {
                None => (tree, dir.to_owned(), root.take().ok_or(INPUT)?),
                Some(pin) => (
                    self.locked_source(requests.remove(label).ok_or(INPUT)?)?,
                    pin.directory(),
                    crate::verified::source_info(pin),
                ),
            };
            let path = match dir.as_str() {
                "" => "flake.nix".to_owned(),
                dir => format!("{dir}/flake.nix"),
            };
            trees.insert(label.clone(), (tree, path));
            bound.insert(label, (dir, info));
        }
        let bundle = self
            .imports
            .as_ref()
            .ok_or(Error::InvalidSourcePath)?
            .bundle;
        // Every input was fetched and verified above, so none is unavailable.
        let none = BTreeMap::new();
        // Like Nix, never apply or mention the flake's nixConfig.
        let checked = locked_inputs::check_archives(
            lock,
            bundle,
            &trees,
            RootTree::Loaded,
            Default::default(),
            &none,
        )
        .map_err(|err| {
            // Declared, or only named by the arguments of `outputs`.
            if text.is_none() && err.is_undeclared() {
                UNLOCKED_INPUTS
            } else {
                invalid(err)
            }
        })?;
        let mut nodes = BTreeMap::new();
        for (label, (dir, info)) in bound {
            let node = &graph.nodes[label];
            // A lock without relative inputs or overrides leaves no spelling
            // open.
            let display = match (checked.spellings.get(label), &node.source) {
                (Some(Spelling::Locked), Some(pin)) => pin.dir.clone().unwrap_or_default(),
                (Some(Spelling::Normalized), _) => dir.clone(),
                _ => return Err(INPUT),
            };
            nodes.insert(
                label.clone(),
                LockedNode {
                    tree: trees[label].0,
                    // Only the root lock's own pins can serve fetchTree.
                    pin: None,
                    flake: node.flake,
                    dir,
                    display,
                    inputs: &node.inputs,
                    info,
                },
            );
        }
        self.locked_graph(&nodes, &none, &graph.root)
    }

    // The tree of one input that the fetched flake's lock pins by hash.
    fn locked_source(&mut self, request: LockedFetch) -> Result<TreeId> {
        match request {
            LockedFetch::GitHub {
                owner,
                repo,
                rev,
                nar_hash,
            } => self
                .github_source(&owner, &repo, &rev, nar_hash, MISMATCH)
                .map(|(tree, ..)| tree),
            request => self.locked_fetch(request, "source").map(|(tree, _)| tree),
        }
    }

    // A GitHub tree with its sourceInfo fields. A tree from the root lock
    // keeps its identity and lock metadata, and also has a sourceInfo value.
    // The lock's hash also applies if its input has no tree.
    // Only a missing tree may be fetched. Ambiguous pins and exhausted
    // budgets stay errors.
    pub(super) fn github_source(
        &mut self,
        owner: &str,
        repo: &str,
        rev: &str,
        hash: Option<String>,
        mismatch: Error,
    ) -> Result<(TreeId, Info, Option<Id>)> {
        let same = |source: &KeptSource| {
            matches!(source, KeptSource::GitHub { owner: o, repo: r, rev: commit }
                if o.eq_ignore_ascii_case(owner) && r.eq_ignore_ascii_case(repo) && commit == rev)
        };
        let hash = self.required_hash(hash, same, &mismatch)?;
        let mut pinned = None;
        if let Some((pin, found)) = self.github_tree(owner, repo, rev)? {
            if hash.as_deref().is_some_and(|given| given != pin.nar_hash) {
                return Err(mismatch);
            }
            if let Some((tree, id)) = found {
                return Ok((tree, crate::verified::source_info(pin), Some(id)));
            }
            // A pin the lock has but cannot serve still fixes the content.
            pinned = Some(pin.nar_hash.clone());
        }
        // Without a fetcher this reports the request it would make.
        let request = LockedFetch::GitHub {
            owner: owner.into(),
            repo: repo.into(),
            rev: rev.into(),
            nar_hash: hash.or(pinned),
        };
        let (tree, modified) = self.locked_fetch(request, "source")?;
        let source = self.archive_source(tree)?;
        let mut info = crate::verified::revision_fields(rev, source.nar_hash());
        info.extend(crate::verified::modified_fields(modified));
        Ok((tree, info, None))
    }
}

fn tarball_fields(nar_hash: &str) -> Info {
    let mut info = vec![
        ("narHash", Meta::Text(nar_hash.to_owned())),
        ("lastModified", Meta::Unknown(LINK_TIME)),
        ("lastModifiedDate", Meta::Unknown(LINK_TIME)),
    ];
    info.extend(MAYBE_ABSENT_FIELDS.map(|name| (name, Meta::Unknown(MAYBE_ABSENT))));
    info
}

// The request for one locked input. Only requests that fetchTree also
// accepts are made.
fn input_request(pin: &locked_inputs::FetchPin) -> Result<LockedFetch> {
    let nar_hash = pin.nar_hash.clone();
    Ok(match &pin.location {
        Location::Forge {
            forge: Forge::Github,
            host: None,
            owner,
            repo,
            rev,
        } if valid_name(owner) && valid_name(repo) && full_rev(rev) => LockedFetch::GitHub {
            owner: owner.clone(),
            repo: repo.clone(),
            rev: rev.clone(),
            nar_hash: Some(nar_hash),
        },
        Location::Tarball { url } => LockedFetch::Tarball {
            url: https(url.clone())?,
            nar_hash,
        },
        Location::File { url } => LockedFetch::File {
            url: https(url.clone())?,
            nar_hash,
        },
        _ => return Err(INPUT),
    })
}

impl Reference {
    /// Parse `github:OWNER/REPO/REV` or `github:OWNER/REPO?rev=REV`, with
    /// optional `dir`, `narHash` and default `host` parameters, or
    /// `https://HOST/PATH?narHash=HASH` or `path:/nix/store/NAME?narHash=HASH`
    /// with an optional `dir`.
    fn parse(text: &str) -> Result<Self> {
        if text.len() > 4096 {
            return Err(REFERENCE);
        }
        let (url, fragment) = text.split_once('#').unwrap_or((text, ""));
        if !fragment.is_empty() {
            return Err(REFERENCE);
        }
        let (path, query) = url.split_once('?').unwrap_or((url, ""));
        let mut params = BTreeMap::new();
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (key, value) = pair.split_once('=').ok_or(REFERENCE)?;
            if params.insert(key, value).is_some() {
                return Err(REFERENCE);
            }
        }
        let unlocked = || {
            Error::PureEval(format!(
                "cannot call 'getFlake' on unlocked flake reference '{}'",
                redact::url(text)
            ))
        };
        // Unlike fetchTree, a reference takes only the SRI form.
        let nar_hash = params
            .get("narHash")
            .map(|hash| {
                let hash = decoded(hash).ok_or(REFERENCE)?;
                if !hash.starts_with("sha256-") {
                    return Err(NAR_HASH);
                }
                sri(&hash, "getFlake narHash")
            })
            .transpose();
        let dir = params.get("dir").copied().unwrap_or_default();
        let directory = || {
            if dir.is_empty() || dir.split('/').all(valid_name) {
                Ok(dir.to_owned())
            } else {
                Err(REFERENCE)
            }
        };
        let store_path = path
            .strip_prefix("path:")
            .filter(|path| path.starts_with("/nix/store/"));
        if (path.starts_with("https://") || store_path.is_some()) && params.contains_key("narHash")
        {
            // Nix sends any other parameter to the server, or reports or
            // ignores it as metadata. None is needed to name the tree.
            if params.keys().any(|key| !matches!(*key, "narHash" | "dir")) {
                return Err(REFERENCE);
            }
            let nar_hash = nar_hash?.ok_or(REFERENCE)?;
            return Ok(Self {
                source: match store_path {
                    Some(path) => Source::Path {
                        store_path: path.to_owned(),
                        nar_hash,
                    },
                    None => Source::Tarball {
                        url: https(path.to_owned())?,
                        nar_hash,
                    },
                },
                dir: directory()?,
            });
        }
        let commit = |rev: &str| rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit());
        let forge = path.split_once(':').and_then(|(forge, path)| {
            locked_inputs::forge_host(forge)?;
            Some((forge, locked_inputs::forge_path(forge, path)))
        });
        let path = match forge {
            Some(("github", path)) => path.map_err(|_| HOST)?,
            other => {
                // Other pinned references are only unsupported.
                let named = other.and_then(|(_, path)| path.ok()?.get(2).copied());
                let locked = params.contains_key("rev")
                    || params.contains_key("narHash")
                    || named.is_some_and(commit);
                return Err(if locked { REFERENCE } else { unlocked() });
            }
        };
        if params
            .keys()
            .any(|key| !matches!(*key, "rev" | "ref" | "narHash" | "dir" | "host"))
            || params.get("host").is_some_and(|host| *host != "github.com")
        {
            return Err(REFERENCE);
        }
        let [owner, repo, named @ ..] = path.as_slice() else {
            return Err(REFERENCE);
        };
        let named = (!named.is_empty()).then(|| named.join("/"));
        if !valid_name(owner) || !valid_name(repo) {
            return Err(REFERENCE);
        }
        // The last component is a commit or the name of a branch or tag.
        let rev = match (
            named.as_deref(),
            params.get("rev").copied(),
            params.contains_key("ref"),
        ) {
            (Some(rev), None, false) if commit(rev) => rev,
            (None, Some(rev), false) if commit(rev) => rev,
            (Some(rev), _, _) if commit(rev) => return Err(REFERENCE),
            (_, None, _) => return Err(unlocked()),
            _ => return Err(REFERENCE),
        };
        Ok(Self {
            source: Source::GitHub {
                owner: (*owner).into(),
                repo: (*repo).into(),
                rev: rev.to_ascii_lowercase(),
                nar_hash: nar_hash?,
            },
            dir: directory()?,
        })
    }
}

// Percent-decode ASCII, as Nix writes the `+`, `/` and `=` of a hash.
fn decoded(text: &str) -> Option<String> {
    let mut parts = text.split('%');
    let mut out = parts.next()?.to_owned();
    for part in parts {
        let byte = u8::from_str_radix(part.get(..2)?, 16).ok()?;
        if !byte.is_ascii_graphic() {
            return None;
        }
        out.push(byte.into());
        out.push_str(&part[2..]);
    }
    Some(out)
}
