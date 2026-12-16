use super::invalid;
use super::paths::{check_parents, check_private, same_dir};
use std::fs::{self, File, Metadata};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

#[cfg(test)]
mod tests;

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

pub(super) struct Stage {
    marker: PathBuf,
    pub(super) tree: PathBuf,
    lock: Option<File>,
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

    pub(super) fn publish(mut self, prefix: &Path) -> io::Result<()> {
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
