use super::{Checkpoint, Error, Result, bounded};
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
        File::create_new(self.0.join("lock"))?;
        self.save(minimum)?;
        self.sync()
    }

    pub(super) fn checkpoint(&self) -> Result<Checkpoint> {
        if !self.0.is_absolute() || !self.0.symlink_metadata()?.is_dir() {
            return Err(
                io::Error::new(io::ErrorKind::InvalidData, "invalid feed directory").into(),
            );
        }
        let path = self.0.join("checkpoint");
        regular(&path)?;
        let bytes = bounded(File::open(path)?, 96)?;
        Ok(std::str::from_utf8(&bytes)
            .map_err(|_| Error::Checkpoint)?
            .parse()?)
    }

    pub(super) fn object<R: Read>(
        &self,
        relative: &str,
        limit: usize,
        fetch: impl FnOnce() -> io::Result<R>,
    ) -> Result<Object> {
        // Only fixed protocol names and authenticated or validated hex IDs.
        // Flatten the path to avoid following any intermediate directory links.
        let path = self.0.join(relative.replace('/', "-"));
        match regular(&path) {
            Ok(()) => Ok(Object {
                bytes: bounded(File::open(path)?, limit)?,
                pending: None,
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Object {
                bytes: bounded(fetch()?, limit)?,
                pending: Some(path),
            }),
            Err(e) => Err(e.into()),
        }
    }

    pub(super) fn commit(&self, target: &Checkpoint, objects: [Object; 5]) -> Result<()> {
        let path = self.0.join("lock");
        regular(&path)?;
        let lock = File::options().read(true).write(true).open(path)?;
        lock.lock()?;
        // A concurrent refresh may have advanced while we fetched these bytes.
        let saved = self.checkpoint()?;
        target.check_floor(&saved)?;
        for object in objects {
            if let Some(path) = object.pending {
                self.replace(&path, &object.bytes)?;
            }
        }
        if target != &saved {
            // A crash must never persist a new checkpoint ahead of the
            // objects we just verified, even if the final sync fails.
            self.sync()?;
            self.save(target)?;
        }
        // Also cover object-only fills and retries after a rename succeeded
        // but a previous directory sync failed. Visibility alone is insufficient.
        self.sync()
    }

    fn save(&self, checkpoint: &Checkpoint) -> io::Result<()> {
        self.replace(
            &self.0.join("checkpoint"),
            checkpoint.to_string().as_bytes(),
        )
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
