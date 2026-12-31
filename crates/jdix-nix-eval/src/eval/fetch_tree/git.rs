//! `builtins.fetchGit` of a full revision, as nixpkgs' `importCargoLock`
//! does for Git dependencies.
//!
//! Nix 2.36 hands such a request to the same Git fetcher as
//! `fetchTree { type = "git"; }`. Without `export-ignore` attributes or
//! submodules, both produce the same tree and store path. `ref` and
//! `allRefs` only help Nix find the commit. A fetcher checks out submodules
//! on request. Requests whose tree we cannot reproduce fail closed instead
//! of yielding a different tree.

use super::super::closure::Meta;
use super::super::{Eval, FieldName, Fields, Head, Id, Thunk};
use crate::bundle::TreeId;
use crate::locked_inputs::FetchPin;
use crate::verified::LockedFetch;
use crate::{Error, Result};
use jdix_core::redact;
use jdix_store::source::Entry;
use std::rc::Rc;

const GIT: Error = Error::Unsupported("builtins.fetchGit expects an HTTPS URL and a full revision");
const HOST: Error = Error::Unsupported(
    "builtins.fetchGit from a host other than github.com, gitlab.com, codeberg.org or git.sr.ht",
);
const EXPORT_IGNORE: Error =
    Error::Unsupported("builtins.fetchGit of a tree with export-ignore attributes");
const SUBMODULES: Error =
    Error::Unsupported("builtins.fetchGit of a tree with submodules without a fetcher");

// A complete revision is only counted by a full clone. A shallow one
// reports zero, as Nix does.
const REV_COUNT: &str = "revCount of a builtins.fetchGit clone";

// Nix gets the same repository from a URL copied with its final slash. Drop it,
// so that one commit has one request, grant and cache entry.
pub(super) fn repository_url(mut url: String) -> String {
    url.truncate(url.trim_end_matches('/').len());
    url
}

#[derive(Default)]
struct Request {
    url: Option<String>,
    name: Option<String>,
    rev: Option<String>,
    reference: Option<String>,
    nar_hash: Option<String>,
    shallow: bool,
    submodules: bool,
    lfs: bool,
    export_ignore: Option<bool>,
}

impl<'a> Eval<'a> {
    /// `builtins.fetchGit`. A request without `rev` is unlocked and fails
    /// as in Nix's pure mode. Others resolve like a pinned Git `fetchTree`
    /// and return its attributes without `sourceInfo`.
    pub(in crate::eval) fn fetch_git_builtin(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let mut request = match self.force(arg, depth)?.without_context() {
            Head::String(url) => {
                let url = url.to_string();
                self.charge(url.len())?;
                Request {
                    url: Some(url),
                    ..Request::default()
                }
            }
            Head::Set(args) => self.git_request(&args, depth)?,
            _ => return Err(Error::Type("URL or attribute set for fetchGit")),
        };
        let url = request
            .url
            .clone()
            .ok_or_else(|| Error::Missing("url".into()))?;
        let Some(rev) = request.rev.clone() else {
            return Err(unlocked(&url, &request));
        };
        // Large files would be fetched from a separate server.
        if request.lfs {
            return Err(Error::Unsupported("builtins.fetchGit with lfs"));
        }
        // Nix applies export-ignore unless asked for submodules.
        let export_ignore = request.export_ignore.unwrap_or(!request.submodules);
        let name = request.name.as_deref().unwrap_or("source");
        if !super::valid_store_name(name) {
            return Err(Error::Fetch(format!(
                "{}: invalid store path name '{name}' for 'fetchGit'",
                redact::url(&url)
            )));
        }
        let url = repository_url(url);
        let mismatch = Error::Unsupported("builtins.fetchGit narHash mismatch");
        request.nar_hash =
            self.required_git_hash(request.nar_hash, &rev, request.submodules, &mismatch)?;
        // Keep arbitrary locations out of typed requests and diagnostics.
        FetchPin::shallow_request(&url, &rev, request.nar_hash.as_deref()).ok_or_else(|| {
            if FetchPin::unsupported_git_host(&url, &rev, request.nar_hash.as_deref()) {
                HOST
            } else {
                GIT
            }
        })?;
        self.charge((128 + url.len() + rev.len()).saturating_mul(self.git_trees.len()))?;
        let mut granted = self
            .git_trees
            .iter()
            .find(|t| t.url == url && t.rev == rev)
            .map(|t| (t.tree, t.modified, t.hash.clone()));
        // A grant holds the tree without its submodules. If it may have
        // some, the tree with them has another hash and only a fetcher can
        // supply it. Otherwise both trees are the same.
        if request.submodules
            && let Some((tree, _, _)) = &granted
            && self.may_have_submodules(*tree)?
        {
            if self.fetched.fetcher.is_none() {
                return Err(SUBMODULES);
            }
            granted = None;
        }
        // A grant already knows the tree's hash, so a conflicting request
        // fails here under any name, before a fetcher is asked.
        if let Some((_, _, hash)) = &granted
            && request
                .nar_hash
                .as_deref()
                .is_some_and(|given| given != hash.as_str())
        {
            return Err(mismatch);
        }
        let (tree, modified) = match granted {
            Some((tree, modified, _)) if name == "source" => (tree, modified),
            _ if self.fetched.fetcher.is_some() => {
                let fetch = LockedFetch::Git {
                    url,
                    rev: rev.clone(),
                    nar_hash: request.nar_hash.clone(),
                    submodules: request.submodules,
                };
                self.locked_fetch(fetch, name)?
            }
            // A granted tree has only its own name, so a demand for a
            // grant under another name could never be served.
            Some(_) => return Err(GIT),
            None if name != "source" => return Err(GIT),
            None => {
                return Err(Error::MissingShallowGit(Box::new(
                    crate::ShallowGitRequest {
                        url: url.as_str().into(),
                        rev: rev.as_str().into(),
                        nar_hash: request.nar_hash.as_deref().map(Into::into),
                    },
                )));
            }
        };
        self.check_git_tree(tree, export_ignore)?;
        let source = self.archive_source(tree)?;
        let mut info = crate::verified::revision_fields(&rev, source.nar_hash());
        info.push(("submodules", Meta::Bool(request.submodules)));
        info.extend(crate::verified::modified_fields(modified));
        let mut overlay = self.source_overlay(tree, "", None, &info)?;
        overlay.remove(&FieldName::from("sourceInfo"));
        let count = if request.shallow {
            Thunk::Done(Head::Int(0))
        } else {
            Thunk::Unsupported(REV_COUNT)
        };
        overlay.insert(FieldName::from("revCount"), self.push(count));
        let fields: Fields<'a> = overlay.into_iter().collect();
        Ok(Head::Set(Rc::new(fields)))
    }

    fn git_request(&mut self, args: &Rc<Fields<'a>>, depth: usize) -> Result<Request> {
        let mut request = Request::default();
        for (key, _) in self.observed(args)? {
            self.charge(64 + key.len())?;
            let Some(key) = key.as_str() else {
                return Err(GIT);
            };
            let text = match key {
                "url" => &mut request.url,
                "name" => &mut request.name,
                "rev" => &mut request.rev,
                "ref" => &mut request.reference,
                "narHash" => &mut request.nar_hash,
                flag @ ("shallow" | "submodules" | "allRefs" | "exportIgnore" | "lfs") => {
                    let id = self.lookup(args, flag)?.ok_or(GIT)?;
                    let Head::Bool(set) = self.force(id, depth)? else {
                        return Err(Error::Type("Boolean fetchGit attribute"));
                    };
                    match flag {
                        "shallow" => request.shallow = set,
                        "submodules" => request.submodules = set,
                        "lfs" => request.lfs = set,
                        "exportIgnore" => request.export_ignore = Some(set),
                        // Only how Nix finds the commit.
                        _ => {}
                    }
                    continue;
                }
                // Commit signatures, locked metadata and options of later
                // releases change what Nix accepts.
                _ => return Err(GIT),
            };
            *text = Some(self.text_field(args, key, depth, GIT)?.ok_or(GIT)?);
        }
        Ok(request)
    }

    // Git records submodules in a `.gitmodules` file at the root.
    fn may_have_submodules(&mut self, tree: TreeId) -> Result<bool> {
        let source = self.archive_source(tree)?;
        for (path, _) in source.entries() {
            self.charge(64 + path.len())?;
            if path == b".gitmodules" {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // Each `.gitattributes` could exclude files. Refuse rather than guess.
    fn check_git_tree(&mut self, tree: TreeId, export_ignore: bool) -> Result<()> {
        let source = self.archive_source(tree)?;
        for (path, entry) in source.entries() {
            self.charge(64 + path.len())?;
            let name = path.rsplit(|b| *b == b'/').next().unwrap_or(path);
            if !export_ignore || name != b".gitattributes" {
                continue;
            }
            let Entry::Regular { contents, .. } = entry else {
                return Err(EXPORT_IGNORE);
            };
            let bytes = contents.bytes().map_err(|_| EXPORT_IGNORE)?;
            self.charge(bytes.len())?;
            if sets_export_ignore(bytes) {
                return Err(EXPORT_IGNORE);
            }
        }
        Ok(())
    }
}

// Whether any line could set export-ignore, directly or in a macro.
// Comments and unset (`-`) or unspecified (`!`) attributes filter
// nothing. Any other token naming it counts, even a value or a pattern.
// Git ends a token at whitespace, a NUL or a quote, so a quoted pattern
// can touch its attributes.
fn sets_export_ignore(bytes: &[u8]) -> bool {
    bytes.split(|b| *b == b'\n').any(|line| {
        // Git skips only these blanks before a comment: `\f#` is a pattern.
        let start = line.iter().position(|b| !matches!(b, b' ' | b'\t' | b'\r'));
        !start.is_some_and(|i| line[i] == b'#')
            && line
                .split(|b| b.is_ascii_whitespace() || matches!(b, 0 | b'"'))
                .any(|token| {
                    token.starts_with(b"export-ignore")
                        && matches!(token.get(13), None | Some(b'='))
                })
    })
}

// Nix's pure-mode error, with the URL's own query and the request's
// attributes sorted into one query string.
fn unlocked(url: &str, request: &Request) -> Error {
    let mut query = Vec::new();
    let (base, own) = url.split_once('?').unwrap_or((url, ""));
    query.extend(own.split('&').filter(|p| !p.is_empty()).map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (key.to_owned(), value.to_owned())
    }));
    if request.export_ignore.unwrap_or(!request.submodules) {
        query.push(("exportIgnore".into(), "1".into()));
    }
    for (set, key) in [
        (request.lfs, "lfs"),
        (request.shallow, "shallow"),
        (request.submodules, "submodules"),
    ] {
        if set {
            query.push((key.into(), "1".into()));
        }
    }
    if let Some(reference) = &request.reference {
        query.push(("ref".into(), reference.clone()));
    }
    query.sort();
    let query = query
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&");
    let separator = if query.is_empty() { "" } else { "?" };
    let scheme = if base.starts_with("git+") { "" } else { "git+" };
    Error::PureEval(format!(
        "in pure evaluation mode, 'fetchGit' doesn't fetch unlocked input '{}'",
        redact::url(&format!("{scheme}{base}{separator}{query}"))
    ))
}
