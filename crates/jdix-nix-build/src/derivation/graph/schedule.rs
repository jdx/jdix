//! Run a graph's nodes, one at a time or several builds at once.
//!
//! Both walks give each node only the outputs of its own dependencies, keep
//! a receipt of every build that succeeded and report the results in graph
//! order. They differ only in when a node may start.

use super::{BUILDING, BuildCache, BuildGraph, Limits, MaxJobs, Node, Recipe, edge};
use crate::derivation::fixed::{Fetcher, Fixed, FixedSource};
use crate::derivation::store::{Built, Context, Pool, StoreOutputs, StorePlan, is_stopped, nix32};
use crate::derivation::{Derivation, STORE};
use crate::output::nar_digest;
use crate::{BuildError, Input, LocalObject};
use BuildError::{Invalid, Unsupported};
use jdix_core::checks;
use jdix_core::progress::{self, Task};
use jdix_core::unavailable::is_unavailable;
use sha2::Sha256;
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::num::NonZeroU32;
use std::panic::resume_unwind;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError, RwLock};
use std::thread;

/// A node's outputs, with a fixed output's source.
type NodeOutputs = (StoreOutputs, Option<FixedSource>);

/// What a successful build leaves in a [BuildCache].
#[derive(Debug, Clone)]
pub(super) struct Receipt {
    /// The NAR hash of every output, by output name.
    nar_hashes: BTreeMap<String, String>,
    /// What a recorded execution lists for this build, so that a later one
    /// that reuses the directory can list it too. `None` if the build ran
    /// without recording.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    records: Option<Vec<crate::LocalBuild>>,
}

/// One node's result.
pub(super) struct Done {
    outputs: StoreOutputs,
    /// Where a fixed output came from.
    source: Option<FixedSource>,
    /// A build's receipt, also one that was reused.
    receipt: Option<Receipt>,
}

/// The objects realized so far, and which one each output edge names.
pub(super) struct Walk<'g> {
    graph: &'g BuildGraph,
    pool: Pool,
    built: BTreeMap<Input, String>,
}

impl<'g> Walk<'g> {
    fn new(graph: &'g BuildGraph) -> Self {
        Self {
            graph,
            pool: graph.pool.clone(),
            built: BTreeMap::new(),
        }
    }

    /// The object bound to each of the node's own edges.
    fn bindings(&self, node: &Node) -> BTreeMap<Input, String> {
        node.edges
            .iter()
            .map(|key| {
                let leaf = self.graph.leaves.get(key);
                let path = leaf.unwrap_or_else(|| &self.built[key]);
                (key.clone(), path.clone())
            })
            .collect()
    }

    /// Plan a build once all its dependencies are here.
    fn plan(
        &self,
        node: &Node,
        drv: &Derivation,
        sandboxed: bool,
        cores: u32,
    ) -> Result<StorePlan, BuildError> {
        let context = Context {
            builds: &self.graph.builds,
            pool: &self.pool,
            sandbox_paths: &self.graph.sandbox_paths,
            sandboxed,
            cores: Some(cores),
        };
        // Only this recipe and its own closure affect its key, never
        // unrelated siblings or the input document's map ordering.
        let identity = serde_json::to_vec(&("graph-v2", &node.name, drv))?;
        let mut plan = StorePlan::prepare(drv, &identity, &context, &self.bindings(node))?;
        plan.keep(node.kept.clone(), &self.pool)?;
        #[cfg(target_os = "linux")]
        {
            plan.network = self.graph.network.clone();
        }
        Ok(plan)
    }

    /// A fixed output's inputs. The pool may hold an object staged for
    /// another node, which is not this one's input.
    pub(super) fn sources(&self, node: &Node) -> Result<Pool, BuildError> {
        self.pool.only(self.bindings(node).values())
    }

    /// Check a node's outputs against the pinned hashes, then hand them to
    /// the nodes that depend on it.
    fn finish(&mut self, node: &Node, outputs: &StoreOutputs) -> Result<(), BuildError> {
        for output in outputs.values() {
            for object in std::iter::once(&output.object).chain(&output.runtime_closure) {
                if let Some(expected) = self.graph.pinned_outputs.get(&object.store_path)
                    && &object.nar_hash != expected
                {
                    return Err(Invalid(format!(
                        "realized object {} has NAR hash {}, expected {expected} from evaluation",
                        object.store_path, object.nar_hash
                    )));
                }
            }
        }
        for (name, output) in outputs {
            self.pool.insert(output.object.clone())?;
            for key in node.aliases.iter().chain([&node.name]) {
                self.built
                    .insert(edge(key, name), output.object.store_path.clone());
            }
        }
        Ok(())
    }
}

impl BuildCache {
    fn is_recording(&self) -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return self.recording.is_some();
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        false
    }

    /// List every build of a finished graph, in graph order, and return the
    /// nodes' outputs.
    fn finish(&mut self, nodes: Vec<Done>) -> Vec<NodeOutputs> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(recording) = &mut self.recording {
            let receipts = nodes.iter().filter_map(|node| node.receipt.as_ref());
            recording.extend(
                receipts
                    .filter_map(|r| r.records.as_ref())
                    .flatten()
                    .cloned(),
            );
        }
        nodes
            .into_iter()
            .map(|node| (node.outputs, node.source))
            .collect()
    }
}

impl BuildGraph {
    /// How many of this graph's nodes are builds, not fixed outputs.
    pub(super) fn builds(&self) -> usize {
        let build = |node: &&Node| matches!(node.recipe, Recipe::Build(_));
        self.nodes.iter().filter(build).count()
    }

    /// The builds that a run in the sandbox takes from `cache`, by name, after
    /// the same audit as there. No builder starts, and nothing is fetched. One
    /// that depends on anything that `cache` lacks is left out.
    pub(super) fn finished(&self, cache: &mut BuildCache) -> BTreeSet<&str> {
        let mut finished = BTreeSet::new();
        let mut walk = Walk::new(self);
        for node in &self.nodes {
            let here = |edge| self.leaves.contains_key(edge) || walk.built.contains_key(edge);
            if !node.edges.iter().all(here) {
                continue;
            }
            let outputs = match &node.recipe {
                Recipe::Fixed(fixed) => walk
                    .sources(node)
                    .and_then(|inputs| self.fetch(node, fixed, &inputs, None, &mut cache.fixed))
                    .map(|done| done.outputs),
                // The number of cores is no part of a recipe.
                Recipe::Build(drv) => walk.plan(node, drv, true, 1).and_then(|plan| {
                    let receipt = cache.receipts.get(&plan.directory);
                    let receipt = receipt.ok_or_else(|| Unsupported("no receipt".into()))?;
                    reuse(&plan, &receipt.nar_hashes)
                }),
            };
            if outputs.is_ok_and(|outputs| walk.finish(node, &outputs).is_ok())
                && matches!(node.recipe, Recipe::Build(_))
            {
                finished.insert(node.name.as_str());
            }
        }
        finished
    }

    /// Put the outputs of builds that `finished` has where this graph's own would
    /// be, and record them in `cache`, so that a run takes them from there.
    /// Returns their names. The name of a derivation covers its recipe and those
    /// of all its inputs, so it is the same build. Each copy is held to the NAR hash
    /// from the receipt and then audited like the result of a run. One that is
    /// missing, damaged or not what evaluation read is built as usual, and so is
    /// all that depends on something that isn't here yet. No builder starts and
    /// nothing is fetched.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn take_finished(
        &self,
        finished: &crate::FinishedBuilds,
        cache: &mut BuildCache,
    ) -> Result<BTreeSet<String>, BuildError> {
        let mut taken = BTreeSet::new();
        if finished.is_empty() {
            return Ok(taken);
        }
        let mut walk = Walk::new(self);
        for node in &self.nodes {
            let here = |edge| self.leaves.contains_key(edge) || walk.built.contains_key(edge);
            if !node.edges.iter().all(here) {
                continue;
            }
            match &node.recipe {
                Recipe::Fixed(fixed) => {
                    if !self.is_earlier(node) {
                        continue;
                    }
                    let inputs = walk.sources(node)?;
                    // A run says what is wrong with it.
                    if let Ok(done) = self.fetch(node, fixed, &inputs, None, &mut cache.fixed) {
                        walk.finish(node, &done.outputs)?;
                    }
                }
                Recipe::Build(drv) => {
                    // The number of cores is no part of a recipe.
                    let plan = walk.plan(node, drv, true, 1)?;
                    let Some((outputs, receipt)) = self.take(node, drv, &plan, finished) else {
                        continue;
                    };
                    walk.finish(node, &outputs)?;
                    cache.receipts.insert(plan.directory.clone(), receipt);
                    taken.insert(node.name.clone());
                }
            }
        }
        Ok(taken)
    }

    /// The first of the `finished` builds of `node` whose
    /// outputs are all there, copied to where `plan` has them.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn take(
        &self,
        node: &Node,
        drv: &Derivation,
        plan: &StorePlan,
        finished: &crate::FinishedBuilds,
    ) -> Option<(StoreOutputs, Receipt)> {
        let full = format!("{STORE}{}", node.name);
        finished.get(&full).iter().find_map(|build| {
            let paths = plan.output_paths();
            if !build.outputs.keys().eq(paths.keys()) {
                return None;
            }
            let mut records = Vec::new();
            for (name, output) in &build.outputs {
                let store_path = format!("{STORE}{}", drv.outputs[name].path);
                let read = self.pinned_outputs.get(&store_path);
                if output.store_path != store_path
                    || read.is_some_and(|read| *read != output.nar_hash)
                {
                    return None;
                }
                records.push(crate::LocalBuild {
                    // What a restore of this plan compares.
                    recipe_id: plan.recipe_id().to_owned(),
                    ..output.clone()
                });
            }
            let nar_hashes: BTreeMap<_, _> = records
                .iter()
                .map(|output| (output.output.clone(), output.nar_hash.clone()))
                .collect();
            // Another run's, which would refuse to share it.
            std::fs::create_dir(&plan.directory).ok()?;
            let copied = paths.iter().all(|(name, path)| {
                let places = build.places(&drv.outputs[name].path);
                places.iter().any(|place| {
                    let copied = crate::output::copy_tree(place, path)
                        .map_err(BuildError::from)
                        .and_then(|()| crate::output::canonicalize(path));
                    let found = copied.and_then(|()| nar_digest::<Sha256>(path));
                    let found = found.map(|digest| nix32(&digest.into()));
                    let same = (found.as_ref()).is_ok_and(|hash| *hash == nar_hashes[name]);
                    if found.is_ok() && !same {
                        // Only a finished build has a receipt.
                        checks::refused(format_args!("{} was altered", place.display()));
                    }
                    if !same {
                        let _ = super::super::store::remove_tree(path);
                    }
                    same
                })
            });
            let outputs = copied.then(|| reuse(plan, &nar_hashes).ok()).flatten();
            let Some(outputs) = outputs else {
                let _ = super::super::store::remove_tree(&plan.directory);
                return None;
            };
            let records = Some(records);
            Some((
                outputs,
                Receipt {
                    nar_hashes,
                    records,
                },
            ))
        })
    }

    /// Realize every node in the sandbox, with as many builds at once as
    /// the limits allow.
    pub(super) fn execute(
        &self,
        cache: &mut BuildCache,
        fetcher: Option<&mut Fetcher<'_>>,
        execute: impl Fn(StorePlan) -> Result<Built, BuildError> + Sync,
    ) -> Result<Vec<NodeOutputs>, BuildError> {
        self.check_environment(cache)?;
        let limits = Limits::new(self.max_jobs, self.cores, self.builds());
        if limits.jobs > 1 {
            self.run_concurrently(BUILDING, cache, fetcher, limits, execute)
        } else {
            self.run_each(BUILDING, cache, fetcher, true, execute)
        }
    }

    /// Realize every node in graph order, one at a time.
    pub(super) fn run_each(
        &self,
        label: &str,
        cache: &mut BuildCache,
        fetcher: Option<&mut Fetcher<'_>>,
        sandboxed: bool,
        execute: impl FnMut(StorePlan) -> Result<Built, BuildError>,
    ) -> Result<Vec<NodeOutputs>, BuildError> {
        let (_, nodes) = self.walk(label, cache, fetcher, sandboxed, None, execute)?;
        Ok(cache.finish(nodes))
    }

    /// Realize every node, or only those at `only`, in graph order, one at a
    /// time. What the nodes at `only` depend on must be among them. The caller
    /// lists the builds of a whole graph with [BuildCache::finish].
    pub(super) fn walk(
        &self,
        label: &str,
        cache: &mut BuildCache,
        mut fetcher: Option<&mut Fetcher<'_>>,
        sandboxed: bool,
        only: Option<&BTreeSet<usize>>,
        mut execute: impl FnMut(StorePlan) -> Result<Built, BuildError>,
    ) -> Result<(Walk<'_>, Vec<Done>), BuildError> {
        self.check_shell(sandboxed)?;
        let one = MaxJobs::Limit(NonZeroU32::MIN);
        let cores = Limits::new(Some(one), self.cores, self.builds()).cores;
        let recording = cache.is_recording();
        let mut walk = Walk::new(self);
        let count = only.map_or(self.nodes.len(), BTreeSet::len);
        let mut nodes = Vec::with_capacity(count);
        let task = Task::counted(label, count as u64);
        for (at, node) in self.nodes.iter().enumerate() {
            if only.is_some_and(|only| !only.contains(&at)) {
                continue;
            }
            task.message(format!("{STORE}{}", node.name));
            let done = match &node.recipe {
                Recipe::Fixed(fixed) => {
                    let inputs = walk.sources(node)?;
                    self.fetch(
                        node,
                        fixed,
                        &inputs,
                        fetcher.as_deref_mut(),
                        &mut cache.fixed,
                    )?
                }
                Recipe::Build(drv) => {
                    let plan = walk.plan(node, drv, sandboxed, cores)?;
                    let directory = plan.directory.clone();
                    let earlier = cache.receipts.get(&directory).cloned();
                    let (outputs, receipt) =
                        build(node, drv, plan, earlier.as_ref(), recording, &mut execute)
                            .inspect_err(|error| {
                                let shown = label == BUILDING || only.is_some();
                                if shown && !is_stopped(error) {
                                    report_failure(&task, node);
                                }
                            })?;
                    cache.receipts.insert(directory, receipt.clone());
                    Done {
                        outputs,
                        source: None,
                        receipt: Some(receipt),
                    }
                }
            };
            walk.finish(node, &done.outputs)?;
            nodes.push(done);
            task.advance(1);
        }
        task.finish();
        Ok((walk, nodes))
    }

    /// Realize every node, up to `limits.jobs` builds at the same time, each
    /// on a thread of its own, and one fixed output on this thread: the
    /// transports of a [Fetcher] can't move to another one. A node starts
    /// once every node it depends on is done, the first in graph order
    /// first.
    ///
    /// The host may refuse some of the threads. The graph still finishes
    /// with fewer, or on this thread alone, one node at a time: a caller
    /// must not take a busy host for a failed build or a bad receipt.
    ///
    /// Once a node fails, no other starts. Those already running finish, so
    /// each either leaves a receipt for a retry or cleans up after itself,
    /// as it does alone. An earlier build that is only gone doesn't stop the
    /// others: one of them can be damaged, and [checks] has to hear of it.
    pub(super) fn run_concurrently(
        &self,
        label: &str,
        cache: &mut BuildCache,
        mut fetcher: Option<&mut Fetcher<'_>>,
        limits: Limits,
        execute: impl Fn(StorePlan) -> Result<Built, BuildError> + Sync,
    ) -> Result<Vec<NodeOutputs>, BuildError> {
        self.check_shell(true)?;
        let recording = cache.is_recording();
        let task = Task::counted(label, self.nodes.len() as u64);
        // Taken with the task running, so what the threads report nests
        // under it.
        let context = progress::context();
        let queue = Queue::new(self, &task, label == BUILDING);
        let walk = RwLock::new(Walk::new(self));
        let receipts = Mutex::new(&mut cache.receipts);
        let fixed = &mut cache.fixed;
        let finish = |node: &Node, done: Done| {
            let mut walk = walk.write().unwrap_or_else(PoisonError::into_inner);
            walk.finish(node, &done.outputs).map(|()| done)
        };
        let run_build = |node: &Node| {
            let Recipe::Build(drv) = &node.recipe else {
                unreachable!("only builds are in this lane")
            };
            let plan = walk.read().unwrap_or_else(PoisonError::into_inner).plan(
                node,
                drv,
                true,
                limits.cores,
            )?;
            let directory = plan.directory.clone();
            let earlier = lock(&receipts).get(&directory).cloned();
            let (outputs, receipt) = build(node, drv, plan, earlier.as_ref(), recording, &execute)
                .inspect_err(|error| {
                    if label != BUILDING && is_gone(error, &directory) {
                        lock(&queue.gone).insert(node.name.clone());
                    }
                })?;
            lock(&receipts).insert(directory, receipt.clone());
            let done = Done {
                outputs,
                source: None,
                receipt: Some(receipt),
            };
            finish(node, done)
        };
        let mut run_fetch = |node: &Node| {
            let Recipe::Fixed(recipe) = &node.recipe else {
                unreachable!("only fixed outputs are in this lane")
            };
            let inputs = walk
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .sources(node)?;
            let done = self.fetch(node, recipe, &inputs, fetcher.as_deref_mut(), fixed)?;
            finish(node, done)
        };
        thread::scope(|scope| {
            let mut threads = Vec::new();
            // A single job at a time needs no other thread.
            let wanted = match limits.jobs {
                1 => 0,
                jobs => jobs.min(self.builds()),
            };
            for _ in 0..wanted {
                let (queue, context, run_build) = (&queue, context.as_ref(), &run_build);
                let spawned = thread::Builder::new()
                    .name("jdix-build".into())
                    .stack_size(limits.stack)
                    .spawn_scoped(scope, move || {
                        progress::enter(context, || queue.work(&[Lane::Build], run_build));
                    });
                match spawned {
                    Ok(thread) => threads.push(thread),
                    Err(_) => break,
                }
            }
            if threads.is_empty() {
                queue.work(&[Lane::Build, Lane::Fetch], |node| match node.recipe {
                    Recipe::Build(_) => run_build(node),
                    Recipe::Fixed(_) => run_fetch(node),
                });
            } else {
                queue.work(&[Lane::Fetch], run_fetch);
            }
            // Joined here so that a panic in a build keeps its own message.
            for thread in threads {
                if let Err(panic) = thread.join() {
                    resume_unwind(panic);
                }
            }
        });
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            cache.only_gone = queue.only_gone();
        }
        let nodes = queue.finish()?;
        task.finish();
        Ok(cache.finish(nodes))
    }

    /// Refuse a graph whose builders need a `/bin/sh` the sandbox lacks,
    /// before any of them starts.
    fn check_shell(&self, sandboxed: bool) -> Result<(), BuildError> {
        if sandboxed
            && !self.sandbox_paths.contains_key("/bin/sh")
            && self
                .nodes
                .iter()
                .any(|node| matches!(&node.recipe, Recipe::Build(drv) if drv.builder == "/bin/sh"))
        {
            return Err(Unsupported(
                "builder /bin/sh requires sandbox /bin/sh".into(),
            ));
        }
        Ok(())
    }

    fn fetch(
        &self,
        node: &Node,
        fixed: &Fixed,
        inputs: &Pool,
        fetcher: Option<&mut Fetcher<'_>>,
        receipts: &mut BTreeMap<PathBuf, (LocalObject, FixedSource)>,
    ) -> Result<Done, BuildError> {
        let earlier = self.earlier.get(&fixed.out).map(PathBuf::as_path);
        let from = (node.alternatives.as_slice(), earlier);
        let (output, source) = fixed.realize(from, &self.builds, inputs, fetcher, receipts)?;
        Ok(Done {
            outputs: BTreeMap::from([("out".to_owned(), output)]),
            source: Some(source),
            receipt: None,
        })
    }
}

/// Whether the audit of an earlier build in `directory` failed only because that
/// directory isn't there at all. One without its output is damaged.
fn is_gone(error: &BuildError, directory: &std::path::Path) -> bool {
    let missing = |error: &std::io::Error| error.kind() == ErrorKind::NotFound;
    matches!(error, BuildError::Io(error) if missing(error))
        && directory.symlink_metadata().is_err_and(|e| missing(&e))
}

/// Tell [checks] about an error that says, or may say, that something was wrong. What
/// could not be had, built or supported isn't. `gone` is from [is_gone].
fn note_failed_check(name: &str, error: &BuildError, gone: bool) {
    match error {
        _ if is_stopped(error) => {}
        BuildError::Io(source) if gone => {
            checks::missing(format_args!("{STORE}{name}: {source}"));
        }
        // Most of these are about not getting an answer, with any kind.
        BuildError::Fetch { source, .. }
        | BuildError::Cache(jdix_store::Error::Fetch { source, .. }) => {
            let wrong = matches!(
                source.kind(),
                ErrorKind::InvalidData | ErrorKind::UnexpectedEof
            );
            // A server that only closed the connection has the second kind, too.
            if wrong && !is_unavailable(source) {
                checks::refused(format_args!("{STORE}{name}: {error}"));
            }
        }
        BuildError::Io(source) | BuildError::Cache(jdix_store::Error::Store { source, .. }) => {
            if source.kind() != ErrorKind::Unsupported {
                checks::judge(format_args!("{STORE}{name}"), source);
            }
        }
        Unsupported(_)
        | BuildError::Failed(_)
        | BuildError::Reference { .. }
        | BuildError::Sandbox(_) => {}
        _ => checks::refused(format_args!("{STORE}{name}: {error}")),
    }
}

/// Say which build failed: errors such as a builder's exit status don't,
/// and with several builds running, the log around them doesn't either.
fn report_failure(task: &Task, node: &Node) {
    task.log(format!("{STORE}{} failed to build", node.name));
}

/// Reuse the build that `earlier` describes, or run the plan.
fn build(
    node: &Node,
    drv: &Derivation,
    plan: StorePlan,
    earlier: Option<&Receipt>,
    recording: bool,
    execute: impl FnOnce(StorePlan) -> Result<Built, BuildError>,
) -> Result<(StoreOutputs, Receipt), BuildError> {
    if let Some(earlier) = earlier {
        let outputs = reuse(&plan, &earlier.nar_hashes)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if recording && earlier.records.is_none() {
            // A receipt must list every build of its graph.
            return Err(Invalid(
                "cannot record a build reused from an unrecorded run".into(),
            ));
        }
        return Ok((outputs, earlier.clone()));
    }
    let result = execute(plan)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let records = if recording {
        // keep() always leaves at least one effective output.
        let (_, first) = result
            .outputs
            .first_key_value()
            .ok_or_else(|| Invalid("no local outputs".into()))?;
        let records = result
            .nar_hashes
            .iter()
            .map(|(output, hash)| crate::LocalBuild {
                drv: format!("{STORE}{}", node.name),
                output: output.clone(),
                store_path: format!("{STORE}{}", drv.outputs[output].path),
                recipe_id: first.recipe_id.clone(),
                nar_hash: hash.clone(),
            })
            .collect();
        Some(records)
    } else {
        None
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = (node, drv, recording);
    let receipt = Receipt {
        nar_hashes: result.nar_hashes,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        records,
    };
    Ok((result.outputs, receipt))
}

/// Audit a receipt's outputs again. Each must still have its NAR hash.
/// An output that is missing or changed is named as such. Any other
/// failure of the audit keeps its own error.
fn reuse(
    plan: &StorePlan,
    expected: &BTreeMap<String, String>,
) -> Result<StoreOutputs, BuildError> {
    for (name, path) in plan.output_paths() {
        let hash = nar_digest::<Sha256>(&path).map(|digest| nix32(&digest.into()));
        if hash.ok().as_ref() != expected.get(&name) {
            return Err(BuildError::Output(path));
        }
    }
    Ok(plan.audit()?.outputs)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic stops the queue, and nothing is read from it after that.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The threads a node can run on.
#[derive(Clone, Copy)]
enum Lane {
    /// A thread of its own.
    Build,
    /// The thread that has the [Fetcher].
    Fetch,
}

impl Lane {
    fn of(node: &Node) -> Self {
        match node.recipe {
            Recipe::Build(_) => Self::Build,
            Recipe::Fixed(_) => Self::Fetch,
        }
    }
}

/// Which nodes can start, for the threads that run them.
struct Queue<'g> {
    nodes: &'g [Node],
    /// The nodes that use each node's outputs.
    dependents: Vec<Vec<usize>>,
    task: &'g Task,
    /// The walk runs builders, whose failures the log names.
    builds: bool,
    state: Mutex<State>,
    changed: Condvar,
    /// The names of the nodes that failed as their earlier build [is gone](is_gone).
    gone: Mutex<BTreeSet<String>>,
}

struct State {
    /// How many nodes each node still waits for.
    waiting: Vec<usize>,
    /// Nodes that can start, by [Lane].
    ready: [BTreeSet<usize>; 2],
    /// How many nodes of each [Lane] have not started.
    left: [usize; 2],
    /// Nodes that started, oldest first.
    running: Vec<usize>,
    done: Vec<Option<Done>>,
    /// Nothing starts any more.
    stopped: bool,
    /// The failed node that comes first in graph order.
    failed: Option<(usize, BuildError)>,
}

impl State {
    /// Keep the failure that is first in graph order.
    fn fail(&mut self, at: usize, error: BuildError) {
        if self.failed.as_ref().is_none_or(|(first, _)| at < *first) {
            self.failed = Some((at, error));
        }
    }

    /// Whether what is left waits for a node that failed.
    fn is_stuck(&self) -> bool {
        self.failed.is_some()
            && self.running.is_empty()
            && self.ready.iter().all(BTreeSet::is_empty)
    }
}

impl<'g> Queue<'g> {
    fn new(graph: &'g BuildGraph, task: &'g Task, builds: bool) -> Self {
        let nodes = &graph.nodes;
        let index = graph.index();
        let mut dependents = vec![Vec::new(); nodes.len()];
        let mut state = State {
            waiting: Vec::with_capacity(nodes.len()),
            ready: Default::default(),
            left: [0; 2],
            running: Vec::new(),
            done: nodes.iter().map(|_| None).collect(),
            stopped: false,
            failed: None,
        };
        for (at, node) in nodes.iter().enumerate() {
            // A bound output is here already, even one of a local node.
            let needs: BTreeSet<usize> = node
                .edges
                .iter()
                .filter(|edge| !graph.leaves.contains_key(edge))
                .map(|edge| match edge {
                    Input::Output { drv, .. } => index[drv.as_str()],
                    Input::Source(name) => unreachable!("validated source {name} is bound"),
                })
                .collect();
            state.waiting.push(needs.len());
            let lane = Lane::of(node) as usize;
            state.left[lane] += 1;
            if needs.is_empty() {
                state.ready[lane].insert(at);
            }
            for need in needs {
                dependents[need].push(at);
            }
        }
        Self {
            nodes,
            dependents,
            task,
            builds,
            state: Mutex::new(state),
            changed: Condvar::new(),
            gone: Mutex::default(),
        }
    }

    /// Run these lanes' nodes until none is left that can start, or one failed.
    fn work(&self, lanes: &[Lane], mut run: impl FnMut(&Node) -> Result<Done, BuildError>) {
        /// Lets the other threads end when a node panics.
        struct StopOnPanic<'q, 'g>(&'q Queue<'g>);
        impl Drop for StopOnPanic<'_, '_> {
            fn drop(&mut self) {
                if thread::panicking() {
                    self.0.stop();
                }
            }
        }
        let _guard = StopOnPanic(self);
        while let Some(at) = self.start(lanes) {
            let result = run(&self.nodes[at]);
            self.end(at, result);
        }
    }

    /// Wait for a node of these lanes that can start.
    fn start(&self, lanes: &[Lane]) -> Option<usize> {
        let mut state = lock(&self.state);
        loop {
            if state.stopped
                || state.is_stuck()
                || lanes.iter().all(|&lane| state.left[lane as usize] == 0)
            {
                return None;
            }
            let first = lanes
                .iter()
                .filter_map(|&lane| Some((*state.ready[lane as usize].first()?, lane)))
                .min_by_key(|&(at, _)| at);
            if let Some((at, lane)) = first {
                state.ready[lane as usize].remove(&at);
                state.left[lane as usize] -= 1;
                state.running.push(at);
                self.show(at);
                return Some(at);
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn end(&self, at: usize, result: Result<Done, BuildError>) {
        let mut state = lock(&self.state);
        let shown = state.running.last() == Some(&at);
        state.running.retain(|running| *running != at);
        match result {
            Ok(done) => {
                state.done[at] = Some(done);
                for &dependent in &self.dependents[at] {
                    state.waiting[dependent] -= 1;
                    if state.waiting[dependent] == 0 {
                        let lane = Lane::of(&self.nodes[dependent]) as usize;
                        state.ready[lane].insert(dependent);
                    }
                }
                self.task.advance(1);
                // Never name a finished node while others still run.
                if shown
                    && !state.stopped
                    && let Some(&latest) = state.running.last()
                {
                    self.show(latest);
                }
            }
            Err(error) => {
                let stopped = is_stopped(&error);
                // Before another node's failure can hide it.
                let name = &self.nodes[at].name;
                let gone = lock(&self.gone).contains(name);
                note_failed_check(name, &error, gone);
                // Before the lock is free, or another thread could start a
                // node while this one reports the failure.
                state.fail(at, error);
                state.stopped |= !gone;
                drop(state);
                self.changed.notify_all();
                if self.builds && !stopped && matches!(self.nodes[at].recipe, Recipe::Build(_)) {
                    report_failure(self.task, &self.nodes[at]);
                }
                return;
            }
        }
        drop(state);
        self.changed.notify_all();
    }

    /// Once the work has ended: whether there were failures, and each was an earlier
    /// build that is gone.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn only_gone(&self) -> bool {
        let state = lock(&self.state);
        state.failed.is_some() && !state.stopped
    }

    /// Start nothing more.
    fn stop(&self) {
        lock(&self.state).stopped = true;
        self.changed.notify_all();
    }

    fn show(&self, at: usize) {
        self.task.message(format!("{STORE}{}", self.nodes[at].name));
    }

    /// Every node's result in graph order, or the first failure.
    fn finish(self) -> Result<Vec<Done>, BuildError> {
        let state = self
            .state
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((_, error)) = state.failed {
            return Err(error);
        }
        Ok(state
            .done
            .into_iter()
            .map(|done| done.expect("every node ran"))
            .collect())
    }
}
