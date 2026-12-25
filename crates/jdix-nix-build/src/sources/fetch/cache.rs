use super::failure::Failure;
use jdix_store::source::{PinnedArchive, ReadNarError, TarballLimits};
use std::fs::File;
use std::io::{self, Read};

/// Optional storage for immutable, uncompressed flake input NARs. Keys are
/// SHA-256 SRI strings. Encode or hash them before use as file names (SRI
/// may contain slashes). Never use a URL or node label as the cache key.
pub trait SourceCache {
    /// Return None only for a miss. The caller bounds reads and independently
    /// authenticates the entire archive against the lock before use.
    fn open(&self, nar_hash: &str) -> io::Result<Option<Box<dyn Read + '_>>>;

    /// Publish a verified input atomically, tolerating concurrent writers.
    fn store(&self, nar_hash: &str, nar: &[u8]) -> io::Result<()>;

    /// Optionally open an entry as a file that supports positional reads,
    /// so a large directory input need not stay in memory. On Linux and
    /// macOS the file is read once to authenticate and index it, then read
    /// on demand, and every block read is checked against a digest taken
    /// during that pass. Keep the entry unchanged while its sources are in
    /// use: a changed entry fails evaluation instead of returning other
    /// bytes. Return None for a miss. The default, None, reads every entry
    /// into memory through [Self::open].
    fn open_file(&self, nar_hash: &str) -> io::Result<Option<File>> {
        let _ = nar_hash;
        Ok(None)
    }

    /// Where to keep the temporary files of a large download, on Linux and macOS.
    /// With a directory, a large input is never held in memory as a whole while
    /// it is downloaded, unpacked and stored. Use a private directory on the
    /// disk of the cache. The default, None, keeps downloads and their NARs in
    /// memory.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn spool(&self) -> Option<jdix_store::source::Spool> {
        None
    }

    /// Like [Self::store], from a file in [Self::spool] that holds the verified
    /// input. The file has no name. A cache can give it one, or copy it. The
    /// input stays in use, so never write to the file. Read it with positional
    /// reads. The default reads it into memory for [Self::store].
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn store_file(&self, nar_hash: &str, nar: &File) -> io::Result<()> {
        use std::os::unix::fs::FileExt;
        let size = usize::try_from(nar.metadata()?.len()).map_err(io::Error::other)?;
        let mut bytes = vec![0; size];
        nar.read_exact_at(&mut bytes, 0)?;
        self.store(nar_hash, &bytes)
    }

    /// The small JSON record [super::LockedFetches] stored under `key`: the
    /// NAR hash and time of a fetched tree. Hash the key before using it as
    /// a file name. Without records, every such fetch downloads again.
    fn open_record(&self, _key: &str) -> io::Result<Option<String>> {
        Ok(None)
    }

    /// Publish a record atomically, keeping any record already under `key`:
    /// the first one published wins, and concurrent fetches adopt it. A
    /// record maps a GitHub commit to a NAR hash, so the cache must be as
    /// trusted as the store.
    fn store_record(&self, _key: &str, _record: &str) -> io::Result<()> {
        Ok(())
    }
}

pub(super) struct Disabled;

impl SourceCache for Disabled {
    fn open(&self, _: &str) -> io::Result<Option<Box<dyn Read + '_>>> {
        Ok(None)
    }

    fn store(&self, _: &str, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
}

/// A cache entry to verify: a reopenable file or a stream read into memory.
pub(super) enum Cached<'a> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    File(File),
    Reader(Box<dyn Read + 'a>),
}

/// Prefer a file for a directory input while `keep` allows retaining one, and
/// always for one that is too large for memory. Few of those fit into a lock.
/// A regular-file input is small and always read into memory, as is a
/// directory input once no more files may stay open: its file is then read
/// like a stream and closed. A failed [SourceCache::open_file] falls back
/// to [SourceCache::open], which is verified the same way. If that fails
/// for lack of descriptors too, the caller can free some and retry.
pub(super) fn open<'a>(
    cache: &'a dyn SourceCache,
    hash: &str,
    file: bool,
    keep: bool,
) -> io::Result<Option<Cached<'a>>> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if !file && let Ok(Some(mut entry)) = cache.open_file(hash) {
        let size = entry.metadata().map_or(0, |entry| entry.len());
        if keep || size > jdix_store::source::LargeSource::MAX_NAR as u64 {
            return Ok(Some(Cached::File(entry)));
        }
        // Positional reads ignore the cursor; a stream starts from it.
        io::Seek::rewind(&mut entry)?;
        return Ok(Some(Cached::Reader(Box::new(entry))));
    }
    let _ = (file, keep);
    Ok(cache.open(hash)?.map(Cached::Reader))
}

/// Whether an open failed because the process or system has no free
/// descriptors.
pub(super) fn exhausted(err: &io::Error) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use rustix::io::Errno;
        [Errno::MFILE, Errno::NFILE]
            .iter()
            .any(|errno| err.raw_os_error() == Some(errno.raw_os_error()))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = err;
        false
    }
}

pub(super) fn verify(
    cached: Cached<'_>,
    hash: &str,
    limits: TarballLimits,
    label: &str,
    file: bool,
) -> Result<(PinnedArchive, usize), Failure> {
    let archive = match cached {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Cached::File(entry) => limits.read_large_nar_file(entry, hash),
        Cached::Reader(reader) if file => limits.read_file_nar(reader, hash),
        Cached::Reader(reader) => limits.read_nar(reader, hash),
    }
    .map_err(|err| source_error(label, err))?;
    let count = archive.entries();
    Ok((archive, count))
}

pub(super) fn source_error(label: &str, err: ReadNarError) -> Failure {
    match err {
        ReadNarError::Read(err) => err.into(),
        ReadNarError::Invalid(err) => {
            Failure::archive(&err, format!("cached source node {label:?}: {err}"))
        }
    }
}
