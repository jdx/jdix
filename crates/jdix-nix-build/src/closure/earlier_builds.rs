//! Fixed outputs that earlier builds left in their private directories.
use crate::derivation::{Unverified, matches_pin, store::private_dir};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The outputs in the build directories of earlier plans, for
/// [crate::PlanOptions::with_earlier_builds].
#[derive(Clone, Debug, Default)]
pub struct EarlierBuilds {
    /// Where an output may be, by its base name in the store, best first.
    outputs: BTreeMap<String, Vec<PathBuf>>,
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
        Self { outputs }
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
                    damaged.push(path.to_path_buf());
                    false
                }
            }
        })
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
