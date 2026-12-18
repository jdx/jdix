//! A lookup in the verified graph or explicitly authorized trees. The result is the original
//! sourceInfo, including its archive context. No output thunk is forced.
//!
//! Requests the expression locks itself, as pure Nix allows, go to the
//! caller's [LockedFetcher] when no verified tree matches. Unlocked requests
//! fail with Nix's pure evaluation error.

use super::closure::Meta;
use super::{Eval, FieldName, Fields, Head, Id};
use crate::bundle::TreeId;
use crate::locked_inputs::FetchPin;
use crate::verified::{LockedFetch, LockedFetcher, TreePin};
use crate::{Error, Result};
use mise_pkg_store::source::LargeSource;
use std::rc::Rc;

const REQUEST: Error =
    Error::Unsupported("builtins.fetchTree expects a pinned GitHub or shallow Git request");
const MISSING: Error =
    Error::Unsupported("builtins.fetchTree without a matching verified GitHub input");
const TARBALL: Error = Error::Unsupported("builtins.fetchTarball expects an HTTPS URL");
// One fetched tree per graph node, as for explicit grants.
const MAX_FETCHED: usize = crate::locked_inputs::MAX_NODES;

pub(super) struct GitTree {
    url: String,
    rev: String,
    hash: String,
    info: Id,
}

/// Trees fetched for requests the expression locked itself.
#[derive(Default)]
pub(super) struct Fetched<'a> {
    pub(super) fetcher: Option<&'a dyn LockedFetcher>,
    trees: Vec<(LockedFetch, TreeId, u64)>,
}

impl<'a> Fetched<'a> {
    pub(super) fn new(fetcher: Option<&'a dyn LockedFetcher>) -> Self {
        Self {
            fetcher,
            trees: Vec::new(),
        }
    }
}

impl<'a> Eval<'a> {
    pub(super) fn register_tree(&mut self, pin: TreePin<'_>, source_info: Id) -> Result<()> {
        match pin {
            TreePin::GitHub(pin) => {
                self.charge(
                    512 + pin.owner.len()
                        + pin.repo.len()
                        + pin.dir.as_ref().map_or(0, String::len),
                )?;
                self.github_trees.push((pin.clone(), source_info));
            }
            TreePin::ShallowGit { url, rev, hash, .. } => {
                self.charge(512 + url.len())?;
                self.git_trees.push(GitTree {
                    url: url.into(),
                    rev: rev.into(),
                    hash: hash.into(),
                    info: source_info,
                });
            }
        }
        Ok(())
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
            Some("tarball") => self.fetch_tarball_tree(&args, depth),
            Some("git") => self.fetch_git(&args, depth),
            _ => Err(REQUEST),
        }
    }

    /// `builtins.fetchTarball`: a URL and a SHA-256 in any of Nix's
    /// encodings. The result is the store path with its source context.
    pub(super) fn fetch_tarball(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let (url, sha256) = match self.force(arg, depth)?.without_context() {
            Head::String(url) => (url.to_string(), None),
            Head::Set(args) => {
                for (key, _) in args.iter() {
                    self.charge(64 + key.len())?;
                    if !matches!(key.as_ref(), "url" | "sha256" | "name") {
                        return Err(Error::Unexpected(key.to_string()));
                    }
                }
                let url = self
                    .text_field(&args, "url", depth, TARBALL)?
                    .ok_or_else(|| Error::Missing("url".into()))?;
                if self
                    .text_field(&args, "name", depth, TARBALL)?
                    .is_some_and(|name| name != "source")
                {
                    return Err(Error::Unsupported("builtins.fetchTarball name"));
                }
                let sha256 = self.text_field(&args, "sha256", depth, TARBALL)?;
                (url, sha256.filter(|hash| !hash.is_empty()))
            }
            _ => return Err(Error::Type("URL or attribute set for fetchTarball")),
        };
        let Some(sha256) = sha256 else {
            return Err(Error::PureEval(
                "in pure evaluation mode, 'fetchTarball' requires a 'sha256' argument".into(),
            ));
        };
        let nar_hash = sri(&sha256, "fetchTarball sha256")?;
        let url = https(url)?;
        let (tree, _) = self.locked_fetch(LockedFetch::Tarball { url, nar_hash })?;
        let overlay = self.source_overlay(tree, "", None, &[])?;
        let out = overlay[&FieldName::from("outPath")];
        self.force(out, depth)
    }

    fn fetch_github(&mut self, args: &Rc<Fields<'a>>, depth: usize) -> Result<Head<'a>> {
        for (key, _) in args.iter() {
            if !matches!(
                key.as_ref(),
                "type" | "owner" | "repo" | "rev" | "ref" | "narHash" | "lastModified"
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
            let reference = reference.map(|r| format!("/{r}")).unwrap_or_default();
            return Err(Error::PureEval(format!(
                "in pure evaluation mode, 'fetchTree' doesn't fetch unlocked input \
                 'github:{owner}/{repo}{reference}'"
            )));
        };
        // A ref next to a full commit is unsupported, as are other options.
        if reference.is_some() || !valid_name(&owner) || !valid_name(&repo) || !full_rev(&rev) {
            return Err(REQUEST);
        }
        // A tree from the root lock keeps its identity and lock metadata.
        // Only a missing tree may be fetched. Ambiguous pins and exhausted
        // budgets stay errors.
        // A pin the lock has but cannot serve still fixes the content.
        let fetcher = self.fetched.fetcher;
        let (pinned, tree) = match self.github_tree(&owner, &repo, &rev) {
            Ok((expected, tree)) => {
                if hash.as_deref().is_some_and(|given| given != expected) {
                    return Err(Error::Unsupported("builtins.fetchTree narHash mismatch"));
                }
                (Some(expected.to_owned()), tree)
            }
            Err(err) if fetcher.is_none() || err != MISSING => return Err(err),
            Err(_) => (None, None),
        };
        let id = match tree {
            Some(id) => id,
            None if fetcher.is_none() => return Err(MISSING),
            None => {
                let request = LockedFetch::GitHub {
                    owner,
                    repo,
                    rev: rev.clone(),
                    nar_hash: hash.or(pinned),
                };
                let (tree, modified) = self.locked_fetch(request)?;
                let (source, _) = self.archive(tree)?;
                let mut info = crate::verified::revision_fields(&rev, source.nar_hash());
                info.extend(crate::verified::modified_fields(modified));
                self.source_info(tree, &info)?
            }
        };
        self.force(id, depth)
    }

    fn fetch_tarball_tree(&mut self, args: &Rc<Fields<'a>>, depth: usize) -> Result<Head<'a>> {
        for (key, _) in args.iter() {
            if !matches!(key.as_ref(), "type" | "url" | "narHash" | "lastModified") {
                return Err(REQUEST);
            }
        }
        let url = self
            .text_field(args, "url", depth, REQUEST)?
            .ok_or(REQUEST)?;
        let given = self.int_field(args, "lastModified", depth)?;
        let Some(hash) = self.text_field(args, "narHash", depth, REQUEST)? else {
            return Err(Error::PureEval(format!(
                "in pure evaluation mode, 'fetchTree' doesn't fetch unlocked input '{url}'"
            )));
        };
        let nar_hash = sri(&hash, "fetchTree narHash")?;
        let url = https(url)?;
        let (tree, modified) = self.locked_fetch(LockedFetch::Tarball {
            url,
            nar_hash: nar_hash.clone(),
        })?;
        let modified = match given {
            Some(time) => u64::try_from(time).map_err(|_| REQUEST)?,
            None => modified,
        };
        let mut info = vec![("narHash", Meta::Text(nar_hash))];
        info.extend(crate::verified::modified_fields(modified));
        let id = self.source_info(tree, &info)?;
        self.force(id, depth)
    }

    fn fetch_git(&mut self, args: &Rc<Fields<'a>>, depth: usize) -> Result<Head<'a>> {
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
        self.charge((128 + url.len() + rev.len()).saturating_mul(self.git_trees.len()))?;
        // SourceOptions rejects duplicate URL/revision pairs before evaluation.
        let Some(tree) = self.git_trees.iter().find(|p| p.url == url && p.rev == rev) else {
            // Keep arbitrary locations out of typed requests and diagnostics.
            FetchPin::shallow_request(&url, &rev, hash.as_deref()).ok_or(REQUEST)?;
            if self.fetched.fetcher.is_some() {
                let request = LockedFetch::Git {
                    url,
                    rev: rev.clone(),
                    nar_hash: hash,
                };
                let (tree, modified) = self.locked_fetch(request)?;
                let (source, _) = self.archive(tree)?;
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
            return Err(Error::Unsupported("builtins.fetchTree narHash mismatch"));
        }
        let id = tree.info;
        self.force(id, depth)
    }

    /// Fetch through the caller, check the NAR against the pinned hash and
    /// mount it as a new tree. Repeated requests share one tree.
    fn locked_fetch(&mut self, request: LockedFetch) -> Result<(TreeId, u64)> {
        let cost = 1024 + request.url().len();
        self.charge(cost.saturating_mul(1 + self.fetched.trees.len()))?;
        if let Some((_, tree, modified)) = self.fetched.trees.iter().find(|(r, ..)| *r == request) {
            return Ok((*tree, *modified));
        }
        let Some(fetcher) = self.fetched.fetcher else {
            return Err(Error::Unsupported(
                "a locked fetch during evaluation without a fetcher",
            ));
        };
        if self.fetched.trees.len() >= MAX_FETCHED {
            return Err(Error::Limit);
        }
        let fail = |message: String| Error::Fetch(format!("{request}: {message}"));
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
        let source = LargeSource::verify(fetched.nar, fetched.nar_hash)
            .map_err(|err| fail(format!("verifying the unpacked tree: {err}")))?;
        let bundle = self
            .imports
            .as_ref()
            .ok_or(Error::InvalidSourcePath)?
            .bundle;
        let tree = bundle.mount_fetched(source)?;
        self.fetched
            .trees
            .push((request, tree, fetched.last_modified));
        Ok((tree, fetched.last_modified))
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

    // The locked NAR hash of a matching pin, with its tree when the pin's
    // metadata lets the lock serve it.
    fn github_tree(&mut self, owner: &str, repo: &str, rev: &str) -> Result<(&str, Option<Id>)> {
        // The graph has at most 512 nodes. Charge for all comparisons even
        // when the first candidate matches. Never select by label order.
        let cost = 128 + owner.len() + repo.len() + rev.len();
        self.charge(cost.saturating_mul(self.github_trees.len()))?;
        let mut matching = self
            .github_trees
            .iter()
            .filter(|(pin, _)| pin.owner == owner && pin.repo == repo && pin.rev == rev);
        let Some((pin, id)) = matching.next() else {
            return Err(MISSING);
        };
        if matching.any(|(other, _)| {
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
            return Ok((&pin.nar_hash, None));
        }
        Ok((&pin.nar_hash, Some(*id)))
    }
}

/// A SHA-256 in base16, nix32, base64 or SRI form, as SRI.
fn sri(hash: &str, what: &'static str) -> Result<String> {
    use mise_pkg_store::derivation::FixedHash;
    let invalid = Error::Unsupported(what);
    if hash.len() > 128 {
        return Err(invalid);
    }
    let hash = FixedHash::parse(hash, Some("sha256"), None).map_err(|_| invalid.clone())?;
    hash.encode("sri").map_err(|_| invalid)
}

// Only a literal HTTPS URL without credentials, whitespace or a fragment.
fn https(url: String) -> Result<String> {
    let rest = url.strip_prefix("https://").ok_or(TARBALL)?;
    let host = rest.split(['/', '?']).next().unwrap_or_default();
    if url.len() > 4096
        || host.is_empty()
        || host.contains('@')
        || url
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || b == b'#' || b >= 0x80)
    {
        return Err(TARBALL);
    }
    Ok(url)
}

// GitHub owner and repository names. Never `.` or `..`.
fn valid_name(name: &str) -> bool {
    (1..=100).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && name != "."
        && name != ".."
}

fn full_rev(rev: &str) -> bool {
    rev.len() == 40 && rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
