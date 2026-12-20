//! A content-addressed, two-level directory keyed by tool name.
//!
//! The root lists exactly [BUCKETS] bucket digests. A tool belongs to the
//! bucket numbered by the first byte of the SHA-256 of its UTF-8 name. Each
//! bucket is a sorted JSON array of the entries for its tools, so a lookup
//! reads the root, one bucket and the object the entry names. A bucket whose
//! entries are unchanged keeps its digest across publications.
//!
//! Only an authenticated root digest makes a tree trustworthy. Every object
//! is bounded and digest-checked before it is parsed. A bucket that holds an
//! entry for another bucket's tool is invalid, so a tool missing from its own
//! verified bucket is absent from the tree.

use crate::{Error, digest, valid_digest};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Number of buckets in every root.
pub const BUCKETS: usize = 256;
/// Size limit for a root document in bytes. A canonical root is about 17 KiB.
pub const ROOT_LIMIT: usize = 32 << 10;
/// Size limit for a bucket document in bytes.
pub const BUCKET_LIMIT: usize = 1 << 20;

/// The bucket that holds a tool's entries.
pub fn bucket(tool: &str) -> usize {
    usize::from(Sha256::digest(tool.as_bytes())[0])
}

/// One sorted, unique bucket entry.
pub trait Entry: Serialize + DeserializeOwned {
    /// The tool that selects this entry's bucket.
    fn tool(&self) -> &str;
    /// Strict sort order within a bucket. It must begin with the tool.
    fn key(&self) -> (&str, &str);
    /// Field validation, including the entry's object digest.
    fn valid(&self) -> bool;
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    format: String,
    buckets: Vec<String>,
}

/// A root checked against an authenticated digest.
pub struct Root {
    format: String,
    buckets: Vec<String>,
}

impl Root {
    /// Check the size and the exact bytes against `sha256` before parsing.
    /// The root must be canonical and declare `format`.
    pub fn open(bytes: &[u8], sha256: &str, format: &str) -> Result<Self, Error> {
        if bytes.len() > ROOT_LIMIT {
            return Err(Error::TooLarge);
        }
        if digest(bytes) != sha256 {
            return Err(Error::Digest);
        }
        let doc: Document = serde_json::from_slice(bytes).map_err(|_| Error::Root)?;
        if doc.format != format
            || doc.buckets.len() != BUCKETS
            || !doc.buckets.iter().all(|hash| valid_digest(hash))
            || serde_json::to_vec(&doc)? != bytes
        {
            return Err(Error::Root);
        }
        Ok(Self {
            format: doc.format,
            buckets: doc.buckets,
        })
    }

    pub fn format(&self) -> &str {
        &self.format
    }

    /// Bucket digests in bucket order. Equal buckets share a digest.
    pub fn buckets(&self) -> &[String] {
        &self.buckets
    }

    /// The digest of the bucket that holds `tool`.
    pub fn bucket_sha256(&self, tool: &str) -> &str {
        &self.buckets[bucket(tool)]
    }

    /// Check bucket `index` against this root before parsing its entries.
    /// Every entry must be valid, belong to this bucket and sort strictly
    /// after the previous one.
    pub fn open_bucket<E: Entry>(&self, index: usize, bytes: &[u8]) -> Result<Vec<E>, Error> {
        let expected = self.buckets.get(index).ok_or(Error::Bucket)?;
        if bytes.len() > BUCKET_LIMIT {
            return Err(Error::TooLarge);
        }
        if &digest(bytes) != expected {
            return Err(Error::Digest);
        }
        let entries: Vec<E> = serde_json::from_slice(bytes).map_err(|_| Error::Bucket)?;
        if entries
            .iter()
            .any(|entry| !entry.valid() || bucket(entry.tool()) != index)
            || entries
                .windows(2)
                .any(|pair| pair[0].key() >= pair[1].key())
        {
            return Err(Error::Bucket);
        }
        Ok(entries)
    }
}

/// Encoded root and bucket documents. Bucket keys are full SHA-256 digests.
#[derive(Debug, Eq, PartialEq)]
pub struct Tree {
    pub root: Vec<u8>,
    pub buckets: BTreeMap<String, Vec<u8>>,
}

/// Encode byte-identical documents for any permutation of the same entries.
/// Fails on an invalid or duplicate entry and on an oversized bucket.
pub fn encode<E: Entry>(format: &str, entries: Vec<E>) -> Result<Tree, Error> {
    let mut groups: Vec<Vec<E>> = (0..BUCKETS).map(|_| Vec::new()).collect();
    for entry in entries {
        if !entry.valid() {
            return Err(Error::Bucket);
        }
        groups[bucket(entry.tool())].push(entry);
    }
    let mut buckets = BTreeMap::new();
    let mut hashes = Vec::with_capacity(BUCKETS);
    for mut group in groups {
        group.sort_unstable_by(|a, b| a.key().cmp(&b.key()));
        if group.windows(2).any(|pair| pair[0].key() == pair[1].key()) {
            return Err(Error::Bucket);
        }
        let bytes = serde_json::to_vec(&group)?;
        if bytes.len() > BUCKET_LIMIT {
            return Err(Error::TooLarge);
        }
        let hash = digest(&bytes);
        hashes.push(hash.clone());
        buckets.insert(hash, bytes);
    }
    let root = serde_json::to_vec(&Document {
        format: format.into(),
        buckets: hashes,
    })?;
    if root.len() > ROOT_LIMIT {
        return Err(Error::TooLarge);
    }
    Ok(Tree { root, buckets })
}
