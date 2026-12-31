//! Keep a large download, and the files and the archive that it unpacks to,
//! in temporary files instead of memory. Nobody else can open these files:
//! each has no name, or loses it right after it was made. The NAR is hashed
//! from the file that it was written to, or already from memory while it is
//! written. That same open file is then read on demand, with every block
//! checked against those hashes.
mod stream;

pub(super) use stream::Pieces;
pub use stream::UnpackedDownload;

use sha2::{Digest, Sha256};

use super::{
    Data, ENTRY_NAR, Packed, SPOOL_THRESHOLD, TarballLimits, TarballNar, TarballWork, Tree,
    read_packed,
};
use crate::nar;
use crate::source::{
    LargeSource, PinnedArchive, ReadNarError, Recorder, VerifiedSource, holds, sri, too_large,
};
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

/// A download up to this size stays in memory. That is more than an archive of
/// nixpkgs.
const DOWNLOAD_MEMORY: usize = 64 << 20;
const COPY: usize = 256 << 10;
/// How much a file grows before the free space is looked at again.
const ROOM_STEP: u64 = 64 << 20;

/// The directory for the temporary files of large sources. Use a private
/// directory on a disk: the system's directory for temporary files is often in
/// memory. An archive that unpacks to more than 8 MiB needs about twice its
/// unpacked size there until it is unpacked, and once while it is in use.
///
/// The system frees the files when they are closed, also if the process is
/// killed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spool {
    dir: PathBuf,
    // Make the directory when a file needs it.
    make: bool,
    // The free space to leave on the disk.
    keep: u64,
}

impl Spool {
    /// Use an existing directory that only the current user can change.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            make: false,
            keep: 0,
        }
    }

    /// Make the directory, with mode 0700, once a source is large enough to need it.
    /// If it is there by then, it has to be one that only the current user can use.
    pub fn made_on_use(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            make: true,
            keep: 0,
        }
    }

    /// Leave `bytes` of the disk free for others. A file that would take more stops
    /// with [io::ErrorKind::StorageFull] in a [SpoolError], as if the disk were full.
    ///
    /// Each file looks at the free space before its first write and then every 64 MiB,
    /// and stops up to 64 MiB early for that. What other files and programs write in
    /// between is not known to it. If the free space cannot be read, there is no limit.
    pub fn keep_free(mut self, bytes: u64) -> Self {
        self.keep = bytes;
        self
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub(super) fn create(&self) -> io::Result<SpoolFile> {
        let made = match self.make {
            true => crate::store::create_private(&self.dir).map(drop),
            false => Ok(()),
        };
        let file = made
            .and_then(|()| tempfile::tempfile_in(&self.dir))
            .and_then(|file| {
                // A cache may later give this file a name.
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
                Ok(file)
            })
            .map_err(|err| SpoolError::wrap(&self.dir, err))?;
        Ok(SpoolFile {
            file,
            dir: self.dir.clone(),
            room: Room {
                keep: self.keep,
                unchecked: 0,
            },
        })
    }
}

impl Spool {
    /// Whether making the directory would change what is in `root`.
    pub(in crate::source) fn would_change(&self, root: &Path) -> bool {
        if !self.make || self.dir.exists() {
            return false;
        }
        let (Ok(root), Ok(dir)) = (root.canonicalize(), std::path::absolute(&self.dir)) else {
            return true;
        };
        // Where `..` leads isn't known before what precedes it is made.
        if dir.components().any(|part| part == Component::ParentDir) {
            return true;
        }
        dir.ancestors()
            .find_map(|dir| dir.canonicalize().ok())
            .is_none_or(|dir| dir.starts_with(root))
    }

    // As [Self::create], for a source that may get as large as allowed. A process that
    // goes over its own limit for the size of a file is killed, so don't start then.
    fn create_for_source(&self) -> io::Result<SpoolFile> {
        use rustix::process::{Resource, getrlimit};
        match getrlimit(Resource::Fsize).current {
            Some(limit) if limit < LargeSource::MAX_NAR as u64 => Err(io::Error::other(format!(
                "this process may only write files of up to {limit} bytes (ulimit -f)"
            ))),
            _ => self.create(),
        }
    }
}

impl Default for Spool {
    /// The system's directory for temporary files.
    fn default() -> Self {
        Self::new(std::env::temp_dir())
    }
}

/// Inside an [io::Error], says that a temporary file could not be made,
/// written or read, as opposed to a fault of the source. The error's kind is
/// that of the failure, such as [io::ErrorKind::StorageFull].
#[derive(Debug)]
#[non_exhaustive]
pub struct SpoolError {
    dir: PathBuf,
    source: io::Error,
}

impl SpoolError {
    /// Whether `err` holds this error, or another [io::Error] that does.
    pub fn is_in(err: &io::Error) -> bool {
        holds::<Self>(err)
    }

    fn wrap(dir: &Path, source: io::Error) -> io::Error {
        io::Error::new(
            source.kind(),
            Self {
                dir: dir.to_owned(),
                source,
            },
        )
    }
}

impl std::fmt::Display for SpoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let dir = self.dir.display();
        match self.source.kind() {
            io::ErrorKind::StorageFull => {
                write!(f, "not enough free disk space in {dir} to unpack a source")?;
                match self.source.get_ref() {
                    // From [Room], and not from the system.
                    Some(reason) => write!(f, " ({reason})"),
                    None => Ok(()),
                }
            }
            io::ErrorKind::QuotaExceeded => {
                write!(f, "disk quota exceeded in {dir} while unpacking a source")
            }
            _ => write!(f, "temporary file in {dir}: {}", self.source),
        }
    }
}

impl std::error::Error for SpoolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// The free space that a temporary file leaves on its disk.
#[derive(Default)]
struct Room {
    keep: u64,
    // What the file may still write before the next look.
    unchecked: u64,
}

impl Room {
    fn check(&mut self, file: &File, next: usize) -> io::Result<()> {
        let next = next as u64;
        if self.keep == 0 {
            return Ok(());
        }
        if let Some(left) = self.unchecked.checked_sub(next) {
            self.unchecked = left;
            return Ok(());
        }
        let step = ROOM_STEP.max(next);
        if free_space(file).is_some_and(|free| free < self.keep.saturating_add(step)) {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                format!("{} MiB are kept free", self.keep >> 20),
            ));
        }
        self.unchecked = step - next;
        Ok(())
    }
}

// None if the file system does not say.
fn free_space(file: &File) -> Option<u64> {
    let disk = rustix::fs::fstatvfs(file).ok()?;
    let block = match disk.f_frsize {
        0 => disk.f_bsize,
        size => size,
    };
    (disk.f_blocks > 0).then(|| disk.f_bavail.saturating_mul(block))
}

/// A temporary file whose own failures are told apart from those of the source.
pub(super) struct SpoolFile {
    file: File,
    dir: PathBuf,
    room: Room,
}

impl SpoolFile {
    pub(super) fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        loop {
            match self.file.read_at(buf, offset) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                result => return result.map_err(|err| SpoolError::wrap(&self.dir, err)),
            }
        }
    }
}

impl Write for SpoolFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.room.check(&self.file, buf.len());
        let written = written.and_then(|()| self.file.write(buf));
        written.map_err(|err| match err.kind() {
            io::ErrorKind::Interrupted => err,
            _ => SpoolError::wrap(&self.dir, err),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Read a temporary file from its start, without the shared file position.
pub(super) struct SpoolReader<'a> {
    file: &'a SpoolFile,
    at: u64,
}

impl<'a> SpoolReader<'a> {
    pub(super) fn new(file: &'a SpoolFile) -> Self {
        Self { file, at: 0 }
    }
}

impl Read for SpoolReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.file.read_at(buf, self.at)?;
        self.at += read as u64;
        Ok(read)
    }
}

/// A downloaded source archive that was not checked yet. A large one is in a
/// temporary file.
pub struct Download {
    data: Data,
    spool: Option<Spool>,
}

impl std::fmt::Debug for Download {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Download")
            .field("len", &self.len())
            .field("spool", &self.spool)
            .finish()
    }
}

impl Download {
    /// Read at most `max` bytes and one more, so that a [Self::len] over `max`
    /// means that the source is too large. Without a `spool`, everything stays
    /// in memory, and so does what [Self::unpack] returns. [SpoolError] tells a
    /// failure to write the download from one to read it.
    pub fn read(reader: impl Read, max: usize, spool: Option<&Spool>) -> io::Result<Self> {
        Self::read_with(reader, max, spool, DOWNLOAD_MEMORY)
    }

    fn read_with(
        reader: impl Read,
        max: usize,
        spool: Option<&Spool>,
        memory: usize,
    ) -> io::Result<Self> {
        let mut reader = reader.take((max as u64).saturating_add(1));
        let mut bytes = Vec::new();
        let Some(spool) = spool else {
            reader.read_to_end(&mut bytes)?;
            return Ok(Self {
                data: Data::Memory(bytes),
                spool: None,
            });
        };
        reader
            .by_ref()
            .take(memory as u64)
            .read_to_end(&mut bytes)?;
        let data = if bytes.len() < memory {
            Data::Memory(bytes)
        } else {
            let mut file = spool.create()?;
            file.write_all(&bytes)?;
            let mut len = bytes.len();
            drop(bytes);
            let mut buf = vec![0; COPY];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(read) => {
                        file.write_all(&buf[..read])?;
                        len += read;
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) => return Err(err),
                }
            }
            Data::File { file, len }
        };
        Ok(Self {
            data,
            spool: Some(spool.clone()),
        })
    }

    pub fn len(&self) -> usize {
        match &self.data {
            Data::Memory(bytes) => bytes.len(),
            Data::File { len, .. } => *len,
        }
    }

    /// Whether there is a [Spool] for large contents.
    pub fn is_spooled(&self) -> bool {
        self.spool.is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Unpack a tar archive under the rules of [super::nar_from_tarball], and
    /// add to `work` what was unpacked. With a `nar_hash`, return the archive
    /// only if it matches. Without one, the result is only as trustworthy as
    /// the transport.
    ///
    /// If this used a [Spool] for the NAR, [PinnedArchive::nar_file] is that
    /// file.
    ///
    /// [PinnedArchive::nar_file]: crate::source::PinnedArchive::nar_file
    pub fn unpack(
        self,
        nar_hash: Option<&str>,
        limits: TarballLimits,
        work: &mut TarballWork,
    ) -> io::Result<TarballNar> {
        self.unpack_up_to(LargeSource::MAX_NAR, nar_hash, limits, work)
    }

    /// Like [Self::unpack], for a NAR of up to [LargeSource::MAX_FILE_NAR].
    ///
    /// Only an archive whose contents and NAR are in a [Spool] can be larger
    /// than [LargeSource::MAX_NAR]. Without a spool, that is the limit.
    pub fn unpack_large(
        self,
        nar_hash: Option<&str>,
        limits: TarballLimits,
        work: &mut TarballWork,
    ) -> io::Result<TarballNar> {
        let most = match self.spool {
            Some(_) => LargeSource::MAX_FILE_NAR,
            None => LargeSource::MAX_NAR,
        };
        self.unpack_up_to(most, nar_hash, limits, work)
    }

    fn unpack_up_to(
        self,
        most: usize,
        nar_hash: Option<&str>,
        limits: TarballLimits,
        work: &mut TarballWork,
    ) -> io::Result<TarballNar> {
        let tree = read_packed(self.data.packed(), limits, most, self.spool, work)?;
        // Free the download before the NAR takes more space.
        drop(self.data);
        tree.finish_pinned(nar_hash)
    }
}

impl Tree {
    // Like [Self::finish], and check the NAR. Write it to a temporary file if
    // the contents are in one, or if it may itself be too large for memory: hard links
    // repeat contents, and many small files take more than they contain.
    fn finish_pinned(mut self, nar_hash: Option<&str>) -> io::Result<TarballNar> {
        // One more for the root, and one for the name of a lone file at the top, which
        // `content` does not have.
        let entries = (self.entries + 2).saturating_mul(ENTRY_NAR);
        let large = matches!(self.data, Data::File { .. })
            || self.content.saturating_add(entries) > SPOOL_THRESHOLD;
        let Some(spool) = self.spool.clone().filter(|_| large) else {
            // This NAR stays in memory.
            self.limits.nar_bytes = self.limits.nar_bytes.min(LargeSource::MAX_NAR);
            let limits = self.limits;
            let (nar, top_level, last_modified) = self.finish()?;
            let archive = match nar_hash {
                Some(hash) => limits.verify_nar(nar, hash)?,
                None => limits.hash_nar(nar)?,
            };
            return Ok(TarballNar {
                archive,
                top_level,
                last_modified,
            });
        };
        let limits = self.limits;
        let mut out = Capped {
            inner: BufWriter::with_capacity(COPY, spool.create()?),
            left: limits.nar_bytes,
        };
        let (top_level, last_modified) = self.finish_to(&mut out)?;
        let SpoolFile { file, dir, .. } = out.inner.into_inner().map_err(|err| err.into_error())?;
        let archive = limits.read_own_file(file, nar_hash, &dir)?;
        Ok(TarballNar {
            archive,
            top_level,
            last_modified,
        })
    }
}

// Of the NAR of a directory.
const LIMITS: TarballLimits = TarballLimits {
    nar_bytes: LargeSource::MAX_NAR,
    entries: TarballLimits::MAX_ENTRIES,
};

/// A NAR as it is written: in memory while it is small, then in a temporary file.
/// Without a file, for example on a full disk, all of it stays in memory.
pub(in crate::source) struct Spooled {
    spool: Option<Spool>,
    file: Option<SpoolFile>,
    // How much of the NAR the file has. The rest is in `bytes`.
    written: usize,
    // Has seen what the file has, but in memory: what is read back has to match.
    seen: Option<Seen>,
    bytes: Vec<u8>,
    unspooled: Option<String>,
    // The most that `bytes` held on the way to a file.
    #[cfg(test)]
    held: usize,
}

impl Spooled {
    pub(in crate::source) fn new(spool: Option<&Spool>) -> Self {
        Self {
            spool: spool.cloned(),
            file: None,
            written: 0,
            seen: None,
            bytes: Vec::new(),
            unspooled: None,
            #[cfg(test)]
            held: 0,
        }
    }

    #[cfg(test)]
    pub(in crate::source) fn held(&self) -> usize {
        self.held
    }

    // Move what is in memory to the file.
    fn spill(&mut self, spool: &Spool) -> io::Result<()> {
        if self.file.is_none() {
            self.file = Some(spool.create_for_source()?);
        }
        let seen = self.seen.get_or_insert_with(Seen::start);
        let file = self.file.as_mut().expect("made above");
        file.write_all(&self.bytes)?;
        self.written += self.bytes.len();
        self.bytes = seen.feed(std::mem::take(&mut self.bytes))?;
        if self.bytes.capacity() > 2 * COPY {
            self.bytes = Vec::with_capacity(COPY + (64 << 10));
        }
        Ok(())
    }

    // Go on in memory, with what the file has.
    fn unspool(&mut self, reason: String) -> io::Result<()> {
        self.spool = None;
        self.unspooled = Some(reason);
        let Some(file) = self.file.take() else {
            return Ok(());
        };
        let mut all = Vec::with_capacity(self.written + self.bytes.len());
        SpoolReader::new(&file)
            .take(self.written as u64)
            .read_to_end(&mut all)?;
        if all.len() != self.written {
            let err = io::ErrorKind::UnexpectedEof.into();
            return Err(SpoolError::wrap(&file.dir, err));
        }
        if let Some(seen) = self.seen.take() {
            VerifiedSource::check_pin(Sha256::digest(&all).into(), &sri(&seen.digest()?))?;
        }
        all.append(&mut self.bytes);
        self.bytes = all;
        self.written = 0;
        Ok(())
    }

    fn settle(&mut self, most: usize) -> io::Result<()> {
        if self.bytes.len() > most
            && let Some(spool) = self.spool.clone()
            && let Err(err) = self.spill(&spool)
        {
            return self.unspool(err.to_string());
        }
        Ok(())
    }

    /// Hash and index the complete NAR of a directory.
    pub(in crate::source) fn archive(mut self) -> io::Result<PinnedArchive> {
        if self.file.is_some() {
            self.settle(0)?;
        }
        let (Some(SpoolFile { file, dir, .. }), Some(seen)) = (self.file, self.seen) else {
            let mut archive = LIMITS.hash_nar(self.bytes)?;
            // A small one belongs there.
            archive.unspooled = self
                .unspooled
                .filter(|_| archive.nar_size() > SPOOL_THRESHOLD);
            return Ok(archive);
        };
        let recorder = match seen {
            Seen::Threads(recorder) => recorder,
            Seen::Here(hash) => {
                let archive = LIMITS.read_own_file(file, None, &dir)?;
                VerifiedSource::check_pin(archive.digest, &sri(&hash.finalize().into()))?;
                return Ok(archive);
            }
        };
        // Reading checks every block. That something is missing can be said at once.
        let len = file.metadata().map_err(|err| SpoolError::wrap(&dir, err))?;
        if len.len() != self.written as u64 {
            let err = io::ErrorKind::UnexpectedEof.into();
            return Err(SpoolError::wrap(&dir, err));
        }
        recorder.archive(LIMITS, file)
    }

    /// Keep everything in memory.
    pub(in crate::source) fn stay(reason: String) -> Self {
        Self {
            unspooled: Some(reason),
            ..Self::new(None)
        }
    }
}

impl Write for Spooled {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes.extend_from_slice(buf);
        #[cfg(test)]
        if self.spool.is_some() {
            self.held = self.held.max(self.bytes.len());
        }
        self.settle(match self.file {
            Some(_) => COPY,
            None => SPOOL_THRESHOLD,
        })?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What was written to the file, as it was in memory.
enum Seen {
    Threads(Recorder),
    // Without threads only the hash. The file is read back for the rest.
    Here(Sha256),
}

impl Seen {
    fn start() -> Self {
        // Hashing can be slower than writing. Up to about 8 MiB may wait, so that a
        // source that just needs a file is written without a pause.
        match Recorder::start(LIMITS, SPOOL_THRESHOLD / COPY) {
            Some(recorder) => Self::Threads(recorder),
            None => Self::Here(Sha256::new()),
        }
    }

    // Returns an empty buffer for what comes next.
    fn feed(&mut self, mut bytes: Vec<u8>) -> io::Result<Vec<u8>> {
        match self {
            Self::Threads(recorder) => recorder.feed(bytes),
            Self::Here(hash) => {
                hash.update(&bytes);
                bytes.clear();
                Ok(bytes)
            }
        }
    }

    fn digest(self) -> io::Result<[u8; 32]> {
        match self {
            Self::Threads(recorder) => recorder.digest(),
            Self::Here(hash) => Ok(hash.finalize().into()),
        }
    }
}

impl TarballLimits {
    // Hash and index a NAR that was written to a temporary file in `dir`.
    fn read_own_file(
        self,
        file: File,
        nar_hash: Option<&str>,
        dir: &Path,
    ) -> io::Result<PinnedArchive> {
        self.read_spooled(file, nar_hash).map_err(|err| match err {
            ReadNarError::Read(err) => SpoolError::wrap(dir, err),
            ReadNarError::Invalid(err) => err,
        })
    }
}

// Fails once the NAR exceeds its limit, before writing more.
pub(in crate::source) struct Capped<W> {
    pub(in crate::source) inner: W,
    pub(in crate::source) left: usize,
}

impl<W: Write> Write for Capped<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.left {
            return Err(too_large("source NAR exceeds size limit"));
        }
        let written = self.inner.write(buf)?;
        self.left -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Data {
    fn packed(&self) -> Packed<'_> {
        match self {
            Data::Memory(bytes) => Packed::Slice(bytes),
            Data::File { file, .. } => Packed::File(file),
        }
    }
}

// Copy file contents into a NAR.
pub(super) fn copy_range(
    file: &SpoolFile,
    out: &mut impl Write,
    start: u64,
    len: usize,
) -> io::Result<()> {
    let mut buf = [0u8; 64 << 10];
    let (mut offset, mut left) = (start, len);
    while left > 0 {
        let want = left.min(buf.len());
        let read = file.read_at(&mut buf[..want], offset)?;
        if read == 0 {
            return Err(nar::invalid("truncated source archive file"));
        }
        out.write_all(&buf[..read])?;
        offset += read as u64;
        left -= read;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
