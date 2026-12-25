//! Ask about every Go module that a graph needs before anything is fetched
//! from the public Go proxy.

use super::{BuildCache, BuildGraph, Recipe};
use crate::derivation::fixed::Fetcher;
use crate::derivation::store::{Built, StorePlan};
use crate::{BuildError, Input};
use std::collections::{BTreeMap, BTreeSet};

impl BuildGraph {
    /// If the fetcher asks for Go modules, realize what the sources with their
    /// `go.sum` need and nothing else, then ask about all modules at once. Those
    /// from an earlier build are not asked for, as nothing is sent for them. The
    /// receipts stay in `cache`, so the run after this uses the same sources.
    ///
    /// Only where a source itself needs Go modules is there another question
    /// about that source, once those are allowed and fetched.
    pub(super) fn ask_for_go_modules(
        &self,
        cache: &mut BuildCache,
        fetcher: &mut Fetcher<'_>,
        sandboxed: bool,
        mut execute: impl FnMut(StorePlan) -> Result<Built, BuildError>,
    ) -> Result<(), BuildError> {
        if !fetcher.asks_for_go_modules() {
            return Ok(());
        }
        let is_go = |node: &super::Node| matches!(&node.recipe, Recipe::Fixed(f) if f.is_go());
        let mut open: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
        let mut index = None;
        for (at, node) in self.nodes.iter().enumerate() {
            if is_go(node) && !self.is_earlier(node) {
                let index = index.get_or_insert_with(|| self.index());
                open.insert(at, self.below(at, index));
            }
        }
        while !open.is_empty() {
            let ready: Vec<usize> = open
                .iter()
                .filter(|(_, below)| below.iter().all(|at| !open.contains_key(at)))
                .map(|(at, _)| *at)
                .collect();
            let needed: BTreeSet<usize> = ready.iter().flat_map(|at| &open[at]).copied().collect();
            let label = "preparing the sources of Go modules";
            let (walk, _) = self.walk(
                label,
                cache,
                Some(&mut *fetcher),
                sandboxed,
                Some(&needed),
                &mut execute,
            )?;
            let mut requests = Vec::new();
            for at in &ready {
                let node = &self.nodes[*at];
                if let Recipe::Fixed(fixed) = &node.recipe {
                    let sources = walk.sources(node)?;
                    // One without a usable source leaves the output to another.
                    let mut recipes = std::iter::once(fixed).chain(&node.alternatives);
                    requests.extend(recipes.find_map(|fixed| fixed.go_request(&sources)));
                }
            }
            fetcher.ask_for_go_modules(requests)?;
            for at in ready {
                open.remove(&at);
            }
        }
        Ok(())
    }

    /// The position of the node that realizes each .drv key.
    pub(super) fn index(&self) -> BTreeMap<&str, usize> {
        let mut index = BTreeMap::new();
        for (at, node) in self.nodes.iter().enumerate() {
            for key in node.aliases.iter().chain([&node.name]) {
                index.insert(key.as_str(), at);
            }
        }
        index
    }

    /// Every node that the node at `at` depends on.
    fn below(&self, at: usize, index: &BTreeMap<&str, usize>) -> BTreeSet<usize> {
        let mut below = BTreeSet::new();
        let mut next = vec![at];
        while let Some(at) = next.pop() {
            for edge in &self.nodes[at].edges {
                // A bound output is here already, even one of a local node.
                if let Input::Output { drv, .. } = edge
                    && !self.leaves.contains_key(edge)
                    && below.insert(index[drv.as_str()])
                {
                    next.push(index[drv.as_str()]);
                }
            }
        }
        below
    }
}
