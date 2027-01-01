//! The trusted checkpoint commits to the feed, floor and the membership of
//! every accepted bucket and shard.
//! Saturation can suppress an offline miss, never authorize a false one.
//! Read and publish only under the cache lock or during private initialization.
use super::{Cache, Checkpoint, Error, Result, at, bounded, regular};
use crate::digest;
use std::fs::{self, File};
use std::io;

const LIMIT: usize = 16 << 20;
// Reserve space for the key ID, checkpoint with a u64 sequence and delimiters.
const MAX_SHARDS: usize = (LIMIT - 160) / 32;
// Cannot collide with a sequence of 32-byte digests.
const SATURATED: &[u8] = b"saturated";
const STAGED: &str = "history.next";
const HISTORY: &str = "history";

pub(super) struct History {
    pub floor: Checkpoint,
    shards: Membership,
}

enum Membership {
    Exact(Vec<[u8; 32]>),
    Saturated,
}

impl History {
    pub fn new(floor: Checkpoint) -> Self {
        Self {
            floor,
            shards: Membership::Exact(Vec::new()),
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
        let shards = match &body[1..] {
            SATURATED => Membership::Saturated,
            bytes => {
                let (shards, remainder) = bytes.as_chunks::<32>();
                if !remainder.is_empty() || !shards.is_sorted_by(|a, b| a < b) {
                    return Err(Error::Checkpoint.into());
                }
                Membership::Exact(shards.to_vec())
            }
        };
        Ok(Self { floor, shards })
    }

    fn encode(&self, namespace: &str, capacity: usize) -> Vec<u8> {
        let mut bytes = format!("{namespace}:{}\n", self.floor).into_bytes();
        // Saturate in the same commit that accepts the overflow shard.
        // Never evict individual digests or block a verified fill.
        bytes.extend_from_slice(match &self.shards {
            Membership::Exact(shards) if shards.len() <= capacity => shards.as_flattened(),
            _ => SATURATED,
        });
        bytes
    }

    pub fn check_unfetched(&self, hash: &[u8; 32]) -> Result<()> {
        let message = match &self.shards {
            Membership::Exact(shards) if shards.binary_search(hash).is_err() => return Ok(()),
            Membership::Exact(_) => "accepted feed object is missing",
            Membership::Saturated => "missing feed object with saturated history",
        };
        Err(io::Error::new(io::ErrorKind::InvalidData, message).into())
    }

    pub fn record(&mut self, hash: [u8; 32]) -> bool {
        let Membership::Exact(shards) = &mut self.shards else {
            return false;
        };
        let Err(slot) = shards.binary_search(&hash) else {
            return false;
        };
        shards.insert(slot, hash);
        true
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
        let bytes = history.encode(self.namespace()?, MAX_SHARDS);
        self.replace(&self.0.join(STAGED), &bytes)?;
        // Sync the staged history and all authenticated objects first.
        self.sync()?;
        self.replace(&self.0.join("checkpoint"), digest(&bytes).as_bytes())?;
        self.finish()
    }

    fn finish(&self) -> Result<()> {
        self.sync()?;
        let path = self.0.join(HISTORY);
        fs::rename(self.0.join(STAGED), &path).map_err(at(&path))?;
        self.sync()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_is_permanent_but_does_not_grow_or_forget_membership() {
        let namespace = "a".repeat(64);
        let floor = format!("1:{}", "b".repeat(64)).parse().unwrap();
        let mut history = History::new(floor);
        assert!(history.record([1; 32]));
        let mut full = History::decode(&history.encode(&namespace, 1), &namespace).unwrap();
        assert!(!full.record([1; 32]));
        assert!(full.check_unfetched(&[2; 32]).is_ok());
        assert!(full.record([2; 32]));
        let compact = full.encode(&namespace, 1);
        let mut saturated = History::decode(&compact, &namespace).unwrap();
        for digest in [[1; 32], [2; 32], [3; 32]] {
            assert!(saturated.check_unfetched(&digest).is_err());
            assert!(!saturated.record(digest));
        }
        assert_eq!(saturated.encode(&namespace, MAX_SHARDS), compact);
    }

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
