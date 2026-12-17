//! Signed snapshot freshness and rollback checks shared by publishers and clients.
//! The caller supplies the trusted key, clock and durable per-feed checkpoint.
//! Bound downloads before buffering them. A channel pointer is untrusted.

// The on-disk client requires directory sync after atomic replacement.
// The in-memory verifier remains available to hosts with other state stores.
#[cfg(unix)]
mod client;
#[cfg(unix)]
pub use client::{Client, ClientError};

use super::{Manifest, digest, valid_digest};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

const FORMAT: &str = "mise-pkg-snapshot-v1";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid checkpoint or channel pointer")]
    Checkpoint,
    #[error("invalid snapshot signature or public key")]
    Signature,
    #[error("invalid snapshot")]
    Snapshot,
    #[error("snapshot outside validity window")]
    Expired,
    #[error("catalog rollback or conflicting snapshot")]
    Rollback,
    #[error("snapshot does not cover this manifest")]
    Manifest,
    #[error(transparent)]
    Index(#[from] super::Error),
}

/// A sequence and the SHA-256 of the exact snapshot bytes. Parsing this value
/// does not authenticate it. Only persist a checkpoint after verification.
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct Checkpoint {
    sequence: u64,
    snapshot_sha256: String,
}

impl Checkpoint {
    fn new(sequence: u64, snapshot_sha256: String) -> Result<Self, Error> {
        if sequence == 0 || !valid_digest(&snapshot_sha256) {
            return Err(Error::Checkpoint);
        }
        Ok(Self {
            sequence,
            snapshot_sha256,
        })
    }

    /// Decode a bounded stable.json locator, rejecting unsafe path components.
    pub fn from_pointer(bytes: &[u8]) -> Result<Self, Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Pointer {
            sequence: u64,
            snapshot_sha256: String,
        }
        if bytes.len() > 256 {
            return Err(Error::Checkpoint);
        }
        let p: Pointer = serde_json::from_slice(bytes).map_err(|_| Error::Checkpoint)?;
        Self::new(p.sequence, p.snapshot_sha256)
    }

    fn check_floor(&self, old: &Self) -> Result<(), Error> {
        if self.sequence < old.sequence || (self.sequence == old.sequence && self != old) {
            return Err(Error::Rollback);
        }
        Ok(())
    }

    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    pub fn snapshot_sha256(&self) -> &str {
        &self.snapshot_sha256
    }

    /// Verify the signed snapshot at this locator against independent state.
    /// Pass None only for an explicit bootstrap with no prior checkpoint.
    pub fn verify_snapshot(
        &self,
        bytes: &[u8],
        signature: &[u8; 64],
        key: &[u8; 32],
        now: u64,
        previous: Option<&Self>,
    ) -> Result<Snapshot, Error> {
        let snapshot = Snapshot::verify(bytes, signature, key, now, previous)?;
        if snapshot.checkpoint() != self {
            return Err(Error::Checkpoint);
        }
        Ok(snapshot)
    }
}

impl fmt::Display for Checkpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.sequence, self.snapshot_sha256)
    }
}

impl FromStr for Checkpoint {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Error> {
        let (number, hash) = text.split_once(':').ok_or(Error::Checkpoint)?;
        let sequence = number.parse::<u64>().map_err(|_| Error::Checkpoint)?;
        if number != sequence.to_string() {
            return Err(Error::Checkpoint);
        }
        Self::new(sequence, hash.to_owned())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    format: String,
    sequence: u64,
    issued: u64,
    expires: u64,
    manifest_sha256: String,
}

impl Document {
    fn check_time(&self, now: u64) -> Result<(), Error> {
        if !(self.issued..self.expires).contains(&now) {
            return Err(Error::Expired);
        }
        Ok(())
    }
}

/// Encode the deterministic bytes for the publisher to sign.
pub fn encode_snapshot(
    sequence: u64,
    issued: u64,
    expires: u64,
    manifest: &[u8],
) -> Result<Vec<u8>, Error> {
    if sequence == 0 || issued >= expires {
        return Err(Error::Snapshot);
    }
    serde_json::to_vec(&Document {
        format: FORMAT.into(),
        sequence,
        issued,
        expires,
        manifest_sha256: digest(manifest),
    })
    .map_err(|_| Error::Snapshot)
}

/// A snapshot authenticated at the supplied time. Reverify cached bytes on
/// each refresh. Never advance durable state on snapshot verification alone.
pub struct Snapshot {
    key: [u8; 32],
    checkpoint: Checkpoint,
    doc: Document,
}

impl Snapshot {
    /// Verify a standalone signed snapshot, for example a local stage. For a
    /// remote channel use [Checkpoint::verify_snapshot] to bind its locator.
    pub fn verify(
        bytes: &[u8],
        signature: &[u8; 64],
        key: &[u8; 32],
        now: u64,
        previous: Option<&Checkpoint>,
    ) -> Result<Self, Error> {
        if bytes.len() > 4096 {
            return Err(Error::Snapshot);
        }
        VerifyingKey::from_bytes(key)
            .and_then(|key| key.verify_strict(bytes, &Signature::from_bytes(signature)))
            .map_err(|_| Error::Signature)?;
        let doc: Document = serde_json::from_slice(bytes).map_err(|_| Error::Snapshot)?;
        if doc.format != FORMAT || !valid_digest(&doc.manifest_sha256) {
            return Err(Error::Snapshot);
        }
        doc.check_time(now)?;
        let checkpoint = Checkpoint::new(doc.sequence, digest(bytes))?;
        if let Some(old) = previous {
            checkpoint.check_floor(old)?;
        }
        Ok(Self {
            key: *key,
            checkpoint,
            doc,
        })
    }

    pub fn checkpoint(&self) -> &Checkpoint {
        &self.checkpoint
    }

    pub fn expires(&self) -> u64 {
        self.doc.expires
    }

    pub fn manifest_sha256(&self) -> &str {
        &self.doc.manifest_sha256
    }

    /// Authenticate the exact manifest with the same pinned snapshot key.
    pub fn open_manifest(&self, bytes: &[u8], signature: &[u8; 64]) -> Result<Manifest, Error> {
        Ok(self.verify_manifest(bytes, signature)?.into_owned())
    }

    fn verify_manifest<'a>(
        &self,
        bytes: &'a [u8],
        signature: &[u8; 64],
    ) -> Result<super::Document<'a>, Error> {
        if bytes.len() > 16 << 20 || digest(bytes) != self.doc.manifest_sha256 {
            return Err(Error::Manifest);
        }
        Ok(super::Document::verify(bytes, signature, &self.key)?)
    }
}
