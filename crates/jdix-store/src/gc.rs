//! Reachability and explicit, locked reclamation for one private store.
//!
//! [plan] is purely in memory. On Linux and macOS, the optional registry
//! reconciles a snapshot with installed objects and persistent root records.
//!
//! Supply one consistent snapshot of authenticated [Object]s and live roots.
//! Callers authenticate metadata and associate history with the full path
//! and NAR hash. The planner checks the graph without reading the store.
//! Discard stale history if identity or continuity of observation is uncertain.
//! A plan is historical evidence only. A lease can appear immediately after
//! the snapshot, so a candidate is never authorization to remove an object.

use crate::{Object, metadata};
use std::collections::{BTreeMap, BTreeSet};

mod auto;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use auto::auto_collect_garbage;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) use auto::auto_collect_garbage_with;
pub use auto::{
    AutoGcPolicy, AutoGcReport, DEFAULT_AUTO_GC_GRACE_SECS, DEFAULT_AUTO_GC_INTERVAL_SECS,
    DEFAULT_AUTO_GC_MAX_DELETIONS,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod fs;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use fs::{FilesystemSupport, filesystem_support};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod registry;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use registry::{
    Collected, KeptObject, Lease, LeasedInstall, Reclaimed, Registry, UnrecordedLease,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use registry::{
    check_reuse, clear_local, forget_missing, linked, lock_publication, lock_registry, lock_reuse,
    missing_names, preflight, record_local, references,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use registry::{ApplicationLease, ClaimError};

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) use registry::{INODE, INTERRUPT};
#[cfg(test)]
mod tests;

/// An object from the private store and its previous reachability history.
#[derive(Debug, Clone, Copy)]
pub struct Entry<'a> {
    pub object: &'a Object,
    /// Unix timestamp in seconds when this object lost its last live root.
    /// None starts a new grace interval if it is unreachable in this snapshot.
    pub unreferenced_since: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RootKind {
    Receipt,
    Pin,
    Lease,
    /// A store object whose files a managed prefix still hard-links.
    /// Removing it would free nothing, and the link shows it is in use.
    Linked,
    /// An installed object with any node another user owns, as after a
    /// restore by another account. It is neither checked nor removed, and
    /// keeps its dependencies. Installs, pins and repair refuse it until the
    /// store is given back to the current user or the object is removed.
    /// GC walks only the objects it may remove and those whose root fails
    /// its check, so an object already kept by another root, with a sound
    /// root over another user's file, keeps that root instead.
    Foreign,
    /// An installed object with a directory this user cannot search, so
    /// the files below it cannot be checked for another owner. Kept,
    /// refused and found like [Self::Foreign].
    /// [crate::gc::Registry::repair] restores the directory modes and then
    /// decides.
    Unverifiable,
    /// An object that an unrecorded local output refers to. A local output
    /// is a store entry with no signed proof, such as an output built and
    /// published here. One recorded at import is an object like any other.
    /// One with no current record, or that names such an entry, is kept,
    /// and so is every object it names: those its record lists, or else
    /// those whose hash part appears in its files or link targets.
    Local,
}

/// A live install receipt, explicit offline pin, currently held lease or
/// hard-linked object.
/// Use the original identity, never a relocated path or a shortened hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Root<'a> {
    pub kind: RootKind,
    pub store_path: &'a str,
    pub nar_hash: &'a str,
}

/// All evidence for one private store at one point in time.
pub struct Inventory<'a> {
    /// Set only when all private objects, live roots and active leases were
    /// accounted for together. Unknown or changing lease state is incomplete.
    pub complete: bool,
    pub entries: &'a [Entry<'a>],
    pub roots: &'a [Root<'a>],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason<'a> {
    /// This root reaches the object, possibly through other references.
    Root(Root<'a>),
    /// This object or a dependent still has time left in grace.
    Grace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision<'a> {
    pub object: &'a Object,
    /// Empty only for a candidate. Identical roots share one attribution.
    pub reasons: BTreeSet<Reason<'a>>,
    /// History for the next snapshot. Live reachability resets this to None.
    pub unreferenced_since: Option<u64>,
}

impl Decision<'_> {
    /// True when neither a live root nor grace protects the object.
    pub fn is_candidate(&self) -> bool {
        self.reasons.is_empty()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Plan<'a> {
    /// One decision per upstream store path, in byte order.
    pub objects: Vec<Decision<'a>>,
    /// Sum of signed NAR sizes for retained objects, counting shared paths once.
    pub retained_nar_bytes: u64,
    /// Sum of signed NAR sizes for candidates. Actual disk usage can differ.
    pub candidate_nar_bytes: u64,
}

/// Dry-run ordering of the candidates in a single [Plan].
/// Both lists count toward [Plan::candidate_nar_bytes].
#[derive(Debug, PartialEq, Eq)]
pub struct CandidateOrder<'a> {
    /// Dependents before dependencies, breaking ties by store path.
    pub ordered: Vec<&'a Object>,
    /// Cycles spanning multiple objects and all candidate dependencies
    /// still needed by those cycles, in store path order.
    pub deferred: Vec<&'a Object>,
}

impl<'a> Plan<'a> {
    /// Preview which candidates could leave the inventory one at a time.
    /// After any prefix of this order, every remaining reference still
    /// resolves. A self-reference disappears with its object. A cycle of
    /// distinct objects needs a separate recovery protocol and is deferred.
    ///
    /// This neither changes the store nor authorizes deletion. A lease can
    /// start immediately after planning. Never act on a saved order.
    pub fn candidate_order(&self) -> CandidateOrder<'a> {
        let mut remaining = BTreeMap::new();
        for decision in &self.objects {
            if decision.is_candidate() {
                let object = decision.object;
                remaining.insert(object.store_path.as_str(), (object, 0usize));
            }
        }
        for decision in &self.objects {
            for dependency in &decision.object.references {
                if dependency != &decision.object.store_path
                    && let Some((_, users)) = remaining.get_mut(dependency.as_str())
                {
                    *users += 1;
                }
            }
        }

        let mut ready: BTreeSet<_> = remaining
            .iter()
            .filter_map(|(&path, &(_, users))| (users == 0).then_some(path))
            .collect();
        let mut ordered = Vec::new();
        while let Some(path) = ready.pop_first() {
            let (object, _) = remaining.remove(path).expect("ready candidate");
            ordered.push(object);
            for dependency in &object.references {
                // The object is already absent, including for self-edges.
                if let Some((_, users)) = remaining.get_mut(dependency.as_str()) {
                    *users -= 1;
                    if *users == 0 {
                        ready.insert(dependency.as_str());
                    }
                }
            }
        }
        CandidateOrder {
            ordered,
            deferred: remaining.into_values().map(|(object, _)| object).collect(),
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("incomplete private store inventory")]
    Incomplete,
    #[error("invalid object identity, size or references: {0}")]
    Invalid(String),
    #[error("duplicate store path or ambiguous cache key: {0}")]
    Ambiguous(String),
    #[error("missing store object: {0}")]
    Missing(String),
    #[error("root NAR hash disagrees with inventory: {0}")]
    RootMismatch(String),
    #[error("unreferenced time is in the future: {0}")]
    Future(String),
    #[error("NAR byte total overflow")]
    Overflow,
}

type Graph<'a> = BTreeMap<&'a str, Decision<'a>>;

fn validate<'a>(entries: &[Entry<'a>], now: u64) -> Result<Graph<'a>, Error> {
    let mut graph = Graph::new();
    let mut keys = BTreeSet::new();
    for entry in entries {
        let object = entry.object;
        let unreferenced_since = entry.unreferenced_since;
        let path = &object.store_path;
        let key = metadata::path_hash(path).ok_or_else(|| Error::Invalid(path.clone()))?;
        if !keys.insert(key) {
            return Err(Error::Ambiguous(path.clone()));
        }
        if !object
            .nar_hash
            .strip_prefix("sha256:")
            .is_some_and(metadata::digest)
            || !(1..=metadata::MAX_NAR_SIZE).contains(&object.nar_size)
            || object.references.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err(Error::Invalid(path.clone()));
        }
        if unreferenced_since.is_some_and(|since| since > now) {
            return Err(Error::Future(path.clone()));
        }
        graph.insert(
            path,
            Decision {
                object,
                reasons: BTreeSet::new(),
                unreferenced_since,
            },
        );
    }
    // Even disconnected components must be complete before reporting candidates.
    for decision in graph.values() {
        for reference in &decision.object.references {
            if !graph.contains_key(reference.as_str()) {
                return Err(Error::Missing(reference.clone()));
            }
        }
    }
    Ok(graph)
}

fn mark<'a>(graph: &mut Graph<'a>, path: &'a str, reason: Reason<'a>) {
    let mut pending = vec![path];
    while let Some(path) = pending.pop() {
        let decision = graph.get_mut(path).expect("validated root and references");
        if decision.reasons.insert(reason) {
            pending.extend(decision.object.references.iter().map(String::as_str));
        }
    }
}

/// Plan at Unix time `now` with a grace interval in seconds. An unreachable
/// object becomes eligible exactly at the boundary unless another retained
/// object depends on it. No partial result is returned on invalid evidence.
pub fn plan<'a>(inventory: &Inventory<'a>, now: u64, grace: u64) -> Result<Plan<'a>, Error> {
    if !inventory.complete {
        return Err(Error::Incomplete);
    }
    decide(
        validate(inventory.entries, now)?,
        inventory.roots,
        now,
        grace,
    )
}

fn decide<'a>(
    mut graph: Graph<'a>,
    roots: &[Root<'a>],
    now: u64,
    grace: u64,
) -> Result<Plan<'a>, Error> {
    for &root in roots {
        let decision = graph
            .get(root.store_path)
            .ok_or_else(|| Error::Missing(root.store_path.to_owned()))?;
        if decision.object.nar_hash != root.nar_hash {
            return Err(Error::RootMismatch(root.store_path.to_owned()));
        }
        mark(&mut graph, root.store_path, Reason::Root(root));
    }

    // Compute history before propagating grace. Otherwise a dependency kept
    // only by grace would restart its own timer on every planning pass.
    let mut recent = Vec::new();
    for (&path, decision) in &mut graph {
        if decision.reasons.is_empty() {
            let since = *decision.unreferenced_since.get_or_insert(now);
            if now - since < grace {
                recent.push(path);
            }
        } else {
            decision.unreferenced_since = None;
        }
    }
    for path in recent {
        mark(&mut graph, path, Reason::Grace);
    }

    let mut retained_nar_bytes = 0u64;
    let mut candidate_nar_bytes = 0u64;
    for decision in graph.values() {
        let total = if decision.is_candidate() {
            &mut candidate_nar_bytes
        } else {
            &mut retained_nar_bytes
        };
        *total = total
            .checked_add(decision.object.nar_size)
            .ok_or(Error::Overflow)?;
    }
    Ok(Plan {
        objects: graph.into_values().collect(),
        retained_nar_bytes,
        candidate_nar_bytes,
    })
}
