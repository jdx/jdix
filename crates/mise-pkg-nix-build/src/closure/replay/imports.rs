//! Import from derivation: realize each derivation output evaluation reads.
use super::{Extra, LocalBuildReceipt, RecordedPlan, Target};
use crate::{BuildError, LocalFlake, LockedFetcher, LockedFetches, Request};
use mise_pkg_nix_eval::verified::FlakeClosure;
use mise_pkg_store::{Client, source::SourceSnapshot};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::Path;

type Get<'a> = Box<dyn FnMut(&str) -> io::Result<Box<dyn Read + 'a>> + 'a>;

// Trees fetched during evaluation, with the NARs a producer plan needs.
trait Fetched: Sync {
    fn fetcher(&self) -> &dyn LockedFetcher;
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

    fn sources<'s>(
        &'s self,
        closure: &FlakeClosure,
    ) -> Result<BTreeMap<String, &'s [u8]>, BuildError> {
        self.plan_sources(closure)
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
        upstream: Get<'a>,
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
/// Evaluation stays lazy: it stops at the first output a read forces,
/// that output is realized, and evaluation restarts with it. Each attempt
/// spends its own evaluation budget, and reads of a realized output are
/// charged like other source reads. At most eight outputs and 256 MiB of
/// realized archives are read per resolution. Any failure, including a
/// signature, hash or reference check, stops evaluation. The evaluator
/// never reads a store path it did not receive from this realizer, and the
/// outputs never change a derivation: only the producer's own graph and
/// the bytes of the output are involved.
pub struct DerivationImports<'a> {
    mode: Mode<'a>,
    fetches: Option<&'a dyn Fetched>,
    receipts: Vec<LocalBuildReceipt>,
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
            upstream: Box::new(move |url| upstream(url).map(|r| Box::new(r) as Box<dyn Read + 'a>)),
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
        }
    }

    /// Let evaluation fetch the sources it locks itself, as
    /// [LocalFlake::resolve_installable_with_fetches] does. A producer
    /// built from such a tree gets its verified NAR.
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

    pub(crate) fn fetcher(&self) -> Option<&'a dyn LockedFetcher> {
        self.fetches.map(|fetches| fetches.fetcher())
    }

    pub(crate) fn enabled(&self) -> bool {
        !matches!(self.mode, Mode::Disabled)
    }

    /// Realize `producer`'s demanded output and return its logical path
    /// and original bytes.
    pub(crate) fn realize_output(
        &mut self,
        root: &LocalFlake,
        producer: &FlakeClosure,
    ) -> Result<(String, SourceSnapshot), BuildError> {
        let fetched = match self.fetches {
            Some(fetches) => fetches.sources(producer)?,
            None => BTreeMap::new(),
        };
        let extra = (!fetched.is_empty()).then_some(Extra::Sources(&fetched));
        let target = Target::source(producer)?;
        match &mut self.mode {
            Mode::Disabled => Err(BuildError::Invalid(
                "import from derivation is disabled".into(),
            )),
            Mode::Realize {
                store,
                cache,
                upstream,
            } => {
                let plan = RecordedPlan::prepare(
                    root,
                    producer,
                    target,
                    store.client,
                    (store.store, store.builds),
                    extra,
                    |key| cache(key),
                )?;
                let (snapshot, receipt) =
                    plan.execute_source_trusted_with_downloads(|url| upstream(url))?;
                let path = receipt.store_path().to_owned();
                self.receipts.push(receipt);
                Ok((path, snapshot))
            }
            Mode::Replay { store, receipts } => {
                let receipt = receipts
                    .iter()
                    .find(|receipt| {
                        receipt.0.inputs.drv == producer.drv_path
                            && receipt.0.inputs.target == target
                    })
                    .ok_or_else(|| {
                        BuildError::Invalid(format!(
                            "no receipt for import from {}^{}",
                            producer.drv_path,
                            target.output()
                        ))
                    })?;
                let (plan, result) = receipt.restore(
                    root,
                    producer,
                    target,
                    store.client,
                    (store.store, store.builds),
                    extra,
                )?;
                let snapshot = plan.capture_source(&result.closure)?;
                Ok((receipt.store_path().to_owned(), snapshot))
            }
        }
    }
}
