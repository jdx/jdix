mod history;

use super::{Checkpoint, Error, Result, bounded};
use history::History;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

pub(super) struct Cache(PathBuf);

pub(super) struct Object {
    pub(super) bytes: Vec<u8>,
    pending: Option<PathBuf>,
}

impl Object {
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
        let lock = File::create_new(self.0.join("lock"))?;
        lock.lock()?;
        self.save(&History::new(minimum.clone()))
    }

    fn lock(&self) -> Result<File> {
        if !self.0.is_absolute() || !self.0.symlink_metadata()?.is_dir() {
            return Err(
                io::Error::new(io::ErrorKind::InvalidData, "invalid feed directory").into(),
            );
        }
        let path = self.0.join("lock");
        regular(&path)?;
        let lock = File::options().read(true).write(true).open(path)?;
        lock.lock()?;
        Ok(lock)
    }

    pub(super) fn checkpoint(&self) -> Result<Checkpoint> {
        let _lock = self.lock()?;
        Ok(self.history()?.floor)
    }

    pub(super) fn confirm_unfetched(&self, target: &Checkpoint, hash: &[u8; 32]) -> Result<()> {
        let _lock = self.lock()?;
        let saved = self.history()?;
        if target != &saved.floor {
            return Err(Error::Rollback.into());
        }
        if saved.contains(hash) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "accepted feed shard is missing",
            )
            .into());
        }
        // The second clock callback could have yielded to another fill at
        // this same checkpoint. Reject new files and dangling links alike.
        let path = self.0.join(format!("shards-{}", hex::encode(hash)));
        match path.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "feed shard changed during lookup",
            )
            .into()),
        }
    }

    pub(super) fn object<R: Read>(
        &self,
        relative: &str,
        limit: usize,
        fetch: impl FnOnce() -> io::Result<Option<R>>,
    ) -> Result<Option<Object>> {
        // Only fixed protocol names and authenticated or validated hex IDs.
        // Flatten the path to avoid following any intermediate directory links.
        let path = self.0.join(relative.replace('/', "-"));
        match regular(&path) {
            Ok(()) => Ok(Some(Object {
                bytes: bounded(File::open(path)?, limit)?,
                pending: None,
            })),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Some(reader) = fetch()? else {
                    return Ok(None);
                };
                Ok(Some(Object {
                    bytes: bounded(reader, limit)?,
                    pending: Some(path),
                }))
            }
            Err(e) => Err(e.into()),
        }
    }

    pub(super) fn commit(
        &self,
        target: &Checkpoint,
        proof: [Object; 4],
        shard: Option<([u8; 32], Object)>,
    ) -> Result<()> {
        let _lock = self.lock()?;
        // Merge concurrent fills even when the snapshot itself didn't change.
        let mut history = self.history()?;
        target.check_floor(&history.floor)?;
        let added = shard
            .as_ref()
            .is_some_and(|(hash, _)| history.record(*hash));
        for object in proof.into_iter().chain(shard.map(|(_, data)| data)) {
            if let Some(path) = object.pending {
                self.replace(&path, &object.bytes)?;
            }
        }
        if added || target != &history.floor {
            history.floor = target.clone();
            return self.save(&history);
        }
        self.sync()
    }

    pub(super) fn sync(&self) -> Result<()> {
        File::open(&self.0)?.sync_all()?;
        // Initialization may have exposed the namespace before syncing
        // its parent. Confirm that entry on retries as well.
        File::open(self.0.parent().unwrap())?.sync_all()?;
        Ok(())
    }

    // Only the serialized writer uses this temporary name. Discard an
    // interrupted write, never the previous committed checkpoint.
    fn replace(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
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
