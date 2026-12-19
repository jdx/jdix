//! Verified flake inputs, keyed by NAR hash, shared across commands.
//! mise-pkg authenticates every entry against the lock before use.
use mise_pkg_nix_build::SourceCache;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

const MAX_RECORD: u64 = 64 * 1024;

pub struct Cache {
    dir: PathBuf,
}

impl Cache {
    pub fn open() -> super::Result<Self> {
        let dir = super::dirs::cache()?.join("inputs");
        super::dirs::private_dir(&dir)?;
        Ok(Self { dir })
    }

    fn path(&self, prefix: &str, key: &str) -> PathBuf {
        self.dir
            .join(format!("{prefix}{}", hex::encode(Sha256::digest(key))))
    }

    fn open_path(&self, path: PathBuf) -> io::Result<Option<File>> {
        match File::options()
            .read(true)
            .custom_flags(libc_nofollow())
            .open(path)
        {
            Ok(file) => Ok(Some(file)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn write(&self, path: PathBuf, bytes: &[u8], replace: bool) -> io::Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(&self.dir)?;
        temp.write_all(bytes)?;
        temp.as_file().sync_all()?;
        let result = if replace {
            temp.persist(&path).map(drop)
        } else {
            temp.persist_noclobber(&path).map(drop)
        };
        match result {
            Ok(()) => Ok(()),
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(err) => Err(err.error),
        }
    }
}

fn libc_nofollow() -> i32 {
    rustix::fs::OFlags::NOFOLLOW.bits() as i32
}

impl SourceCache for Cache {
    fn open(&self, nar_hash: &str) -> io::Result<Option<Box<dyn Read + '_>>> {
        Ok(self
            .open_path(self.path("", nar_hash))?
            .map(|f| Box::new(f) as Box<dyn Read>))
    }

    fn store(&self, nar_hash: &str, nar: &[u8]) -> io::Result<()> {
        self.write(self.path("", nar_hash), nar, true)
    }

    fn open_file(&self, nar_hash: &str) -> io::Result<Option<File>> {
        self.open_path(self.path("", nar_hash))
    }

    fn open_record(&self, key: &str) -> io::Result<Option<String>> {
        let Some(file) = self.open_path(self.path("r-", key))? else {
            return Ok(None);
        };
        let bytes = super::http::read_limited(file, MAX_RECORD)?;
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| io::Error::other("invalid cache record"))
    }

    fn store_record(&self, key: &str, record: &str) -> io::Result<()> {
        if record.len() as u64 > MAX_RECORD {
            return Err(io::Error::other("cache record is too large"));
        }
        self.write(self.path("r-", key), record.as_bytes(), false)
    }
}

/// Remove nothing; exposed for `store gc` to report the cache's size.
pub fn size() -> u64 {
    super::dirs::cache()
        .ok()
        .and_then(|d| fs::read_dir(d.join("inputs")).ok())
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| e.metadata().ok())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0)
}
