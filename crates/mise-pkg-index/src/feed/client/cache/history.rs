//! The trusted checkpoint file commits to the feed, rollback floor and every
//! shard digest accepted in this namespace, including across snapshot changes.
//! Read and publish only under the cache lock or during private initialization.
use super::{Cache, Checkpoint, Error, Result, bounded, regular};
use crate::digest;
use std::fs::{self, File};
use std::io;

const LIMIT: usize = 16 << 20;
const STAGED: &str = "history.next";
const HISTORY: &str = "history";

pub(super) struct History {
    pub floor: Checkpoint,
    // Sorted unique SHA-256 digests. Never forget a shard on rollover.
    shards: Vec<[u8; 32]>,
}

impl History {
    pub fn new(floor: Checkpoint) -> Self {
        Self {
            floor,
            shards: Vec::new(),
        }
    }

    fn decode(bytes: &[u8], namespace: &str) -> Result<Self> {
        let (header, body) = bytes.split_at(
            bytes
                .iter()
                .position(|&b| b == b'\n')
                .ok_or(Error::Checkpoint)?,
        );
        let floor = std::str::from_utf8(header)
            .ok()
            .and_then(|s| s.strip_prefix(namespace))
            .and_then(|s| s.strip_prefix(':'))
            .ok_or(Error::Checkpoint)?
            .parse()?;
        let (shards, remainder) = body[1..].as_chunks::<32>();
        if !remainder.is_empty() || !shards.is_sorted_by(|a, b| a < b) {
            return Err(Error::Checkpoint.into());
        }
        Ok(Self {
            floor,
            shards: shards.to_vec(),
        })
    }

    pub fn contains(&self, hash: &[u8; 32]) -> bool {
        self.shards.binary_search(hash).is_ok()
    }

    pub fn record(&mut self, hash: [u8; 32]) -> bool {
        match self.shards.binary_search(&hash) {
            Ok(_) => false,
            Err(slot) => {
                self.shards.insert(slot, hash);
                true
            }
        }
    }
}

impl Cache {
    fn namespace(&self) -> Result<&str> {
        self.0
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| Error::Checkpoint.into())
    }

    pub(super) fn history(&self) -> Result<History> {
        let checkpoint = self.0.join("checkpoint");
        regular(&checkpoint)?;
        let expected = bounded(File::open(checkpoint)?, 64)?;
        let staged = self.0.join(STAGED);
        match regular(&staged) {
            Ok(()) => {
                let bytes = bounded(File::open(&staged)?, LIMIT)?;
                if digest(&bytes).as_bytes() == expected {
                    // Interrupted after publishing the new root. Confirm it
                    // is durable before replacing the previous history.
                    let history = History::decode(&bytes, self.namespace()?)?;
                    self.finish()?;
                    return Ok(history);
                }
                // An unpublished candidate cannot authorize a lookup.
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let path = self.0.join(HISTORY);
        regular(&path)?;
        let bytes = bounded(File::open(path)?, LIMIT)?;
        if digest(&bytes).as_bytes() != expected {
            return Err(Error::Checkpoint.into());
        }
        History::decode(&bytes, self.namespace()?)
    }

    pub(super) fn save(&self, history: &History) -> Result<()> {
        let mut bytes = format!("{}:{}\n", self.namespace()?, history.floor).into_bytes();
        bytes.extend_from_slice(history.shards.as_flattened());
        if bytes.len() > LIMIT {
            return Err(
                io::Error::new(io::ErrorKind::InvalidData, "feed history too large").into(),
            );
        }
        self.replace(&self.0.join(STAGED), &bytes)?;
        // Sync the staged history and all authenticated objects first.
        self.sync()?;
        self.replace(&self.0.join("checkpoint"), digest(&bytes).as_bytes())?;
        self.finish()
    }

    fn finish(&self) -> Result<()> {
        self.sync()?;
        fs::rename(self.0.join(STAGED), self.0.join(HISTORY))?;
        self.sync()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_requires_the_same_feed_and_canonical_digests() {
        let namespace = "1".repeat(64);
        let header = format!("{namespace}:7:{}\n", "2".repeat(64));
        let mut bytes = header.into_bytes();
        bytes.extend([3; 32]);
        assert!(History::decode(&bytes, &"4".repeat(64)).is_err());
        for digest in [[2; 32], [3; 32], [4; 32]] {
            let mut candidate = bytes.clone();
            candidate.extend(digest);
            assert_eq!(
                History::decode(&candidate, &namespace).is_ok(),
                digest[0] == 4
            );
        }
        bytes.pop();
        assert!(History::decode(&bytes, &namespace).is_err());
    }
}
