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
    /// layout and trust requirements. The first object is the selected root.
    /// A snapshot cannot slip between installation and root registration.
    /// Concurrent installers may share this store but must reserve separate
    /// prefixes. Keep one trust anchor per regular store. Signed narinfos
    /// are retained for offline [Self::objects] even after all owners retire.
    /// Never publish a prefix when this returns an error.
    pub fn install<R: Read>(
        &self,
        client: &Client,
        root: &str,
        fetch: impl FnMut(&str) -> io::Result<R>,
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
        let objects = self.install_recorded(client, root, fetch)?;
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
