use crate::{BuildError, LocalFlake};
use mise_pkg_nix_eval::verified::FlakeClosure;
use mise_pkg_store::identity;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use {
    crate::{ClosurePlan, FixedOutputNars, PublicGoProxy},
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
    /// Reuse the evaluator's filtered and copied subpath NARs and the whole
    /// snapshot for `src = self` or a copy of the whole root (`src = ./.`).
    /// No source files are reopened.
    /// [ClosurePlan::with_sources] verifies each needed archive against its
    /// declared store identity and handles cache lookups for the other inputs.
    /// Its directory and transport requirements apply. No builder runs here.
    #[cfg(target_os = "linux")]
    pub fn plan<R: Read>(
        &self,
        closure: &FlakeClosure,
        output: Option<&str>,
        client: &Client,
        store: &Path,
        builds: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<ClosurePlan, BuildError> {
        let sources = self.plan_sources(closure)?;
        ClosurePlan::with_sources(closure, output, client, store, builds, &sources, fetch)
    }

    /// Like [Self::plan], also supplying the trees `fetches` fetched while
    /// evaluating `closure`, as [crate::LockedFetches::plan_sources] finds
    /// them.
    #[cfg(target_os = "linux")]
    pub fn plan_with_fetches<R: Read, F, T: Read>(
        &self,
        closure: &FlakeClosure,
        output: Option<&str>,
        (client, store, builds): (&Client, &Path, &Path),
        fetches: &crate::LockedFetches<'_, F>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<ClosurePlan, BuildError>
    where
        F: FnMut(&crate::Request<'_>) -> io::Result<T> + Send,
    {
        let mut sources = self.plan_sources(closure)?;
        for (path, nar) in fetches.plan_sources(closure)? {
            sources.entry(path).or_insert(nar);
        }
        ClosurePlan::with_sources(closure, output, client, store, builds, &sources, fetch)
    }

    /// Like [Self::plan], including explicitly supplied NARs for recursive
    /// fixed outputs after cache misses. Supply `directories` as the private
    /// store and build directory. See [ClosurePlan::with_fixed_nars].
    #[cfg(target_os = "linux")]
    pub fn plan_with_fixed_nars<R: Read>(
        &self,
        closure: &FlakeClosure,
        output: Option<&str>,
        client: &Client,
        directories: (&Path, &Path),
        fixed_nars: &FixedOutputNars<'_>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<ClosurePlan, BuildError> {
        let sources = self.plan_sources(closure)?;
        ClosurePlan::with_fixed_nars(
            closure,
            output,
            client,
            directories,
            &sources,
            fixed_nars,
            fetch,
        )
    }

    /// Like [Self::plan], with downloads for explicitly approved public Go
    /// modules enabled through [ClosurePlan::with_public_go_proxy].
    #[cfg(target_os = "linux")]
    pub fn plan_with_public_go_proxy<R: Read>(
        &self,
        closure: &FlakeClosure,
        output: Option<&str>,
        client: &Client,
        directories: (&Path, &Path),
        proxy: &PublicGoProxy,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<ClosurePlan, BuildError> {
        let sources = self.plan_sources(closure)?;
        ClosurePlan::with_public_go_proxy(
            closure,
            output,
            client,
            directories,
            &sources,
            proxy,
            fetch,
        )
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
        let missing: Vec<_> = closure
            .sources
            .iter()
            .filter(|path| !sources.contains_key(*path))
            .collect();
        if missing.is_empty() {
            return Ok(sources);
        }
        // Any other source may be a whole copy of the snapshot: `src = ./.`
        // names it "source", builtins.path may name it anything, and a copy
        // of a copy takes the previous store base name. A store path fixes
        // both the name and the NAR digest, so check each by its own name.
        let digest = Sha256::digest(self.nar()).into();
        for path in missing {
            let name = &crate::derivation::store::store_name(path)?[33..];
            if identity::nar(name, digest, &[])? == *path {
                sources.insert(path.clone(), self.nar());
            }
        }
        Ok(sources)
    }
}
