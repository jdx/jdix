use super::invalid;
use super::paths::{check_parents, check_private, same_dir};
use jdix_core::FileLock;
use std::fs::{self, File, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

#[cfg(test)]
pub(super) mod tests;

// The reservation lock serializes retries. An unpublished stage always
// has one of two names. It starts empty at a known private location, then
// moves to a short sibling only after its recovery record exists. Cleanup
// reverses the move before deleting the record or releasing the inode.
pub(super) fn recover_stage(
    reservation: &File,
    prefix: &Path,
    store: &Path,
) -> io::Result<PathBuf> {
    reservation.try_lock()?;
    let reserved = reservation.metadata()?;
    let parent = prefix
        .parent()
        .ok_or_else(|| invalid("missing installation parent"))?;
    let marker = marker_path(parent, &reserved);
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
        if !is_stage_name(leaf) || !identity.starts_with("mise-pkg-v1:") {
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

const MARKER: &str = ".mise-pkg-install-";

/// Where the staging record is for the prefix that is the directory `reserved`.
fn marker_path(parent: &Path, reserved: &Metadata) -> PathBuf {
    parent.join(format!("{MARKER}{:x}-{:x}", reserved.dev(), reserved.ino()))
}

/// Clean up after a [Stage::exchange] that was stopped once it had moved the new package to
/// `prefix`, which is the directory `current`. [recover_stage] does the rest, also if it
/// was stopped before.
///
/// The new package still has the tag of its stage then, and the record names it, so it is
/// certain that they belong together. The old package is where the stage was.
pub(super) fn recover_exchange(current: &File, prefix: &Path) -> io::Result<()> {
    current.try_lock()?;
    let meta = current.metadata()?;
    // Another refresh can have replaced the package after `current` was opened.
    if !same_dir(&meta, &prefix.symlink_metadata()?) {
        return Err(invalid("installed package changed before it was locked"));
    }
    let Some(nonce) = stage_nonce(current)? else {
        return Ok(());
    };
    let identity = stage_identity(&meta, nonce);
    let parent = prefix
        .parent()
        .ok_or_else(|| invalid("missing installation parent"))?;
    for entry in parent.read_dir()? {
        let entry = entry?;
        if !entry.file_name().as_bytes().starts_with(MARKER.as_bytes()) {
            continue;
        }
        let marker = entry.path();
        // Others can be at work in this directory, and end meanwhile. Without the tag nothing
        // finds the record again, so any other failure to read one has to stop this.
        let target = match fs::read_link(marker.join("record")) {
            Ok(target) => target,
            Err(e) if not_a_record(e.kind()) => continue,
            Err(e) => return Err(e),
        };
        let Some(leaf) = target
            .to_str()
            .and_then(|s| s.strip_prefix(&identity)?.strip_prefix('/'))
        else {
            continue;
        };
        if !is_stage_name(leaf) {
            return Err(invalid("invalid staging name"));
        }
        check_private(&marker.symlink_metadata()?)?;
        finish_exchange(&marker, &parent.join(leaf), current, None)?;
    }
    rustix::fs::fremovexattr(current, STAGE_TAG)?;
    Ok(())
}

/// Whether reading the record of a staging directory fails so because there is none: no
/// such file, something else than a directory or a link, or a directory that got no
/// permissions yet, see [remove_masked_empty]. Those with a record are readable.
fn not_a_record(kind: io::ErrorKind) -> bool {
    use io::ErrorKind::{InvalidInput, NotADirectory, NotFound, PermissionDenied};
    matches!(
        kind,
        NotFound | NotADirectory | InvalidInput | PermissionDenied
    )
}

/// Remove the old package at `tree`, and then the record of the exchange in `marker`.
/// `current` is the new package, and `held` the old one if the caller has it locked.
fn finish_exchange(
    marker: &Path,
    tree: &Path,
    current: &File,
    held: Option<&File>,
) -> io::Result<()> {
    let meta = current.metadata()?;
    // The record has the name for the old directory. [recover_stage] looks for that of the
    // one at the prefix, also when only the directory of the record is left. If the name
    // is taken, [recover_exchange] still finds the record while there is one.
    let renamed = marker_path(marker.parent().unwrap_or(Path::new("/")), &meta);
    let marker = match marker != renamed && move_exclusive(marker, &renamed).is_ok() {
        true => &renamed,
        false => marker,
    };
    #[cfg(test)]
    tests::stop_at("renamed");
    let parked = marker.join("empty");
    if parked.symlink_metadata().is_ok() {
        // Only the empty directory is left of the old package. Another installer can have
        // its stage at the short name by now.
        fs::remove_dir(&parked)?;
    } else if let Some(old) = optional(tree.symlink_metadata())? {
        check_private(&old)?;
        let opened = File::open(tree)?;
        if same_dir(&meta, &old) || !same_dir(&old, &opened.metadata()?) {
            return Err(invalid("staging directory changed during recovery"));
        }
        // An old package never has a tag, and a stage always has one. After an
        // installation nothing is at the short name, or the stage of another one.
        if stage_nonce(&opened)?.is_none() {
            let lock = held.unwrap_or(&opened);
            lock.try_lock()?;
            discard(marker, tree, lock)?;
            return fs::remove_dir(marker);
        }
    }
    fs::remove_file(marker.join("record"))?;
    fs::remove_dir(marker)
}

const STAGE_TAG: &str = "user.mise-pkg.stage";

/// The nonce of a directory that is a stage, or was one until just now.
fn stage_nonce(dir: &File) -> io::Result<Option<[u8; 16]>> {
    use rustix::{buffer::spare_capacity, io::Errno};
    #[cfg(target_os = "macos")]
    const MISSING: Errno = Errno::NOATTR;
    #[cfg(not(target_os = "macos"))]
    const MISSING: Errno = Errno::NODATA;
    let mut nonce = Vec::with_capacity(16);
    match rustix::fs::fgetxattr(dir, STAGE_TAG, spare_capacity(&mut nonce)) {
        Ok(_) => match nonce.try_into() {
            Ok(nonce) => Ok(Some(nonce)),
            Err(_) => Err(invalid("invalid staging nonce")),
        },
        Err(MISSING) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn is_stage_name(leaf: &str) -> bool {
    leaf.strip_prefix('@')
        .is_some_and(|suffix| suffix.bytes().all(|b| b.is_ascii_alphanumeric()))
}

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

fn exchange(new: &Path, old: &Path) -> io::Result<()> {
    #[cfg(test)]
    if tests::NO_EXCHANGE.get() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    jdix_core::sealed::exchange_paths(new, old)
}

fn discard(marker: &Path, tree: &Path, lock: &File) -> io::Result<()> {
    if !same_dir(&lock.metadata()?, &tree.symlink_metadata()?) {
        return Err(invalid("staging directory changed during cleanup"));
    }
    // Keep both the inode and the record until the last child is gone.
    // In particular, EMFILE partway through recursive removal is retryable.
    clear_stage(tree)?;
    #[cfg(test)]
    tests::stop_at("cleared");
    let parked = marker.join("empty");
    move_exclusive(tree, &parked)?;
    #[cfg(test)]
    tests::stop_at("parked");
    fs::remove_file(marker.join("record"))?;
    #[cfg(test)]
    tests::stop_at("unrecorded");
    fs::remove_dir(parked)
}

// Relocation leaves object trees read-only. Removal restores the owner's
// access to a populated directory first. A stop between mkdir and chmod can
// leave an empty directory with no owner permissions at any depth, which is
// removed without changing its mode.
fn clear_stage(tree: &Path) -> io::Result<()> {
    for entry in tree.read_dir()? {
        jdix_relocate::remove_tree(&entry?.path())?;
    }
    Ok(())
}

pub(super) struct Stage {
    marker: PathBuf,
    pub(super) tree: PathBuf,
    // Released even if a process that is starting has a duplicate of it, as the next
    // refresh needs that of a published stage.
    lock: Option<FileLock>,
}

impl Stage {
    pub(super) fn create(prefix: &Path, marker: PathBuf) -> io::Result<Self> {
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
        let lock = FileLock::try_exclusive(File::open(&parked)?)?;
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
        let identity = stage_identity(&lock.file().metadata()?, nonce);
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

    pub(super) fn publish(mut self, prefix: &Path) -> io::Result<()> {
        let lock = self.lock.as_ref().unwrap().file();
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

    /// Put the stage at `prefix`, where the package `old` is, in one step, and remove that.
    /// The caller holds the lock on `old`.
    ///
    /// Nothing has changed after an error, which is Unsupported if the file system can't
    /// do that. If this stops after the step, [recover_exchange] removes what is left.
    pub(super) fn exchange(mut self, prefix: &Path, old: &File) -> io::Result<()> {
        let lock = self.lock.as_ref().unwrap().file();
        if !same_dir(&lock.metadata()?, &self.tree.symlink_metadata()?) {
            return Err(invalid("staging directory changed during the refresh"));
        }
        // Before the step, as an error after it must not hide that it took place.
        let parent = File::open(prefix.parent().unwrap_or(prefix))?;
        #[cfg(test)]
        tests::stop_at("staged");
        exchange(&self.tree, prefix).map_err(|e| match e.kind() {
            io::ErrorKind::Unsupported => io::Error::new(
                e.kind(),
                format!(
                    "the file system at {} can't swap two directories in one step",
                    prefix.display()
                ),
            ),
            _ => e,
        })?;
        // The stage is the package now. What fails from here on is left for a later refresh.
        let Some(lock) = self.lock.take() else {
            return Ok(());
        };
        let _ = self.remove_old(lock.file(), old, &parent);
        Ok(())
    }

    fn remove_old(&self, new: &File, old: &File, parent: &File) -> io::Result<()> {
        #[cfg(test)]
        tests::stop_at("exchanged");
        // The swap must not be lost to a power cut that the removal survives.
        parent.sync_all()?;
        finish_exchange(&self.marker, &self.tree, new, Some(old))?;
        #[cfg(test)]
        tests::stop_at("removed");
        rustix::fs::fremovexattr(new, STAGE_TAG)?;
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if let Some(lock) = &self.lock
            && discard(&self.marker, &self.tree, lock.file()).is_ok()
        {
            let _ = fs::remove_dir(&self.marker);
        }
    }
}
