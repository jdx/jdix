//! Import from derivation: realize each derivation output evaluation reads.
use super::{LocalBuildReceipt, RecordedPlan, Resolved, Target};
use crate::{
    BuildCache, BuildDirs, BuildError, FetchedSources, LocalFlake, LockedFetcher, LockedFetches,
    MaxJobs, PlanOptions, Request,
};
use jdix_nix_eval::verified::{FetchedArchive, FlakeClosure, LockedFetch};
use jdix_store::{Client, source::SourceSnapshot};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::Path;

type Get<'a> = Box<dyn FnMut(&str) -> io::Result<Box<dyn Read + 'a>> + 'a>;
type SendRequest<'a> = Box<dyn FnMut(&Request<'_>) -> io::Result<Box<dyn Read + 'a>> + 'a>;

enum Upstream<'a> {
    Get(Get<'a>),
    Send(SendRequest<'a>),
}

// Trees fetched during evaluation, with the NARs a producer plan needs.
trait Fetched: Sync {
    fn fetcher(&self) -> &dyn LockedFetcher;
    fn holds(&self, request: &LockedFetch) -> bool;
    fn sources<'s>(
        &'s self,
        closure: &FlakeClosure,
    ) -> Result<BTreeMap<String, &'s [u8]>, BuildError>;
}

impl<F, R> Fetched for LockedFetches<'_, F>
where
    F: FnMut(&Request<'_>) -> io::Result<R> + Send,
    R: Read,
{
    fn fetcher(&self) -> &dyn LockedFetcher {
        self
    }

    fn holds(&self, request: &LockedFetch) -> bool {
        self.fetched().any(|(held, _)| held == request)
    }

    fn sources<'s>(
        &'s self,
        closure: &FlakeClosure,
    ) -> Result<BTreeMap<String, &'s [u8]>, BuildError> {
        self.plan_sources(closure)
    }
}

/// The evaluator's fetcher. Replay serves only trees already verified and
/// held, so it never reaches the caller's transport.
pub(crate) struct ImportFetcher<'a> {
    fetches: &'a dyn Fetched,
    offline: bool,
}

impl LockedFetcher for ImportFetcher<'_> {
    fn fetch(&self, request: &LockedFetch) -> Result<FetchedArchive<'_>, String> {
        if self.offline && !self.fetches.holds(request) {
            return Err(format!("offline replay has not fetched {request}"));
        }
        self.fetches.fetcher().fetch(request)
    }
}

struct Store<'a> {
    client: &'a Client,
    store: &'a Path,
    builds: &'a Path,
}

enum Mode<'a> {
    Disabled,
    Realize {
        store: Store<'a>,
        cache: Get<'a>,
        upstream: Upstream<'a>,
        // Shared by every producer, so one reuses another's builds.
        builds: BuildCache,
    },
    Replay {
        store: Store<'a>,
        receipts: &'a [LocalBuildReceipt],
    },
}

/// Nix's import from derivation, for [LocalFlake::resolve_with_derivation_imports].
///
/// Evaluation can read a derivation output: `import`, `builtins.readFile`,
/// `readDir`, `pathExists` and the other reads of a path whose string
/// context names a derivation output. Nix then realizes that output first,
/// unless `allow-import-from-derivation` (default true) is disabled.
///
/// - [Self::realize] does what Nix does by default. [RecordedPlan::for_source]
///   substitutes signed cache hits, including the output itself when the
///   cache has it. The remaining derivations build in the sandbox, with
///   their pinned fixed-output downloads, as `nix build` would run them.
/// - [Self::replay] reads each output from a receipt [Self::realize]
///   recorded, offline: no builder, download or cache request runs.
/// - [Self::disabled] is `allow-import-from-derivation = false`. The read
///   fails with Nix's error, and nothing is realized.
///
/// Evaluation stays lazy: it pauses at a read of an output, that output is
/// realized, and the same evaluation continues with it. The graphs of the
/// producers spend the evaluation's one budget, and reads of a realized
/// output are charged like other source reads. The evaluator keeps its
/// memory while a producer builds. At most 64 outputs and 512 MiB of
/// realized archives are read per resolution. Any failure, including a
/// signature, hash or reference check, stops evaluation, even inside
/// `builtins.tryEval`. The evaluator never reads a store path it did not
/// receive from this realizer. Only the producer's own graph, the bytes of
/// the output and its verified references are involved. `builtins.readFile`
/// puts the references that the file mentions into the context of its
/// result, so a derivation that uses the text has them as input sources.
pub struct DerivationImports<'a> {
    mode: Mode<'a>,
    fetches: Option<&'a dyn Fetched>,
    receipts: Vec<LocalBuildReceipt>,
    /// The parallelism of producers' builds, and which builders may run.
    limits: PlanOptions<'a>,
}

impl<'a> DerivationImports<'a> {
    /// Realize every output evaluation reads, as Nix does with its default
    /// settings. `cache` reads a signed binary cache as for [LocalFlake::plan],
    /// with the same trusted keys in `client`. `upstream` serves the
    /// fixed-output downloads of producers, as for
    /// [RecordedPlan::execute_trusted_with_downloads]. Keep the private
    /// `(store, builds)` directories exclusively held and immutable while
    /// the receipts are in use.
    ///
    /// This authorizes every builder and download that the producers need,
    /// without a separate review. Evaluate only trusted flakes with it.
    pub fn realize<R: Read + 'a, T: Read + 'a>(
        client: &'a Client,
        (store, builds): (&'a Path, &'a Path),
        mut cache: impl FnMut(&str) -> io::Result<R> + 'a,
        mut upstream: impl FnMut(&str) -> io::Result<T> + 'a,
    ) -> Self {
        Self::new(Mode::Realize {
            store: Store {
                client,
                store,
                builds,
            },
            cache: Box::new(move |key| cache(key).map(|r| Box::new(r) as Box<dyn Read + 'a>)),
            upstream: Upstream::Get(Box::new(move |url| {
                upstream(url).map(|r| Box::new(r) as Box<dyn Read + 'a>)
            })),
            builds: BuildCache::default(),
        })
    }

    /// Like [Self::realize] with a [Request] transport as for
    /// [RecordedPlan::execute_trusted_with_requests], so producers can also
    /// fetch `fetchgit` fixed-output derivations.
    pub fn realize_with_requests<R: Read + 'a, T: Read + 'a>(
        client: &'a Client,
        (store, builds): (&'a Path, &'a Path),
        mut cache: impl FnMut(&str) -> io::Result<R> + 'a,
        mut send: impl FnMut(&Request<'_>) -> io::Result<T> + 'a,
    ) -> Self {
        Self::new(Mode::Realize {
            store: Store {
                client,
                store,
                builds,
            },
            cache: Box::new(move |key| cache(key).map(|r| Box::new(r) as Box<dyn Read + 'a>)),
            upstream: Upstream::Send(Box::new(move |request| {
                send(request).map(|r| Box::new(r) as Box<dyn Read + 'a>)
            })),
            builds: BuildCache::default(),
        })
    }

    /// Read each output from the receipt [Self::realize] recorded for the
    /// same snapshot, producer and output, in the same private directories.
    /// Each output is reverified as in [LocalBuildReceipt::replay_source]. A
    /// read without a receipt fails. Nothing is built, fetched or requested.
    pub fn replay(
        client: &'a Client,
        (store, builds): (&'a Path, &'a Path),
        receipts: &'a [LocalBuildReceipt],
    ) -> Self {
        Self::new(Mode::Replay {
            store: Store {
                client,
                store,
                builds,
            },
            receipts,
        })
    }

    /// Nix's `allow-import-from-derivation = false`: reading a derivation
    /// output fails with Nix's error, naming the output.
    pub fn disabled() -> Self {
        Self::new(Mode::Disabled)
    }

    fn new(mode: Mode<'a>) -> Self {
        Self {
            mode,
            fetches: None,
            receipts: Vec::new(),
            limits: PlanOptions::new(),
        }
    }

    /// Set `NIX_BUILD_CORES` for the builders of producers, as
    /// [PlanOptions::with_cores] does.
    #[must_use]
    pub fn with_cores(mut self, cores: u32) -> Self {
        self.limits = self.limits.with_cores(cores);
        self
    }

    /// Build at most this many of a producer's derivations at the same
    /// time, as [PlanOptions::with_max_jobs] does.
    #[must_use]
    pub fn with_max_jobs(mut self, max_jobs: MaxJobs) -> Self {
        self.limits = self.limits.with_max_jobs(max_jobs);
        self
    }

    /// Run the builder of a producer's uncached fixed output that no native
    /// fetcher supports, as [PlanOptions::with_fixed_builders] does. Such a
    /// builder has network access. By default the producer is refused. Pass
    /// this to [Self::replay] too for receipts that have such an output.
    #[must_use]
    pub fn with_fixed_builders(mut self) -> Self {
        self.limits = self.limits.with_fixed_builders();
        self
    }

    /// Let evaluation fetch the sources it locks itself, as
    /// [LocalFlake::resolve_installable_with_fetches] does. A producer
    /// built from such a tree gets its verified NAR. On [Self::replay],
    /// evaluation only receives the trees `fetches` already holds.
    #[must_use]
    pub fn with_fetches<F, R>(mut self, fetches: &'a LockedFetches<'a, F>) -> Self
    where
        F: FnMut(&Request<'_>) -> io::Result<R> + Send + 'a,
        R: Read + 'a,
    {
        self.fetches = Some(fetches);
        self
    }

    /// The receipts recorded by [Self::realize] so far, in the order
    /// evaluation read the outputs. Pass them to [Self::replay].
    pub fn receipts(&self) -> &[LocalBuildReceipt] {
        &self.receipts
    }

    /// Like [Self::receipts], taking ownership.
    pub fn into_receipts(self) -> Vec<LocalBuildReceipt> {
        self.receipts
    }

    pub(crate) fn fetcher(&self) -> Option<ImportFetcher<'a>> {
        self.fetches.map(|fetches| ImportFetcher {
            fetches,
            offline: matches!(self.mode, Mode::Replay { .. }),
        })
    }

    pub(crate) fn enabled(&self) -> bool {
        !matches!(self.mode, Mode::Disabled)
    }

    /// Realize `producer`'s demanded output and return its logical path,
    /// original bytes and references.
    pub(crate) fn realize_output(
        &mut self,
        root: &LocalFlake,
        inputs: &FetchedSources,
        producer: &FlakeClosure,
    ) -> Result<(String, SourceSnapshot), BuildError> {
        let owned = PlanOptions::new()
            .with_inputs(inputs)
            .plan_sources(root, producer)?;
        let mut fetched = super::borrow_fetched(&owned);
        if let Some(fetches) = self.fetches {
            for (path, nar) in fetches.sources(producer)? {
                fetched.entry(path).or_insert(nar.into());
            }
        }
        let target = Target::source(producer)?;
        match &mut self.mode {
            Mode::Disabled => Err(BuildError::Invalid(
                "import from derivation is disabled".into(),
            )),
            Mode::Realize {
                store,
                cache,
                upstream,
                builds,
            } => {
                let plan = RecordedPlan::prepare_with(
                    root,
                    producer,
                    (target, Vec::new()),
                    store.client,
                    BuildDirs::new(store.store, store.builds),
                    Resolved {
                        options: self.limits,
                        fetched: &fetched,
                    },
                    |key| cache(key),
                )?;
                let (snapshot, receipt) = match upstream {
                    Upstream::Get(upstream) => {
                        plan.execute_source_with_cache(builds, |url| upstream(url))?
                    }
                    Upstream::Send(send) => {
                        plan.execute_source_with_cache_requests(builds, |request| send(request))?
                    }
                };
                let path = receipt.store_path().to_owned();
                self.receipts.push(receipt);
                Ok((path, snapshot))
            }
            Mode::Replay { store, receipts } => {
                // Several receipts can match, for example from before and
                // after a signing key rotation. Use the first that verifies.
                let mut error = BuildError::Invalid(format!(
                    "no receipt for import from {}^{}",
                    producer.drv_path,
                    target.output()
                ));
                for receipt in receipts.iter().filter(|receipt| {
                    let inputs = &receipt.0.inputs;
                    inputs.snapshot == root.nar_hash()
                        && inputs.git.is_none()
                        && inputs.drv == producer.drv_path
                        && inputs.target == target
                }) {
                    let restored = receipt
                        .restore_with(
                            root,
                            producer,
                            Target::source(producer)?,
                            store.client,
                            BuildDirs::new(store.store, store.builds),
                            Resolved {
                                options: self.limits,
                                fetched: &fetched,
                            },
                        )
                        .and_then(|(plan, result)| plan.capture_source(&result.closure));
                    match restored {
                        Ok(snapshot) => return Ok((receipt.store_path().to_owned(), snapshot)),
                        Err(err) => error = err,
                    }
                }
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Holds no tree. Any request would reach the caller's transport.
    struct Transport;

    impl LockedFetcher for Transport {
        fn fetch(&self, _: &LockedFetch) -> Result<FetchedArchive<'_>, String> {
            Err("sent".into())
        }
    }

    impl Fetched for Transport {
        fn fetcher(&self) -> &dyn LockedFetcher {
            self
        }

        fn holds(&self, _: &LockedFetch) -> bool {
            false
        }

        fn sources<'s>(
            &'s self,
            _: &FlakeClosure,
        ) -> Result<BTreeMap<String, &'s [u8]>, BuildError> {
            Ok(BTreeMap::new())
        }
    }

    #[test]
    fn replay_serves_only_held_trees() {
        let request = LockedFetch::Tarball {
            url: "https://example.invalid/source.tar.gz".into(),
            nar_hash: "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
        };
        let fetch = |offline| {
            ImportFetcher {
                fetches: &Transport,
                offline,
            }
            .fetch(&request)
            .map(|_| ())
            .unwrap_err()
        };
        assert_eq!(fetch(false), "sent");
        assert!(fetch(true).starts_with("offline replay has not fetched"));
    }
}
