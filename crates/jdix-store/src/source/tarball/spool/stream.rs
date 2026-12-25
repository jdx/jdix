//! Unpack a download while it arrives.
use super::super::{Packed, TarballLimits, TarballNar, TarballWork, Tree, read_packed};
use super::{COPY, Download, Spool};
use crate::source::LargeSource;
use std::io::{self, Read};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::{panic, thread};

/// How many pieces of [COPY] bytes wait in memory if they arrive faster than
/// they are unpacked. Together they are as much as a [Download] keeps there.
const WAITING: usize = super::DOWNLOAD_MEMORY / COPY;

/// A download that was unpacked while it arrived, but not checked yet.
pub struct UnpackedDownload {
    len: usize,
    tree: io::Result<Tree>,
    work: TarballWork,
    spooled: bool,
}

impl std::fmt::Debug for UnpackedDownload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnpackedDownload")
            .field("len", &self.len)
            .field("work", &self.work)
            .finish_non_exhaustive()
    }
}

impl Download {
    /// Like [Self::read] and then [Self::unpack_large], but unpack on another
    /// thread what has arrived. At most 64 MiB wait in memory for that, and
    /// then `reader` has to wait. The download itself takes no disk space.
    ///
    /// This always reads `reader` to its end or its error, or to one byte over
    /// `max`, also if the archive turns out to be invalid before that. Only an
    /// error of `reader` is returned here.
    /// [UnpackedDownload::finish] returns one of the archive, so check
    /// [UnpackedDownload::len] first. Nothing is left if either fails.
    ///
    /// If `reader` fails, what was unpacked until then is added to `work`, so that a
    /// caller can charge it to a shared limit. Otherwise, [UnpackedDownload::finish]
    /// adds it.
    pub fn read_unpacking(
        reader: impl Read,
        max: usize,
        spool: Option<&Spool>,
        limits: TarballLimits,
        work: &mut TarballWork,
    ) -> io::Result<UnpackedDownload> {
        unpacking(reader, max, spool, limits, WAITING, work)
    }
}

impl UnpackedDownload {
    /// How many bytes were downloaded. See [Download::read].
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether there is a [Spool] for large contents.
    pub fn is_spooled(&self) -> bool {
        self.spooled
    }

    /// Return the archive as [Download::unpack_large] does: with a `nar_hash`
    /// only if it matches.
    pub fn finish(self, nar_hash: Option<&str>, work: &mut TarballWork) -> io::Result<TarballNar> {
        add(work, self.work);
        self.tree?.finish_pinned(nar_hash)
    }
}

fn add(work: &mut TarballWork, more: TarballWork) {
    work.bytes = work.bytes.saturating_add(more.bytes);
    work.entries = work.entries.saturating_add(more.entries);
}

pub(super) fn unpacking(
    reader: impl Read,
    max: usize,
    spool: Option<&Spool>,
    limits: TarballLimits,
    waiting: usize,
    wasted: &mut TarballWork,
) -> io::Result<UnpackedDownload> {
    let unpack = |archive: Packed<'_>| {
        let most = match spool {
            Some(_) => LargeSource::MAX_FILE_NAR,
            None => LargeSource::MAX_NAR,
        };
        let mut work = TarballWork::default();
        let tree = read_packed(archive, limits, most, spool.cloned(), &mut work);
        (tree, work)
    };
    let done = |len, (tree, work)| UnpackedDownload {
        len,
        tree,
        work,
        spooled: spool.is_some(),
    };
    thread::scope(|scope| {
        let (send, receive) = sync_channel(waiting);
        let work = move || unpack(Packed::Pieces(Pieces::new(receive)));
        #[cfg(test)]
        let refused = tests::NO_THREAD.get();
        #[cfg(not(test))]
        let refused = false;
        let thread = match refused {
            true => Err(io::ErrorKind::WouldBlock.into()),
            false => thread::Builder::new().spawn_scoped(scope, work),
        };
        let Ok(thread) = thread else {
            // No more threads are allowed. Do one after the other.
            let download = Download::read(reader, max, spool)?;
            return Ok(done(download.len(), unpack(download.data.packed())));
        };
        // The reader stays on this thread: it need not be Send.
        let len = pass_on(reader, max, send);
        // The end of the pieces also ends the other thread, after a failed
        // transfer too. What it made of them is then dropped, but it counts.
        let unpacked = thread
            .join()
            .unwrap_or_else(|err| panic::resume_unwind(err));
        match len {
            Ok(len) => Ok(done(len, unpacked)),
            Err(err) => {
                add(wasted, unpacked.1);
                Err(err)
            }
        }
    })
}

// Read up to one byte over `max`, and return how much it was.
fn pass_on(reader: impl Read, max: usize, send: SyncSender<Vec<u8>>) -> io::Result<usize> {
    let mut reader = reader.take((max as u64).saturating_add(1));
    let mut send = Some(send);
    let mut len = 0;
    loop {
        let mut piece = Vec::with_capacity(COPY);
        let read = reader.by_ref().take(COPY as u64).read_to_end(&mut piece)?;
        if read == 0 {
            return Ok(len);
        }
        len += read;
        // The other side is gone once it has seen the end of the archive or an
        // error in it. Go on, so that a failed transfer is reported first.
        if send.as_ref().is_some_and(|send| send.send(piece).is_err()) {
            send = None;
        }
    }
}

/// The pieces of a download in order.
pub(in super::super) struct Pieces {
    receive: Receiver<Vec<u8>>,
    piece: Vec<u8>,
    at: usize,
}

impl Pieces {
    fn new(receive: Receiver<Vec<u8>>) -> Self {
        Self {
            receive,
            piece: Vec::new(),
            at: 0,
        }
    }
}

impl Read for Pieces {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.at == self.piece.len() {
            // Free the old piece before waiting. No piece is empty.
            self.piece = Vec::new();
            self.at = 0;
            let Ok(piece) = self.receive.recv() else {
                return Ok(0);
            };
            self.piece = piece;
        }
        let read = (&self.piece[self.at..]).read(buf)?;
        self.at += read;
        Ok(read)
    }
}

#[cfg(test)]
mod tests;
