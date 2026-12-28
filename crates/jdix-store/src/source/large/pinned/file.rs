//! Verify a cached NAR file once, then read it on demand. One sequential
//! pass decodes the archive, hashes the whole NAR for the pin and hashes
//! each fixed-size block. Later reads check every block they touch against
//! those digests, so a file changed after verification fails closed.
use super::{Data, PinnedArchive, ReadNarError};
use crate::nar::{invalid, too_large};
use crate::source::{
    LargeSource, LimitExceeded, Positioned, RootPolicy, Scan, TarballLimits, VerifiedSource,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, Scope, ScopedJoinHandle};

// Small blocks keep the bytes read and hashed for one source file low.
// 256 MiB of NAR needs 512 KiB of digests.
const BLOCK: usize = 16 << 10;
// Read and hand off this much at a time. A multiple of BLOCK.
const CHUNK: usize = 64 * BLOCK;

/// A verified NAR file with the digest of each block. Bodies loaded for
/// evaluation are kept so borrows can outlive a single lookup.
pub(crate) struct FileNar {
    file: File,
    size: u32,
    blocks: Box<[[u8; 32]]>,
    bodies: Box<[OnceLock<Box<[u8]>>]>,
    links: Box<[u8]>,
    // Standalone NAR digests of copied nodes, by node offset. Evaluation
    // copies the same small files, such as setup hooks, many times.
    digests: Mutex<HashMap<u32, [u8; 32]>>,
}

impl FileNar {
    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    pub(crate) fn size(&self) -> u32 {
        self.size
    }

    pub(crate) fn link(&self, range: Range<usize>) -> &[u8] {
        &self.links[range]
    }

    // A body that [Self::contents] has loaded.
    pub(crate) fn loaded(&self, slot: u32) -> Option<&[u8]> {
        self.bodies[slot as usize].get().map(|body| &**body)
    }

    pub(crate) fn contents(&self, offset: u32, len: u32, slot: u32) -> io::Result<&[u8]> {
        let cell = &self.bodies[slot as usize];
        if let Some(body) = cell.get() {
            return Ok(body);
        }
        let mut body = Vec::with_capacity(len as usize);
        self.each(offset, len, |bytes| {
            body.extend_from_slice(bytes);
            Ok(())
        })?;
        // Another thread may have loaded the same verified bytes first.
        let _ = cell.set(body.into_boxed_slice());
        Ok(cell.get().expect("body set above"))
    }

    // The SHA-256 of a node as its own NAR, after the header `prefix`.
    pub(crate) fn node_digest(&self, prefix: &[u8], start: u32, len: u32) -> io::Result<[u8; 32]> {
        let digests = || self.digests.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(digest) = digests().get(&start) {
            return Ok(*digest);
        }
        let mut hash = Sha256::new_with_prefix(prefix);
        self.each(start, len, |bytes| {
            hash.update(bytes);
            Ok(())
        })?;
        let digest = hash.finalize().into();
        digests().insert(start, digest);
        Ok(digest)
    }

    // Read only the blocks a range covers.
    pub(crate) fn each(
        &self,
        offset: u32,
        len: u32,
        f: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        self.each_ahead(&mut Ahead::default(), offset, len, offset + len, f)
    }

    // Pass the bytes of a range to `f` in order. Serve what `ahead` holds
    // and refill it with whole checked blocks, from the first block still
    // needed up to `limit` and at most a chunk at a time. A walk in archive
    // order that shares `ahead` reads and checks each block about once.
    pub(crate) fn each_ahead(
        &self,
        ahead: &mut Ahead,
        offset: u32,
        len: u32,
        limit: u32,
        mut f: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let (mut start, end) = (offset as usize, offset as usize + len as usize);
        let size = self.size as usize;
        if end > size {
            return Err(invalid("range outside the verified source NAR"));
        }
        let limit = (limit as usize).clamp(end, size);
        while start < end {
            if !(ahead.from..ahead.from + ahead.buf.len()).contains(&start) {
                let from = start / BLOCK * BLOCK;
                let to = (from + CHUNK).min(limit.next_multiple_of(BLOCK)).min(size);
                ahead.buf.resize(to - from, 0);
                let checked = self
                    .file
                    .read_exact_at(&mut ahead.buf, from as u64)
                    // A file shortened since verification changed too.
                    .map_err(|err| match err.kind() {
                        io::ErrorKind::UnexpectedEof => invalid("verified NAR file was truncated"),
                        _ => err,
                    })
                    .and_then(|()| self.check(from, &ahead.buf));
                if let Err(err) = checked {
                    ahead.buf.clear();
                    return Err(err);
                }
                ahead.from = from;
            }
            let stop = end.min(ahead.from + ahead.buf.len());
            f(&ahead.buf[start - ahead.from..stop - ahead.from])?;
            start = stop;
        }
        Ok(())
    }

    pub(crate) fn reader(&self) -> FileReader<'_> {
        FileReader {
            nar: self,
            ahead: Ahead::default(),
            at: 0,
        }
    }

    // `bytes` starts at a block boundary and ends at one or at the end.
    fn check(&self, from: usize, bytes: &[u8]) -> io::Result<()> {
        for (i, block) in bytes.chunks(BLOCK).enumerate() {
            if Sha256::digest(block)[..] != self.blocks[from / BLOCK + i] {
                return Err(invalid("cached source NAR changed after verification"));
            }
        }
        Ok(())
    }
}

/// Checked bytes kept between reads of one walk. Empty when a read fails.
#[derive(Default)]
pub(crate) struct Ahead {
    from: usize,
    buf: Vec<u8>,
}

/// All checked bytes of a [FileNar] in order, a chunk at a time.
pub(crate) struct FileReader<'a> {
    nar: &'a FileNar,
    ahead: Ahead,
    at: u32,
}

impl Read for FileReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let size = self.nar.size;
        let len = buf.len().min((size - self.at) as usize).min(CHUNK);
        let mut out = &mut buf[..len];
        let ahead = &mut self.ahead;
        self.nar
            .each_ahead(ahead, self.at, len as u32, size, |bytes| {
                let (now, rest) = std::mem::take(&mut out).split_at_mut(bytes.len());
                now.copy_from_slice(bytes);
                out = rest;
                Ok(())
            })?;
        self.at += len as u32;
        Ok(len)
    }
}

impl TarballLimits {
    /// Verify a directory NAR file under the same limits as [Self::read_nar]
    /// without keeping its bytes. The file must not be written while the
    /// archive is in use: each later read is checked against digests taken
    /// during this pass and fails if the bytes differ. Read at most one
    /// chunk past the limit to detect overflow.
    pub fn read_nar_file(self, file: File, nar_hash: &str) -> Result<PinnedArchive, ReadNarError> {
        self.read_nar_file_up_to(LargeSource::MAX_NAR, file, Some(nar_hash))
    }

    /// Like [Self::read_nar_file], for up to [LargeSource::MAX_FILE_NAR]. A
    /// larger archive than [LargeSource::MAX_NAR] cannot be read into memory
    /// later, so its file has to stay open.
    pub fn read_large_nar_file(
        self,
        file: File,
        nar_hash: &str,
    ) -> Result<PinnedArchive, ReadNarError> {
        self.read_nar_file_up_to(LargeSource::MAX_FILE_NAR, file, Some(nar_hash))
    }

    // A NAR that this process wrote to a private file. Without a pin, only
    // compute its hash. The caller has checked the size against its own limit.
    pub(crate) fn read_spooled(
        self,
        file: File,
        nar_hash: Option<&str>,
    ) -> Result<PinnedArchive, ReadNarError> {
        self.read_nar_file_up_to(LargeSource::MAX_FILE_NAR, file, nar_hash)
    }

    fn read_nar_file_up_to(
        mut self,
        most: usize,
        file: File,
        nar_hash: Option<&str>,
    ) -> Result<PinnedArchive, ReadNarError> {
        self.nar_bytes = self.nar_bytes.min(most);
        let parallel = thread::available_parallelism().is_ok_and(|n| n.get() > 1);
        self.read_nar_file_with(file, nar_hash, parallel)
    }

    fn read_nar_file_with(
        self,
        file: File,
        nar_hash: Option<&str>,
        parallel: bool,
    ) -> Result<PinnedArchive, ReadNarError> {
        let max = self.nar_bytes;
        let (scan, size, digest, blocks) = thread::scope(|scope| {
            let mut input = Chunks {
                file: &file,
                max: max as u64,
                chunk: Arc::default(),
                at: 0,
                base: 0,
                read: 0,
                eof: false,
                failed: false,
                oversized: false,
                whole: Worker::new(scope, parallel),
                blocks: Worker::new(scope, parallel),
            };
            // The fetch budget, as for an archive in memory. Indexing for
            // evaluation applies the stricter link limit.
            let scan = match Scan::decode(
                &mut input,
                max,
                RootPolicy::Directory,
                true,
                self.max_nodes(),
            ) {
                // Report too many entries only for the pinned archive.
                Err(limit) if LimitExceeded::is_in(&limit) && !input.failed && !input.oversized => {
                    input.drain().map(|()| Err(limit))
                }
                scan => scan.map(Ok),
            };
            let scan = match scan {
                Ok(scan) => scan,
                Err(_) if input.oversized => {
                    return Err(ReadNarError::Invalid(too_large(
                        "exceeds the remaining byte budget",
                    )));
                }
                Err(err) if input.failed => return Err(ReadNarError::Read(err)),
                Err(err) => return Err(ReadNarError::Invalid(err)),
            };
            let size = input.position();
            let Chunks { whole, blocks, .. } = input;
            Ok((scan, size, whole.finish()?, blocks.finish()?))
        })?;
        if let Some(nar_hash) = nar_hash {
            VerifiedSource::check_pin(digest, nar_hash).map_err(ReadNarError::Invalid)?;
        }
        let mut scan = scan.map_err(ReadNarError::Invalid)?;
        // Scan::decode has bounded the size by u32::MAX.
        let size = size as u32;
        let nar = FileNar {
            file,
            size,
            blocks: blocks.into(),
            bodies: (0..scan.files).map(|_| OnceLock::new()).collect(),
            links: scan.links.take().unwrap_or_default().into(),
            digests: Mutex::default(),
        };
        self.pinned(Data::File(nar), scan, size as usize, digest)
            .map_err(ReadNarError::Invalid)
    }
}

// Sequential chunks of a file, each handed to both digests as it is read
// and then served to the decoder. Every byte decoded is a byte hashed.
struct Chunks<'f, 's> {
    file: &'f File,
    max: u64,
    chunk: Arc<Vec<u8>>,
    at: usize,
    // File offset of chunk[0].
    base: u64,
    // File offset of the next chunk.
    read: u64,
    eof: bool,
    // The file itself failed, as opposed to its contents.
    failed: bool,
    oversized: bool,
    whole: Worker<'s, Whole>,
    blocks: Worker<'s, Blocks>,
}

impl Chunks<'_, '_> {
    // Hash the rest of the file without decoding it.
    fn drain(&mut self) -> io::Result<()> {
        while self.next()? {}
        Ok(())
    }

    // Load the next chunk. Return false at the end of the file.
    fn next(&mut self) -> io::Result<bool> {
        if self.eof {
            return Ok(false);
        }
        let mut buf = vec![0; CHUNK];
        let mut len = 0;
        while len < CHUNK {
            match self.file.read_at(&mut buf[len..], self.read + len as u64) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(n) => len += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => {
                    self.failed = true;
                    return Err(err);
                }
            }
        }
        buf.truncate(len);
        if self.read + len as u64 > self.max {
            self.oversized = true;
            return Err(too_large("source NAR exceeds size limit"));
        }
        // An empty refill at the end keeps the consumed position, so a NAR
        // that ends on a chunk boundary still reports its own size.
        if len == 0 {
            return Ok(false);
        }
        self.base = self.read;
        self.read += len as u64;
        let chunk = Arc::new(buf);
        self.whole.feed(&chunk)?;
        self.blocks.feed(&chunk)?;
        self.chunk = chunk;
        self.at = 0;
        Ok(true)
    }
}

impl Read for Chunks<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.at == self.chunk.len() && !self.next()? {
            return Ok(0);
        }
        let n = buf.len().min(self.chunk.len() - self.at);
        buf[..n].copy_from_slice(&self.chunk[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

impl Positioned for Chunks<'_, '_> {
    fn position(&self) -> u64 {
        self.base + self.at as u64
    }

    fn skip(&mut self, mut len: u64) -> io::Result<()> {
        while len > 0 {
            if self.at == self.chunk.len() && !self.next()? {
                return Err(invalid("truncated NAR file"));
            }
            let n = len.min((self.chunk.len() - self.at) as u64);
            self.at += n as usize;
            len -= n;
        }
        Ok(())
    }
}

// A digest over a sequence of chunks.
trait Fold: Default + Send {
    type Out: Send;
    fn feed(&mut self, chunk: &[u8]);
    fn finish(self) -> Self::Out;
}

#[derive(Default)]
struct Whole(Sha256);

impl Fold for Whole {
    type Out = [u8; 32];

    fn feed(&mut self, chunk: &[u8]) {
        self.0.update(chunk);
    }

    fn finish(self) -> [u8; 32] {
        self.0.finalize().into()
    }
}

// Chunks other than the last are whole blocks, so blocks stay aligned.
#[derive(Default)]
struct Blocks(Vec<[u8; 32]>);

impl Fold for Blocks {
    type Out = Vec<[u8; 32]>;

    fn feed(&mut self, chunk: &[u8]) {
        self.0.extend(
            chunk
                .chunks(BLOCK)
                .map(|block| <[u8; 32]>::from(Sha256::digest(block))),
        );
    }

    fn finish(self) -> Vec<[u8; 32]> {
        self.0
    }
}

// Digest on a scoped thread when one can be started, otherwise inline.
enum Worker<'s, F: Fold> {
    Thread(SyncSender<Arc<Vec<u8>>>, ScopedJoinHandle<'s, F::Out>),
    Inline(F),
}

impl<'s, F: Fold + 's> Worker<'s, F>
where
    F::Out: 's,
{
    fn new<'e>(scope: &'s Scope<'s, 'e>, parallel: bool) -> Self {
        if !parallel {
            return Self::Inline(F::default());
        }
        // Bound the chunks in flight when hashing falls behind reading.
        let (send, chunks) = sync_channel::<Arc<Vec<u8>>>(4);
        match thread::Builder::new().spawn_scoped(scope, move || {
            let mut fold = F::default();
            for chunk in chunks {
                fold.feed(&chunk);
            }
            fold.finish()
        }) {
            Ok(handle) => Self::Thread(send, handle),
            Err(_) => Self::Inline(F::default()),
        }
    }

    fn feed(&mut self, chunk: &Arc<Vec<u8>>) -> io::Result<()> {
        match self {
            Self::Thread(send, _) => send
                .send(Arc::clone(chunk))
                .map_err(|_| io::Error::other("source digest worker stopped")),
            Self::Inline(fold) => {
                fold.feed(chunk);
                Ok(())
            }
        }
    }

    fn finish(self) -> Result<F::Out, ReadNarError> {
        match self {
            Self::Thread(send, handle) => {
                drop(send);
                handle.join().map_err(|_| {
                    ReadNarError::Read(io::Error::other("source digest worker panicked"))
                })
            }
            Self::Inline(fold) => Ok(fold.finish()),
        }
    }
}

#[cfg(test)]
mod tests;
