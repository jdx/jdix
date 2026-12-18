//! Explicit reclamation under one exclusive activity lock. The same-parent
//! rename commits a single removal. Never replay a list of intended removals.
use super::{Client, Registry, Root, history, invalid, inventory, metadata, store, sync_directory};
use journal::Journal;
use rustix::fs::{RenameFlags, renameat_with};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;

mod journal;
mod tree;

pub(super) const DIRECTORY: &str = "reclaim-v1";
pub(super) const DETACHED: &str = ".mise-pkg-reclaim-v1";
#[cfg(test)]
thread_local! {
    pub(crate) static INTERRUPT: std::cell::Cell<fn(&str) -> io::Result<()>> = const { std::cell::Cell::new(|_| Ok(())) };
}

/// Objects detached and cleaned by this call. Completing an earlier interrupted
/// cleanup is excluded. Signed NAR sizes are not a measure of free disk space.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Reclaimed {
    pub objects: usize,
    pub nar_bytes: u64,
}

fn check_directory(directory: &File, path: &Path) -> io::Result<()> {
    let held = directory.metadata()?;
    let current = store::open_private(path)?.metadata()?;
    if (held.dev(), held.ino()) != (current.dev(), current.ino()) {
        return Err(invalid("store replaced during reclamation"));
    }
    Ok(())
}

impl Registry {
    /// Reclaim at most `limit` objects from one dedicated regular signed store.
    /// Zero only finishes interrupted cleanup and observes grace. Like
    /// [Self::with_candidates], authenticates everything again under one lock.
    /// No saved plan or caller-selected paths are accepted. Multi-object cycles
    /// and their dependencies are deferred. Signed proofs survive reclamation.
    ///
    /// Only use this with a stable private store, trusted registry and parents,
    /// a trustworthy clock, and *all* writers and consumers participating.
    /// Readers must register before lookup, recheck presence and hold leases
    /// through final use. Hold host locks before calling, account for all
    /// additional owners, and return an error on uncertainty. Do not reenter
    /// the registry from the callback. A grace interval cannot replace a lease.
    ///
    /// On Linux this requires openat2 with RESOLVE_NO_XDEV. The lock spans
    /// whole-store verification and cleanup. Bound the batch for busy stores.
    /// Returns WouldBlock if the store is busy. Errors may follow a committed
    /// prefix. Retry with fresh roots, even after a crash. An interrupted
    /// cleanup may block ordinary observations until recovered. Never remove
    /// journal files manually or authorize removal from a stale preview.
    /// A retry finishes authenticated detached cleanup before requesting
    /// external roots or verifying the live inventory. Either can still fail,
    /// preventing new removals without stranding the committed cleanup.
    /// Before switching registry versions, quiesce all users and run
    /// a zero-limit retry to completion to retire reclamation metadata.
    pub fn reclaim<'a>(
        &self,
        client: &Client,
        now: u64,
        grace: u64,
        limit: usize,
        external_roots: impl FnOnce() -> io::Result<Vec<Root<'a>>>,
    ) -> io::Result<Reclaimed> {
        let observation = self.observation()?;
        let store = &observation.activity.0;
        check_directory(store, &self.store)?;
        let registry = self.store.join(super::DIRECTORY);
        let parent = store::open_private(&registry)?;
        let directory = registry.join(DIRECTORY);
        // A committed detach is independent of the live inventory. Finish it
        // even if another install has since left a missing proof. Only the
        // fully verified live snapshot below can authorize a new detach.
        Journal::recover_pending(store, &parent, &registry, client)?;

        let roots = external_roots()?;
        // The callback runs host code. Never plan against different paths
        // from the ones covered by our lock and recovery.
        check_directory(store, &self.store)?;
        check_directory(&parent, &registry)?;
        observation.with_plan(client, now, grace, &roots, |mut plan| {
            let mut result = Reclaimed::default();
            let mut batch = plan.candidate_order().ordered;
            batch.truncate(limit);
            if batch.is_empty() {
                return Ok(result);
            }
            // A prior publication or retirement might have stopped before
            // syncing its destination. Recovery needs the signed proof even
            // if a crash follows the first rename.
            sync_directory(&store::open_private(&registry.join(inventory::DIRECTORY))?)?;
            if let Some(archive) = super::owner::open_history(&registry)? {
                sync_directory(&archive)?;
            }
            fs::DirBuilder::new().mode(0o700).create(&directory)?;
            let journal = store::open_private(&directory)?;
            sync_directory(&parent)?;

            // Write the survivor checkpoint first. An interrupted batch can
            // restart grace for its uncommitted suffix and dependencies, but
            // never exposes stale grace on a reinstall or resets unrelated ages.
            let selected: HashSet<_> = batch.iter().map(|o| o.store_path.as_str()).collect();
            plan.objects
                .retain(|d| !selected.contains(d.object.store_path.as_str()));
            let ages = registry.join(history::DIRECTORY);
            history::save(&ages, &plan, now)?;
            sync_directory(&store::open_private(&ages)?)?;
            for object in batch {
                let name = &object.store_path[metadata::PREFIX.len()..];
                let tx = Journal::prepare(store, object, &directory, &journal)?;
                #[cfg(test)]
                INTERRUPT.get()("prepared")?;
                renameat_with(store, name, store, DETACHED, RenameFlags::NOREPLACE)?;
                #[cfg(test)]
                INTERRUPT.get()("renamed")?;
                tx.finish(store, &journal)?;
                result.objects += 1;
                result.nar_bytes += object.nar_size;
            }
            Journal::close(&parent)?;
            Ok(result)
        })
    }
}
