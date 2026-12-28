//! Nix's import from derivation: get each output that evaluation reads, from a
//! cache or by building it.
//!
//! Such a build is a local build like any other. [Session::allow_evaluation_builds] decides about
//! it, it runs in the same sandbox, and it leaves its directory in
//! `<root>/local`. The evaluator gets the original bytes of that one output,
//! and can follow links only within the output's own closure.
//!
//! What was built is kept with its receipt, and a later evaluation of the same
//! files verifies and reads that instead. The evaluation itself is not saved. What
//! several outputs need is checked only once in an evaluation, see [State::checked].
//! A package or shell that has the same derivation as an input takes a copy too,
//! see [Session::finished].
use crate::projects::Usage;
use crate::realise::{
    FINISHED, Local, Runtime, Send, Session, Shared, Substituter, and_no_cache, is_fixed_output,
    narinfo_key,
};
use crate::shortcut::Shortcut;
use crate::source::Flake;
use crate::{Error, Result, nix_config};
use jdix_core::FileLock;
use jdix_core::progress::Task;
use jdix_nix_build::{
    BuildCache, BuildDirs, BuildError, CheckedObjects, FetchedSources, FinishedBuilds,
    FlakeClosure, LocalBuildReceipt, LockedFetches, PlanOptions, PublicGoProxy, RecordedPlan,
};
use jdix_nix_eval::verified::{AttributeRequest, EvaluatedAttribute};
use jdix_store::source::SourceSnapshot;
use rustix::fs::FlockOperation;
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Supplies one output, or refuses it.
pub(crate) trait Import {
    fn import(
        &self,
        producer: &FlakeClosure,
    ) -> std::result::Result<(String, SourceSnapshot), BuildError>;
}

/// Gets the outputs that one evaluation of `flake` reads.
pub(crate) struct Imports<'a> {
    session: &'a Session,
    flake: &'a Flake,
    inputs: &'a FetchedSources,
    fetches: &'a LockedFetches<'a, Send>,
    state: RefCell<State>,
    refused: RefCell<Option<Error>>,
    /// Where large locked inputs are, see [crate::shared_inputs].
    shared: Option<PathBuf>,
}

/// From the first output on. The evaluator reads other objects of an output's
/// closure only when it needs them, so the lock that keeps everything in place is
/// held until the evaluation has ended.
#[derive(Default)]
struct State {
    runtime: Option<Runtime>,
    /// Where this evaluation builds, once it had to.
    own: Option<PathBuf>,
    /// The directories that it reads from.
    used: Vec<PathBuf>,
    builds: BuildCache,
    /// What restoring an output checked, so that the next one doesn't do it again: many
    /// need the same large inputs and packages. It ends with this evaluation.
    checked: CheckedObjects,
}

impl<'a> Imports<'a> {
    /// None if evaluation of `flake` may not read any output.
    pub(crate) fn new(
        session: &'a Session,
        flake: &'a Flake,
        inputs: &'a FetchedSources,
        fetches: &'a LockedFetches<'a, Send>,
    ) -> Option<Self> {
        (session.import_from_derivation && enabled_for(flake)).then(|| Self {
            session,
            flake,
            inputs,
            fetches,
            state: RefCell::default(),
            refused: RefCell::default(),
            shared: crate::shared_inputs::directory(&session.root),
        })
    }

    fn get(&self, producer: &FlakeClosure) -> Result<(String, SourceSnapshot)> {
        let session = self.session;
        let output = producer.output_name.as_deref().unwrap_or("out");
        let key = hex::encode(Sha256::digest(serde_json::to_vec(&(
            "jdix-import-v1",
            session.root.as_os_str().as_encoded_bytes(),
            self.flake.snapshot.nar_hash(),
            &producer.attribute,
            &producer.drv_path,
            output,
        ))?));
        if let Some(failed) = session.failed_imports.borrow().get(&key) {
            return Err(Error::msg(failed.clone()));
        }
        let mut state = self.state.borrow_mut();
        let state = &mut *state;
        let runtime = match &mut state.runtime {
            Some(runtime) => runtime,
            none => none.insert(Runtime::open(&session.root, "import")?),
        };
        let identity = format!("import:{key}");
        // Not below, where an error means to build again and replace the record.
        let saved = runtime.usable_for::<Local>(&identity, &*session.report)?;
        match self.restore((runtime, &state.checked), saved, &key, producer) {
            Ok(Some((work, found))) => {
                self.note(&work, producer, output);
                state.used.push(work);
                return Ok(found);
            }
            Ok(None) => {}
            // A record that no longer restores vouches for nothing.
            Err(err) => session
                .report
                .debug(&format!("restoring {}: {err}", producer.drv_path)),
        }
        let work = match &state.own {
            Some(work) => work.clone(),
            None => {
                let work = self.fresh(&key, &state.used)?;
                state.used.push(work.clone());
                state.own.insert(work).clone()
            }
        };
        self.note(&work, producer, output);
        let found = self.build(
            runtime,
            &mut state.builds,
            &work,
            (&identity, &key),
            producer,
        );
        found.inspect_err(|err| {
            let mut failed = session.failed_imports.borrow_mut();
            failed.insert(key, err.to_string());
        })
    }

    fn note(&self, work: &Path, producer: &FlakeClosure, output: &str) {
        Usage::new(self.flake, &producer.attribute, Some(output)).note(work, &*self.session.report);
    }

    /// An empty directory to build in. What an earlier evaluation left under the
    /// name goes, unless this one reads from it, a command that is still going to
    /// build has it, see [Self::finished], it has a finished output, or jdix did not
    /// make it.
    fn fresh(&self, key: &str, used: &[PathBuf]) -> Result<PathBuf> {
        let local = self.session.root.join("local");
        let names = std::iter::once(String::new()).chain(COPIES.map(|n| format!("-{n}")));
        let works = names.map(|copy| local.join(format!("{PREFIX}{key}{copy}")));
        let free: Vec<_> = works
            .filter(|work| !used.contains(work) && crate::old_builds::is_replaceable(work))
            .collect();
        // Whether this build may start is not known yet, and it can fail. So what has a
        // finished output stays, see [Self::replaced]. If all nine have one, the first goes.
        let root = &self.session.root;
        let empty = free
            .iter()
            .find(|work| has_output(root, work).is_ok_and(|has_one| !has_one));
        let work = empty.or(free.first()).cloned().ok_or_else(|| {
            let first = local.join(format!("{PREFIX}{key}"));
            Error::msg(format!("{} and its copies are in use", first.display()))
        })?;
        crate::old_builds::remove(root, &work)?;
        crate::fs::private_dir(&work)?;
        // As for a package: this shows that jdix made it.
        let store = work.join("store");
        crate::fs::private_dir(&jdix_store::state_directory(&store)?)?;
        crate::fs::private_dir(&store)?;
        crate::fs::private_dir(&work.join("builds"))?;
        crate::projects::record(&work, self.flake)?;
        Ok(work)
    }

    /// With `shared` the large locked inputs are there, otherwise in the build's own store.
    fn options<'o>(
        &'o self,
        runtime: &'o Runtime,
        go_proxy: &'o PublicGoProxy,
        shared: Option<&'o Path>,
    ) -> PlanOptions<'o> {
        let mut options = PlanOptions::new()
            .with_public_go_proxy(go_proxy)
            .with_fixed_builders()
            .with_inputs(self.inputs)
            .with_fetches(self.fetches)
            .with_signed_store(&runtime.store);
        if let Some(shared) = shared {
            options = options.with_shared_inputs(shared);
        }
        if let Some(cores) = self.session.settings.cores {
            options = options.with_cores(cores);
        }
        if let Some(max_jobs) = self.session.max_jobs {
            options = options.with_max_jobs(max_jobs);
        }
        options
    }

    /// Verify and read what an earlier evaluation of the same files got.
    /// Nothing is built or sent.
    fn restore(
        &self,
        (runtime, checked): (&Runtime, &CheckedObjects),
        saved: Option<Local>,
        key: &str,
        producer: &FlakeClosure,
    ) -> Result<Option<(PathBuf, (String, SourceSnapshot))>> {
        let Some(saved) = saved else {
            return Ok(None);
        };
        let work = self.session.root.join("local").join(saved.build()?);
        let pin = (saved.pin()).ok_or_else(|| Error::msg("invalid jdix receipt"))?;
        let receipt = LocalBuildReceipt::open(&receipt(&work, key), pin)?;
        let go_proxy = PublicGoProxy::undecided();
        // An earlier version left large inputs with the build, and no list that would keep
        // shared ones.
        let shared = self.shared.as_deref();
        let shared = shared.filter(|_| crate::shared_inputs::are_noted(&work));
        let snapshot = receipt.replay_source(
            &self.flake.snapshot,
            producer,
            &self.session.client.borrow(),
            BuildDirs::new(&work.join("store"), &work.join("builds")),
            self.options(runtime, &go_proxy, shared)
                .with_checked_objects(checked),
        )?;
        self.finished(&receipt, &work);
        Ok(Some((work, (receipt.store_path().to_owned(), snapshot))))
    }

    /// Let later builds of this session take what `receipt` has. The runtime lock is
    /// held here, but not until they do.
    fn finished(&self, receipt: &LocalBuildReceipt, work: &Path) {
        // Without the lock, a collection could only make them build it again.
        if let Ok(dir) = std::fs::File::open(work)
            && rustix::fs::flock(&dir, FlockOperation::NonBlockingLockShared).is_ok()
        {
            let lock = FileLock::held(dir);
            let mut reading = self.session.reading.borrow_mut();
            reading.insert(work.to_owned(), lock);
        }
        let mut finished = self.session.finished.borrow_mut();
        finished.add(self.flake, receipt, &work.join("builds"));
    }

    fn build(
        &self,
        runtime: &Runtime,
        builds: &mut BuildCache,
        work: &Path,
        (identity, key): (&str, &str),
        producer: &FlakeClosure,
    ) -> Result<(String, SourceSnapshot)> {
        let session = self.session;
        let earlier = session.earlier(self.flake)?;
        let go_proxy = PublicGoProxy::undecided();
        let options = self
            .options(runtime, &go_proxy, self.shared.as_deref())
            .with_earlier_builds(&earlier);
        let (store, build) = (work.join("store"), work.join("builds"));
        let name = crate::realise::short_name(&producer.drv_path);
        let task = Task::start(format!("planning {name} for evaluation"));
        let output = producer.output_name.as_deref().unwrap_or("out");
        let logical = producer.outputs().get(output);
        let fixed = logical.filter(|_| is_fixed_output(producer, output));
        let plan = |substituter: &Substituter, hidden: Option<&str>| {
            session.repairing(&runtime.store, || {
                RecordedPlan::for_source_concurrent(
                    &self.flake.snapshot,
                    producer,
                    &session.client.borrow(),
                    BuildDirs::new(&store, &build),
                    options,
                    |key: &str| {
                        if hidden == Some(key) {
                            return Err(std::io::ErrorKind::NotFound.into());
                        }
                        substituter.get(key)
                    },
                )
            })
        };
        let done = |substituter: Substituter, recorded: &Result<RecordedPlan>| {
            if let Ok(recorded) = recorded {
                substituter.keep_narinfos_of(recorded.plan(), &*session.report);
            }
            substituter.flush_debug(&*session.report);
        };
        // Whether the source of the fixed output is needed, as no cache has it.
        let needs_source = |recorded: &RecordedPlan| {
            let plan = recorded.plan();
            let mut needed = plan.fetches().iter().chain(plan.builds());
            needed.any(|drv| *drv == producer.drv_path)
        };
        let mut execute = |mut recorded: RecordedPlan| -> Result<_> {
            crate::shared_inputs::note(work, recorded.plan().shared_inputs())?;
            recorded.take_finished(&session.finished.borrow().of(self.flake))?;
            crate::realise::warn_damaged(&*session.report, recorded.plan());
            session.warn_refused_by(recorded.plan(), fixed.map(String::as_str));
            session.allow_evaluation_builds(self.flake, recorded.plan())?;
            let got = session.announce_reused(recorded.plan());
            let shared = Shared::new(build_name(work)?, recorded.plan());
            let mut send = session.sender();
            // An earlier build of this evaluation can have left it. If this one is
            // interrupted, a half download is no altered one.
            crate::realise::remove_tree(&work.join(FINISHED))?;
            let (snapshot, built) = session.asking_for_go_modules(self.flake, |ask| {
                recorded.execute_source_trusted_choosing(builds, |request| send(request), ask)
            })?;
            session.remember_got(got);
            Ok((snapshot, built, shared))
        };

        let mut substituter = session.substituter();
        substituter.shortcut = fixed.and_then(|logical| session.shortcut(logical));
        let shortcut = substituter.shortcut.clone();
        let narinfo = fixed.and_then(|logical| narinfo_key(logical));
        // What was downloaded here comes before any cache.
        let here = fixed.is_some_and(|logical| earlier.may_have(logical));
        let mut recorded = plan(&substituter, narinfo.as_deref().filter(|_| here));
        let found = shortcut.as_ref().is_some_and(Shortcut::found);
        let failure = shortcut.map(|shortcut| shortcut.failure());
        let failure = failure.unwrap_or_default();
        let again = here || failure.reason.is_some();
        let mut refused = failure.reason;
        // If the caches fail for a fixed output, its source does as well: the pinned hash
        // protects the result. So plan as if no cache had it, unless they failed for
        // something that its source needs. If they have an entry for it, they were only
        // asked for what that refers to.
        if let Err(err) = &recorded
            && !here
            && (found || !substituter.others_failed())
            && let Some(narinfo) = &narinfo
        {
            let reason = err.to_string();
            let without = plan(&substituter, Some(narinfo));
            // The same error twice is not about the entry for the fixed output.
            if !matches!(&without, Err(err) if err.to_string() == reason) {
                refused = Some(reason);
                recorded = without;
            }
        }
        let refused_by = |recorded: &RecordedPlan| {
            let refused = recorded.plan().refused_from_cache();
            fixed.and_then(|logical| refused.get(logical).cloned())
        };
        match &recorded {
            // One cache can fail and another one have it.
            Ok(found) if !needs_source(found) => refused = None,
            Ok(found) => refused = refused_by(found).or(refused),
            Err(_) => {}
        }
        done(substituter, &recorded);
        if let (Some(logical), Some(reason)) = (fixed, &refused) {
            session.warn_refused(logical, reason, !again || failure.new);
        }
        let result = recorded.and_then(|recorded| {
            task.finish();
            execute(recorded)
        });
        let (snapshot, built, shared) = match (result, refused) {
            // Its source failed too. So the caches get their usual attempts, but only once in
            // a session if they fail.
            (Err(err), refused) if here || refused.is_some() => {
                if !here && (!again || session.failing.gave_up()) {
                    return Err(match refused {
                        Some(refused) => and_no_cache(err, &refused),
                        None => err,
                    });
                }
                let mut substituter = session.substituter();
                if here {
                    substituter.shortcut = fixed.and_then(|logical| session.last_attempt(logical));
                }
                let shortcut = substituter.shortcut.clone();
                let recorded = plan(&substituter, None);
                done(substituter, &recorded);
                let recorded = match recorded {
                    Ok(recorded) => recorded,
                    Err(reason) => {
                        session.failing.give_up();
                        return Err(and_no_cache(err, &reason.to_string()));
                    }
                };
                if needs_source(&recorded) {
                    let failure = || shortcut?.failure().reason;
                    return Err(match refused_by(&recorded).or_else(failure) {
                        Some(refused) => and_no_cache(err, &refused),
                        None => err,
                    });
                }
                execute(recorded).map_err(|cache| and_no_cache(err, &cache.to_string()))?
            }
            (result, _) => result?,
        };
        let path = built.store_path().to_owned();
        self.finished(&built, work);
        let pin = built.publish(&receipt(work, key))?;
        // Only a warning about a damaged download depends on it.
        let _ = std::fs::write(work.join(FINISHED), "");
        let old = runtime.read_for::<Local>(identity).ok().flatten();
        runtime.publish_for(identity, &Local::imported(pin, shared))?;
        if let Some(old) = old
            && let Err(err) = self.replaced(&old, work)
        {
            let message = format!("deleting an old build of {}: {err}", producer.drv_path);
            session.report.debug(&message);
        }
        Ok((path, snapshot))
    }

    /// Delete the directory of `old`, whose output `work` has now, unless a command or
    /// the record of another output needs it.
    fn replaced(&self, old: &Local, work: &Path) -> Result<()> {
        let root = &self.session.root;
        let name = old.build()?;
        let dir = root.join("local").join(name);
        if dir != work
            && is_import(name)
            && crate::old_builds::is_replaceable(&dir)
            && !has_output(root, &dir)?
        {
            crate::old_builds::remove(root, &dir)?;
        }
        Ok(())
    }
}

/// How the directory in `<root>/local` of what an evaluation built starts.
const PREFIX: &str = "import-";

/// The numbers at the end of the names, if directories without one are in use.
const COPIES: std::ops::RangeInclusive<u8> = 2..=9;

/// Whether `name` is that of such a directory.
pub(crate) fn is_import(name: &str) -> bool {
    let key = name.strip_prefix(PREFIX);
    let Some(key) = key else { return false };
    let copy = COPIES
        .into_iter()
        .find_map(|n| key.strip_suffix(&format!("-{n}")));
    crate::projects::is_digest(copy.unwrap_or(key))
}

/// Remove the records in `root` of what the directory `name` had, which is in `work`
/// now. A record can be of another directory by now, and stays then. The caller holds
/// the runtime lock.
pub(crate) fn forget(root: &Path, name: &str, work: &Path) -> Result<()> {
    for key in receipts(work)? {
        let identity = format!("import:{key}");
        if let Some(saved) = Runtime::read_in::<Local>(root, &identity)?
            && saved.build()? == name
        {
            Runtime::remove_in(root, &identity)?;
        }
    }
    Ok(())
}

/// What the evaluations of one session built or restored, by the contents of the flake
/// that it was for. No other flake gets any of it: whoever knows the hash of a download
/// gets its contents from here, which can be private.
#[derive(Default)]
pub(crate) struct Finished(BTreeMap<String, (FinishedBuilds, Vec<PathBuf>)>);

impl Finished {
    fn add(&mut self, flake: &Flake, receipt: &LocalBuildReceipt, builds: &Path) {
        let (finished, dirs) = self
            .0
            .entry(flake.snapshot.nar_hash().to_owned())
            .or_default();
        finished.add(receipt, builds);
        if !dirs.iter().any(|dir| dir == builds) {
            dirs.push(builds.to_owned());
        }
    }

    /// The builds that `flake` can take.
    pub(crate) fn of(&self, flake: &Flake) -> FinishedBuilds {
        let found = self.0.get(flake.snapshot.nar_hash());
        found
            .map(|(finished, _)| finished.clone())
            .unwrap_or_default()
    }

    /// Where they are, with the downloads that they needed.
    pub(crate) fn dirs(&self, flake: &Flake) -> Vec<PathBuf> {
        let found = self.0.get(flake.snapshot.nar_hash());
        found.map(|(_, dirs)| dirs.clone()).unwrap_or_default()
    }
}

fn receipt(work: &Path, key: &str) -> PathBuf {
    work.join(format!("receipt-{key}.json"))
}

/// Whether a record in `root` says that its output is in `work`. The caller holds the
/// runtime lock.
fn has_output(root: &Path, work: &Path) -> Result<bool> {
    let name = build_name(work)?;
    for key in receipts(work)? {
        if let Some(saved) = Runtime::read_in::<Local>(root, &format!("import:{key}"))?
            && saved.build()? == name
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// An error if a record of what is finished in `work` can't be read. It may be of a later
/// version, which can still use the directory.
pub(crate) fn check_records(root: &Path, work: &Path) -> Result<()> {
    for key in receipts(work)? {
        Runtime::read_in::<Local>(root, &format!("import:{key}"))?;
    }
    Ok(())
}

/// The keys of the outputs that are finished in `work`. None if there is no directory.
fn receipts(work: &Path) -> std::io::Result<Vec<String>> {
    let entries = match std::fs::read_dir(work) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut keys = Vec::new();
    for entry in entries {
        let file = entry?.file_name();
        let key = file.to_str().and_then(|file| file.strip_prefix("receipt-"));
        keys.extend(
            key.and_then(|key| key.strip_suffix(".json"))
                .map(str::to_owned),
        );
    }
    Ok(keys)
}

fn build_name(work: &Path) -> Result<String> {
    let name = work.file_name().and_then(|name| name.to_str());
    Ok(name
        .ok_or_else(|| Error::msg("invalid build directory"))?
        .to_owned())
}

impl Import for Imports<'_> {
    fn import(
        &self,
        producer: &FlakeClosure,
    ) -> std::result::Result<(String, SourceSnapshot), BuildError> {
        self.get(producer).map_err(|err| {
            let output = producer.output_name.as_deref().unwrap_or("out");
            let text = format!(
                "cannot get '{}^{output}', which evaluation reads: {err}",
                producer.drv_path
            );
            *self.refused.borrow_mut() = Some(match err {
                Error::Unsupported(_) => Error::Unsupported(text.clone()),
                Error::Msg(_) => Error::msg(text.clone()),
            });
            BuildError::Invalid(text)
        })
    }
}

/// Refuses every output, and remembers that one was wanted.
#[derive(Default)]
pub(crate) struct Later(Cell<bool>);

impl Later {
    pub(crate) fn wanted(&self) -> bool {
        self.0.get()
    }
}

impl Import for Later {
    fn import(
        &self,
        _: &FlakeClosure,
    ) -> std::result::Result<(String, SourceSnapshot), BuildError> {
        self.0.set(true);
        Err(BuildError::Unsupported("a build on this thread".into()))
    }
}

/// Whether `flake` leaves import from derivation on. A flake can turn it off for
/// itself without trust, but never on for a session.
pub(crate) fn enabled_for(flake: &Flake) -> bool {
    nix_config::read(flake)
        .get("allow-import-from-derivation")
        .is_none_or(|value| value != "false")
}

impl Session {
    /// What [Self::flake_error] says, or why an output was refused.
    pub(crate) fn evaluation_error(
        &self,
        flake: &Flake,
        err: BuildError,
        imports: Option<Imports<'_>>,
    ) -> Error {
        let refused = imports.and_then(|imports| imports.refused.into_inner());
        let err = self.flake_error(flake, err);
        refused.unwrap_or(err)
    }

    /// Evaluate an attribute of an open flake, as
    /// [jdix_nix_build::LocalFlake::evaluate_attribute] does. With
    /// [Self::import_from_derivation] this gets the outputs of derivations that
    /// evaluation reads, and so can build.
    pub fn evaluate_attribute(
        &self,
        flake: &Flake,
        inputs: &FetchedSources,
        request: AttributeRequest<'_>,
        fetches: &LockedFetches<'_, Send>,
    ) -> Result<EvaluatedAttribute> {
        let (snapshot, system) = (&flake.snapshot, self.system());
        let imports = Imports::new(self, flake, inputs, fetches);
        let evaluated = match &imports {
            Some(imports) => snapshot.evaluate_attribute_with_imports_trusted(
                inputs,
                &system,
                request,
                Some(fetches),
                |producer| imports.import(producer),
            ),
            None => snapshot.evaluate_attribute(inputs, &system, request, Some(fetches)),
        };
        let evaluated = evaluated.map_err(|err| self.evaluation_error(flake, err, imports))?;
        self.report_separate(flake);
        Ok(evaluated)
    }
}
