//! Outputs that earlier builds left in their private directories.
use crate::derivation::{Unverified, matches_pin, store::private_dir};
use crate::{LocalBuild, LocalBuildReceipt};
use jdix_core::checks;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The outputs in the build directories of earlier plans, for
/// [crate::PlanOptions::with_earlier_builds].
#[derive(Clone, Debug, Default)]
pub struct EarlierBuilds {
    /// Where an output may be, by its base name in the store, best first.
    outputs: BTreeMap<String, Vec<PathBuf>>,
    /// See [Self::with_finished].
    finished: BTreeSet<PathBuf>,
}

impl EarlierBuilds {
    /// Look into directories that were [crate::BuildDirs::builds] of earlier
    /// plans, the preferred one first. Only names are read here. A directory
    /// that is missing, unreadable or not private has nothing to offer.
    ///
    /// Pass only directories of the same project. Whoever knows the hash of an
    /// output gets its contents from here, and a hash is often public where
    /// the contents are not.
    pub fn new(builds: impl IntoIterator<Item = impl AsRef<Path>>) -> Self {
        let mut outputs: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        for builds in builds {
            let builds = builds.as_ref();
            if private_dir(builds).is_err() {
                continue;
            }
            for build in directories(builds) {
                for entry in build.read_dir().into_iter().flatten().flatten() {
                    if let Ok(name) = entry.file_name().into_string() {
                        outputs.entry(name).or_default().push(entry.path());
                    }
                }
            }
        }
        Self {
            outputs,
            finished: BTreeSet::new(),
        }
    }

    /// Say which of the directories given to [Self::new] are of builds that finished. All
    /// that is in them was right then, so what isn't now was altered. In any other one,
    /// it can also be a download that was interrupted.
    #[must_use]
    pub fn with_finished(mut self, builds: impl IntoIterator<Item = PathBuf>) -> Self {
        self.finished = builds.into_iter().collect();
        self
    }

    /// Whether any of them has something for `store_path`. Only its name says so: it can
    /// be damaged.
    pub fn may_have(&self, store_path: &str) -> bool {
        self.outputs.contains_key(super::base(store_path))
    }

    /// An output with the store path that the fixed-output derivation `drv`
    /// declares and the contents that it pins. Every byte is read. One with
    /// other contents is added to `damaged` and left alone.
    pub(super) fn find(
        &self,
        drv: &str,
        json: &str,
        declared: &str,
        damaged: &mut Vec<PathBuf>,
    ) -> Option<&Path> {
        let paths = self.outputs.get(super::base(declared))?;
        paths.iter().map(PathBuf::as_path).find(|path| {
            match matches_pin(super::base(drv), json, declared, path) {
                Ok(()) => true,
                Err(Unverified::Unsupported) => false,
                Err(Unverified::Damaged) => {
                    // `<builds>/<derivation>/<output>`
                    let builds = path.ancestors().nth(2);
                    if builds.is_some_and(|builds| self.finished.contains(builds)) {
                        checks::refused(format_args!("{} was altered", path.display()));
                    }
                    damaged.push(path.to_path_buf());
                    false
                }
            }
        })
    }
}

/// Finished local builds that receipts vouch for, for
/// [crate::RecordedPlan::take_finished].
#[derive(Clone, Debug, Default)]
pub struct FinishedBuilds {
    /// By [LocalBuild::drv], in the order they were added.
    builds: BTreeMap<String, Vec<Finished>>,
}

/// One build: what the receipt says about each output, by name, and where its
/// graph was built.
#[derive(Clone, Debug)]
pub(crate) struct Finished {
    pub(crate) outputs: BTreeMap<String, LocalBuild>,
    places: Arc<EarlierBuilds>,
}

impl Finished {
    /// Where an output with this base name in the store may be.
    pub(crate) fn places(&self, name: &str) -> &[PathBuf] {
        self.places.outputs.get(name).map_or(&[], Vec::as_slice)
    }
}

impl FinishedBuilds {
    /// Add every build that `receipt` lists. `builds` was the
    /// [crate::BuildDirs::builds] of its plan. The receipt must come from
    /// [LocalBuildReceipt::open] with a pin that the caller kept, or from the run
    /// itself, and its builds must have run in the sandbox. Nothing in `builds` is
    /// trusted.
    pub fn add(&mut self, receipt: &LocalBuildReceipt, builds: &Path) {
        let places = Arc::new(EarlierBuilds::new([builds]));
        let mut found: BTreeMap<&str, BTreeMap<String, LocalBuild>> = BTreeMap::new();
        for build in receipt.built() {
            let outputs = found.entry(&build.drv).or_default();
            outputs.insert(build.output.clone(), build.clone());
        }
        for (drv, outputs) in found {
            let places = Arc::clone(&places);
            let builds = self.builds.entry(drv.to_owned()).or_default();
            builds.push(Finished { outputs, places });
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.builds.is_empty()
    }

    pub(crate) fn get(&self, drv: &str) -> &[Finished] {
        self.builds.get(drv).map_or(&[], Vec::as_slice)
    }
}

/// The directories in `path`, without following links, in a fixed order.
fn directories(path: &Path) -> BTreeSet<PathBuf> {
    let entries = path.read_dir().into_iter().flatten().flatten();
    entries
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}
