//! Realize a plan once, then either relocate or capture the original directory.
use super::{CachedOutput, ClosurePlan, ClosureReport, FetchedOutput, LocalBuild, STORE};
use crate::derivation::{FixedSource, store::nix32};
use crate::{BuildCache, BuildError, Fetcher, LocalObject};
use mise_pkg_store::source::DirectorySnapshot;
use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::path::Path;

struct Realization {
    closure: Vec<LocalObject>,
    cached: Vec<CachedOutput>,
    fetched: Vec<FetchedOutput>,
    built: Vec<LocalBuild>,
}

impl ClosurePlan {
    /// Fetch and build the uncached derivations with
    /// [crate::BuildGraph::execute_trusted_with_fetcher], then relocate the requested
    /// package output and its runtime closure into `prefix` with
    /// [crate::StoreOutput::relocate]. `output` and `prefix` follow
    /// [mise_pkg_relocate::relocate]. The same trust requirements apply.
    /// Publish only after success.
    ///
    /// `upstream` downloads the sources of [Self::fetches], as for
    /// [Fetcher::new]. Planning already found them missing from the binary
    /// cache, so it is not asked again. A download that does not match the
    /// pinned hash fails before any consumer is built.
    pub fn execute_trusted<R: Read>(
        &self,
        cache: &mut BuildCache,
        upstream: impl FnMut(&str) -> io::Result<R>,
        output: &Path,
        prefix: &Path,
    ) -> Result<ClosureReport, BuildError> {
        let result = self.realize(cache, upstream)?;
        self.relocate(
            &result.closure,
            result.cached,
            result.fetched,
            result.built,
            output,
            prefix,
        )
    }

    /// Realize a trusted directory output for evaluation, with the same
    /// trust and network requirements as [Self::execute_trusted]. Any
    /// planned local builders run here. Review [Self::builds] and
    /// [Self::fetches] before calling. For a cache-only request require
    /// both to be empty.
    ///
    /// Returns an immutable snapshot checked against the original NAR
    /// hash of [Self::store_path]. The directory may contain live logical
    /// store references. No relocation, hook activation or import occurs.
    /// Keep the private store and build roots stable throughout capture.
    pub fn execute_directory_trusted<R: Read>(
        &self,
        cache: &mut BuildCache,
        upstream: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<DirectorySnapshot, BuildError> {
        let result = self.realize(cache, upstream)?;
        let root = result
            .closure
            .iter()
            .find(|object| object.store_path == self.store_path)
            .ok_or_else(|| BuildError::Invalid("missing directory output".into()))?;
        let snapshot = DirectorySnapshot::capture(&root.path, |_| true, &Default::default())?;
        if nix32(&Sha256::digest(snapshot.nar()).into()) != root.nar_hash {
            return Err(BuildError::Invalid(format!(
                "directory output hash mismatch for {}",
                self.store_path
            )));
        }
        Ok(snapshot)
    }

    fn realize<R: Read>(
        &self,
        cache: &mut BuildCache,
        upstream: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Realization, BuildError> {
        let mut cached = self.cached.clone();
        let mut fetched = Vec::new();
        let mut built = Vec::new();
        let closure = match &self.graph {
            Some(graph) => {
                let mut fetcher = Fetcher::new(upstream);
                if let Some(proxy) = &self.public_go_proxy {
                    fetcher = fetcher.with_public_go_proxy(proxy);
                }
                let mut nodes = graph.execute_each_trusted(cache, Some(&mut fetcher))?;
                for (name, outputs, source) in &nodes {
                    for (output, node) in outputs {
                        let drv = format!("{STORE}{name}");
                        let store_path = node.object.store_path.clone();
                        // Report where the bytes came from, not what was
                        // planned: a shared BuildCache can hold a receipt
                        // from a binary cache.
                        match source {
                            Some(FixedSource::Download) => {
                                fetched.push(FetchedOutput {
                                    drv,
                                    store_path,
                                    nar_hash: node.object.nar_hash.clone(),
                                });
                                continue;
                            }
                            Some(FixedSource::Cache) => {
                                cached.push(CachedOutput {
                                    drv,
                                    output: output.clone(),
                                    store_path,
                                });
                                continue;
                            }
                            None => {}
                        }
                        built.push(LocalBuild {
                            drv,
                            output: output.clone(),
                            store_path,
                            recipe_id: node.recipe_id.clone(),
                            nar_hash: node.object.nar_hash.clone(),
                        });
                    }
                }
                let (_, mut root, _) = nodes.pop().expect("a graph contains its root");
                match root.remove(&self.output) {
                    Some(output) => output.runtime_closure,
                    // Only an output the cache had is missing.
                    None => self.runtime_closure()?,
                }
            }
            None => self.runtime_closure()?,
        };
        Ok(Realization {
            closure,
            cached,
            fetched,
            built,
        })
    }
}
