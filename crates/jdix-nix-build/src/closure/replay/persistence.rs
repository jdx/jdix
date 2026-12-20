//! Bounded serialization and authentication of local build receipts.
use super::{BuildError, Invalid, LIMIT, LocalBuildReceipt, Record, Unsupported, VERSION};
use crate::derivation::store::private_dir;
use rustix::fs::{Mode, OFlags, open};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

/// Only the version, read before the rest of a receipt.
#[derive(Deserialize)]
struct Version {
    version: u32,
}

impl LocalBuildReceipt {
    /// Atomically publish a new, private receipt of at most 16 MiB without
    /// replacing any existing file. Supply a canonical, caller-controlled
    /// parent outside the project, build directories and store. Persist the
    /// returned SHA-256 separately in trusted host state. A crash can leave
    /// an unpinned file, which is never evidence of a successful build.
    pub fn publish(&self, path: &Path) -> Result<[u8; 32], BuildError> {
        let parent = directory(path)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        let pin = self.0.write_to(io::BufWriter::new(file.as_file_mut()))?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path).map_err(|e| e.error)?;
        File::open(parent)?.sync_all()?;
        Ok(pin)
    }

    /// Authenticate the bounded file before decoding. The expected SHA-256
    /// must come from [Self::publish] via independent trusted storage. Never
    /// derive it from the receipt, its directory or project-controlled data.
    pub fn open(path: &Path, pin: [u8; 32]) -> Result<Self, BuildError> {
        directory(path)?;
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let file = File::from(open(path, flags, Mode::empty()).map_err(io::Error::from)?);
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > LIMIT as u64 {
            return Err(Invalid("expected a bounded local build receipt".into()));
        }
        let mut bytes = Vec::new();
        file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > LIMIT || Sha256::digest(&bytes)[..] != pin {
            return Err(Invalid("local build receipt digest mismatch".into()));
        }
        let Version { version } = serde_json::from_slice(&bytes)?;
        if version != VERSION {
            return Err(Unsupported(format!(
                "unknown local build receipt version {version}"
            )));
        }
        Ok(Self(serde_json::from_slice(&bytes)?))
    }
}

fn directory(path: &Path) -> Result<&Path, BuildError> {
    let parent = path
        .parent()
        .ok_or_else(|| Invalid("missing receipt directory".into()))?;
    private_dir(parent)?;
    Ok(parent)
}

impl Record {
    pub(super) fn write_to(&self, file: impl Write) -> Result<[u8; 32], BuildError> {
        let mut writer = Writer {
            file,
            remaining: LIMIT,
            hash: Sha256::new(),
        };
        if let Err(e) = serde_json::to_writer(&mut writer, self) {
            if e.io_error_kind() == Some(io::ErrorKind::FileTooLarge) {
                return Err(Invalid("local receipt too large".into()));
            }
            return Err(e.into());
        }
        writer.flush()?;
        Ok(writer.hash.finalize().into())
    }
}

struct Writer<W> {
    file: W,
    remaining: usize,
    hash: Sha256,
}

impl<W: Write> Write for Writer<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or(io::ErrorKind::FileTooLarge)?;
        self.file.write_all(bytes)?;
        self.hash.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Inputs, Target};
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::Barrier;

    fn receipt(snapshot: String) -> LocalBuildReceipt {
        LocalBuildReceipt(Record {
            version: VERSION,
            inputs: Inputs {
                snapshot,
                git: None,
                attribute: String::new(),
                drv: String::new(),
                target: Target::Package("out".into()),
                store_path: String::new(),
                go_vendors: Vec::new(),
                narinfos: BTreeMap::new(),
            },
            built: Vec::new(),
            fetched: Vec::new(),
        })
    }

    #[test]
    fn concurrent_publication_has_one_complete_winner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("receipt");
        let barrier = Barrier::new(4);
        let winners = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..4)
                .map(|i| {
                    let (path, start) = (&path, &barrier);
                    scope.spawn(move || {
                        let receipt = receipt(i.to_string());
                        start.wait();
                        receipt.publish(path).ok().map(|pin| (i, pin))
                    })
                })
                .collect();
            threads
                .into_iter()
                .filter_map(|t| t.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(winners.len(), 1);
        let (winner, pin) = winners[0];
        let loaded = LocalBuildReceipt::open(&path, pin).unwrap();
        assert_eq!(loaded.0.inputs.snapshot, winner.to_string());
        let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(json["version"], VERSION);
        assert_eq!(json["fetched"], serde_json::json!([]));
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        assert!(LocalBuildReceipt::open(&path, [0; 32]).is_err());
        let link = path.with_extension("link");
        symlink(&path, &link).unwrap();
        assert!(LocalBuildReceipt::open(&link, pin).is_err());
        assert!(loaded.publish(&link).is_err());
        fs::write(&path, b"{").unwrap();
        assert!(LocalBuildReceipt::open(&path, pin).is_err());
        assert!(loaded.publish(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{");
        // A receipt of another version is unknown, not malformed, even
        // though its records lack fields this version requires.
        for old_version in [1u32, 8] {
            let old =
                format!(r#"{{"version":{old_version},"inputs":{{}},"built":[{{"drv":"x"}}]}}"#);
            fs::write(&path, old.as_bytes()).unwrap();
            let pin = Sha256::digest(old.as_bytes()).into();
            assert!(matches!(
                LocalBuildReceipt::open(&path, pin),
                Err(BuildError::Unsupported(m)) if m.contains(&format!("version {old_version}"))
            ));
        }
    }

    #[test]
    fn missing_download_list_or_go_vendors_is_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("receipt");
        let mut json = serde_json::to_value(receipt(String::new()).0).unwrap();
        json.as_object_mut().unwrap().remove("fetched");
        let bytes = serde_json::to_vec(&json).unwrap();
        fs::write(&path, &bytes).unwrap();
        let pin = Sha256::digest(&bytes).into();
        assert!(matches!(
            LocalBuildReceipt::open(&path, pin),
            Err(BuildError::Json(_))
        ));

        let mut json = serde_json::to_value(receipt(String::new()).0).unwrap();
        json["inputs"].as_object_mut().unwrap().remove("go_vendors");
        let bytes = serde_json::to_vec(&json).unwrap();
        fs::write(&path, &bytes).unwrap();
        let pin = Sha256::digest(&bytes).into();
        assert!(matches!(
            LocalBuildReceipt::open(&path, pin),
            Err(BuildError::Json(_))
        ));
    }

    #[test]
    fn oversized_publication_stops_before_commit_and_reads_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("receipt");
        // Overflow during serialization, after the temporary file has been written.
        let oversized = receipt("x".repeat(LIMIT - 1));
        assert!(oversized.publish(&path).is_err());
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
        File::create(&path)
            .unwrap()
            .set_len(LIMIT as u64 + 1)
            .unwrap();
        assert!(matches!(LocalBuildReceipt::open(&path, [0;32]),
            Err(Invalid(reason)) if reason.contains("bounded")));
    }
}
