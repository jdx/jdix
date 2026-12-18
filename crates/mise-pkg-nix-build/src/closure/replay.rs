//! Offline reuse of an explicitly authorized local build.
use super::{Body, Transport, execute::Realization, private_dir};
use crate::{
    BuildCache, BuildError, ClosurePlan, ClosureReport, FetchedOutput, LocalBuild, LocalFlake,
    PublicGoProxy,
};
use BuildError::{Invalid, Unsupported};
use mise_pkg_nix_eval::verified::FlakeClosure;
use mise_pkg_store::{Client, source::DirectorySnapshot};
use rustix::fs::{Mode, OFlags, open};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

// Bound the complete wire format, including JSON escaping and local records.
const LIMIT: usize = 16 * 1024 * 1024;

mod go_vendor;
pub use go_vendor::GoVendorPackage;

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Inputs {
    snapshot: String,
    attribute: String,
    drv: String,
    target: Target,
    store_path: String,
    // None records an actual NotFound. An absent key is always an error.
    narinfos: BTreeMap<String, Option<String>>,
}

const VERSION: u32 = 6;

/// Only the version, read before the rest of a receipt.
#[derive(Deserialize)]
struct Version {
    version: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    inputs: Inputs,
    // Includes every builder output, even copies superseded by signed cache
    // objects. ClosureReport::built only lists the ones used as local outputs.
    built: Vec<LocalBuild>,
    fetched: Vec<FetchedOutput>,
}

/// A plan with the cache responses needed to verify its inputs again.
/// Review [Self::plan] before authorizing [Self::execute_trusted] for a package
/// or [Self::execute_directory_trusted] for [Self::for_directory].
pub struct RecordedPlan {
    plan: ClosurePlan,
    inputs: Inputs,
}

/// A recorded package or directory, just authorized or independently authenticated.
/// Keep this private. It contains cache metadata, including unsigned transport
/// fields. It holds no lease on the original objects and grants no execution rights.
pub struct LocalBuildReceipt(Record);

#[derive(Serialize, Deserialize, PartialEq)]
enum Target {
    GoVendor {
        package: String,
        drv: String,
        toolchain: String,
    },
    Package(String),
    Directory(String),
}

impl Target {
    fn directory(producer: &FlakeClosure) -> Result<Self, BuildError> {
        producer
            .output_name
            .as_ref()
            .filter(|name| !name.is_empty())
            .cloned()
            .map(Self::Directory)
            .ok_or_else(|| Invalid("missing producer output name".into()))
    }

    fn output(&self) -> &str {
        match self {
            Self::GoVendor { package, .. } => package,
            Self::Package(name) | Self::Directory(name) => name,
        }
    }
}

impl LocalFlake {
    /// Like [Self::plan] for a selected `(closure, output_name)`. Retain signed
    /// metadata and definite cache misses for offline replay. Supports multi-output
    /// builds and native fixed-output downloads. Inspect [ClosurePlan::fetches]
    /// before authorizing downloads via [RecordedPlan::execute_trusted_with_downloads].
    /// For fully cached packages use [ClosurePlan::substitute_recorded].
    pub fn plan_recorded<R: Read>(
        &self,
        (closure, output): (&FlakeClosure, &str),
        client: &Client,
        store: &Path,
        builds: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<RecordedPlan, BuildError> {
        RecordedPlan::prepare(
            self,
            closure,
            Target::Package(output.to_owned()),
            client,
            (store, builds),
            None,
            fetch,
        )
    }

    /// Like [Self::plan_recorded], with the host's explicit public Go module
    /// approvals. The callback only accesses the signed cache. Inspect
    /// [ClosurePlan::fetches] before supplying a separately constrained
    /// upstream to [RecordedPlan::execute_trusted_with_downloads].
    pub fn plan_recorded_with_public_go_proxy<R: Read>(
        &self,
        (closure, output): (&FlakeClosure, &str),
        client: &Client,
        directories: (&Path, &Path),
        proxy: &PublicGoProxy,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<RecordedPlan, BuildError> {
        RecordedPlan::prepare(
            self,
            closure,
            Target::Package(output.to_owned()),
            client,
            directories,
            Some(proxy),
            fetch,
        )
    }
}

impl RecordedPlan {
    /// Record the exact named output requested by a generated import.
    /// Authenticate the snapshot and producer as for [LocalFlake::plan].
    /// Planning installs signed cache hits but never starts a builder.
    /// A fully cached directory can also be recorded without relocation.
    pub fn for_directory<R: Read>(
        root: &LocalFlake,
        producer: &FlakeClosure,
        client: &Client,
        store: &Path,
        builds: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        Self::prepare(
            root,
            producer,
            Target::directory(producer)?,
            client,
            (store, builds),
            None,
            fetch,
        )
    }

    fn prepare<R: Read>(
        root: &LocalFlake,
        closure: &FlakeClosure,
        target: Target,
        client: &Client,
        directories: (&Path, &Path),
        proxy: Option<&PublicGoProxy>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        let output = target.output();
        let mut transport = Transport::new(fetch);
        let mut remaining = LIMIT;
        let fetch = |key: &str| {
            let body = transport.get(key);
            let size = match &body {
                Ok(Body::Live(_)) => return body,
                Ok(Body::Memo(bytes)) => bytes.get_ref().len(),
                Err(_) => 0,
            };
            remaining = remaining
                .checked_sub(key.len() + size)
                .ok_or_else(|| io::Error::other("local receipt too large"))?;
            body
        };
        let plan = match proxy {
            Some(proxy) => root.plan_with_public_go_proxy(
                closure,
                Some(output),
                client,
                directories,
                proxy,
                fetch,
            )?,
            None if matches!(target, Target::GoVendor { .. }) => {
                target.plan_with_vendor(root, closure, client, directories, fetch)?
            }
            None => root.plan(
                closure,
                Some(output),
                client,
                directories.0,
                directories.1,
                fetch,
            )?,
        };
        if matches!(target, Target::Package(_) | Target::GoVendor { .. })
            && plan.builds().is_empty()
            && plan.fetches().is_empty()
        {
            return Err(Unsupported(
                "fully cached packages use substitution receipts".into(),
            ));
        }
        let mut narinfos = BTreeMap::new();
        for (key, body) in transport.narinfos {
            let text = body
                .map(String::from_utf8)
                .transpose()
                .map_err(|_| Invalid(format!("invalid metadata for {key}")))?;
            narinfos.insert(key, text);
        }
        let inputs = Inputs {
            snapshot: root.nar_hash().to_owned(),
            attribute: closure.attribute.clone(),
            drv: closure.drv_path.clone(),
            target,
            store_path: plan.store_path().to_owned(),
            narinfos,
        };
        // Use the actual JSON encoder before authorizing any work. Only the
        // two fixed-width SHA-256 fields are unknown until a node is built.
        let mut built = Vec::new();
        for drv in plan.builds() {
            let node = &closure.derivations[drv];
            let outputs = &node.json["outputs"];
            if !outputs
                .as_object()
                .is_some_and(|map| map.len() == node.outputs.len())
            {
                return Err(Invalid(format!("inconsistent local outputs for {drv}")));
            }
            for (name, path) in &node.outputs {
                if outputs[name]["path"].as_str() != Some(super::store_name(path)?) {
                    return Err(Invalid(format!("inconsistent local output for {drv}")));
                }
                built.push(LocalBuild {
                    drv: drv.clone(),
                    output: name.clone(),
                    store_path: path.clone(),
                    recipe_id: hex::encode([0; 32]),
                    nar_hash: crate::derivation::store::nix32(&[0; 32]),
                });
            }
        }
        let fetched: Vec<_> = plan
            .fetches()
            .iter()
            .map(|drv| FetchedOutput {
                drv: drv.clone(),
                store_path: closure.derivations[drv].outputs["out"].clone(),
                nar_hash: crate::derivation::store::nix32(&[0; 32]),
            })
            .collect();
        let preview = Record {
            version: VERSION,
            inputs,
            built,
            fetched,
        };
        preview.write_to(io::sink())?;
        Ok(RecordedPlan {
            plan,
            inputs: preview.inputs,
        })
    }

    /// Inspect every builder and input before explicitly authorizing this plan.
    pub fn plan(&self) -> &ClosurePlan {
        &self.plan
    }

    /// Run [ClosurePlan::execute_trusted] with fresh private build state.
    /// The caller must authorize the entire plan and keep all objects immutable
    /// and exclusively held through use. Publish only after success.
    /// Rejects a plan requiring downloads before starting any builder.
    pub fn execute_trusted(
        self,
        output: &Path,
        prefix: &Path,
    ) -> Result<(ClosureReport, LocalBuildReceipt), BuildError> {
        self.require_no_downloads()?;
        self.execute_trusted_with_downloads(no_upstream, output, prefix)
    }

    fn require_no_downloads(&self) -> Result<(), BuildError> {
        if !self.plan.fetches().is_empty() {
            return Err(Unsupported(
                "local plan requires explicit fixed-output downloads".into(),
            ));
        }
        Ok(())
    }

    /// As [Self::execute_trusted], also authorizing the plan's native
    /// fixed-output downloads. Follow [crate::Fetcher::new] for the upstream
    /// transport. Downloaded objects must be retained with the build outputs.
    pub fn execute_trusted_with_downloads<R: Read>(
        self,
        upstream: impl FnMut(&str) -> io::Result<R>,
        output: &Path,
        prefix: &Path,
    ) -> Result<(ClosureReport, LocalBuildReceipt), BuildError> {
        if !matches!(
            self.inputs.target,
            Target::Package(_) | Target::GoVendor { .. }
        ) {
            return Err(Invalid("expected a package plan".into()));
        }
        let mut cache = BuildCache::recording();
        let report = self
            .plan
            .execute_trusted(&mut cache, upstream, output, prefix)?;
        let receipt = self.receipt(cache, report.fetched.clone());
        Ok((report, receipt))
    }

    /// Capture a trusted producer's original directory as in
    /// [ClosurePlan::execute_directory_trusted]. Authorize all builders in
    /// [Self::plan] first. Refuses downloads before any builder starts.
    pub fn execute_directory_trusted(
        self,
    ) -> Result<(DirectorySnapshot, LocalBuildReceipt), BuildError> {
        self.require_no_downloads()?;
        self.execute_directory_trusted_with_downloads(no_upstream)
    }

    /// Also authorize the native downloads in [Self::plan]. Apply the
    /// transport policy of [Self::execute_trusted_with_downloads].
    pub fn execute_directory_trusted_with_downloads<R: Read>(
        self,
        upstream: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<(DirectorySnapshot, LocalBuildReceipt), BuildError> {
        if !matches!(self.inputs.target, Target::Directory(_)) {
            return Err(Invalid("expected a directory plan".into()));
        }
        let mut cache = BuildCache::recording();
        let result = self.plan.realize(&mut cache, upstream)?;
        let snapshot = self.plan.capture_directory(&result.closure)?;
        Ok((snapshot, self.receipt(cache, result.fetched)))
    }

    fn receipt(self, cache: BuildCache, fetched: Vec<FetchedOutput>) -> LocalBuildReceipt {
        LocalBuildReceipt(Record {
            version: VERSION,
            inputs: self.inputs,
            built: cache.recording.expect("recorded execution"),
            fetched,
        })
    }
}

fn no_upstream(_: &str) -> io::Result<io::Empty> {
    Err(io::Error::other("unexpected download"))
}

impl LocalBuildReceipt {
    /// Original, logical store path of the exact selected output.
    pub fn store_path(&self) -> &str {
        &self.0.inputs.store_path
    }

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

    /// Re-plan offline with the independently authenticated snapshot,
    /// selected `(closure, output_name)` and trusted signing keys. Recheck every
    /// recipe and original output before relocating into a fresh `(output, prefix)` as in
    /// [ClosurePlan::execute_trusted]. Keep the same private store and builds
    /// exclusively held, immutable and protected from GC. No builder or
    /// download is available, including on any verification failure.
    pub fn replay(
        &self,
        root: &LocalFlake,
        package: (&FlakeClosure, &str),
        client: &Client,
        store: &Path,
        builds: &Path,
        destination: (&Path, &Path),
    ) -> Result<ClosureReport, BuildError> {
        self.replay_with_policy(root, package, client, (store, builds), None, destination)
    }

    /// Like [Self::replay], with current host approvals for the Go recipes
    /// selected by [LocalFlake::plan_recorded_with_public_go_proxy]. The
    /// receipt grants no approvals. Missing or revoked permissions fail
    /// offline without calling a builder or an upstream transport.
    pub fn replay_with_public_go_proxy(
        &self,
        root: &LocalFlake,
        package: (&FlakeClosure, &str),
        client: &Client,
        directories: (&Path, &Path),
        proxy: &PublicGoProxy,
        destination: (&Path, &Path),
    ) -> Result<ClosureReport, BuildError> {
        // A newly approved sibling may sort before the recorded fetcher for
        // the same fixed output. Only narrow the current policy here. The
        // planner still checks the entire recipe and the graph checks its drv.
        let selected = proxy.restricted_to(self.0.fetched.iter().map(|output| output.drv.clone()));
        self.replay_with_policy(
            root,
            package,
            client,
            directories,
            Some(&selected),
            destination,
        )
    }

    fn replay_with_policy(
        &self,
        root: &LocalFlake,
        package: (&FlakeClosure, &str),
        client: &Client,
        directories: (&Path, &Path),
        proxy: Option<&PublicGoProxy>,
        destination: (&Path, &Path),
    ) -> Result<ClosureReport, BuildError> {
        let (plan, result) = self.restore(
            root,
            package.0,
            Target::Package(package.1.to_owned()),
            client,
            directories,
            proxy,
        )?;
        plan.relocate(
            &result.closure,
            result.cached,
            result.fetched,
            result.built,
            destination.0,
            destination.1,
        )
    }

    /// Recheck the exact producer output against the independently trusted
    /// snapshot, graph and cache keys. As in [Self::replay], retain the raw
    /// private trees exclusively. No builder, download or relocation runs.
    pub fn replay_directory(
        &self,
        root: &LocalFlake,
        producer: &FlakeClosure,
        client: &Client,
        store: &Path,
        builds: &Path,
    ) -> Result<DirectorySnapshot, BuildError> {
        let (plan, result) = self.restore(
            root,
            producer,
            Target::directory(producer)?,
            client,
            (store, builds),
            None,
        )?;
        plan.capture_directory(&result.closure)
    }

    fn restore(
        &self,
        root: &LocalFlake,
        closure: &FlakeClosure,
        target: Target,
        client: &Client,
        directories: (&Path, &Path),
        proxy: Option<&PublicGoProxy>,
    ) -> Result<(ClosurePlan, Realization), BuildError> {
        let inputs = &self.0.inputs;
        let output = inputs.target.output();
        if target != inputs.target
            || root.nar_hash() != inputs.snapshot
            || closure.attribute != inputs.attribute
            || closure.drv_path != inputs.drv
            || closure
                .derivations
                .get(&closure.drv_path)
                .and_then(|d| d.outputs.get(output))
                != Some(&inputs.store_path)
        {
            return Err(Invalid("local receipt selection mismatch".into()));
        }
        let recorded =
            RecordedPlan::prepare(root, closure, target, client, directories, proxy, |key| {
                match inputs.narinfos.get(key) {
                    Some(Some(body)) if key.ends_with(".narinfo") => Ok(body.as_bytes()),
                    Some(None) if key.ends_with(".narinfo") => Err(io::ErrorKind::NotFound.into()),
                    _ => Err(io::Error::other(format!("missing offline input {key}"))),
                }
            })?;
        if &recorded.inputs != inputs {
            return Err(Invalid("changed local receipt inputs".into()));
        }
        let plan = recorded.plan;
        let (objects, built) = if let Some(graph) = &plan.graph {
            let (mut outputs, built) = graph.replay(&self.0.built, &self.0.fetched)?;
            let root = outputs
                .remove(output)
                .ok_or_else(|| Invalid("missing local root output".into()))?;
            (root.runtime_closure, built)
        } else {
            if !self.0.built.is_empty() || !self.0.fetched.is_empty() {
                return Err(Invalid(
                    "unexpected local outputs for cached directory".into(),
                ));
            }
            (plan.runtime_closure()?, Vec::new())
        };
        let result = Realization {
            closure: objects,
            cached: plan.cached.clone(),
            fetched: self.0.fetched.clone(),
            built,
        };
        Ok((plan, result))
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
    fn write_to(&self, file: impl Write) -> Result<[u8; 32], BuildError> {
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
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::Barrier;

    fn receipt(snapshot: String) -> LocalBuildReceipt {
        LocalBuildReceipt(Record {
            version: VERSION,
            inputs: Inputs {
                snapshot,
                attribute: String::new(),
                drv: String::new(),
                target: Target::Package("out".into()),
                store_path: String::new(),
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
        let old = br#"{"version":1,"inputs":{},"built":[{"drv":"x"}]}"#;
        fs::write(&path, old).unwrap();
        let pin = Sha256::digest(old).into();
        assert!(matches!(
            LocalBuildReceipt::open(&path, pin),
            Err(BuildError::Unsupported(m)) if m.contains("version 1")
        ));
    }

    #[test]
    fn missing_download_list_is_invalid_even_without_downloads() {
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
