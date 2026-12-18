//! A lookup in the verified graph or explicitly authorized trees. The result is the original
//! sourceInfo, including its archive context. No output thunk is forced.

use super::{Eval, Head, Id};
use crate::locked_inputs::FetchPin;
use crate::verified::TreePin;
use crate::{Error, Result};

const REQUEST: Error =
    Error::Unsupported("builtins.fetchTree expects a pinned GitHub or shallow Git request");
const MISSING: Error =
    Error::Unsupported("builtins.fetchTree without a matching verified GitHub input");

pub(super) struct GitTree {
    url: String,
    rev: String,
    hash: String,
    info: Id,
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
        if !(4..=6).contains(&args.len()) {
            return Err(REQUEST);
        }
        for (key, _) in args.iter() {
            self.charge(64 + key.len())?;
        }
        let field = |eval: &mut Self, key: &str| {
            let id = eval.lookup(&args, key)?.ok_or(REQUEST)?;
            eval.force(id, depth)
        };
        let text = |eval: &mut Self, key: &str| match field(eval, key)? {
            Head::String(value) => Ok(value),
            _ => Err(REQUEST),
        };
        let kind = text(self, "type")?;
        let rev = text(self, "rev")?;
        let hash = self
            .lookup(&args, "narHash")?
            .map(|_| text(self, "narHash"))
            .transpose()?;
        // Require all fields for exactly one fetcher. Once these are
        // accounted for, no unknown options may remain.
        let count = args.len() - usize::from(hash.is_some());
        let (expected, id) = match (kind.as_ref(), count) {
            ("github", 4) => {
                let owner = text(self, "owner")?;
                let repo = text(self, "repo")?;
                self.github_tree(&owner, &repo, &rev)?
            }
            ("git", 5) => {
                let url = text(self, "url")?;
                if text(self, "ref")?.as_ref() != "HEAD"
                    || !matches!(field(self, "shallow")?, Head::Bool(true))
                {
                    return Err(REQUEST);
                }
                self.charge((128 + url.len() + rev.len()).saturating_mul(self.git_trees.len()))?;
                // SourceOptions rejects duplicate URL/revision pairs before evaluation.
                let Some(tree) = self
                    .git_trees
                    .iter()
                    .find(|p| p.url == url.as_ref() && p.rev == rev.as_ref())
                else {
                    // Keep arbitrary locations out of typed requests and diagnostics.
                    FetchPin::shallow_request(&url, &rev, hash.as_deref()).ok_or(REQUEST)?;
                    return Err(Error::MissingShallowGit(Box::new(
                        crate::ShallowGitRequest {
                            url: url.as_ref().into(),
                            rev: rev.as_ref().into(),
                            nar_hash: hash.as_deref().map(Into::into),
                        },
                    )));
                };
                (tree.hash.as_str(), tree.info)
            }
            _ => return Err(REQUEST),
        };
        if hash.as_deref().is_some_and(|given| given != expected) {
            return Err(Error::Unsupported("builtins.fetchTree narHash mismatch"));
        }
        self.force(id, depth)
    }

    fn github_tree(&mut self, owner: &str, repo: &str, rev: &str) -> Result<(&str, Id)> {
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
            return Err(MISSING);
        }
        Ok((&pin.nar_hash, *id))
    }
}
