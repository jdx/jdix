//! Verify a cached NAR file once, then read it on demand. One sequential
//! pass decodes the archive, hashes the whole NAR for the pin and hashes
//! each fixed-size block. Later reads check every block they touch against
//! those digests, so a file changed after verification fails closed.
use super::{Data, PinnedArchive, ReadNarError};
use crate::nar::{invalid, too_large};
use crate::source::{
    LargeSource, LimitExceeded, Positioned, RootPolicy, Scan, SourceChanged, TarballLimits,
    VerifiedSource,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, JoinHandle, Scope, ScopedJoinHandle};

// Small blocks keep the bytes read and hashed for one source file low.
// 256 MiB of NAR needs 512 KiB of digests.
const BLOCK: usize = 16 << 10;
// Read and hand off this much at a time. A multiple of BLOCK.
const CHUNK: usize = 64 * BLOCK;
// After this much was read in order, threads read and check what follows.
const RUN: usize = 4 * CHUNK;
const READERS: usize = 2;

// Whether threads can run at the same time. Finding out reads several files.
fn parallel() -> bool {
    static PARALLEL: OnceLock<bool> = OnceLock::new();
    *PARALLEL.get_or_init(|| thread::available_parallelism().is_ok_and(|n| n.get() > 1))
}

/// A verified NAR file with the digest of each block. Bodies loaded for
/// evaluation are kept so borrows can outlive a single lookup.
pub(crate) struct FileNar {
    checked: Arc<Checked>,
    size: u32,
    bodies: Box<[OnceLock<Box<[u8]>>]>,
    links: Box<[u8]>,
    // Standalone NAR digests of copied nodes, by node offset. Evaluation
    // copies the same small files, such as setup hooks, many times.
    digests: Mutex<HashMap<u32, [u8; 32]>>,
}

// What every read of the file goes through.
struct Checked {
    file: File,
    size: usize,
    blocks: Box<[[u8; 32]]>,
}

impl Checked {
    // Fill `buf` with the bytes up to `to`. `from` is the start of a block, and `to` the
    // end of one or of the file.
    fn read(&self, from: usize, to: usize, buf: &mut Vec<u8>) -> io::Result<()> {
        buf.resize(to - from, 0);
        self.file
            .read_exact_at(buf, from as u64)
            // A file shortened since verification changed too.
            .map_err(|err| match err.kind() {
                io::ErrorKind::UnexpectedEof => {
                    SourceChanged::new("verified NAR file was truncated").into()
                }
                _ => err,
            })?;
        for (i, block) in buf.chunks(BLOCK).enumerate() {
            let digest = self.blocks.get(from / BLOCK + i);
            if digest.is_none_or(|digest| Sha256::digest(block)[..] != digest[..]) {
                return Err(
                    SourceChanged::new("cached source NAR changed after verification").into(),
                );
            }
        }
        Ok(())
    }
}

impl FileNar {
    fn new(file: File, blocks: Vec<[u8; 32]>, size: usize, scan: &mut Scan) -> io::Result<Self> {
        if blocks.len() != size.div_ceil(BLOCK) {
            return Err(io::Error::other("wrong number of source block digests"));
        }
        Ok(Self {
            checked: Arc::new(Checked {
                file,
                size,
                blocks: blocks.into(),
            }),
            // Scan::decode has bounded the size by u32::MAX.
            size: size as u32,
            bodies: (0..scan.files).map(|_| OnceLock::new()).collect(),
            links: scan.links.take().unwrap_or_default().into(),
            digests: Mutex::default(),
        })
    }

    pub(crate) fn file(&self) -> &File {
        &self.checked.file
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
                ahead.refill(&self.checked, start, limit)?;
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
            ahead: Ahead::walk(),
            at: 0,
        }
    }
}

/// Checked bytes kept between reads of one walk. Empty when a read fails.
#[derive(Default)]
pub(crate) struct Ahead {
    from: usize,
    buf: Vec<u8>,
    // Read to the end of the archive if reads go on in order.
    walk: bool,
    // How much was read in order.
    run: usize,
    // Only to stay Sync and UnwindSafe, as public types have this.
    pipe: Option<Mutex<Pipe>>,
    // Whether the system once refused to start a thread.
    #[cfg(test)]
    refused: bool,
}

impl Ahead {
    /// For a walk over most of an archive in its order.
    pub(crate) fn walk() -> Self {
        Self {
            walk: true,
            ..Self::default()
        }
    }

    // Hold the block of `start`, and what follows it up to about `limit`.
    fn refill(&mut self, checked: &Arc<Checked>, start: usize, limit: usize) -> io::Result<()> {
        let from = start / BLOCK * BLOCK;
        let end = self.from + self.buf.len();
        let result = self.fill(checked, from, limit, end);
        if result.is_err() {
            self.buf.clear();
            self.pipe = None;
            self.run = 0;
        }
        result
    }

    fn fill(
        &mut self,
        checked: &Arc<Checked>,
        from: usize,
        limit: usize,
        end: usize,
    ) -> io::Result<()> {
        // Names between two files can fill a block that nobody asks for.
        if from < end || from > end + BLOCK {
            self.pipe = None;
            self.run = 0;
        }
        let last = limit.next_multiple_of(BLOCK).min(checked.size);
        let to = if self.walk { checked.size } else { last };
        if self.pipe.is_none() && self.run >= RUN && to.saturating_sub(from) >= RUN && parallel() {
            self.pipe = Pipe::start(checked, from, to).map(Mutex::new);
            #[cfg(test)]
            {
                self.refused |= self.pipe.is_none();
            }
        }
        while let Some(pipe) = &mut self.pipe {
            let pipe = pipe.get_mut().unwrap_or_else(PoisonError::into_inner);
            let Some((at, buf)) = pipe.next()? else {
                self.pipe = None;
                break;
            };
            if from < at + buf.len() {
                (self.from, self.buf) = (at, buf);
                return Ok(());
            }
        }
        let to = (from + CHUNK).min(last);
        checked.read(from, to, &mut self.buf)?;
        self.from = from;
        self.run += to - from;
        Ok(())
    }
}

/// Threads that read and check the chunks from `at` to `end`, which are used in order.
struct Pipe {
    readers: Vec<Reader>,
    at: usize,
    end: usize,
}

struct Reader {
    chunks: Receiver<io::Result<Vec<u8>>>,
    thread: JoinHandle<()>,
}

impl Pipe {
    // None if a thread cannot be started.
    fn start(checked: &Arc<Checked>, from: usize, end: usize) -> Option<Self> {
        #[cfg(test)]
        if REFUSE_THREADS.get() {
            return None;
        }
        let mut pipe = Self {
            readers: Vec::new(),
            at: from,
            end,
        };
        for i in 0..READERS {
            // Each has one chunk ready while it reads another.
            let (send, chunks) = sync_channel(1);
            let checked = Arc::clone(checked);
            let read = move || {
                for at in (from + i * CHUNK..end).step_by(READERS * CHUNK) {
                    let mut buf = Vec::new();
                    let result = checked.read(at, (at + CHUNK).min(end), &mut buf);
                    let failed = result.is_err();
                    if send.send(result.map(|()| buf)).is_err() || failed {
                        break;
                    }
                }
            };
            let thread = thread::Builder::new().spawn(read).ok()?;
            pipe.readers.push(Reader { chunks, thread });
        }
        Some(pipe)
    }

    // The next chunk and where it starts, or None at the end.
    fn next(&mut self) -> io::Result<Option<(usize, Vec<u8>)>> {
        let at = self.at;
        if at >= self.end {
            return Ok(None);
        }
        let chunk = self.readers[0]
            .chunks
            .recv()
            .map_err(|_| io::Error::other("source reader stopped"))??;
        self.readers.rotate_left(1);
        self.at += chunk.len();
        Ok(Some((at, chunk)))
    }
}

#[cfg(test)]
thread_local! {
    static REFUSE_THREADS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl Drop for Pipe {
    // No thread outlives the walk.
    fn drop(&mut self) {
        let threads: Vec<_> = self.readers.drain(..).map(|reader| reader.thread).collect();
        for thread in threads {
            let _ = thread.join();
        }
    }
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
        self.read_nar_file_with(file, nar_hash, parallel())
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
        let size = size as usize;
        let nar = FileNar::new(file, blocks, size, &mut scan).map_err(ReadNarError::Read)?;
        self.pinned(Data::File(nar), scan, size, digest)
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

// The digest of each block. Chunks can end anywhere.
#[derive(Default)]
struct Blocks {
    done: Vec<[u8; 32]>,
    // The start of a block that goes on in the next chunk.
    open: Sha256,
    len: usize,
}

impl Fold for Blocks {
    type Out = Vec<[u8; 32]>;

    fn feed(&mut self, mut chunk: &[u8]) {
        if self.len > 0 {
            let (rest, next) = chunk.split_at(chunk.len().min(BLOCK - self.len));
            self.open.update(rest);
            self.len += rest.len();
            chunk = next;
            if self.len < BLOCK {
                return;
            }
            self.done.push(self.open.finalize_reset().into());
            self.len = 0;
        }
        let (blocks, rest) = chunk.as_chunks::<BLOCK>();
        self.open.update(rest);
        self.len = rest.len();
        self.done.extend(
            blocks
                .iter()
                .map(|block| <[u8; 32]>::from(Sha256::digest(block))),
        );
    }

    fn finish(mut self) -> Vec<[u8; 32]> {
        if self.len > 0 {
            self.done.push(self.open.finalize().into());
        }
        self.done
    }
}

/// Hashes and indexes a NAR from memory while its writer puts the same bytes into a file.
/// The file is not read for that. Whatever is read from it later is checked against the
/// digests of these bytes.
pub(crate) struct Recorder {
    // None after a failure, or once it is finished.
    threads: Option<Threads>,
    size: usize,
}

struct Threads {
    whole: Folding<[u8; 32]>,
    blocks: Folding<Vec<[u8; 32]>>,
    index: Folding<io::Result<Scan>>,
    // Buffers that every thread is done with, to be used again.
    spare: Receiver<Vec<u8>>,
}

struct Folding<T> {
    buffers: SyncSender<Arc<Vec<u8>>>,
    thread: JoinHandle<T>,
}

impl<T: Send + 'static> Folding<T> {
    fn start(
        queue: usize,
        spare: &Sender<Vec<u8>>,
        fold: impl FnOnce(&mut Buffers) -> T + Send + 'static,
    ) -> io::Result<Self> {
        let (buffers, full) = sync_channel(queue);
        let mut input = Buffers {
            full,
            spare: spare.clone(),
            buffer: Arc::default(),
            at: 0,
            base: 0,
        };
        let thread = thread::Builder::new().spawn(move || {
            let out = fold(&mut input);
            // The others can need more than this one.
            while input.next() {}
            out
        })?;
        Ok(Self { buffers, thread })
    }

    fn finish(self) -> io::Result<T> {
        drop(self.buffers);
        self.thread
            .join()
            .map_err(|_| io::Error::other("source digest worker panicked"))
    }
}

impl Recorder {
    /// Up to `queue` buffers wait for each thread. None if threads cannot run or help.
    pub(crate) fn start(limits: TarballLimits, queue: usize) -> Option<Self> {
        if !parallel() {
            return None;
        }
        Self::spawn(limits, queue).ok()
    }

    pub(crate) fn spawn(limits: TarballLimits, queue: usize) -> io::Result<Self> {
        let (empty, spare) = channel();
        let whole = Folding::start(queue, &empty, fold::<Whole>)?;
        let blocks = Folding::start(queue, &empty, fold::<Blocks>)?;
        let index = Folding::start(queue, &empty, move |input| {
            let policy = RootPolicy::Directory;
            Scan::decode(input, limits.nar_bytes, policy, true, limits.max_nodes())
        })?;
        Ok(Self {
            threads: Some(Threads {
                whole,
                blocks,
                index,
                spare,
            }),
            size: 0,
        })
    }

    /// Take what follows, and return an empty buffer for the next bytes.
    pub(crate) fn feed(&mut self, bytes: Vec<u8>) -> io::Result<Vec<u8>> {
        let stopped = || io::Error::other("source digest worker stopped");
        let threads = self.threads.as_ref().ok_or_else(stopped)?;
        self.size += bytes.len();
        let bytes = Arc::new(bytes);
        let send = |buffers: &SyncSender<_>, bytes| buffers.send(bytes).map_err(|_| stopped());
        send(&threads.whole.buffers, Arc::clone(&bytes))?;
        send(&threads.blocks.buffers, Arc::clone(&bytes))?;
        send(&threads.index.buffers, bytes)?;
        let mut next = threads.spare.try_recv().unwrap_or_default();
        next.clear();
        Ok(next)
    }

    // Wait for all threads, also if one failed.
    fn finish(&mut self) -> io::Result<Recorded> {
        let threads = self.threads.take();
        let threads = threads.ok_or_else(|| io::Error::other("source digest worker stopped"))?;
        let whole = threads.whole.finish();
        let blocks = threads.blocks.finish();
        let index = threads.index.finish();
        Ok(Recorded {
            whole: whole?,
            blocks: blocks?,
            index: index?,
        })
    }

    /// The SHA-256 of all bytes.
    pub(crate) fn digest(mut self) -> io::Result<[u8; 32]> {
        Ok(self.finish()?.whole)
    }

    /// The archive in `file`, which has to hold the same bytes.
    pub(crate) fn archive(
        mut self,
        limits: TarballLimits,
        file: File,
    ) -> io::Result<PinnedArchive> {
        let recorded = self.finish()?;
        let mut scan = recorded.index?;
        let nar = FileNar::new(file, recorded.blocks, self.size, &mut scan)?;
        limits.pinned(Data::File(nar), scan, self.size, recorded.whole)
    }
}

impl Drop for Recorder {
    // No thread outlives a capture that failed.
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

struct Recorded {
    whole: [u8; 32],
    blocks: Vec<[u8; 32]>,
    index: io::Result<Scan>,
}

fn fold<F: Fold>(input: &mut Buffers) -> F::Out {
    let mut fold = F::default();
    while input.next() {
        fold.feed(&input.buffer);
    }
    fold.finish()
}

// The bytes given to a [Recorder], for one of its threads.
struct Buffers {
    full: Receiver<Arc<Vec<u8>>>,
    spare: Sender<Vec<u8>>,
    buffer: Arc<Vec<u8>>,
    at: usize,
    // Where `buffer` starts in the archive.
    base: u64,
}

impl Buffers {
    // Go to the next buffer. False at the end.
    fn next(&mut self) -> bool {
        let next = self.full.recv();
        self.base += self.buffer.len() as u64;
        self.at = 0;
        let ended = next.is_err();
        let done = std::mem::replace(&mut self.buffer, next.unwrap_or_default());
        if let Some(done) = Arc::into_inner(done).filter(|done| done.capacity() > 0) {
            let _ = self.spare.send(done);
        }
        !ended
    }
}

impl Read for Buffers {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.at == self.buffer.len() {
            if !self.next() {
                return Ok(0);
            }
        }
        let n = buf.len().min(self.buffer.len() - self.at);
        buf[..n].copy_from_slice(&self.buffer[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

impl Positioned for Buffers {
    fn position(&self) -> u64 {
        self.base + self.at as u64
    }

    fn skip(&mut self, mut len: u64) -> io::Result<()> {
        while len > 0 {
            if self.at == self.buffer.len() && !self.next() {
                return Err(invalid("truncated NAR file"));
            }
            let n = len.min((self.buffer.len() - self.at) as u64);
            self.at += n as usize;
            len -= n;
        }
        Ok(())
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
