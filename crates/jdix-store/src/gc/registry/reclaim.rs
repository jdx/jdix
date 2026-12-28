//! Explicit reclamation under one exclusive activity lock. The same-parent
//! rename commits a single removal. Never replay a list of intended removals.
use super::{
    Client, Faults, Inventory, Object, Registry, Root, history, invalid, inventory, metadata,
    store, sync_directory,
};
use crate::gc::{Entry, Plan, Reason, RootKind};
use journal::Journal;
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
    /// Installed objects found with a node another user owns, kept
    /// unchecked with their dependencies. Only objects this pass could
    /// otherwise remove, or whose root fails its check, are walked: see
    /// [crate::gc::RootKind::Foreign].
    pub foreign: Vec<String>,
    /// Installed objects found with a directory this user cannot search,
    /// kept unchecked with their dependencies. Walked as for
    /// [Self::foreign]. See [crate::gc::RootKind::Unverifiable].
    pub unverifiable: Vec<String>,
}

/// What [Registry::collect] did, or [Registry::preview_collect] would do.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Collected {
    /// Objects detached and cleaned by this call, as in [Reclaimed::objects].
    pub objects: usize,
    /// The sum of their signed NAR sizes.
    pub nar_bytes: u64,
    /// Objects found that could not be checked, so they were kept with
    /// everything they refer to, by store path.
    pub kept: Vec<KeptObject>,
}

/// An object that [Registry::collect] could not check.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct KeptObject {
    pub store_path: String,
    /// Why, for a person to read.
    pub reason: String,
}

// The objects a pass removes, dependents first.
fn batch(limit: usize) -> impl for<'p> Fn(&Plan<'p>) -> Vec<&'p Object> {
    move |plan| {
        let mut batch = plan.candidate_order().ordered;
        batch.truncate(limit);
        batch
    }
}

// The objects kept by a root of this kind on themselves.
fn kept(plan: &Plan<'_>, kind: RootKind) -> Vec<String> {
    let found = plan.objects.iter().filter(|decision| {
        decision.reasons.iter().any(|reason| {
            matches!(reason, Reason::Root(root)
                if root.kind == kind && root.store_path == decision.object.store_path)
        })
    });
    found.map(|d| d.object.store_path.clone()).collect()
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
    /// One damaged object ends the pass: see [Self::collect] for one that
    /// keeps it and goes on.
    /// A local output that [crate::system::SystemStore::import_nar] recorded
    /// is removed like any other object once nothing keeps it. One without a
    /// current record is never removed, and keeps every object it names: see
    /// [crate::gc::RootKind::Local].
    /// Zero only finishes interrupted cleanup and observes grace. Under one
    /// lock it authenticates the journal of any interrupted cleanup, then
    /// rechecks the signed metadata, reference graph and root metadata of
    /// every installed tree, as [Self::observe] does. It hashes the full
    /// contents of only the batch it selects, before saving grace history
    /// or removing anything. The exception is a store that may hold local
    /// outputs, such as the system store: if there is something to remove, its
    /// first run also hashes each kept signed object once, which can take
    /// long in a large store. Later runs hash only what changed since, also
    /// after a run that was interrupted, and each output that a version up
    /// to 1.7.0 left at the path of a removed signed object. Private stores
    /// without local outputs never pay this. Success is no integrity check of retained
    /// trees: see [Self::objects]. An object it could otherwise remove, or
    /// whose root fails its check, is walked first. If it has any node
    /// another user owns, or a directory this user cannot search, it is
    /// kept unchecked with its dependencies and listed in
    /// [Reclaimed::foreign] or [Reclaimed::unverifiable]. An object already
    /// kept by another root, with a sound root, is not walked or listed.
    /// In a store that may hold local outputs, one whose files can't be read
    /// keeps everything, as nobody knows what it needs, and is listed.
    /// No saved plan or caller-selected paths are accepted. Multi-object cycles
    /// and their dependencies are deferred. Signed proofs survive reclamation.
    ///
    /// Require a private store with persistent inode numbers across restarts
    /// for the store directory and all its contents (such as ext4, XFS, Btrfs,
    /// ZFS, or APFS; ephemeral `tmpfs` also satisfies this within its mount
    /// lifetime because no state survives a reboot). Do not rely on
    /// cross-restart reclamation recovery on an overlay or other filesystem
    /// without that guarantee; see [crate::gc::filesystem_support]. Also require
    /// trusted registry and parents, a trustworthy clock, and participation
    /// by *all* writers and consumers.
    /// Readers must register before lookup, recheck presence and hold leases
    /// through final use. Hold host locks before calling, account for all
    /// additional owners, and return an error on uncertainty. Do not reenter
    /// the registry from the callback. A grace interval cannot replace a lease.
    ///
    /// On Linux this requires openat2 with RESOLVE_NO_XDEV. The lock spans
    /// the inventory checks, hashing of the batch and cleanup. Bound the
    /// batch for busy stores.
    /// Returns WouldBlock if the store is busy. Errors may follow a committed
    /// prefix. Retry with fresh roots, even after a crash. An interrupted
    /// cleanup may block ordinary observations until recovered. Never remove
    /// journal files manually or authorize removal from a stale preview.
    /// A retry finishes authenticated detached cleanup before requesting
    /// external roots or verifying the live inventory. Either can still fail,
    /// preventing new removals without stranding the committed cleanup.
    /// Stages that an interrupted install left are removed after that cleanup.
    /// Before switching registry versions, quiesce all users and run
    /// a zero-limit retry to completion to retire reclamation metadata.
    ///
    /// # Offline recovery after inode renumbering
    ///
    /// A changed inode is indistinguishable from replacement. The collector
    /// refuses to purge the remaining tree even if its bytes match. If an
    /// operator independently confirms inode renumbering and ownership of
    /// this dedicated store and detached tree, preserve the tree as follows.
    /// Stop on uncertainty or suspected tampering.
    ///
    /// 1. Stop all store users and keep them stopped. Take the exclusive
    ///    advisory lock on the store directory and verify its identity.
    /// 2. Atomically rename only the reserved `.mise-pkg-reclaim-v1` entry
    ///    into a private directory outside the store on the same filesystem.
    ///    Use a no-replace rename without following links. Moving a sealed
    ///    directory between parents can require owner write permission.
    ///    Only for an independently verified directory, grant that permission
    ///    through a no-follow directory descriptor and restore the original
    ///    mode through it after the attempt. Never copy and delete, touch
    ///    live names, or edit the journal. Sync the destination directory and
    ///    then the store directory before releasing the lock.
    /// 3. With users still stopped, run this method with limit zero and
    ///    accurate roots. It authenticates the journal, confirms the detached
    ///    name is absent and retires the journal. Verify the contents of the
    ///    inventory before resuming use, for example with a warm
    ///    [Self::install] of each root. Keep the preserved tree for independent inspection
    ///    and leave reclamation disabled on this filesystem.
    pub fn reclaim<'a>(
        &self,
        client: &Client,
        now: u64,
        grace: u64,
        limit: usize,
        external_roots: impl FnOnce() -> io::Result<Vec<Root<'a>>>,
    ) -> io::Result<Reclaimed> {
        let faults = &mut Faults::end();
        self.reclaim_with(client, now, grace, limit, external_roots, faults)
    }

    /// [Self::reclaim], but an object that cannot be checked, such as one
    /// that was edited, doesn't end the pass. It is kept with everything it
    /// refers to, and listed with the reason in [Collected::kept], as is one
    /// that [Reclaimed::foreign] or [Reclaimed::unverifiable] would list. The
    /// rest is removed as usual.
    ///
    /// Only objects this pass could otherwise remove, or whose root fails its
    /// check, are found. What a kept object refers to comes from its signed
    /// proof or its local record. If it fails its check, what its files and
    /// links name is kept as well, as they can be other than recorded. What
    /// they name but the store doesn't have is ignored. If a proof, a record
    /// or such a file cannot be read, something is mounted among those files
    /// (without mount IDs, as before Linux 5.8, a mount of the same filesystem
    /// goes unnoticed), one of them is a pipe, a socket or a device, or an
    /// object that a proof refers to is missing, nobody can tell what is still
    /// needed: this then fails and removes nothing. A local output can be
    /// recorded before what it refers to is there. It is kept with what is.
    pub fn collect<'a>(
        &self,
        client: &Client,
        now: u64,
        grace: u64,
        limit: usize,
        external_roots: impl FnOnce() -> io::Result<Vec<Root<'a>>>,
    ) -> io::Result<Collected> {
        let mut faults = Faults::keep();
        let done = self.reclaim_with(client, now, grace, limit, external_roots, &mut faults)?;
        Ok(Collected {
            objects: done.objects,
            nar_bytes: done.nar_bytes,
            kept: self.kept(faults, done.foreign.into_iter().chain(done.unverifiable)),
        })
    }

    /// What [Self::collect] would remove without a grace period or a limit.
    /// Removes no object, only temporary folders of killed installs, and
    /// leaves the grace history as it is. If that history is damaged,
    /// [Self::collect] fails, but this doesn't notice. It doesn't finish an
    /// interrupted cleanup as [Self::collect] does first, and fails if that
    /// left an object detached.
    pub fn preview_collect<'a>(
        &self,
        client: &Client,
        now: u64,
        external_roots: impl FnOnce() -> io::Result<Vec<Root<'a>>>,
    ) -> io::Result<Collected> {
        let observation = self.observation()?;
        // As in a cleanup, which can't list the store with a stage in it.
        if crate::system::guard(&self.store).is_ok() {
            store::clear_stages(&self.store)?;
        }
        let roots = external_roots()?;
        let objects = observation.objects(client)?;
        let entries: Vec<_> = objects
            .iter()
            .map(|object| Entry {
                object,
                unreferenced_since: None,
            })
            .collect();
        let inventory = Inventory {
            complete: true,
            entries: &entries,
            roots: &roots,
        };
        let mut faults = Faults::keep();
        let (graph, roots) = observation.snapshot(&inventory, now, &mut faults)?;
        // Select as [Self::collect] does, so that both check the same objects.
        let batch = batch(usize::MAX);
        let plan = observation.judge(graph, &roots, now, 0, &batch, &mut faults)?;
        let removed = batch(&plan);
        let owned = [RootKind::Foreign, RootKind::Unverifiable].map(|kind| kept(&plan, kind));
        Ok(Collected {
            objects: removed.len(),
            nar_bytes: removed.iter().map(|object| object.nar_size).sum(),
            kept: self.kept(faults, owned.into_iter().flatten()),
        })
    }

    // Name the faults, and the objects kept for their owner or modes.
    fn kept(&self, faults: Faults, owned: impl Iterator<Item = String>) -> Vec<KeptObject> {
        let mut reasons = faults.into_reasons();
        for path in owned {
            reasons.entry(path).or_insert_with_key(|path| {
                let tree = self.store.join(&path[metadata::PREFIX.len()..]);
                let owned =
                    store::tree_ownership(&tree, false).and_then(|owner| owner.require_own());
                owned.err().map_or_else(
                    || "its owner or its modes just changed".into(),
                    |error| error.to_string(),
                )
            });
        }
        (reasons.into_iter())
            .map(|(store_path, reason)| KeptObject { store_path, reason })
            .collect()
    }

    fn reclaim_with<'a>(
        &self,
        client: &Client,
        now: u64,
        grace: u64,
        limit: usize,
        external_roots: impl FnOnce() -> io::Result<Vec<Root<'a>>>,
        faults: &mut Faults,
    ) -> io::Result<Reclaimed> {
        let observation = self.observation()?;
        // The store may have become one that a fresh open refuses. Finishing a
        // committed removal writes too, so its journal then stays until the
        // store is admitted again.
        crate::system::guard(&self.store)?;
        let store = observation.activity.file();
        check_directory(store, &self.store)?;
        let registry = self.store.join(super::DIRECTORY);
        let parent = store::open_private(&registry)?;
        let directory = registry.join(DIRECTORY);
        // A committed detach is independent of the live inventory. Finish it
        // even if another install has since left a missing proof. Only the
        // fully verified live snapshot below can authorize a new detach.
        Journal::recover_pending(store, &parent, &registry, client)?;
        store::clear_temporary(&self.store)?;
        store::clear_stages(&self.store)?;
        inventory::clear_pending(&registry)?;

        let roots = external_roots()?;
        // The callback runs host code. Never plan against different paths
        // from the ones covered by our lock and recovery.
        check_directory(store, &self.store)?;
        check_directory(&parent, &registry)?;
        // Only the selected objects are hashed, so the cost follows the
        // limit rather than the size of the store. They are hashed before
        // the grace checkpoint is saved.
        let batch = batch(limit);
        observation.with_plan(client, (now, grace), &roots, &batch, faults, |mut plan| {
            let mut result = Reclaimed {
                foreign: kept(&plan, RootKind::Foreign),
                unverifiable: kept(&plan, RootKind::Unverifiable),
                ..Reclaimed::default()
            };
            let batch = batch(&plan);
            if batch.is_empty() {
                return Ok(result);
            }
            // A prior publication or retirement might have stopped before
            // syncing its destination. Recovery needs the signed proof even
            // if a crash follows the first rename.
            for records in [inventory::DIRECTORY, super::local::DIRECTORY] {
                match store::open_private(&registry.join(records)) {
                    Ok(dir) => sync_directory(&dir)?,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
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
                jdix_core::sealed::rename_noreplace(
                    store,
                    Path::new(name),
                    store,
                    Path::new(DETACHED),
                )?;
                #[cfg(test)]
                INTERRUPT.get()("renamed")?;
                // Persist the detach before retiring the local record, while
                // the journal still names it, so a rolled-back rename keeps
                // its record and a crash after leaves recovery to finish.
                // Nothing can be at the name it left: this pass holds the lock.
                sync_directory(store)?;
                super::local::forget(
                    &registry,
                    &object.store_path,
                    &super::identity(object)?,
                    None,
                )?;
                tx.finish(store, &journal)?;
                result.objects += 1;
                result.nar_bytes += object.nar_size;
            }
            Journal::close(&parent)?;
            Ok(result)
        })
    }
}
