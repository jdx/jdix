//! A lookup in the current verified flake graph. The result is the original
//! sourceInfo, including its archive context. No output thunk is forced.

use super::{Eval, Head, Id};
use crate::locked_inputs::{Forge, Source};
use crate::{Error, Result};

const REQUEST: Error = Error::Unsupported("builtins.fetchTree expects a pinned GitHub request");
const MISSING: Error =
    Error::Unsupported("builtins.fetchTree without a matching verified GitHub input");

impl<'a> Eval<'a> {
    pub(super) fn register_tree(&mut self, pin: &Source, source_info: Id) -> Result<()> {
        if pin.forge == Forge::Github {
            self.charge(
                512 + pin.owner.len() + pin.repo.len() + pin.dir.as_ref().map_or(0, String::len),
            )?;
            self.github_trees.push((pin.clone(), source_info));
        }
        Ok(())
    }

    pub(super) fn fetch_tree(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::Set(args) = self.force(arg, depth)? else {
            return Err(REQUEST);
        };
        if !(4..=5).contains(&args.len()) {
            return Err(REQUEST);
        }
        let mut owner = None;
        let mut repo = None;
        let mut rev = None;
        let mut hash = None;
        let mut github = false;
        for (key, id) in args.iter() {
            self.charge(64 + key.len())?;
            let Head::String(value) = self.force(*id, depth)? else {
                return Err(REQUEST);
            };
            match key.as_ref() {
                "type" if value.as_ref() == "github" => github = true,
                "owner" => owner = Some(value),
                "repo" => repo = Some(value),
                "rev" => rev = Some(value),
                "narHash" => hash = Some(value),
                _ => return Err(REQUEST),
            }
        }
        let (true, Some(owner), Some(repo), Some(rev)) = (github, owner, repo, rev) else {
            return Err(REQUEST);
        };
        // The graph has at most 512 nodes. Charge for all comparisons even
        // when the first candidate matches. Never select by label order.
        let cost = 128 + owner.len() + repo.len() + rev.len();
        self.charge(cost.saturating_mul(self.github_trees.len()))?;
        let mut matching = self.github_trees.iter().filter(|(pin, _)| {
            pin.owner == owner.as_ref() && pin.repo == repo.as_ref() && pin.rev == rev.as_ref()
        });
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
        if hash
            .as_deref()
            .is_some_and(|expected| expected != pin.nar_hash)
        {
            return Err(Error::Unsupported("builtins.fetchTree narHash mismatch"));
        }
        self.force(*id, depth)
    }
}
