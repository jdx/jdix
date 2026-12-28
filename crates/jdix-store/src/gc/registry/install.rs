use super::{Registry, RootKind, StoreLock, store};
use crate::{Client, Error, Installed, Object};
use std::io::{self, Read};

/// An installed closure whose root stays leased while the caller prepares
/// a private prefix. Drop on preparation failure. Use [Self::publish] for
/// the final rename, after all relocation and verification have succeeded.
#[must_use]
pub struct LeasedInstall<'a> {
    registry: &'a Registry,
    objects: Vec<Installed>,
    _lease: StoreLock,
}

impl Registry {
    /// Install an authenticated cache selection using [Client::install]'s
    /// layout and trust requirements (or [Client::install_verbatim]'s layout
    /// when this registry manages [crate::system::STORE]). The first object is
    /// the selected root.
    /// A snapshot cannot slip between installation and root registration.
    /// Concurrent installers may share this store but must reserve separate
    /// prefixes. Keep one trust anchor per regular store. Signed narinfos
    /// are retained for offline [Self::objects] even after all owners retire.
    /// Never publish a prefix when this returns an error.
    ///
    /// On [crate::system::STORE], verbatim installs root and lease only the
    /// declared signed closure (the root object and its signed narinfo
    /// references). If a verbatim tree contains a symlink to a store path
    /// outside that signed closure, the lease does not protect that external
    /// target from GC unless the caller roots it independently.
    pub fn install<R: Read>(
        &self,
        client: &Client,
        root: &str,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<LeasedInstall<'_>, Error> {
        self.leased(|| self.install_recorded(client, root, fetch))
    }

    /// Like [Self::install], but fetches and verifies narinfos concurrently,
    /// then downloads, verifies and stages the missing objects concurrently
    /// with up to `max_in_flight` requests (clamped to `1..=64`, see
    /// [crate::DEFAULT_CONCURRENCY]). `fetch` runs on worker threads.
    ///
    /// Output order, trust requirements, limits, root checks and proofs match
    /// [Self::install], including the verbatim closure-leasing rule on
    /// [crate::system::STORE] (only the declared signed closure is leased;
    /// symlink targets outside it must be rooted independently). Objects are
    /// published in the same order, dependencies
    /// first, and a failure still leaves every object before the failed one
    /// installed with its proof. On Linux filesystems that report lost writes
    /// themselves, such as ext4, XFS and Btrfs, a batch of objects shares one
    /// flush and one hold of the registry lock. If writing or flushing its
    /// staged trees and proofs fails, for example because the disk is full,
    /// none of that batch is published.
    ///
    /// Installs that run at once in one process share its open files: each
    /// then stages fewer objects ahead. The caller bounds their requests
    /// together, for example by having `fetch` wait for a permit that the
    /// reader it returns holds.
    pub fn install_concurrent<R: Read>(
        &self,
        client: &Client,
        root: &str,
        max_in_flight: usize,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
    ) -> Result<LeasedInstall<'_>, Error> {
        self.leased(|| self.install_recorded_concurrent(client, root, max_in_flight, fetch))
    }

    fn leased(
        &self,
        install: impl FnOnce() -> Result<Vec<Installed>, Error>,
    ) -> Result<LeasedInstall<'_>, Error> {
        let local = |source| Error::Store {
            path: self.store.display().to_string(),
            source,
        };
        // Bridge Client::install's activity lock to the root-specific lock.
        // Keep snapshots available during potentially lengthy relocation.
        let _activity = store::open_private(&self.store)
            .and_then(StoreLock::shared)
            .map_err(local)?;
        store::open_private(&self.store.join(super::DIRECTORY)).map_err(local)?;
        let objects = install()?;
        let lease = self
            .register(&objects[0].object, RootKind::Lease)
            .map_err(local)?;
        Ok(LeasedInstall {
            registry: self,
            objects,
            _lease: lease,
        })
    }
}

impl LeasedInstall<'_> {
    /// The authenticated output to register before passing control to a
    /// different owner. Keep this guard alive until the handoff succeeds.
    pub fn root(&self) -> &Object {
        &self.objects[0].object
    }

    /// Borrow the verified closure for relocation while its root stays live.
    pub fn objects(&self) -> &[Installed] {
        &self.objects
    }

    /// Commit a permanent receipt, then publish while still holding the lease.
    /// As with [super::Lease::record_receipt], all installs of this root
    /// share the receipt. Use this only for indefinite retention.
    /// If the callback fails or the process exits, the extra receipt stays
    /// live. A receipt is evidence for retention, never proof of publication.
    pub fn publish<T>(self, publish: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        self.registry.register(self.root(), RootKind::Receipt)?;
        publish()
    }
}
