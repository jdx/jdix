mod history;

use super::{Checkpoint, ClientError, DamagedFile, Error, Result, bounded};
use history::History;
use jdix_core::FileLock;
use std::fmt;
use std::fs::{self, File};
use std::io::ErrorKind::{PermissionDenied, ReadOnlyFilesystem};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

pub(super) struct Cache(PathBuf);

pub(super) struct Object {
    pub(super) bytes: Vec<u8>,
    path: PathBuf,
    /// Read from the cache. Otherwise downloaded, and not saved before a commit.
    pub(super) saved: bool,
}

impl Object {
    /// The error for a saved file that `reason` makes unusable.
    pub(super) fn damaged(self, reason: impl fmt::Display) -> ClientError {
        let (path, reason) = (self.path, reason.to_string());
        io::Error::new(io::ErrorKind::InvalidData, DamagedFile { path, reason }).into()
    }

    pub(super) fn signature(&self) -> Result<&[u8; 64]> {
        self.bytes
            .as_slice()
            .try_into()
            .map_err(|_| Error::Signature.into())
    }
}

fn regular(path: &Path) -> io::Result<()> {
    if !path.symlink_metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected regular feed file",
        ));
    }
    Ok(())
}

/// `error` with the file that it is about.
fn at(path: &Path) -> impl FnOnce(io::Error) -> io::Error {
    move |error| io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

impl Cache {
    pub(super) fn new(path: PathBuf) -> Self {
        Self(path)
    }

    pub(super) fn initialize(&self, minimum: &Checkpoint) -> Result<()> {
        if !self.0.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected absolute feed directory",
            )
            .into());
        }
        fs::create_dir(&self.0)?;
        let _lock = FileLock::exclusive(File::create_new(self.0.join("lock"))?)?;
        self.save(&History::new(minimum.clone()))
    }

    fn lock(&self) -> Result<FileLock> {
        if !self.0.is_absolute() || !self.0.symlink_metadata()?.is_dir() {
            return Err(
                io::Error::new(io::ErrorKind::InvalidData, "invalid feed directory").into(),
            );
        }
        let path = self.0.join("lock");
        regular(&path)?;
        // The lock doesn't need write access, so a saved index that can only be read works.
        let lock = match File::options().read(true).write(true).open(&path) {
            Err(error) if matches!(error.kind(), PermissionDenied | ReadOnlyFilesystem) => {
                File::open(&path)
            }
            lock => lock,
        };
        Ok((lock.and_then(FileLock::exclusive)).map_err(at(&path))?)
    }

    pub(super) fn checkpoint(&self) -> Result<Checkpoint> {
        let _lock = self.lock()?;
        Ok(self.history()?.floor)
    }

    pub(super) fn confirm_unfetched(
        &self,
        target: &Checkpoint,
        kind: &str,
        hash: &[u8; 32],
    ) -> Result<()> {
        let _lock = self.lock()?;
        let saved = self.history()?;
        if target != &saved.floor {
            return Err(Error::Rollback.into());
        }
        saved.check_unfetched(hash)?;
        // The second clock callback could have yielded to another fill at
        // this same checkpoint. Reject new files and dangling links alike.
        let path = self.0.join(format!("{kind}-{}", hex::encode(hash)));
        match path.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "feed object changed during lookup",
            )
            .into()),
        }
    }

    // Only fixed protocol names and authenticated or validated hex IDs.
    // Flatten the path to avoid following any intermediate directory links.
    fn path(&self, relative: &str) -> PathBuf {
        self.0.join(relative.replace('/', "-"))
    }

    /// The unverified file of an earlier commit. One over the limit keeps
    /// enough bytes to fail verification.
    pub(super) fn saved(&self, relative: &str, limit: usize) -> Result<Option<Object>> {
        let path = self.path(relative);
        match regular(&path) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let mut bytes = Vec::new();
        (File::open(&path).map_err(at(&path))?)
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)?;
        Ok(Some(Object {
            bytes,
            path,
            saved: true,
        }))
    }

    /// A download to verify. Only [Self::commit] saves it.
    pub(super) fn downloaded(&self, relative: &str, bytes: Vec<u8>) -> Object {
        Object {
            bytes,
            path: self.path(relative),
            saved: false,
        }
    }

    pub(super) fn commit(
        &self,
        target: &Checkpoint,
        proof: [Object; 3],
        fills: Vec<([u8; 32], Object)>,
    ) -> Result<()> {
        let _lock = self.lock()?;
        // Merge concurrent fills even when the snapshot itself didn't change.
        let mut history = self.history()?;
        target.check_floor(&history.floor)?;
        let mut added = false;
        for (hash, _) in &fills {
            added |= history.record(*hash);
        }
        for object in proof
            .into_iter()
            .chain(fills.into_iter().map(|(_, data)| data))
        {
            if !object.saved {
                self.replace(&object.path, &object.bytes)?;
            }
        }
        if added || target != &history.floor {
            history.floor = target.clone();
            return self.save(&history);
        }
        self.sync()
    }

    pub(super) fn sync(&self) -> Result<()> {
        let sync = |path: &Path| {
            let folder = File::open(path);
            folder.and_then(|f| f.sync_all()).map_err(at(path))
        };
        sync(&self.0)?;
        // Initialization may have exposed the namespace before syncing
        // its parent. Confirm that entry on retries as well.
        Ok(sync(self.0.parent().unwrap())?)
    }

    // Only the serialized writer uses this temporary name. Discard an
    // interrupted write, never the previous committed checkpoint.
    fn replace(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        self.write(path, bytes).map_err(at(path))
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let temp = self.0.join("pending");
        match fs::remove_file(&temp) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        let mut file = File::create_new(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temp, path)
    }
}
