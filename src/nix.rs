//! Install a pinned Nix output without invoking Nix or running the package.
pub use mise_pkg_relocate::Report;
pub use mise_pkg_store::Client;

use mise_pkg_relocate::{StoreObject, relocate};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, FileType, Metadata};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error(transparent)]
    Cache(#[from] mise_pkg_store::Error),
    #[error("cannot publish a private Nix closure: {0}")]
    Local(#[from] io::Error),
}

/// Verify and extract the closure into a reusable store, then publish a
/// relocated copy in one rename. The caller must authenticate the choice of
/// `root`, supply a trusted cache reader and hold exclusive access to the
/// installation paths. A cache key is relative to the caller's trusted origin.
/// If fetching over HTTP, restrict redirects to that origin and set timeouts.
/// The first object in the returned report is the requested output.
///
/// Reserve `prefix` as an empty 0700 directory in a private, writable parent.
/// Use disjoint, canonical absolute paths under trusted parents. The store
/// must be a dedicated private directory or absent with an existing parent.
/// The prefix must be stable and short enough for binary relocation.
/// Its filesystem must support exclusive rename (no replacement), directory
/// locks and user extended attributes. Names starting with `@` or
/// `.mise-pkg-install-` are reserved for staging. A one-byte prefix uses
/// the single `@` slot and can contend with other installs in that parent.
/// Retry with the same empty prefix to reclaim an interrupted staging tree.
///
/// A successful call replaces the empty directory with the entire closure.
/// On error the reserved prefix stays empty and verified upstream objects
/// remain reusable. Publication is atomic for readers, not crash-durable.
/// Keep the returned report local. Its paths and digests describe the copy.
pub fn install<R: Read>(
    client: &Client,
    root: &str,
    store: &Path,
    prefix: &Path,
    fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<Report, InstallError> {
    let reservation = validate_paths(store, prefix)?;
    let marker = recover_stage(&reservation, prefix, store)?;
    let installed = client.install(root, store, fetch)?;
    let closure = installed
        .into_iter()
        .map(|installed| StoreObject {
            store_path: installed.object.store_path,
            nar_hash: installed.object.nar_hash,
        })
        .collect::<Vec<_>>();
    let stage = Stage::create(prefix, marker)?;
    let report = relocate(store, &stage.tree, prefix, &closure)?;
    for object in &report.objects {
        let upstream = Path::new(&object.source.store_path);
        let source = store.join(
            upstream
                .file_name()
                .ok_or_else(|| invalid("missing store name"))?,
        );
        let local = object
            .path
            .file_name()
            .ok_or_else(|| invalid("missing relocated name"))?;
        verify_names(&source, &stage.tree.join(local))?;
    }
    // Keep a descriptor open so a replacement cannot reuse the same inode.
    // Rename also refuses to replace a nonempty directory.
    if !same_dir(&reservation.metadata()?, &prefix.symlink_metadata()?) {
        return Err(invalid("reserved prefix changed during installation").into());
    }
    stage.publish(prefix)?;
    Ok(report)
}

// The reservation lock serializes retries. An unpublished stage always
// has one of two names. It starts empty at a known private location, then
// moves to a short sibling only after its recovery record exists. Cleanup
// reverses the move before deleting the record or releasing the inode.
fn recover_stage(reservation: &File, prefix: &Path, store: &Path) -> io::Result<PathBuf> {
    reservation.try_lock()?;
    let reserved = reservation.metadata()?;
    let parent = prefix
        .parent()
        .ok_or_else(|| invalid("missing installation parent"))?;
    let marker = parent.join(format!(
        ".mise-pkg-install-{:x}-{:x}",
        reserved.dev(),
        reserved.ino()
    ));
    if store.starts_with(&marker) || prefix == marker {
        return Err(invalid(
            "installation path overlaps reserved staging record",
        ));
    }
    let Some(meta) = optional(marker.symlink_metadata())? else {
        return Ok(marker);
    };
    if remove_masked_empty(&marker, &meta)? {
        return Ok(marker);
    }
    check_parents(store, Some(&meta))?;
    if store.try_exists()? && same_dir(&meta, &store.metadata()?) {
        return Err(invalid("staging record aliases the store"));
    }
    let parked = marker.join("empty");
    let record = marker.join("record");
    // read_link ensures an unexpected regular file is never unlinked.
    let target = optional(fs::read_link(&record))?;
    if let Some(meta) = optional(parked.symlink_metadata())? {
        // A stop before the first rename or after the reverse rename.
        // Never consult the short name here: it can belong to someone else.
        if remove_masked_empty(&parked, &meta)? {
            fs::remove_dir(&marker)?;
            return Ok(marker);
        }
        if parked.read_dir()?.next().transpose()?.is_some() {
            return Err(invalid("unexpected files in reserved staging directory"));
        }
        if target.is_some() {
            fs::remove_file(record)?;
        }
        fs::remove_dir(parked)?;
    } else if let Some(target) = target {
        let (identity, leaf) = target
            .to_str()
            .and_then(|s| s.split_once('/'))
            .ok_or_else(|| invalid("invalid staging record"))?;
        if !leaf
            .strip_prefix('@')
            .is_some_and(|suffix| suffix.bytes().all(|b| b.is_ascii_alphanumeric()))
            || !identity.starts_with("mise-pkg-v1:")
        {
            return Err(invalid("invalid staging name"));
        }
        let tree = parent.join(leaf);
        if let Some(dir) = optional(tree.symlink_metadata())? {
            check_private(&dir)?;
            if same_dir(&reserved, &dir)
                || store.try_exists()? && same_dir(&store.metadata()?, &dir)
            {
                return Err(invalid("staging record aliases an installation path"));
            }
            check_parents(store, Some(&dir))?;
            let lock = File::open(&tree)?;
            if !same_dir(&dir, &lock.metadata()?) {
                return Err(invalid("staging directory changed during recovery"));
            }
            // Inode numbers can be reused after publication. Only the
            // original stage carries the nonce written before its first move.
            let mut nonce = [0u8; 16];
            if rustix::fs::fgetxattr(&lock, STAGE_TAG, &mut nonce[..])? != nonce.len() {
                return Err(invalid("invalid staging nonce"));
            }
            if identity == stage_identity(&dir, nonce) {
                lock.try_lock()?;
                discard(&marker, &tree, &lock)?;
            } else {
                // Another installer has reused the short name. Its lock
                // protects its own tree and is irrelevant to our stale record.
                fs::remove_file(record)?;
            }
        } else {
            // Publication may have committed just before the process stopped.
            fs::remove_file(record)?;
        }
    }
    fs::remove_dir(&marker)?;
    Ok(marker)
}

const STAGE_TAG: &str = "user.mise-pkg.stage";

fn stage_identity(dir: &Metadata, nonce: [u8; 16]) -> String {
    format!(
        "mise-pkg-v1:{:x}:{:x}:{:032x}",
        dir.dev(),
        dir.ino(),
        u128::from_be_bytes(nonce)
    )
}

fn private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

// A stop between mkdir and chmod may leave a directory masked by umask.
// rmdir accepts only empty directories. Never loosen permissions on recovery.
fn remove_masked_empty(path: &Path, meta: &Metadata) -> io::Result<bool> {
    if meta.is_dir()
        && meta.uid() == rustix::process::geteuid().as_raw()
        && meta.mode() & 0o077 == 0
        && meta.mode() & 0o700 != 0o700
    {
        fs::remove_dir(path)?;
        return Ok(true);
    }
    check_private(meta)?;
    Ok(false)
}

fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        other => other.map(Some),
    }
}

fn move_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(|err| {
        let err = io::Error::from(err);
        io::Error::new(
            err.kind(),
            format!(
                "prefix filesystem must support exclusive rename from {} to {}: {err}",
                from.display(),
                to.display()
            ),
        )
    })
}

fn discard(marker: &Path, tree: &Path, lock: &File) -> io::Result<()> {
    if !same_dir(&lock.metadata()?, &tree.symlink_metadata()?) {
        return Err(invalid("staging directory changed during cleanup"));
    }
    // Keep both the inode and the record until the last child is gone.
    // In particular, EMFILE partway through recursive removal is retryable.
    clear_stage(tree)?;
    let parked = marker.join("empty");
    move_exclusive(tree, &parked)?;
    fs::remove_file(marker.join("record"))?;
    fs::remove_dir(parked)
}

fn clear_stage(tree: &Path) -> io::Result<()> {
    for entry in tree.read_dir()? {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_dir() {
            fs::remove_file(path)?;
            continue;
        }
        // A stop between mkdir and chmod can leave an empty directory
        // with no owner permissions at any depth. rmdir needs no read
        // access to the child. Only descend into populated directories.
        match fs::remove_dir(&path) {
            Ok(()) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::AlreadyExists
                ) =>
            {
                clear_stage(&path)?;
                fs::remove_dir(path)?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

struct Stage {
    marker: PathBuf,
    tree: PathBuf,
    lock: Option<File>,
}

impl Stage {
    fn create(prefix: &Path, marker: PathBuf) -> io::Result<Self> {
        let parent = prefix
            .parent()
            .ok_or_else(|| invalid("missing installation parent"))?;
        let leaf = prefix
            .file_name()
            .ok_or_else(|| invalid("missing prefix name"))?;
        let parked = marker.join("empty");
        let record = marker.join("record");
        private_dir(&marker)?;
        private_dir(&parked)?;
        let lock = File::open(&parked)?;
        lock.try_lock()?;
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|e| io::Error::other(e.to_string()))?;
        rustix::fs::fsetxattr(&lock, STAGE_TAG, &nonce, rustix::fs::XattrFlags::CREATE).map_err(
            |e| {
                io::Error::new(
                    io::Error::from(e).kind(),
                    format!(
                        "prefix filesystem at {} must support user extended attributes: {e}",
                        parent.display()
                    ),
                )
            },
        )?;
        let identity = stage_identity(&lock.metadata()?, nonce);
        // Match the final path length, including for one-byte prefixes. The
        // record is atomic and NOREPLACE retries occupied names safely.
        let slot = tempfile::Builder::new()
            .prefix("@")
            .rand_bytes(leaf.len() - 1)
            .disable_cleanup(true)
            .make_in(parent, |tree| {
                let name = tree.file_name().unwrap().to_string_lossy();
                symlink(format!("{identity}/{name}"), &record)?;
                if let Err(err) = move_exclusive(&parked, tree) {
                    fs::remove_file(&record)?;
                    return Err(err);
                }
                Ok(())
            })?;
        Ok(Self {
            marker,
            tree: slot.path().to_owned(),
            lock: Some(lock),
        })
    }

    fn publish(mut self, prefix: &Path) -> io::Result<()> {
        let lock = self.lock.as_ref().unwrap();
        if !same_dir(&lock.metadata()?, &self.tree.symlink_metadata()?) {
            return Err(invalid("staging directory changed during installation"));
        }
        fs::rename(&self.tree, prefix)?;
        let _ = rustix::fs::fremovexattr(lock, STAGE_TAG);
        self.lock.take();
        // Publication has committed. A leftover record cannot turn success
        // into an error or authorize removal of the published prefix.
        let _ = fs::remove_file(self.marker.join("record"));
        let _ = fs::remove_dir(&self.marker);
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if let Some(lock) = &self.lock
            && discard(&self.marker, &self.tree, lock).is_ok()
        {
            let _ = fs::remove_dir(&self.marker);
        }
    }
}

// The relocation digest covers the exact input filename bytes. A lookup by
// name can succeed even when the destination normalized those bytes on write.
// Enumerate both directories and never descend through links.
fn verify_names(source: &Path, staged: &Path) -> io::Result<()> {
    fn entries(dir: &Path) -> io::Result<BTreeMap<OsString, FileType>> {
        dir.read_dir()?
            .map(|entry| {
                let entry = entry?;
                Ok((entry.file_name(), entry.file_type()?))
            })
            .collect()
    }

    let kind = source.symlink_metadata()?.file_type();
    if kind != staged.symlink_metadata()?.file_type() {
        return Err(invalid("relocated object changed type"));
    }
    if kind.is_dir() {
        let names = entries(source)?;
        if names != entries(staged)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "destination changed names or file types in {}",
                    source.display()
                ),
            ));
        }
        for (name, kind) in names {
            if kind.is_dir() {
                verify_names(&source.join(&name), &staged.join(&name))?;
            }
        }
    }
    Ok(())
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

fn same_dir(a: &Metadata, b: &Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

// Check both trees before handing any cache data to the store. In addition
// to symlinks, reject aliases of a reserved directory through a bind mount.
fn validate_paths(store: &Path, prefix: &Path) -> io::Result<File> {
    if prefix.iter().chain(store.iter()).any(|component| {
        let name = component.as_encoded_bytes();
        name.starts_with(b"@") || name.to_ascii_lowercase().starts_with(b".mise-pkg-install-")
    }) {
        return Err(invalid("installation paths use a reserved staging name"));
    }
    if !prefix.is_absolute()
        || !store.is_absolute()
        || prefix.starts_with("/nix")
        || store.starts_with("/nix")
        || prefix.starts_with(store)
        || store.starts_with(prefix)
        || prefix.canonicalize()?.as_os_str() != prefix.as_os_str()
    {
        return Err(invalid("expected disjoint canonical paths outside /nix"));
    }
    let parent = prefix
        .parent()
        .ok_or_else(|| invalid("missing installation parent"))?
        .symlink_metadata()?;
    // A sticky shared directory protects existing entries, but cannot reserve
    // a recovery filename against another user's preemptive creation.
    if parent.uid() != rustix::process::geteuid().as_raw() || parent.mode() & 0o022 != 0 {
        return Err(invalid("expected a user-controlled installation parent"));
    }
    let reserved = prefix.symlink_metadata()?;
    check_private(&reserved)?;
    if prefix.read_dir()?.next().transpose()?.is_some() {
        return Err(invalid("expected an empty installation prefix"));
    }
    let existing = match store.symlink_metadata() {
        Ok(meta) => {
            if store.canonicalize()?.as_os_str() != store.as_os_str() || same_dir(&meta, &reserved)
            {
                return Err(invalid("expected an independent canonical store"));
            }
            check_private(&meta)?;
            Some(meta)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let (Some(parent), Some(name)) = (store.parent(), store.file_name()) else {
                return Err(invalid("missing store parent or name"));
            };
            if parent.canonicalize()?.join(name).as_os_str() != store.as_os_str() {
                return Err(invalid("expected a canonical store parent"));
            }
            None
        }
        Err(e) => return Err(e),
    };
    check_parents(store, Some(&reserved))?;
    check_parents(prefix, existing.as_ref())?;
    File::open(prefix)
}

fn check_private(meta: &Metadata) -> io::Result<()> {
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o777 != 0o700
    {
        return Err(invalid("expected a private user-owned 0700 directory"));
    }
    Ok(())
}

fn check_parents(path: &Path, other: Option<&Metadata>) -> io::Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    for parent in path.ancestors().skip(1) {
        let meta = parent.symlink_metadata()?;
        if !meta.is_dir()
            || (meta.uid() != uid && meta.uid() != 0)
            || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
            || other.is_some_and(|dir| same_dir(dir, &meta))
        {
            return Err(invalid("expected trusted, disjoint installation parents"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interrupt(mut stage: Stage) -> PathBuf {
        // Model process exit: release the lock without running cleanup.
        stage.lock.take();
        stage.tree.clone()
    }

    #[test]
    fn recovery_requires_the_original_nonce_and_tolerates_a_committed_move() -> io::Result<()> {
        let parent = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let prefix = parent.path().canonicalize()?.join("p");
        let store = prefix.with_file_name("store");
        private_dir(&prefix)?;
        let marker = recover_stage(&File::open(&prefix)?, &prefix, &store)?;
        let stage = Stage::create(&prefix, marker.clone())?;
        assert_eq!(stage.tree.file_name().unwrap(), "@");
        let tree = interrupt(stage);
        fs::write(tree.join("keep"), b"data")?;
        // Simulate reuse of the exact device, inode and name by another tree.
        rustix::fs::fsetxattr(
            File::open(&tree)?,
            STAGE_TAG,
            &[0; 16],
            rustix::fs::XattrFlags::REPLACE,
        )?;
        let other = File::open(&tree)?;
        other.try_lock()?;
        recover_stage(&File::open(&prefix)?, &prefix, &store)?;
        assert!(!marker.exists());
        assert_eq!(fs::read(tree.join("keep"))?, b"data");
        drop(other);
        fs::rename(tree, prefix.with_file_name("other"))?;

        // A stop immediately after publication leaves no short sibling.
        let published = prefix.with_file_name("published");
        let stage = Stage::create(&prefix, marker.clone())?;
        fs::write(stage.tree.join("keep"), b"data")?;
        fs::rename(interrupt(stage), &published)?;
        recover_stage(&File::open(&prefix)?, &prefix, &store)?;
        assert!(!marker.exists());
        assert_eq!(fs::read(published.join("keep"))?, b"data");
        Ok(())
    }

    #[test]
    fn recovery_only_removes_empty_masked_directories() -> io::Result<()> {
        let parent = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let prefix = parent.path().canonicalize()?.join("p");
        let store = prefix.with_file_name("store");
        private_dir(&prefix)?;
        let marker = recover_stage(&File::open(&prefix)?, &prefix, &store)?;
        for path in [&marker, &marker.join("empty")] {
            private_dir(&marker)?;
            if path != &marker {
                private_dir(path)?;
            }
            fs::set_permissions(path, fs::Permissions::from_mode(0o000))?;
            recover_stage(&File::open(&prefix)?, &prefix, &store)?;
            assert!(!marker.exists());
        }
        let stage = Stage::create(&prefix, marker.clone())?;
        let nested = stage.tree.join("object/lib");
        fs::create_dir_all(&nested)?;
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o000))?;
        fs::write(parent.path().join("sentinel"), b"keep")?;
        symlink(parent.path(), stage.tree.join("object/link"))?;
        let tree = interrupt(stage);
        recover_stage(&File::open(&prefix)?, &prefix, &store)?;
        assert!(!tree.exists());
        assert_eq!(fs::read(parent.path().join("sentinel"))?, b"keep");

        private_dir(&marker)?;
        fs::write(marker.join("keep"), b"data")?;
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o000))?;
        assert!(recover_stage(&File::open(&prefix)?, &prefix, &store).is_err());
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o700))?;
        assert_eq!(fs::read(marker.join("keep"))?, b"data");
        Ok(())
    }

    #[test]
    fn retry_never_follows_a_reused_short_name_after_cleanup() -> io::Result<()> {
        let parent = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let prefix = parent.path().canonicalize()?.join("p");
        let store = prefix.with_file_name("store");
        fs::DirBuilder::new().mode(0o700).create(&prefix)?;
        let active = File::open(&prefix)?;
        let marker = recover_stage(&active, &prefix, &store)?;
        let stage = Stage::create(&prefix, marker.clone())?;
        let slot = interrupt(stage);
        drop(active);
        // Stop after moving the empty directory back, before unlinking the
        // record. Model an exact identity match for another install.
        move_exclusive(&slot, &marker.join("empty"))?;
        fs::DirBuilder::new().mode(0o700).create(&slot)?;
        fs::write(slot.join("keep"), b"other")?;
        let record = marker.join("record");
        fs::remove_file(&record)?;
        symlink(
            format!(
                "{}/{}",
                stage_identity(&slot.metadata()?, [0; 16]),
                slot.file_name().unwrap().display()
            ),
            &record,
        )?;
        recover_stage(&File::open(&prefix)?, &prefix, &store)?;
        assert!(!marker.exists());
        assert_eq!(fs::read(slot.join("keep"))?, b"other");

        // Forced stop before the recovery record or short name exists.
        for path in [&marker, &marker.join("empty")] {
            fs::DirBuilder::new().mode(0o700).create(path)?;
        }
        fs::write(&record, b"foreign")?;
        assert!(recover_stage(&File::open(&prefix)?, &prefix, &store).is_err());
        assert_eq!(fs::read(&record)?, b"foreign");
        fs::remove_file(&record)?;
        recover_stage(&File::open(&prefix)?, &prefix, &store)?;
        assert!(!marker.exists());
        Ok(())
    }

    #[test]
    fn failed_cleanup_preserves_the_recovery_record() -> io::Result<()> {
        let parent = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let prefix = parent.path().canonicalize()?.join("p");
        let store = prefix.with_file_name("store");
        fs::DirBuilder::new().mode(0o700).create(&prefix)?;
        let active = File::open(&prefix)?;
        let marker = recover_stage(&active, &prefix, &store)?;
        let stage = Stage::create(&prefix, marker.clone())?;
        let tree = stage.tree.clone();
        fs::write(tree.join("partial"), b"partial")?;
        // Force the reverse rename to fail, even when testing as root.
        let blocker = marker.join("empty");
        fs::write(&blocker, b"blocker")?;
        drop(stage);
        drop(active);
        assert!(marker.join("record").is_symlink());
        assert!(tree.is_dir());
        fs::remove_file(blocker)?;
        recover_stage(&File::open(&prefix)?, &prefix, &store)?;
        assert!(!tree.exists());
        assert!(!marker.exists());
        Ok(())
    }

    #[test]
    fn retry_reclaims_only_an_inactive_stage_for_the_same_reservation() -> io::Result<()> {
        let parent = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let prefix = parent.path().canonicalize()?.join("p");
        let store = parent.path().canonicalize()?.join("store");
        fs::DirBuilder::new().mode(0o700).create(&prefix)?;
        let active = File::open(&prefix)?;
        let marker = recover_stage(&active, &prefix, &store)?;
        let stage = Stage::create(&prefix, marker.clone())?;
        assert_eq!(stage.tree.as_os_str().len(), prefix.as_os_str().len());
        fs::write(stage.tree.join("partial"), b"interrupted")?;
        let retry = File::open(&prefix)?;
        assert_eq!(
            recover_stage(&retry, &prefix, &store).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(stage.tree.join("partial").exists());

        // Even a caller holding the prefix lock cannot discard a live stage.
        drop(active);
        assert_eq!(
            recover_stage(&File::open(&prefix)?, &prefix, &store)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(stage.tree.join("partial").exists());
        let stale = interrupt(stage);
        let unrelated = parent.path().join(".mise-pkg-install-0-0");
        fs::write(&unrelated, b"other")?;
        assert_eq!(recover_stage(&retry, &prefix, &store)?, marker);
        assert!(!stale.exists());
        assert!(!marker.exists());
        assert_eq!(fs::read(unrelated)?, b"other");
        Ok(())
    }

    #[test]
    fn retry_refuses_replaced_staging_directories_and_store_aliases() -> io::Result<()> {
        let parent = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let prefix = parent.path().canonicalize()?.join("p");
        let store = parent.path().canonicalize()?.join("store");
        fs::DirBuilder::new().mode(0o700).create(&prefix)?;
        let active = File::open(&prefix)?;
        let marker = recover_stage(&active, &prefix, &store)?;
        let stage = Stage::create(&prefix, marker.clone())?;
        let stale = interrupt(stage);
        drop(active);
        assert!(recover_stage(&File::open(&prefix)?, &prefix, &stale).is_err());
        assert!(stale.is_dir());
        fs::rename(&stale, parent.path().join("moved"))?;
        fs::DirBuilder::new().mode(0o700).create(&stale)?;
        fs::write(stale.join("keep"), b"unrelated")?;
        assert!(recover_stage(&File::open(&prefix)?, &prefix, &store).is_err());
        assert_eq!(fs::read(stale.join("keep"))?, b"unrelated");
        fs::rename(&stale, parent.path().join("other"))?;
        std::os::unix::fs::symlink(&prefix, &stale)?;
        assert!(recover_stage(&File::open(&prefix)?, &prefix, &store).is_err());
        assert_eq!(fs::read_link(stale)?, prefix);
        Ok(())
    }

    #[test]
    fn compare_staged_names_recursively_without_following_symlinks() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let source = tempfile::tempdir()?;
        let staged = tempfile::tempdir()?;
        for root in [source.path(), staged.path()] {
            fs::create_dir(root.join("lib"))?;
            symlink("missing", root.join("dangling"))?;
            fs::write(root.join("lib/file"), b"data")?;
        }
        verify_names(source.path(), staged.path())?;
        fs::rename(
            staged.path().join("lib/file"),
            staged.path().join("lib/FILE"),
        )?;
        assert_eq!(
            verify_names(source.path(), staged.path())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        Ok(())
    }

    #[test]
    fn reject_overlapping_paths_before_fetch() {
        for (store, prefix) in [
            ("/private", "/private/bin"),
            ("/tmp/nix/store", "/tmp/nix"),
            ("/x", "/x"),
        ] {
            let err = install::<io::Empty>(
                &Client::default(),
                "invalid",
                Path::new(store),
                Path::new(prefix),
                |_| panic!("unexpected request"),
            )
            .unwrap_err();
            assert!(matches!(err, InstallError::Local(e) if e.kind()==io::ErrorKind::InvalidInput));
        }
    }
}
