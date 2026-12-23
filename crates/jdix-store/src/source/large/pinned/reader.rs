use super::{LargeSource, PinnedArchive, RootPolicy, TarballLimits, VerifiedSource, nar};
use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::sync::mpsc::sync_channel;
use std::thread;

const PREFIX: u64 = 1 << 20;
const BLOCK: u64 = 256 << 10;

/// Keep cache read failures distinct from untrusted or malformed data.
#[derive(Debug, thiserror::Error)]
pub enum ReadNarError {
    /// The reader failed before the end of the archive.
    #[error(transparent)]
    Read(#[from] io::Error),
    /// The bytes failed a size, pin, format or entry check.
    /// [LimitExceeded](crate::source::LimitExceeded) tells a size or entry
    /// limit from the others.
    #[error(transparent)]
    Invalid(io::Error),
}

impl TarballLimits {
    /// Read and verify a directory NAR under the same limits as [Self::verify_nar].
    /// Read at most one extra byte to detect overflow. For large inputs a
    /// scoped worker can hash earlier blocks while the caller reads the next.
    pub fn read_nar(
        self,
        reader: impl Read,
        nar_hash: &str,
    ) -> Result<PinnedArchive, ReadNarError> {
        self.read_pinned(reader, nar_hash, RootPolicy::Directory)
    }

    /// Read cached NAR bytes for a non-executable regular file.
    pub fn read_file_nar(
        mut self,
        reader: impl Read,
        nar_hash: &str,
    ) -> Result<PinnedArchive, ReadNarError> {
        self.nar_bytes = self.nar_bytes.min(crate::source::MAX_NAR);
        self.read_pinned(reader, nar_hash, RootPolicy::File)
    }

    fn read_pinned(
        self,
        reader: impl Read,
        nar_hash: &str,
        policy: RootPolicy,
    ) -> Result<PinnedArchive, ReadNarError> {
        let max = self.nar_bytes.min(LargeSource::MAX_NAR);
        let mut reader = reader.take(max as u64);
        let mut bytes = Vec::new();
        reader.by_ref().take(PREFIX).read_to_end(&mut bytes)?;
        let mut hash = Sha256::new();
        hash.update(&bytes);
        if bytes.len() as u64 == PREFIX && reader.limit() > 0 {
            let parallel = thread::available_parallelism().is_ok_and(|n| n.get() > 1)
                && read_large(&mut reader, &mut bytes, &mut hash)?;
            if !parallel {
                let start = bytes.len();
                reader.read_to_end(&mut bytes)?;
                hash.update(&bytes[start..]);
            }
        }
        // Probe separately so a single excess byte cannot double the allocation.
        if reader.limit() == 0 && io::copy(&mut reader.into_inner().take(1), &mut io::sink())? != 0
        {
            return Err(ReadNarError::Invalid(nar::too_large(
                "exceeds the remaining byte budget",
            )));
        }
        let digest = VerifiedSource::check_pin(hash.finalize().into(), nar_hash)
            .map_err(ReadNarError::Invalid)?;
        self.checked_archive(bytes, digest, policy)
            .map_err(ReadNarError::Invalid)
    }
}

// Return false only when no worker could be started, before consuming
// any input. A read failure always aborts verification. The reader stays
// on the caller thread, so it need not be Send.
fn read_large(reader: &mut impl Read, bytes: &mut Vec<u8>, hash: &mut Sha256) -> io::Result<bool> {
    thread::scope(|scope| {
        let (send, pending) = sync_channel::<Vec<u8>>(1);
        let (recycle, spare) = sync_channel(1);
        let Ok(_worker) = thread::Builder::new().spawn_scoped(scope, move || {
            let mut buffer = Vec::new();
            for block in pending {
                // Return the previous buffer before starting the next digest.
                // The reader may already have finished or failed.
                let _ = recycle.send(buffer);
                hash.update(&block);
                buffer = block;
            }
        }) else {
            return Ok(false);
        };
        // Only two buffers circulate. Copy each block to the retained NAR
        // before handing it off, then recover the previous buffer for reuse.
        let mut block = Vec::new();
        loop {
            block.clear();
            reader.by_ref().take(BLOCK).read_to_end(&mut block)?;
            let eof = (block.len() as u64) < BLOCK;
            bytes.extend_from_slice(&block);
            send.send(block).map_err(io::Error::other)?;
            if eof {
                return Ok(true);
            }
            block = spare.recv().map_err(io::Error::other)?;
        }
    })
}

#[cfg(test)]
mod tests;
