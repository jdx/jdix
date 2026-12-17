//! Immutable Nix package resolutions. See the crate README for the wire format.
//! Only verified manifests can open shards. Providers can supply a version order
//! or follow the publisher's preferred installer record.

pub mod feed;

use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::BTreeMap;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid index manifest signature or public key")]
    Signature,
    #[error("invalid index JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid or unsupported index manifest")]
    Manifest,
    #[error("shard absent from manifest")]
    Missing,
    #[error("shard SHA-256 mismatch")]
    Digest,
    #[error("index has no authenticated installer metadata")]
    MissingInstallMetadata,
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

/// Unsigned generation result. Sign the exact manifest bytes outside this crate.
#[derive(Debug, Eq, PartialEq)]
pub struct Bundle {
    pub manifest: Vec<u8>,
    /// Full lowercase SHA-256 hex digest to shard bytes.
    pub shards: BTreeMap<String, Vec<u8>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document<'a> {
    format: String,
    #[serde(borrow)]
    shards: Vec<Entry<'a>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry<'a> {
    #[serde(borrow)]
    tool: Cow<'a, str>,
    #[serde(borrow)]
    system: Cow<'a, str>,
    #[serde(borrow)]
    sha256: Cow<'a, str>,
}

impl Entry<'_> {
    fn key(&self) -> (&str, &str) {
        (&self.tool, &self.system)
    }
}

const FORMAT: &str = "mise-pkg-index-v1";
const INSTALL_FORMAT: &str = "mise-pkg-index-v2";

/// Installer pins from the catalog publisher. Only use records obtained through
/// a signature-verified manifest and its digest-checked shard.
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
}

#[derive(Serialize)]
#[serde(untagged)]
enum Row {
    Path(Resolution),
    Install(InstallRow),
}

#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum InstallRow {
    Preferred { preferred: InstallRecord },
    Plain(InstallRecord),
}

impl InstallRow {
    fn record(&self) -> &InstallRecord {
        match self {
            Self::Preferred { preferred } => preferred,
            Self::Plain(record) => record,
        }
    }
}

impl Row {
    fn resolution(&self) -> &Resolution {
        match self {
            Self::Path(row) => row,
            Self::Install(row) => &row.record().resolution,
        }
    }

    fn signed_preference(&self) -> Option<&InstallRecord> {
        match self {
            Self::Install(InstallRow::Preferred { preferred }) => Some(preferred),
            _ => None,
        }
    }

    fn valid(&self) -> bool {
        self.resolution().valid()
            && match self {
                Self::Path(_) => true,
                Self::Install(row) => {
                    let record = row.record();
                    valid_digest(&record.narinfo_sha256)
                        && (2..=record.resolution.store_path.len() - 2)
                            .contains(&record.max_prefix_bytes)
                }
            }
    }
}

fn valid_digest(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Generate byte-identical JSON for any permutation of the same unique rows.
pub fn generate(rows: Vec<Resolution>) -> Result<Bundle, Error> {
    encode(FORMAT, rows.into_iter().map(Row::Path))
}

/// Generate installer shards from publisher-verified closure metadata.
pub fn generate_install(rows: Vec<InstallRecord>) -> Result<Bundle, Error> {
    generate_install_with_preference(rows, |_| false)
}

/// Generate installer shards with at most one marked record per tool and
/// system. The publisher supplies the preference for each record.
pub fn generate_install_with_preference(
    rows: Vec<InstallRecord>,
    mut preferred: impl FnMut(&InstallRecord) -> bool,
) -> Result<Bundle, Error> {
    encode(
        INSTALL_FORMAT,
        rows.into_iter().map(|record| {
            Row::Install(if preferred(&record) {
                InstallRow::Preferred { preferred: record }
            } else {
                InstallRow::Plain(record)
            })
        }),
    )
}

fn encode(format: &str, rows: impl Iterator<Item = Row>) -> Result<Bundle, Error> {
    let mut groups = BTreeMap::new();
    for row in rows {
        let identity = row.resolution();
        groups
            .entry((identity.tool.clone(), identity.system.clone()))
            .or_insert_with(Vec::new)
            .push(row);
    }
    let mut doc = Document {
        format: format.into(),
        shards: Vec::new(),
    };
    let mut shards = BTreeMap::new();
    for ((tool, system), mut rows) in groups {
        rows.sort_unstable_by(|a, b| a.resolution().key().cmp(&b.resolution().key()));
        validate(&tool, &system, &rows)?;
        let bytes = serde_json::to_vec(&rows)?;
        let sha256 = digest(&bytes);
        shards.insert(sha256.clone(), bytes);
        doc.shards.push(Entry {
            tool: tool.into(),
            system: system.into(),
            sha256: sha256.into(),
        });
    }
    Ok(Bundle {
        manifest: serde_json::to_vec(&doc)?,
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
        || rows
            .iter()
            .any(|r| r.resolution().tool != tool || r.resolution().system != system || !r.valid())
        || rows.windows(2).any(|pair| {
            let (a, b) = (pair[0].resolution(), pair[1].resolution());
            a.key() >= b.key() || (a.attr == b.attr && a.version == b.version && a.flake != b.flake)
        })
    {
        return Err(Error::InvalidShard {
            tool: tool.into(),
            system: system.into(),
        });
    }
    Ok(())
}

/// Signature-verified directory of immutable shards.
pub struct Manifest(Document<'static>);

impl Manifest {
    /// Authenticate before parsing. The trust anchor must come from outside the index.
    pub fn verify(
        bytes: &[u8],
        signature: &[u8; 64],
        trusted_key: &[u8; 32],
    ) -> Result<Self, Error> {
        Ok(Document::verify(bytes, signature, trusted_key)?.into_owned())
    }

    pub fn digest(&self, tool: &str, system: &str) -> Option<&str> {
        self.0.digest(tool, system)
    }

    /// Check the exact bytes against this entry before decoding any resolutions.
    pub fn open(&self, tool: &str, system: &str, bytes: &[u8]) -> Result<Shard, Error> {
        self.0.open(tool, system, bytes)
    }
}

impl<'a> Document<'a> {
    // The feed client needs the directory for one lookup only. Borrow plain
    // JSON strings and let serde allocate only when unescaping is necessary.
    fn verify(
        bytes: &'a [u8],
        signature: &[u8; 64],
        trusted_key: &[u8; 32],
    ) -> Result<Self, Error> {
        VerifyingKey::from_bytes(trusted_key)
            .and_then(|key| key.verify_strict(bytes, &Signature::from_bytes(signature)))
            .map_err(|_| Error::Signature)?;
        let doc: Document = serde_json::from_slice(bytes)?;
        if !matches!(doc.format.as_str(), FORMAT | INSTALL_FORMAT)
            || doc
                .shards
                .windows(2)
                .any(|pair| pair[0].key() >= pair[1].key())
            || doc.shards.iter().any(|entry| {
                !valid_name(&entry.tool)
                    || !valid_name(&entry.system)
                    || !valid_digest(&entry.sha256)
            })
        {
            return Err(Error::Manifest);
        }
        Ok(doc)
    }

    fn into_owned(self) -> Manifest {
        Manifest(Document {
            format: self.format,
            shards: self
                .shards
                .into_iter()
                .map(|entry| Entry {
                    tool: Cow::Owned(entry.tool.into_owned()),
                    system: Cow::Owned(entry.system.into_owned()),
                    sha256: Cow::Owned(entry.sha256.into_owned()),
                })
                .collect(),
        })
    }

    fn digest(&self, tool: &str, system: &str) -> Option<&str> {
        let entries = &self.shards;
        let index = entries
            .binary_search_by(|e| e.key().cmp(&(tool, system)))
            .ok()?;
        Some(&entries[index].sha256)
    }

    fn open(&self, tool: &str, system: &str, bytes: &[u8]) -> Result<Shard, Error> {
        if self.digest(tool, system).ok_or(Error::Missing)? != digest(bytes) {
            return Err(Error::Digest);
        }
        let rows: Vec<Row> = if self.format == INSTALL_FORMAT {
            serde_json::from_slice::<Vec<InstallRow>>(bytes)?
                .into_iter()
                .map(Row::Install)
                .collect()
        } else {
            serde_json::from_slice::<Vec<Resolution>>(bytes)?
                .into_iter()
                .map(Row::Path)
                .collect()
        };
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
        self.row(attr, version, output).map(Row::resolution)
    }

    fn row(&self, attr: &str, version: &str, output: &str) -> Option<&Row> {
        let index = self
            .0
            .binary_search_by(|r| r.resolution().key().cmp(&(attr, version, output)))
            .ok()?;
        Some(&self.0[index])
    }

    /// Select the first matching root in provider order. A path-only v1 shard
    /// cannot safely supply installer inputs, even when no versions match.
    pub fn select_install<'a>(
        &self,
        attr: &str,
        versions: impl IntoIterator<Item = &'a str>,
        output: &str,
    ) -> Result<Option<&InstallRecord>, Error> {
        if matches!(self.0.first(), Some(Row::Path(_))) {
            return Err(Error::MissingInstallMetadata);
        }
        Ok(versions
            .into_iter()
            .find_map(|version| match self.row(attr, version, output) {
                Some(Row::Install(row)) => Some(row.record()),
                _ => None,
            }))
    }

    /// Return the publisher's preferred installer record or the sole record.
    /// A multi-record shard without a preference returns None.
    pub fn preferred_install(&self) -> Result<Option<&InstallRecord>, Error> {
        match self.0.as_slice() {
            [Row::Install(row)] => Ok(Some(row.record())),
            [Row::Path(_), ..] => Err(Error::MissingInstallMetadata),
            rows => Ok(rows.iter().find_map(Row::signed_preference)),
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

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn directory_borrows_plain_strings_and_checks_even_unrequested_escaped_keys() {
        let key = SigningKey::from_bytes(&[42; 32]);
        let public = key.verifying_key().to_bytes();
        let hash = "ab".repeat(32);
        let bytes = format!(
            r#"{{"format":"mise-pkg-index-v2","shards":[
            {{"tool":"demo","system":"linux","sha256":"{hash}"}},
            {{"tool":"oth\u0065r","system":"linux","sha256":"{hash}"}}
        ]}}"#
        );
        let signature = key.sign(bytes.as_bytes()).to_bytes();
        let doc = Document::verify(bytes.as_bytes(), &signature, &public).unwrap();
        let first = &doc.shards[0];
        assert!(matches!(first.tool, Cow::Borrowed(_)));
        assert!(matches!(first.system, Cow::Borrowed(_)));
        assert!(matches!(first.sha256, Cow::Borrowed(_)));
        assert_eq!(doc.digest("other", "linux"), Some(hash.as_str()));
        assert_eq!(
            doc.into_owned().digest("other", "linux"),
            Some(hash.as_str())
        );

        let duplicate = bytes.replace(r"oth\u0065r", r"d\u0065mo");
        let signature = key.sign(duplicate.as_bytes()).to_bytes();
        assert!(matches!(
            Document::verify(duplicate.as_bytes(), &signature, &public),
            Err(Error::Manifest)
        ));
    }
}
