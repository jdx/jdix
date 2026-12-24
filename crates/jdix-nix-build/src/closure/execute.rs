//! Realize a plan once, then either relocate or capture a generated source.
use super::{CachedOutput, ClosurePlan, ClosureReport, FetchedOutput, LocalBuild, STORE};
use crate::derivation::{FixedSource, store::nix32};
use crate::{
    BuildCache, BuildError, Fetcher, GoProxyRequest, LocalObject, PublicGoProxy, Request,
    StoreOutput,
};
use jdix_store::source::{ClosureFiles, ClosureObject, SourceSnapshot};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::Path;

pub(super) trait IntoFetcher {
    fn into_fetcher<'a>(self) -> Fetcher<'a>
    where
        Self: 'a;
}

pub(super) struct GetUpstream<F, R>(F, std::marker::PhantomData<fn() -> R>);
pub(super) struct SendUpstream<F, R>(F, std::marker::PhantomData<fn() -> R>);

pub(super) fn get_upstream<F, R>(fetch: F) -> GetUpstream<F, R>
where
    F: FnMut(&str) -> io::Result<R>,
    R: Read,
{
    GetUpstream(fetch, std::marker::PhantomData)
}

pub(super) fn send_upstream<F, R>(send: F) -> SendUpstream<F, R>
where
    F: FnMut(&Request<'_>) -> io::Result<R>,
    R: Read,
{
    SendUpstream(send, std::marker::PhantomData)
}

impl<F, R> IntoFetcher for GetUpstream<F, R>
where
    F: FnMut(&str) -> io::Result<R>,
    R: Read,
{
    fn into_fetcher<'a>(self) -> Fetcher<'a>
    where
        Self: 'a,
    {
        Fetcher::new(self.0)
    }
}

impl<F, R> IntoFetcher for SendUpstream<F, R>
where
    F: FnMut(&Request<'_>) -> io::Result<R>,
    R: Read,
{
    fn into_fetcher<'a>(self) -> Fetcher<'a>
    where
        Self: 'a,
    {
        Fetcher::with_requests(self.0)
    }
}

/// An upstream with the host's answer about Go modules.
pub(super) struct Asking<U, A>(U, A);

pub(super) fn asking<U, A>(upstream: U, ask: A) -> Asking<U, A>
where
    A: FnMut(&[GoProxyRequest]) -> Result<Option<PublicGoProxy>, BuildError>,
{
    Asking(upstream, ask)
}

impl<U, A> IntoFetcher for Asking<U, A>
where
    U: IntoFetcher,
    A: FnMut(&[GoProxyRequest]) -> Result<Option<PublicGoProxy>, BuildError>,
{
    fn into_fetcher<'a>(self) -> Fetcher<'a>
    where
        Self: 'a,
    {
        self.0.into_fetcher().asking_for_go_modules(self.1)
    }
}

/// A yes to all modules of a question, or a no.
pub(super) fn all_or_none(
    mut ask: impl FnMut(&[GoProxyRequest]) -> Result<bool, BuildError>,
) -> impl FnMut(&[GoProxyRequest]) -> Result<Option<PublicGoProxy>, BuildError> {
    move |requests| Ok(ask(requests)?.then(|| PublicGoProxy::for_requests(requests)))
}

pub(crate) struct Realization {
    pub(super) closure: Vec<LocalObject>,
    pub(super) cached: Vec<CachedOutput>,
    pub(super) fetched: Vec<FetchedOutput>,
    pub(super) built: Vec<LocalBuild>,
}

impl ClosurePlan {
    /// Fetch and build the uncached derivations with
    /// [crate::BuildGraph::execute_trusted_with_fetcher], then relocate the requested
    /// package output and its runtime closure into `prefix` with
    /// [crate::StoreOutput::relocate]. `output` and `prefix` follow
    /// [jdix_relocate::relocate]. The same trust requirements apply.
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
        self.require_package()?;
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

    /// Like [Self::execute_trusted] with a transport that can also send the
    /// headers and POST bodies of [Request], as [Fetcher::with_requests]
    /// requires for `fetchgit` fixed-output derivations.
    pub fn execute_trusted_with_requests<R: Read>(
        &self,
        cache: &mut BuildCache,
        send: impl FnMut(&Request<'_>) -> io::Result<R>,
        output: &Path,
        prefix: &Path,
    ) -> Result<ClosureReport, BuildError> {
        self.require_package()?;
        let result = self.realize_with_requests(cache, send)?;
        self.relocate(
            &result.closure,
            result.cached,
            result.fetched,
            result.built,
            output,
            prefix,
        )
    }

    /// Realize a trusted file or directory output for evaluation, with the same
    /// trust and network requirements as [Self::execute_trusted]. Any
    /// planned local builders run here. Review [Self::builds] and
    /// [Self::fetches] before calling. For a cache-only request require
    /// both to be empty.
    ///
    /// Returns an immutable snapshot checked against the original NAR
    /// hash of [Self::store_path]. The output may contain live logical
    /// store references, which [SourceSnapshot::references] lists. No
    /// relocation, hook activation or import occurs.
    ///
    /// This is for generated sources. Even a valid store output can exceed
    /// the evaluator's source limits (1 GiB of NAR on 64-bit hosts, which
    /// includes link targets, and 4096-byte paths, 32 MiB in total). Use
    /// [Self::execute_trusted] for installing packages without these bounds.
    /// Keep the private store and build roots stable throughout capture.
    pub fn execute_source_trusted<R: Read>(
        &self,
        cache: &mut BuildCache,
        upstream: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<SourceSnapshot, BuildError> {
        self.require_package()?;
        let result = self.realize(cache, upstream)?;
        self.capture_source(&result.closure)
    }

    /// Like [Self::execute_source_trusted] with a [Request] transport as for
    /// [Fetcher::with_requests].
    pub fn execute_source_trusted_with_requests<R: Read>(
        &self,
        cache: &mut BuildCache,
        send: impl FnMut(&Request<'_>) -> io::Result<R>,
    ) -> Result<SourceSnapshot, BuildError> {
        self.require_package()?;
        let result = self.realize_with_requests(cache, send)?;
        self.capture_source(&result.closure)
    }

    pub(super) fn require_package(&self) -> Result<(), BuildError> {
        match self.shell_inputs {
            Some(_) => Err(BuildError::Invalid(
                "a development shell plan has no package output".into(),
            )),
            None => Ok(()),
        }
    }

    /// The objects a development shell uses: every input it names and the
    /// runtime closure of each, from the plan's installed objects and the
    /// outputs this execution realized.
    pub(super) fn shell_closure<'a>(
        &self,
        roots: &BTreeSet<String>,
        realized: impl IntoIterator<Item = &'a StoreOutput>,
    ) -> Result<Vec<LocalObject>, BuildError> {
        let mut available: BTreeMap<&str, &LocalObject> = self
            .objects
            .iter()
            .map(|(path, object)| (path.as_str(), object))
            .collect();
        for output in realized {
            for object in std::iter::once(&output.object).chain(&output.runtime_closure) {
                available.entry(&object.store_path).or_insert(object);
            }
        }
        let mut pending: Vec<&str> = roots.iter().map(String::as_str).collect();
        let mut seen = BTreeSet::new();
        let mut closure = Vec::new();
        while let Some(path) = pending.pop() {
            if !seen.insert(path) {
                continue;
            }
            let object = available.get(path).copied().ok_or_else(|| {
                BuildError::Invalid(format!("missing development shell object {path}"))
            })?;
            pending.extend(object.references.iter().map(String::as_str));
            closure.push(object.clone());
        }
        Ok(closure)
    }

    pub(super) fn capture_source(
        &self,
        closure: &[LocalObject],
    ) -> Result<SourceSnapshot, BuildError> {
        let root = closure
            .iter()
            .find(|object| object.store_path == self.store_path)
            .ok_or_else(|| BuildError::Invalid("missing source output".into()))?;
        let snapshot = SourceSnapshot::capture_output(&root.path).map_err(|error| {
            BuildError::Invalid(format!(
                "cannot capture {} as an evaluation source: {error}",
                self.store_path
            ))
        })?;
        if nix32(snapshot.nar_digest()) != root.nar_hash {
            return Err(BuildError::Invalid(format!(
                "source output hash mismatch for {}",
                self.store_path
            )));
        }
        let files = closure
            .iter()
            .map(|object| {
                let file = ClosureObject {
                    path: object.path.clone(),
                    nar_hash: object.nar_hash.clone(),
                    references: object.references.clone(),
                };
                (object.store_path.clone(), file)
            })
            .collect();
        // A run and its replay both capture here, so evaluation learns the
        // same references from either.
        Ok(snapshot
            .with_references(root.references.clone())
            .with_closure(ClosureFiles::new(files)))
    }

    pub(super) fn realize<R: Read>(
        &self,
        cache: &mut BuildCache,
        upstream: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Realization, BuildError> {
        self.realize_with_fetcher(cache, get_upstream(upstream))
    }

    pub(super) fn realize_with_requests<R: Read>(
        &self,
        cache: &mut BuildCache,
        send: impl FnMut(&Request<'_>) -> io::Result<R>,
    ) -> Result<Realization, BuildError> {
        self.realize_with_fetcher(cache, send_upstream(send))
    }

    pub(super) fn realize_with_fetcher(
        &self,
        cache: &mut BuildCache,
        upstream: impl IntoFetcher,
    ) -> Result<Realization, BuildError> {
        let mut cached = self.cached.clone();
        let mut fetched = Vec::new();
        let mut built = Vec::new();
        let closure = match &self.graph {
            Some(graph) => {
                // The caller has refused what it doesn't allow by now, and
                // nothing has been built.
                #[cfg(target_os = "linux")]
                graph.check_network(&self.network_builds)?;
                let mut fetcher = upstream.into_fetcher();
                if let Some(proxy) = &self.public_go_proxy {
                    fetcher = fetcher.with_public_go_proxy(proxy);
                }
                let mut nodes = if self.sandboxed {
                    graph.execute_each_trusted(cache, Some(&mut fetcher))?
                } else {
                    #[cfg(target_os = "linux")]
                    {
                        graph.execute_each_unsandboxed(cache, Some(&mut fetcher))?
                    }
                    #[cfg(not(target_os = "linux"))]
                    unreachable!("without_sandbox refuses every other platform")
                };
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
                if let Some(roots) = &self.shell_inputs {
                    self.shell_closure(
                        roots,
                        nodes.iter().flat_map(|(_, outputs, _)| outputs.values()),
                    )?
                } else {
                    let (_, mut root, _) = nodes.pop().expect("a graph contains its root");
                    match root.remove(&self.output) {
                        Some(output) => output.runtime_closure,
                        // Only an output the cache had is missing.
                        None => self.runtime_closure()?,
                    }
                }
            }
            None => match &self.shell_inputs {
                Some(roots) => self.shell_closure(roots, [])?,
                None => self.runtime_closure()?,
            },
        };
        // In the system store, local outputs join the cached objects at
        // their original paths.
        let closure = if self.system {
            super::system::publish(closure)?
        } else {
            closure
        };
        Ok(Realization {
            closure,
            cached,
            fetched,
            built,
        })
    }
}
