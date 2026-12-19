//! Immutable Nix package resolutions. See the crate README for the wire format.
//! Only a root opened against an authenticated digest can open buckets, and
//! only a verified bucket can open shards. Providers can supply a version
//! order or follow the publisher's preferred installer record.

pub mod feed;
pub mod tree;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid index JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid or unsupported index root")]
    Root,
    #[error("invalid index bucket or entry outside its bucket")]
    Bucket,
    #[error("index object exceeds its size limit")]
    TooLarge,
    #[error("shard absent from index")]
    Missing,
    #[error("index object SHA-256 mismatch")]
    Digest,
    #[error("invalid or ambiguous resolution in shard for {tool} on {system}")]
    InvalidShard { tool: String, system: String },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum Flake {
    Github {
        owner: String,
        repo: String,
        rev: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resolution {
    pub tool: String,
    pub version: String,
    pub system: String,
    pub flake: Flake,
    pub attr: String,
    pub output: String,
    pub store_path: String,
}

fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains(['/', '\\'])
        && !name.contains(char::is_control)
}

fn github_component(name: &str) -> bool {
    valid_name(name)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

impl Resolution {
    fn key(&self) -> (&str, &str, &str) {
        (&self.attr, &self.version, &self.output)
    }

    fn valid(&self) -> bool {
        let Flake::Github { owner, repo, rev } = &self.flake;
        let Some((hash, name)) = self
            .store_path
            .strip_prefix("/nix/store/")
            .and_then(|s| s.split_once('-'))
        else {
            return false;
        };
        [&self.tool, &self.system, &self.attr, &self.output]
            .into_iter()
            .all(|s| valid_name(s))
            && !self.version.is_empty()
            && !self.version.contains(char::is_control)
            && github_component(owner)
            && github_component(repo)
            && rev.len() == 40
            && rev.bytes().all(|b| b.is_ascii_hexdigit())
            && hash.len() == 32
            && hash
                .bytes()
                .all(|b| b"0123456789abcdfghijklmnpqrsvwxyz".contains(&b))
            && !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
    }
}

/// Unsigned generation result. Sign a snapshot over the root outside this crate.
#[derive(Debug, Eq, PartialEq)]
pub struct Bundle {
    /// The root document. Its digest is the only value a snapshot signs.
    pub root: Vec<u8>,
    /// Full lowercase SHA-256 hex digest to bucket bytes.
    pub buckets: BTreeMap<String, Vec<u8>>,
    /// Full lowercase SHA-256 hex digest to shard bytes.
    pub shards: BTreeMap<String, Vec<u8>>,
}

impl Bundle {
    pub fn root_sha256(&self) -> String {
        digest(&self.root)
    }

    /// Open a shard through this bundle's own digest chain. This checks
    /// local consistency only. It authenticates nothing.
    pub fn shard(&self, tool: &str, system: &str) -> Result<Shard, Error> {
        let index = Index::open(&self.root, &self.root_sha256())?;
        let bucket = index.bucket_sha256(tool);
        let bucket = index.open_bucket(tool, self.buckets.get(bucket).ok_or(Error::Bucket)?)?;
        let hash = bucket.digest(tool, system)?.ok_or(Error::Missing)?;
        bucket.open(tool, system, self.shards.get(hash).ok_or(Error::Missing)?)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    tool: String,
    system: String,
    sha256: String,
}

impl tree::Entry for Entry {
    fn tool(&self) -> &str {
        &self.tool
    }

    fn key(&self) -> (&str, &str) {
        (&self.tool, &self.system)
    }

    fn valid(&self) -> bool {
        valid_name(&self.tool) && valid_name(&self.system) && valid_digest(&self.sha256)
    }
}

const FORMAT: &str = "mise-pkg-index-v3";
/// Size limit for one shard in bytes.
pub const SHARD_LIMIT: usize = 4 << 20;

/// Installer pins from the catalog publisher. Only use records obtained through
/// a digest-checked shard below an authenticated root.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallRecord {
    pub resolution: Resolution,
    /// Lowercase SHA-256 hex of the complete, unmodified root narinfo file.
    pub narinfo_sha256: String,
    /// Absolute relocation prefix budget in bytes across the whole closure.
    pub max_prefix_bytes: usize,
}

impl InstallRecord {
    /// Check the exact response that will be passed on to the store client.
    pub fn matches_narinfo(&self, bytes: &[u8]) -> bool {
        digest(bytes) == self.narinfo_sha256
    }

    fn valid(&self) -> bool {
        self.resolution.valid()
            && valid_digest(&self.narinfo_sha256)
            && (2..=self.resolution.store_path.len() - 2).contains(&self.max_prefix_bytes)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Row {
    Preferred { preferred: InstallRecord },
    Plain(InstallRecord),
}

impl Row {
    fn record(&self) -> &InstallRecord {
        match self {
            Self::Preferred { preferred } => preferred,
            Self::Plain(record) => record,
        }
    }

    fn resolution(&self) -> &Resolution {
        &self.record().resolution
    }

    fn signed_preference(&self) -> Option<&InstallRecord> {
        match self {
            Self::Preferred { preferred } => Some(preferred),
            Self::Plain(_) => None,
        }
    }
}

fn valid_digest(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Check approved resolutions with the publisher's rules without building
/// installer records: valid fields, one flake per attribute and version, and
/// no duplicate tool, system, attribute, version and output.
pub fn check_resolutions<'a>(rows: impl IntoIterator<Item = &'a Resolution>) -> Result<(), Error> {
    let mut groups = BTreeMap::<_, Vec<&Resolution>>::new();
    for row in rows {
        groups
            .entry((row.tool.as_str(), row.system.as_str()))
            .or_default()
            .push(row);
    }
    for ((tool, system), mut rows) in groups {
        rows.sort_unstable_by(|a, b| a.key().cmp(&b.key()));
        if rows.iter().any(|row| !row.valid()) || ambiguous(rows.iter().copied()) {
            return Err(Error::InvalidShard {
                tool: tool.into(),
                system: system.into(),
            });
        }
    }
    Ok(())
}

fn ambiguous<'a>(rows: impl Iterator<Item = &'a Resolution>) -> bool {
    let rows: Vec<_> = rows.collect();
    rows.windows(2).any(|pair| {
        let (a, b) = (pair[0], pair[1]);
        a.key() >= b.key() || (a.attr == b.attr && a.version == b.version && a.flake != b.flake)
    })
}

/// Generate installer shards from publisher-verified closure metadata.
pub fn generate_install(rows: Vec<InstallRecord>) -> Result<Bundle, Error> {
    generate_install_with_preference(rows, |_| false)
}

/// Generate installer shards with at most one marked record per tool and
/// system. The publisher supplies the preference for each record. The
/// result is byte-identical for any permutation of the same records.
pub fn generate_install_with_preference(
    rows: Vec<InstallRecord>,
    mut preferred: impl FnMut(&InstallRecord) -> bool,
) -> Result<Bundle, Error> {
    let mut groups = BTreeMap::new();
    for record in rows {
        let row = if preferred(&record) {
            Row::Preferred { preferred: record }
        } else {
            Row::Plain(record)
        };
        let identity = row.resolution();
        groups
            .entry((identity.tool.clone(), identity.system.clone()))
            .or_insert_with(Vec::new)
            .push(row);
    }
    let mut entries = Vec::with_capacity(groups.len());
    let mut shards = BTreeMap::new();
    for ((tool, system), mut rows) in groups {
        rows.sort_unstable_by(|a, b| a.resolution().key().cmp(&b.resolution().key()));
        validate(&tool, &system, &rows)?;
        let bytes = serde_json::to_vec(&rows)?;
        if bytes.len() > SHARD_LIMIT {
            return Err(Error::TooLarge);
        }
        let sha256 = digest(&bytes);
        shards.insert(sha256.clone(), bytes);
        entries.push(Entry {
            tool,
            system,
            sha256,
        });
    }
    let tree::Tree { root, buckets } = tree::encode(FORMAT, entries)?;
    Ok(Bundle {
        root,
        buckets,
        shards,
    })
}

fn validate(tool: &str, system: &str, rows: &[Row]) -> Result<(), Error> {
    if rows.is_empty()
        || rows
            .iter()
            .filter_map(Row::signed_preference)
            .nth(1)
            .is_some()
        || rows.iter().any(|r| {
            r.resolution().tool != tool || r.resolution().system != system || !r.record().valid()
        })
        || ambiguous(rows.iter().map(Row::resolution))
    {
        return Err(Error::InvalidShard {
            tool: tool.into(),
            system: system.into(),
        });
    }
    Ok(())
}

/// An index root checked against an authenticated digest, such as the one
/// in a verified snapshot.
pub struct Index(tree::Root);

impl Index {
    /// Check the size and exact bytes against `sha256` before parsing.
    pub fn open(bytes: &[u8], sha256: &str) -> Result<Self, Error> {
        tree::Root::open(bytes, sha256, FORMAT).map(Self)
    }

    /// The digest of the bucket that must list every shard for `tool`.
    pub fn bucket_sha256(&self, tool: &str) -> &str {
        self.0.bucket_sha256(tool)
    }

    /// Bucket digests in bucket order, for publishers that check every object.
    pub fn buckets(&self) -> &[String] {
        self.0.buckets()
    }

    /// Check the bytes of `tool`'s bucket before decoding any entries.
    pub fn open_bucket(&self, tool: &str, bytes: &[u8]) -> Result<Bucket, Error> {
        self.open_bucket_at(tree::bucket(tool), bytes)
    }

    /// Check the bytes of bucket `index` before decoding any entries.
    pub fn open_bucket_at(&self, index: usize, bytes: &[u8]) -> Result<Bucket, Error> {
        Ok(Bucket {
            index,
            entries: self.0.open_bucket(index, bytes)?,
        })
    }
}

/// A verified bucket. It lists every tool and system of its tools.
pub struct Bucket {
    index: usize,
    entries: Vec<Entry>,
}

impl Bucket {
    /// The shard digest for a tool and system. `None` proves absence. A tool
    /// that belongs to another bucket is an error, never an absence.
    pub fn digest(&self, tool: &str, system: &str) -> Result<Option<&str>, Error> {
        if tree::bucket(tool) != self.index {
            return Err(Error::Bucket);
        }
        Ok(self
            .entries
            .binary_search_by(|e| (e.tool.as_str(), e.system.as_str()).cmp(&(tool, system)))
            .ok()
            .map(|index| self.entries[index].sha256.as_str()))
    }

    /// Every listed tool, system and shard digest, in order.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &str, &str)> {
        self.entries
            .iter()
            .map(|e| (e.tool.as_str(), e.system.as_str(), e.sha256.as_str()))
    }

    /// Check the exact bytes against this entry before decoding any resolutions.
    pub fn open(&self, tool: &str, system: &str, bytes: &[u8]) -> Result<Shard, Error> {
        let expected = self.digest(tool, system)?.ok_or(Error::Missing)?;
        if bytes.len() > SHARD_LIMIT {
            return Err(Error::TooLarge);
        }
        if digest(bytes) != expected {
            return Err(Error::Digest);
        }
        let rows: Vec<Row> = serde_json::from_slice(bytes)?;
        validate(tool, system, &rows)?;
        Ok(Shard(rows))
    }
}

/// Verified resolutions for one tool and system.
pub struct Shard(Vec<Row>);

impl Shard {
    /// Enumerate distinct opaque candidates. Storage order implies no preference.
    pub fn versions<'a>(&'a self, attr: &'a str) -> impl Iterator<Item = &'a str> {
        self.0
            .chunk_by(|a, b| {
                let (a, b) = (a.resolution(), b.resolution());
                a.attr == b.attr && a.version == b.version
            })
            .filter(move |group| group[0].resolution().attr == attr)
            .map(|group| group[0].resolution().version.as_str())
    }

    pub fn lookup(&self, attr: &str, version: &str, output: &str) -> Option<&Resolution> {
        self.record(attr, version, output).map(|r| &r.resolution)
    }

    fn record(&self, attr: &str, version: &str, output: &str) -> Option<&InstallRecord> {
        let index = self
            .0
            .binary_search_by(|r| r.resolution().key().cmp(&(attr, version, output)))
            .ok()?;
        Some(self.0[index].record())
    }

    /// Select the first matching root in provider order.
    pub fn select_install<'a>(
        &self,
        attr: &str,
        versions: impl IntoIterator<Item = &'a str>,
        output: &str,
    ) -> Option<&InstallRecord> {
        versions
            .into_iter()
            .find_map(|version| self.record(attr, version, output))
    }

    /// Return the publisher's preferred installer record or the sole record.
    /// A multi-record shard without a preference returns None.
    pub fn preferred_install(&self) -> Option<&InstallRecord> {
        match self.0.as_slice() {
            [row] => Some(row.record()),
            rows => rows.iter().find_map(Row::signed_preference),
        }
    }

    /// Try concrete versions in provider order. All requested outputs must be
    /// present at one revision. Providers must expand default outputs first.
    pub fn select<'a>(
        &self,
        attr: &str,
        versions: impl IntoIterator<Item = &'a str>,
        outputs: &[&str],
    ) -> Option<Vec<&Resolution>> {
        if outputs.is_empty() {
            return None;
        }
        versions.into_iter().find_map(|version| {
            outputs
                .iter()
                .map(|output| self.lookup(attr, version, output))
                .collect()
        })
    }
}
