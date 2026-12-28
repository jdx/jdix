//! An opt-in store at `/nix/store` itself, owned by the current user.
//!
//! By default mise-pkg keeps verbatim objects in a private store and
//! publishes relocated copies, so nothing needs root. A user who prefers
//! speed can instead dedicate `/nix/store` to mise-pkg: objects are then
//! installed at their original paths and used there, with no relocation,
//! no rewritten bytes and no Mach-O re-signing. It is single-user and has no
//! daemon. Setting it up needs root once, through a [plan] that the user
//! has explicitly agreed to. Nothing here selects this mode on its own: a
//! caller opts in by passing [STORE] as the store directory.
//!
//! [SystemStore::open] refuses any `/nix/store` that mise-pkg did not set
//! up for this user, and any sign of a Nix installation, so mise-pkg never
//! writes into or takes over a store that Nix manages. Every installer in
//! this crate that is handed a store under `/nix` runs the same check
//! first.

use rustix::process::geteuid;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub mod setup;
pub use setup::{
    Action, Plan, RootCommand, Runner, Status, Step, StepFailed, Sudo, VOLUME, plan, status,
};

/// The only store directory under `/nix` that mise-pkg accepts.
pub const STORE: &str = "/nix/store";

/// Written by [setup] as root. It names the user the store belongs to, so
/// mise-pkg can tell its own store from one another tool created.
pub const MARKER: &str = "/nix/.mise-pkg-store";

/// The store's private state beside it, such as the fingerprints that let a
/// reuse skip hashing an unchanged object again. `/nix` is root's, so
/// [setup] creates it for the user, with mode 0700. Nothing in it is needed:
/// without it every reuse hashes in full.
pub const STATE: &str = "/nix/.mise-pkg-state-store";

const MARKER_VERSION: &str = "mise-pkg-store v1";

/// Paths that only a Nix installation creates, relative to `/`. Any of them
/// means `/nix` belongs to Nix, whatever its owner, so mise-pkg leaves it
/// alone. The daemon's service definitions count even without a store: a
/// daemon could start and adopt one.
pub(crate) const NIX_EVIDENCE: &[&str] = &[
    "nix/var/nix/db",
    "nix/var/nix/daemon-socket",
    "nix/var/nix/profiles",
    "nix/var/nix/gcroots",
    "nix/receipt.json",
    "nix/nix-installer",
    "Library/LaunchDaemons/org.nixos.nix-daemon.plist",
    "Library/LaunchDaemons/systems.determinate.nix-daemon.plist",
    "etc/systemd/system/nix-daemon.service",
    "etc/systemd/system/nix-daemon.socket",
    "usr/lib/systemd/system/nix-daemon.service",
    "lib/systemd/system/nix-daemon.service",
];

/// Why `/nix/store` cannot be used as a mise-pkg system store.
#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    #[error(
        "{} belongs to a Nix installation, so mise-pkg will not use /nix/store. \
         mise-pkg never writes into a store that Nix manages",
        evidence.display()
    )]
    NixInstallation { evidence: PathBuf },
    #[error("{} does not exist. Set up the mise-pkg system store first", path.display())]
    Missing { path: PathBuf },
    #[error(
        "{} was not set up by mise-pkg ({reason}). mise-pkg only uses a /nix/store it set up",
        path.display()
    )]
    NotOurs { path: PathBuf, reason: String },
    #[error(
        "{} belongs to uid {owner}, not to the current user (uid {user})",
        path.display()
    )]
    Foreign {
        path: PathBuf,
        owner: u32,
        user: u32,
    },
    #[error("{} is unsafe: {reason}", path.display())]
    Unsafe { path: PathBuf, reason: String },
    #[error("cannot inspect {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl From<Refusal> for io::Error {
    fn from(refusal: Refusal) -> Self {
        let kind = match &refusal {
            Refusal::Missing { .. } => io::ErrorKind::NotFound,
            Refusal::Io { source, .. } => source.kind(),
            _ => io::ErrorKind::PermissionDenied,
        };
        io::Error::new(kind, refusal)
    }
}

/// A `/nix/store` that mise-pkg set up for the current user, checked when
/// opened. Keep the check fresh: open it again for each operation.
#[derive(Debug, Clone)]
pub struct SystemStore {
    root: PathBuf,
    user: u32,
}

impl SystemStore {
    /// Check `/nix/store`. It must be a real directory owned by the current
    /// user with no access for anyone else, under a `/nix` that only root or
    /// this user can change, next to the [MARKER] that [setup] wrote for this
    /// user. Nothing may show a Nix installation (see [Refusal::NixInstallation]).
    /// Nothing is created or changed.
    pub fn open() -> Result<Self, Refusal> {
        Self::open_in(Path::new("/"))
    }

    /// [Self::open] with every absolute path taken relative to `root`, for
    /// tests. Only `/` gives a store usable at original store paths.
    #[doc(hidden)]
    pub fn open_in(root: &Path) -> Result<Self, Refusal> {
        Self::open_for(root, geteuid().as_raw())
    }

    /// [Self::open_in] for the user `user`.
    pub(crate) fn open_for(root: &Path, user: u32) -> Result<Self, Refusal> {
        let at = |path: &str| root.join(path.trim_start_matches('/'));
        if let Some(evidence) = nix_installation(root)? {
            return Err(Refusal::NixInstallation { evidence });
        }
        let nix = at("/nix");
        let meta = metadata(&nix)?;
        trusted_directory(&nix, &meta, user)?;
        check_marker(&at(MARKER), user)?;
        let store = at(STORE);
        let meta = metadata(&store)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(Refusal::Unsafe {
                path: store,
                reason: "expected a directory, not a link or file".into(),
            });
        }
        if meta.uid() != user {
            return Err(Refusal::Foreign {
                path: store,
                owner: meta.uid(),
                user,
            });
        }
        // Its owner must be able to add objects, and no one else reach them.
        if meta.mode() & 0o777 != 0o700 {
            return Err(Refusal::Unsafe {
                path: store,
                reason: format!("mode {:o}, expected 700", meta.mode() & 0o777),
            });
        }
        Ok(Self {
            root: root.to_owned(),
            user,
        })
    }

    /// The store directory, [STORE] for [Self::open].
    pub fn path(&self) -> PathBuf {
        self.root.join(STORE.trim_start_matches('/'))
    }

    /// Open an existing GC [crate::gc::Registry] for this system store.
    ///
    /// Performs a fresh admission check before opening. Returns
    /// [io::ErrorKind::NotFound] if no registry has been initialized yet.
    ///
    /// Note that verbatim installs through [crate::gc::Registry::install] or
    /// [crate::gc::Registry::install_concurrent] into [STORE] root and lease
    /// only the declared signed closure (the object and its signed narinfo
    /// references); if a verbatim tree contains a symlink to a store path
    /// outside that signed closure, the lease does not protect that external
    /// target from GC unless the caller roots it independently.
    pub fn open_registry(&self) -> io::Result<crate::gc::Registry> {
        Self::open_for(&self.root, self.user)?;
        crate::gc::Registry::open(&self.path())
    }

    /// Initialize (or open an existing) GC [crate::gc::Registry] for this
    /// system store.
    ///
    /// Performs a fresh admission check before initializing. As with
    /// [Self::open_registry], verbatim installs into [STORE] root and lease
    /// only the declared signed closure; symlink targets outside that signed
    /// closure must be rooted independently to be protected from GC.
    pub fn initialize_registry(&self) -> io::Result<crate::gc::Registry> {
        Self::open_for(&self.root, self.user)?;
        crate::gc::Registry::initialize(&self.path())
    }

    /// Publish a local object that has no signed narinfo, such as a build
    /// output, at its original path from its uncompressed NAR. The archive
    /// must hash to `nar_size` and `nar_hash` (`sha256:<nix32>`), checked on
    /// the extracted tree before publication. An object already at that path
    /// must have the same hash, or this fails and leaves it alone. Links are
    /// kept verbatim. The caller authenticates the object and its references.
    /// Returns the object's path.
    ///
    /// If the store has a GC registry, the object is recorded there with
    /// its NAR hash and its `references`, the complete set the caller
    /// authenticated, as a build reports them, along with every store
    /// entry its files name. GC removes it once nothing keeps it, after the
    /// grace period, as it does signed objects. Until every reference is in
    /// the store, GC keeps it and what it names, so objects may be imported
    /// in any order.
    /// Root what must stay: a caller root with its store path and NAR hash,
    /// or a lease or pin on the object [crate::gc::Registry::local] returns
    /// for it. A build that uses an imported input for longer than the
    /// grace period must lease it.
    pub fn import_nar(
        &self,
        store_path: &str,
        nar_size: u64,
        nar_hash: &str,
        references: &[String],
        nar: impl io::Read,
    ) -> io::Result<PathBuf> {
        // The store may have changed since it was opened. Check it again
        // while the import holds it; the import never creates it.
        let check = || {
            Self::open_for(&self.root, self.user)
                .map(drop)
                .map_err(io::Error::from)
        };
        let expected = (nar_size, nar_hash);
        crate::store::import_verbatim(&self.path(), check, store_path, expected, references, nar)
    }

    /// Claim `store_path` for a build that writes it in place, such as an
    /// unsandboxed one. Until the claim is released, every installation and
    /// import refuses that path, and GC refuses to plan. See [Claim] for
    /// how a crashed holder's claim is finished.
    ///
    /// Fails with WouldBlock if the path is claimed already, and with
    /// AlreadyExists if anything is at it. This waits for installations
    /// into the store to finish, so never call it while installing into
    /// the store in the same process. The claim lives in [STATE],
    /// which setup creates.
    pub fn claim(&self, store_path: &str) -> io::Result<Claim> {
        let name = store_path
            .strip_prefix(crate::metadata::PREFIX)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid store path"))?;
        let check = || {
            Self::open_for(&self.root, self.user)
                .map(drop)
                .map_err(io::Error::from)
        };
        crate::store::claim(&self.path(), name, check)
    }
}

pub use crate::store::Claim;

/// Whether `path` spells the system store, [STORE]. It says nothing about
/// whether that store may be used: see [SystemStore::open].
pub fn is_system_store(path: &Path) -> bool {
    #[cfg(test)]
    if TEST_SYSTEM_STORE.with(|slot| slot.borrow().as_deref() == Some(path)) {
        return true;
    }
    path.as_os_str() == STORE
}

#[cfg(test)]
thread_local! {
    /// How often [guard] still admits a store in this thread, if limited.
    pub(crate) static ADMITTED: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// Optional path treated as the system store in tests on this thread.
    pub(crate) static TEST_SYSTEM_STORE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// For an installer handed `store`: refuse every path under `/nix` except a
/// valid [SystemStore], and say whether `store` is that store. A store
/// outside `/nix` passes untouched, as before.
pub(crate) fn guard(store: &Path) -> io::Result<bool> {
    #[cfg(test)]
    match ADMITTED.get() {
        Some(0) => return Err(io::Error::other("not admitted")),
        left => ADMITTED.set(left.map(|left| left - 1)),
    }
    #[cfg(test)]
    if TEST_SYSTEM_STORE.with(|slot| slot.borrow().as_deref() == Some(store)) {
        return Ok(true);
    }
    if !store.starts_with("/nix") {
        // Another spelling of /nix, as on a case-insensitive file system,
        // or a link to it, would skip these checks.
        if let Ok(nix) = fs::metadata("/nix")
            && store.ancestors().any(|dir| {
                fs::metadata(dir).is_ok_and(|m| m.dev() == nix.dev() && m.ino() == nix.ino())
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{} is /nix under another name. Use {STORE} itself",
                    store.display()
                ),
            ));
        }
        return Ok(false);
    }
    if !is_system_store(store) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is under /nix. The only store there mise-pkg uses is {STORE}",
                store.display()
            ),
        ));
    }
    SystemStore::open()?;
    Ok(true)
}

/// The first path that shows a Nix installation under `root`, if any.
pub fn nix_installation(root: &Path) -> Result<Option<PathBuf>, Refusal> {
    for path in NIX_EVIDENCE {
        let path = root.join(path);
        match path.symlink_metadata() {
            Ok(_) => return Ok(Some(path)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            // A directory we cannot search can hide the evidence.
            Err(source) => return Err(Refusal::Io { path, source }),
        }
    }
    Ok(None)
}

fn metadata(path: &Path) -> Result<fs::Metadata, Refusal> {
    path.symlink_metadata().map_err(|source| {
        if source.kind() == io::ErrorKind::NotFound {
            Refusal::Missing {
                path: path.to_owned(),
            }
        } else {
            Refusal::Io {
                path: path.to_owned(),
                source,
            }
        }
    })
}

/// A directory only root or `user` can change.
fn trusted_directory(path: &Path, meta: &fs::Metadata, user: u32) -> Result<(), Refusal> {
    let reason = if meta.file_type().is_symlink() || !meta.is_dir() {
        "expected a directory, not a link or file".to_owned()
    } else if meta.uid() != 0 && meta.uid() != user {
        format!(
            "owned by uid {}, neither root nor the current user",
            meta.uid()
        )
    } else if meta.mode() & 0o022 != 0 {
        format!("mode {:o} lets other users write", meta.mode() & 0o777)
    } else {
        return Ok(());
    };
    Err(Refusal::Unsafe {
        path: path.to_owned(),
        reason,
    })
}

/// The marker's contents for `uid`.
pub(crate) fn marker_text(uid: u32) -> String {
    format!("{MARKER_VERSION}\nuid {uid}\n")
}

fn check_marker(path: &Path, user: u32) -> Result<(), Refusal> {
    let not_ours = |reason: &str| Refusal::NotOurs {
        path: path.to_owned(),
        reason: reason.to_owned(),
    };
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(not_ours("no marker file"));
        }
        Err(source) => {
            return Err(Refusal::Io {
                path: path.to_owned(),
                source,
            });
        }
    };
    if !meta.is_file()
        || (meta.uid() != 0 && meta.uid() != user)
        || meta.mode() & 0o022 != 0
        || meta.len() > 64
    {
        return Err(Refusal::Unsafe {
            path: path.to_owned(),
            reason: "expected a small regular file that only root or this user can change".into(),
        });
    }
    let text = fs::read_to_string(path).map_err(|source| Refusal::Io {
        path: path.to_owned(),
        source,
    })?;
    let owner = text
        .strip_prefix(MARKER_VERSION)
        .and_then(|rest| rest.strip_prefix("\nuid "))
        .and_then(|rest| rest.strip_suffix('\n'))
        .and_then(|uid| uid.parse::<u32>().ok())
        .ok_or_else(|| not_ours("unrecognized marker"))?;
    if owner != user {
        return Err(Refusal::Foreign {
            path: path.to_owned(),
            owner,
            user,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests;
