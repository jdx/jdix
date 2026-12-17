use crate::{BuildError, LocalFlake};
use mise_pkg_nix_eval::verified::FlakeClosure;
use mise_pkg_store::identity;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use {
    crate::ClosurePlan,
    mise_pkg_store::Client,
    std::{
        io::{self, Read},
        path::Path,
    },
};

impl LocalFlake {
    /// Plan a Linux build from the unchanged [FlakeClosure] evaluated from
    /// this snapshot. The caller must authenticate the snapshot and closure.
    ///
    /// Reuse the evaluator's filtered `builtins.path` NARs and the whole
    /// snapshot for `src = self` when referenced. No source files are reopened.
    /// [ClosurePlan::with_sources] verifies each needed archive against its
    /// declared store identity and handles cache lookups for the other inputs.
    /// Its directory and transport requirements apply. No builder runs here.
    #[cfg(target_os = "linux")]
    pub fn plan<R: Read>(
        &self,
        closure: &FlakeClosure,
        output: &str,
        client: &Client,
        store: &Path,
        builds: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<ClosurePlan, BuildError> {
        let sources = self.plan_sources(closure)?;
        ClosurePlan::with_sources(closure, output, client, store, builds, &sources, fetch)
    }

    pub(crate) fn plan_sources<'a>(
        &'a self,
        closure: &'a FlakeClosure,
    ) -> Result<BTreeMap<String, &'a [u8]>, BuildError> {
        let mut sources: BTreeMap<_, _> = closure
            .generated_sources
            .iter()
            .map(|(path, nar)| (path.clone(), nar.as_slice()))
            .collect();
        if closure
            .sources
            .iter()
            .any(|path| !sources.contains_key(path))
        {
            let root = identity::nar("source", Sha256::digest(self.nar()).into(), &[])?;
            if closure.sources.contains(&root) {
                sources.entry(root).or_insert(self.nar());
            }
        }
        Ok(sources)
    }
}
