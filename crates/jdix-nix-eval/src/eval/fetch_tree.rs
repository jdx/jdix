//! A lookup in the verified graph or explicitly authorized trees. The result is the original
//! sourceInfo, including its archive context. No output thunk is forced.
//!
//! Requests the expression locks itself, as pure Nix allows, go to the
//! caller's [LockedFetcher] when no verified tree matches. Unlocked requests
//! fail with Nix's pure evaluation error.

use super::closure::Meta;
use super::{Eval, FieldName, Fields, Head, Id};
use crate::bundle::TreeId;
use crate::locked_inputs::{FetchPin, KeptHash, KeptSource, Source};
use crate::verified::{LockedFetch, LockedFetcher, TreePin};
use crate::{Error, Result};
use jdix_core::redact;
use jdix_store::source::LargeSource;
use sha2::{Digest, Sha256};
use std::rc::Rc;

mod git;

const REQUEST: Error =
    Error::Unsupported("builtins.fetchTree expects a pinned GitHub or shallow Git request");
const GIT_HOST: Error = Error::Unsupported(
    "builtins.fetchTree of Git from a host other than github.com, gitlab.com, codeberg.org or git.sr.ht",
);
const TARBALL: Error = Error::Unsupported("builtins.fetchTarball expects an HTTPS URL");
const FETCHURL: Error = Error::Unsupported("builtins.fetchurl expects an HTTPS URL");
// Nix reads an empty hash as SHA-256 zero, fetches and then reports the
// actual hash in the mismatch.
const ZERO_HASH: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
// One fetched tree per graph node, as for explicit grants.
const MAX_FETCHED: usize = crate::locked_inputs::MAX_NODES;
// Most files and directories of a fetched tree, itself included. A flake input may have
// more, and [LargeSource::verify] accepts those.
const MAX_ENTRIES: usize = 400_000;

pub(super) struct GitTree {
    url: String,
    rev: String,
    hash: String,
    tree: TreeId,
    modified: u64,
    info: Id,
}

/// Trees fetched for requests the expression locked itself.
#[derive(Default)]
pub(super) struct Fetched<'a> {
    pub(super) fetcher: Option<&'a dyn LockedFetcher>,
    // Hashes from the root lock for inputs without a tree.
    kept: Vec<KeptHash>,
    // Each request's tree, fetched and verified once, and its time.
    archives: Vec<(LockedFetch, Rc<LargeSource<'a>>, u64)>,
    // A tree per archive and store name.
    trees: Vec<(usize, String, TreeId)>,
    // One value per reference passed to getFlake.
    pub(super) flakes: Vec<(super::get_flake::Reference, Id)>,
}

impl<'a> Fetched<'a> {
    pub(super) fn new(fetcher: Option<&'a dyn LockedFetcher>, kept: &[KeptHash]) -> Self {
        Self {
            fetcher,
            kept: kept.to_vec(),
            archives: Vec::new(),
            trees: Vec::new(),
            flakes: Vec::new(),
        }
    }
}

// A tree the root lock can serve, with its sourceInfo.
type Served = (TreeId, Id);

#[derive(Clone, Copy, PartialEq, Eq)]
enum UrlKind {
    Tarball,
    File,
}

impl<'a> Eval<'a> {
    pub(super) fn register_tree(
        &mut self,
        pin: TreePin<'_>,
        tree: TreeId,
        source_info: Id,
    ) -> Result<()> {
        match pin {
            TreePin::GitHub(pin) => {
                self.charge(
                    512 + pin.owner.len()
                        + pin.repo.len()
                        + pin.dir.as_ref().map_or(0, String::len),
                )?;
                self.github_trees.push((pin.clone(), tree, source_info));
            }
            TreePin::ShallowGit {
                url,
                rev,
                hash,
                modified,
            } => {
                self.charge(512 + url.len())?;
                self.git_trees.push(GitTree {
                    url: url.into(),
                    rev: rev.into(),
                    hash: hash.into(),
                    tree,
                    modified,
                    info: source_info,
                });
            }
        }
        Ok(())
    }

    /// The hash a request must match: the one it gives, or else the one the
    /// root lock gives for the same source in an input that has no tree. A
    /// present input's tree is found by [Self::github_tree]. Different hashes
    /// for one source are an error, whatever the source holds.
    pub(super) fn required_hash(
        &mut self,
        given: Option<String>,
        same: impl Fn(&KeptSource) -> bool,
        mismatch: &Error,
    ) -> Result<Option<String>> {
        self.charge(self.fetched.kept.len().saturating_mul(512))?;
        let mut required = given;
        for kept in self.fetched.kept.iter().filter(|kept| same(&kept.source)) {
            match &required {
                Some(hash) if *hash != kept.nar_hash => return Err(mismatch.clone()),
                Some(_) => {}
                None => required = Some(kept.nar_hash.clone()),
            }
        }
        Ok(required)
    }

    /// [Self::required_hash] for the tree of a Git commit.
    fn required_git_hash(
        &mut self,
        given: Option<String>,
        commit: &str,
        with_submodules: bool,
        mismatch: &Error,
    ) -> Result<Option<String>> {
        let same = |source: &KeptSource| {
            matches!(source, KeptSource::Git { rev, submodules }
                if rev == commit && *submodules == with_submodules)
        };
        self.required_hash(given, same, mismatch)
    }

    pub(super) fn fetch_tree(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::Set(args) = self.force(arg, depth)? else {
            return Err(REQUEST);
        };
        for (key, _) in args.iter() {
            self.charge(64 + key.len())?;
        }
        let kind = self.text_field(&args, "type", depth, REQUEST)?;
        match kind.as_deref() {
            Some("github") => self.fetch_github(&args, depth),
            Some("tarball") => self.fetch_url_tree(&args, depth, UrlKind::Tarball),
            Some("file") => self.fetch_url_tree(&args, depth, UrlKind::File),
            Some("git") => self.fetch_git(&args, depth),
            Some(forge @ ("gitlab" | "sourcehut")) => self.fetch_forge(forge, &args, depth),
            _ => Err(REQUEST),
        }
    }

    /// `builtins.fetchTarball`: a URL and a SHA-256 in any of Nix's
    /// encodings, with an optional store name. The result is the store
    /// path with its source context.
    pub(super) fn fetch_tarball(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let (url, sha256, name) = match self.force(arg, depth)?.without_context() {
            Head::String(url) => (url.to_string(), None, None),
            Head::Set(args) => {
                for (key, _) in args.iter() {
                    self.charge(64 + key.len())?;
                    if !matches!(key.as_str(), Some("url" | "sha256" | "name")) {
                        return Err(Error::Unexpected(key.to_string()));
                    }
                }
                let url = self
                    .text_field(&args, "url", depth, TARBALL)?
                    .ok_or_else(|| Error::Missing("url".into()))?;
                let name = self.text_field(&args, "name", depth, TARBALL)?;
                let sha256 = self.text_field(&args, "sha256", depth, TARBALL)?;
                (url, sha256, name)
            }
            _ => return Err(Error::Type("URL or attribute set for fetchTarball")),
        };
        let Some(sha256) = sha256 else {
            return Err(Error::PureEval(
                "in pure evaluation mode, 'fetchTarball' requires a 'sha256' argument".into(),
            ));
        };
        let nar_hash = pinned_hash(&sha256, "fetchTarball sha256")?;
        let url = https(url)?;
        // An empty name falls back to the URL's base name, as in Nix.
        let name = match name {
            None => "source".to_owned(),
            Some(name) if name.is_empty() => base_name(&url).to_owned(),
            Some(name) => name,
        };
        if !valid_store_name(&name) {
            return Err(Error::Fetch(format!(
                "{}: invalid store path name '{}' for 'fetchTarball'",
                redact::url(&url),
                redact::query(&name)
            )));
        }
        let (tree, _) = self.locked_fetch(LockedFetch::Tarball { url, nar_hash }, &name)?;
        let overlay = self.source_overlay(tree, "", None, &[])?;
        let out = overlay[&FieldName::from("outPath")];
        self.force(out, depth)
    }

    /// `builtins.fetchurl`: a URL and a flat SHA-256 in any of Nix's
    /// encodings, with an optional store name (defaulting to the URL's
    /// base name). The result is the flat-hashed store path string with
    /// its source context.
    pub(super) fn fetch_url_builtin(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let (url, sha256, name) = match self.force(arg, depth)?.without_context() {
            Head::String(url) => (url.to_string(), None, None),
            Head::Set(args) => {
                for (key, _) in args.iter() {
                    self.charge(64 + key.len())?;
                    if !matches!(key.as_str(), Some("url" | "sha256" | "name")) {
                        return Err(Error::Unexpected(key.to_string()));
                    }
                }
                let url = self
                    .text_field(&args, "url", depth, FETCHURL)?
                    .ok_or_else(|| Error::Missing("url".into()))?;
                let name = self.text_field(&args, "name", depth, FETCHURL)?;
                let sha256 = self.text_field(&args, "sha256", depth, FETCHURL)?;
                (url, sha256, name)
            }
            _ => return Err(Error::Type("URL or attribute set for fetchurl")),
        };
        let Some(sha256) = sha256 else {
            return Err(Error::PureEval(
                "in pure evaluation mode, 'fetchurl' requires a 'sha256' argument".into(),
            ));
        };
        let sha256 = pinned_hash(&sha256, "fetchurl sha256")?;
        let url = https_with(url, FETCHURL)?;
        // Unlike fetchTarball (which defaults to "source"), fetchurl derives
        // the store name from the URL's base name when omitted or empty.
        let name = match name {
            None => base_name(&url).to_owned(),
            Some(name) if name.is_empty() => base_name(&url).to_owned(),
            Some(name) => name,
        };
        if !valid_store_name(&name) {
            return Err(Error::Fetch(format!(
                "{}: invalid store path name '{}' for 'fetchurl'",
                redact::url(&url),
                redact::query(&name)
            )));
        }
        let (tree, _) = self.locked_fetch(LockedFetch::Url { url, sha256 }, &name)?;
        let overlay = self.source_overlay(tree, "", None, &[])?;
        let out = overlay[&FieldName::from("outPath")];
        self.force(out, depth)
    }

    fn fetch_github(&mut self, args: &Rc<Fields<'a>>, depth: usize) -> Result<Head<'a>> {
        for (key, _) in args.iter() {
            if !matches!(
                key.as_str(),
                Some("type" | "owner" | "repo" | "rev" | "ref" | "narHash" | "lastModified")
            ) {
                return Err(REQUEST);
            }
        }
        let owner = self
            .text_field(args, "owner", depth, REQUEST)?
            .ok_or(REQUEST)?;
        let repo = self
            .text_field(args, "repo", depth, REQUEST)?
            .ok_or(REQUEST)?;
        let reference = self.text_field(args, "ref", depth, REQUEST)?;
        let hash = self.text_field(args, "narHash", depth, REQUEST)?;
        let hash = hash
            .map(|hash| sri(&hash, "fetchTree narHash"))
            .transpose()?;
        // Nix reports the archive's own time and ignores this attribute.
        self.int_field(args, "lastModified", depth)?;
        let Some(rev) = self.text_field(args, "rev", depth, REQUEST)? else {
            // Nix resolves the branch through the GitHub API, then checks
            // the hash. Only a commit is supported here.
            if hash.is_some() {
                return Err(Error::Unsupported(
                    "builtins.fetchTree of a GitHub branch pinned only by narHash",
                ));
            }
            let reference = reference.map(|r| format!("/{r}")).unwrap_or_default();
            return Err(unlocked(&format!("github:{owner}/{repo}{reference}")));
        };
        // A ref next to a full commit is unsupported, as are other options.
        if reference.is_some() || !valid_name(&owner) || !valid_name(&repo) || !full_rev(&rev) {
            return Err(REQUEST);
        }
        let mismatch = Error::Unsupported("builtins.fetchTree narHash mismatch");
        let (tree, info, known) = self.github_source(&owner, &repo, &rev, hash, mismatch)?;
        let id = match known {
            Some(id) => id,
            None => self.source_info(tree, &info)?,
        };
        self.force(id, depth)
    }

    /// `type = "tarball"` or `type = "file"` with a `narHash`. A tarball
    /// reports its newest entry's time unless the request names one. A file
    /// reports a time only when given one. Both echo `rev` and `revCount`,
    /// as flake-compat passes them for a lockable tarball.
    fn fetch_url_tree(
        &mut self,
        args: &Rc<Fields<'a>>,
        depth: usize,
        kind: UrlKind,
    ) -> Result<Head<'a>> {
        for (key, _) in args.iter() {
            if !matches!(
                key.as_str(),
                Some("type" | "url" | "narHash" | "lastModified" | "rev" | "revCount" | "unpack")
            ) {
                return Err(REQUEST);
            }
        }
        let url = self
            .text_field(args, "url", depth, REQUEST)?
            .ok_or(REQUEST)?;
        let given = self.int_field(args, "lastModified", depth)?;
        let rev = self.text_field(args, "rev", depth, REQUEST)?;
        let rev_count = self.int_field(args, "revCount", depth)?;
        // Nix accepts and ignores `unpack` for both types, as it does any
        // string, Boolean or non-negative integer input attribute.
        if let Some(id) = self.lookup(args, "unpack")?
            && !matches!(
                self.force(id, depth)?.without_context(),
                Head::Bool(_) | Head::Int(0..) | Head::String(_)
            )
        {
            return Err(REQUEST);
        }
        let Some(hash) = self.text_field(args, "narHash", depth, REQUEST)? else {
            return Err(unlocked(&url));
        };
        if rev.as_deref().is_some_and(|rev| !full_rev(rev)) || rev_count.is_some_and(|n| n < 0) {
            return Err(REQUEST);
        }
        let nar_hash = pinned_hash(&hash, "fetchTree narHash")?;
        let url = https(url)?;
        let request = match kind {
            UrlKind::Tarball => LockedFetch::Tarball {
                url,
                nar_hash: nar_hash.clone(),
            },
            UrlKind::File => LockedFetch::File {
                url,
                nar_hash: nar_hash.clone(),
            },
        };
        let (tree, modified) = self.locked_fetch(request, "source")?;
        let modified = match (given, kind) {
            (Some(time), _) => Some(u64::try_from(time).map_err(|_| REQUEST)?),
            (None, UrlKind::Tarball) => Some(modified),
            (None, UrlKind::File) => None,
        };
        let mut info = match &rev {
            Some(rev) => crate::verified::revision_fields(rev, &nar_hash),
            None => vec![("narHash", Meta::Text(nar_hash))],
        };
        if let Some(count) = rev_count {
            info.push(("revCount", Meta::Int(count)));
        }
        info.extend(
            modified
                .into_iter()
                .flat_map(crate::verified::modified_fields),
        );
        let id = self.source_info(tree, &info)?;
        self.force(id, depth)
    }

    /// GitLab and SourceHut inputs are unsupported. Report an unlocked one
    /// as Nix's pure mode does.
    fn fetch_forge(
        &mut self,
        forge: &str,
        args: &Rc<Fields<'a>>,
        depth: usize,
    ) -> Result<Head<'a>> {
        const FORGE: Error =
            Error::Unsupported("builtins.fetchTree of a GitLab or SourceHut input");
        for (key, _) in args.iter() {
            if !matches!(key.as_str(), Some("type" | "owner" | "repo" | "ref")) {
                return Err(FORGE);
            }
        }
        let owner = self.text_field(args, "owner", depth, REQUEST)?;
        let repo = self.text_field(args, "repo", depth, REQUEST)?;
        let reference = self.text_field(args, "ref", depth, REQUEST)?;
        let (Some(owner), Some(repo)) = (owner, repo) else {
            return Err(FORGE);
        };
        let reference = reference.map(|r| format!("/{r}")).unwrap_or_default();
        Err(unlocked(&format!("{forge}:{owner}/{repo}{reference}")))
    }

    fn fetch_git(&mut self, args: &Rc<Fields<'a>>, depth: usize) -> Result<Head<'a>> {
        if self.lookup(args, "rev")?.is_none() {
            return self.unlocked_git(args, depth);
        }
        if !(4..=6).contains(&args.len()) {
            return Err(REQUEST);
        }
        let rev = self
            .text_field(args, "rev", depth, REQUEST)?
            .ok_or(REQUEST)?;
        let hash = self.text_field(args, "narHash", depth, REQUEST)?;
        // Require all fields for exactly one fetcher. Once these are
        // accounted for, no unknown options may remain.
        if args.len() - usize::from(hash.is_some()) != 5 {
            return Err(REQUEST);
        }
        let url = self
            .text_field(args, "url", depth, REQUEST)?
            .ok_or(REQUEST)?;
        if self.text_field(args, "ref", depth, REQUEST)?.as_deref() != Some("HEAD")
            || !matches!(
                self.lookup(args, "shallow")?
                    .map(|id| self.force(id, depth))
                    .transpose()?,
                Some(Head::Bool(true))
            )
        {
            return Err(REQUEST);
        }
        let url = git::repository_url(url);
        let mismatch = Error::Unsupported("builtins.fetchTree narHash mismatch");
        let hash = self.required_git_hash(hash, &rev, false, &mismatch)?;
        self.charge((128 + url.len() + rev.len()).saturating_mul(self.git_trees.len()))?;
        // SourceOptions rejects duplicate URL/revision pairs before evaluation.
        let Some(tree) = self.git_trees.iter().find(|p| p.url == url && p.rev == rev) else {
            // Keep arbitrary locations out of typed requests and diagnostics.
            FetchPin::shallow_request(&url, &rev, hash.as_deref()).ok_or_else(|| {
                if FetchPin::unsupported_git_host(&url, &rev, hash.as_deref()) {
                    GIT_HOST
                } else {
                    REQUEST
                }
            })?;
            if self.fetched.fetcher.is_some() {
                let request = LockedFetch::Git {
                    url,
                    rev: rev.clone(),
                    nar_hash: hash,
                    submodules: false,
                };
                let (tree, modified) = self.locked_fetch(request, "source")?;
                let source = self.archive_source(tree)?;
                let mut info = crate::verified::revision_fields(&rev, source.nar_hash());
                info.push(("submodules", Meta::Bool(false)));
                info.extend(crate::verified::modified_fields(modified));
                let id = self.source_info(tree, &info)?;
                return self.force(id, depth);
            }
            return Err(Error::MissingShallowGit(Box::new(
                crate::ShallowGitRequest {
                    url: url.as_str().into(),
                    rev: rev.as_str().into(),
                    nar_hash: hash.as_deref().map(Into::into),
                },
            )));
        };
        if hash.as_deref().is_some_and(|given| given != tree.hash) {
            return Err(mismatch);
        }
        let id = tree.info;
        self.force(id, depth)
    }

    /// Without a `rev`, Nix's pure mode refuses a Git input unless it has
    /// a `narHash`, and then resolves the reference over the network.
    fn unlocked_git(&mut self, args: &Rc<Fields<'a>>, depth: usize) -> Result<Head<'a>> {
        let mut query = Vec::new();
        let mut shallow = true;
        for (key, _) in args.iter() {
            match key.as_str() {
                Some("type" | "url") => {}
                Some("narHash") => {
                    return Err(Error::Unsupported(
                        "builtins.fetchTree of a Git reference pinned only by narHash",
                    ));
                }
                Some("ref") => {
                    let value = self
                        .text_field(args, "ref", depth, REQUEST)?
                        .ok_or(REQUEST)?;
                    query.push(("ref".to_owned(), value));
                }
                Some(flag @ ("shallow" | "submodules" | "lfs")) => {
                    let id = self.lookup(args, flag)?.ok_or(REQUEST)?;
                    let Head::Bool(set) = self.force(id, depth)? else {
                        return Err(REQUEST);
                    };
                    if flag == "shallow" {
                        shallow = set;
                    } else if set {
                        query.push((flag.to_owned(), "1".to_owned()));
                    }
                }
                _ => return Err(REQUEST),
            }
        }
        // fetchTree's Git inputs are shallow unless told otherwise.
        if shallow {
            query.push(("shallow".to_owned(), "1".to_owned()));
        }
        let url = self
            .text_field(args, "url", depth, REQUEST)?
            .ok_or(REQUEST)?;
        // Nix renders the URL's own query and these attributes sorted.
        let (base, own) = url.split_once('?').unwrap_or((&url, ""));
        query.extend(own.split('&').filter(|p| !p.is_empty()).map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (key.to_owned(), value.to_owned())
        }));
        query.sort();
        let query = query
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("&");
        let separator = if query.is_empty() { "" } else { "?" };
        Err(unlocked(&format!("git+{base}{separator}{query}")))
    }

    /// Fetch through the caller, check the NAR against the pinned hash and
    /// mount it as a new tree named `name`. A request is fetched once and
    /// mounted once per name.
    pub(super) fn locked_fetch(
        &mut self,
        request: LockedFetch,
        name: &str,
    ) -> Result<(TreeId, u64)> {
        let cost = 1024 + request.url().len() + name.len();
        self.charge(cost.saturating_mul(1 + self.fetched.trees.len()))?;
        let found = self
            .fetched
            .archives
            .iter()
            .position(|(r, ..)| *r == request);
        if let Some(index) = found
            && let Some((.., tree)) = self
                .fetched
                .trees
                .iter()
                .find(|(i, n, _)| *i == index && n == name)
        {
            return Ok((*tree, self.fetched.archives[index].2));
        }
        if self.fetched.trees.len() >= MAX_FETCHED {
            return Err(Error::Limit);
        }
        let fail = |message: String| Error::Fetch(format!("{request}: {}", redact::text(&message)));
        let index = match found {
            Some(index) => index,
            None => {
                let Some(fetcher) = self.fetched.fetcher else {
                    return Err(Error::FetchUnavailable(request.to_string()));
                };
                let fetched = fetcher.fetch(&request).map_err(fail)?;
                if request
                    .nar_hash()
                    .is_some_and(|expected| expected != fetched.nar_hash)
                {
                    return Err(fail(format!(
                        "NAR hash mismatch: expected {}, got {}",
                        request.nar_hash().unwrap_or_default(),
                        fetched.nar_hash
                    )));
                }
                // Verify and index once. Every name mounts this index.
                let source = match request {
                    LockedFetch::File { .. } | LockedFetch::Url { .. } => {
                        LargeSource::verify_file(fetched.nar, fetched.nar_hash)
                    }
                    _ => LargeSource::verify(fetched.nar, fetched.nar_hash),
                }
                .map_err(|err| fail(format!("verifying the unpacked tree: {err}")))?;
                check_entries(&source, MAX_ENTRIES).map_err(fail)?;
                if let LockedFetch::Url { ref sha256, .. } = request {
                    let bytes = source
                        .file("")
                        .map_err(|err| fail(format!("reading fetched file: {err}")))?;
                    let actual =
                        jdix_store::derivation::FixedHash::Flat(Sha256::digest(bytes).into())
                            .encode("sri")
                            .map_err(|_| fail("encoding SHA-256".into()))?;
                    if actual != *sha256 {
                        return Err(fail(format!(
                            "SHA-256 hash mismatch: expected {sha256}, got {actual}"
                        )));
                    }
                }
                self.fetched.archives.push((
                    request.clone(),
                    Rc::new(source),
                    fetched.last_modified,
                ));
                self.fetched.archives.len() - 1
            }
        };
        let (_, source, modified) = &self.fetched.archives[index];
        let (source, modified) = (Rc::clone(source), *modified);
        let bundle = self
            .imports
            .as_ref()
            .ok_or(Error::InvalidSourcePath)?
            .bundle;
        let tree = if let LockedFetch::Url { ref sha256, .. } = request {
            let jdix_store::derivation::FixedHash::Flat(digest) =
                jdix_store::derivation::FixedHash::parse(sha256, Some("sha256"), Some("flat"))
                    .map_err(|_| Error::InvalidSourcePath)?
            else {
                return Err(Error::InvalidSourcePath);
            };
            let root =
                jdix_store::identity::flat(name, digest).map_err(|_| Error::InvalidSourcePath)?;
            bundle.mount_fetched_at(source, &root)?
        } else {
            bundle.mount_fetched(source, name)?
        };
        self.fetched.trees.push((index, name.to_owned(), tree));
        Ok((tree, modified))
    }

    fn source_info(&mut self, tree: TreeId, info: &[(&'static str, Meta)]) -> Result<Id> {
        let overlay = self.source_overlay(tree, "", None, info)?;
        Ok(overlay[&FieldName::from("sourceInfo")])
    }

    fn text_field(
        &mut self,
        args: &Rc<Fields<'a>>,
        key: &str,
        depth: usize,
        invalid: Error,
    ) -> Result<Option<String>> {
        let Some(id) = self.lookup(args, key)? else {
            return Ok(None);
        };
        match self.force(id, depth)? {
            Head::String(value) => {
                self.charge(value.len())?;
                Ok(Some(value.to_string()))
            }
            _ => Err(invalid),
        }
    }

    fn int_field(&mut self, args: &Rc<Fields<'a>>, key: &str, depth: usize) -> Result<Option<i64>> {
        let Some(id) = self.lookup(args, key)? else {
            return Ok(None);
        };
        match self.force(id, depth)? {
            Head::Int(value) => Ok(Some(value)),
            _ => Err(REQUEST),
        }
    }

    // A matching pin, with its tree and sourceInfo when the pin's metadata
    // lets the lock serve it. None when the lock has no such pin.
    // GitHub ignores ASCII case in names, and a lock may spell one repository
    // in several ways.
    pub(super) fn github_tree(
        &mut self,
        owner: &str,
        repo: &str,
        rev: &str,
    ) -> Result<Option<(&Source, Option<Served>)>> {
        // The graph has at most 512 nodes. Charge for all comparisons even
        // when the first candidate matches. Never select by label order.
        let cost = 128 + owner.len() + repo.len() + rev.len();
        self.charge(cost.saturating_mul(self.github_trees.len()))?;
        let mut matching = self.github_trees.iter().filter(|(pin, ..)| {
            pin.owner.eq_ignore_ascii_case(owner)
                && pin.repo.eq_ignore_ascii_case(repo)
                && pin.rev == rev
        });
        let Some((pin, tree, id)) = matching.next() else {
            return Ok(None);
        };
        if matching.any(|(other, ..)| {
            other.nar_hash != pin.nar_hash
                || other.last_modified != pin.last_modified
                || other.rev_count != pin.rev_count
        }) {
            return Err(Error::Unsupported("ambiguous builtins.fetchTree pin"));
        }
        if pin.rev.bytes().all(|b| b == b'0')
            || pin
                .last_modified
                .is_none_or(|time| i64::try_from(time).is_err())
            || pin.rev_count.is_some()
        {
            return Ok(Some((pin, None)));
        }
        Ok(Some((pin, Some((*tree, *id)))))
    }
}

fn unlocked(input: &str) -> Error {
    Error::PureEval(format!(
        "in pure evaluation mode, 'fetchTree' doesn't fetch unlocked input '{}'",
        redact::url(input)
    ))
}

/// A requested hash as SRI. Like Nix, an empty one means SHA-256 zero.
fn pinned_hash(hash: &str, what: &'static str) -> Result<String> {
    if hash.is_empty() {
        return Ok(ZERO_HASH.to_owned());
    }
    sri(hash, what)
}

/// A SHA-256 in base16, nix32, base64 or SRI form, as SRI.
pub(super) fn sri(hash: &str, what: &'static str) -> Result<String> {
    use jdix_store::derivation::FixedHash;
    let invalid = Error::Unsupported(what);
    if hash.len() > 128 {
        return Err(invalid);
    }
    let hash = FixedHash::parse(hash, Some("sha256"), None).map_err(|_| invalid.clone())?;
    hash.encode("sri").map_err(|_| invalid)
}

// Only a literal HTTPS URL without credentials, whitespace or a fragment.
pub(super) fn https(url: String) -> Result<String> {
    https_with(url, TARBALL)
}

fn https_with(url: String, invalid: Error) -> Result<String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| invalid.clone())?;
    let host = rest.split(['/', '?']).next().unwrap_or_default();
    if url.len() > 4096
        || host.is_empty()
        || host.contains('@')
        || url
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || b == b'#' || b >= 0x80)
    {
        return Err(invalid);
    }
    Ok(url)
}

fn check_entries(source: &LargeSource<'_>, most: usize) -> std::result::Result<(), String> {
    match source.entries().nth(most) {
        Some(_) => Err("verifying the unpacked tree: NAR exceeds entry limit".into()),
        None => Ok(()),
    }
}

// `baseNameOf` of a URL: its last nonempty path segment.
fn base_name(url: &str) -> &str {
    let url = url.trim_end_matches('/');
    url.rsplit('/').next().unwrap_or(url)
}

// Nix's store path names: at most 211 bytes of `[A-Za-z0-9+._?=-]`, never
// `.` or `..`, alone or before a dash.
fn valid_store_name(name: &str) -> bool {
    let dots = name.strip_prefix("..").or_else(|| name.strip_prefix('.'));
    (1..=211).contains(&name.len())
        && dots.is_none_or(|rest| !rest.is_empty() && !rest.starts_with('-'))
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
}

// GitHub owner and repository names. Never `.` or `..`.
pub(super) fn valid_name(name: &str) -> bool {
    (1..=100).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && name != "."
        && name != ".."
}

pub(super) fn full_rev(rev: &str) -> bool {
    rev.len() == 40 && rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jdix_store::source::{nar_from_files, nar_hash};

    #[test]
    fn a_fetched_tree_has_an_entry_limit_of_its_own() {
        let nar = nar_from_files([("a/b", &b""[..], false)]).unwrap();
        let hash = nar_hash(&nar);
        let source = LargeSource::verify(&nar, &hash).unwrap();
        // The root, a directory and a file.
        assert_eq!(check_entries(&source, 3), Ok(()));
        assert!(check_entries(&source, 2).is_err());
    }
}
