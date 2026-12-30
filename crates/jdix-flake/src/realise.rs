//! Evaluate an installable and realise it: signed substitution first, then a
//! sandboxed local build, each relocated into a private prefix under the
//! jdix root. Identity paths stay `/nix/store/...`; the paths a user opens
//! are the relocated ones.
use crate::batch::Evaluated;
use crate::cache::Cache;
use crate::failure::Failure;
use crate::flakeref::FlakeRef;
#[cfg(feature = "http")]
use crate::http::Http;
use crate::imports::{Import, Imports};
use crate::narinfos::Narinfos;
use crate::nix_config;
use crate::remotes::Remotes;
use crate::shortcut::{Failing, Shortcut};
use crate::source::{self, Flake, RemoteInfo};
use crate::transport::{Backend, RetryState, SendBody, Transport};
use crate::waiting::Patience;
use crate::{Error, Reporter, Result, Settings, TrustPolicy};
use jdix_core::FileLock;
use jdix_core::progress::Task;
use jdix_core::redact;
use jdix_nix_build::activation::{ActivationCache, Miss, Reuse};
use jdix_nix_build::{
    AppProgram, BuildError, ClosurePlan, ClosureProfile, EarlierBuilds, FetchedSources,
    GoProxyRequest, Installable, LocalBuildReceipt, LockedFetchPolicy, LockedFetcher,
    LockedFetches, PlanOptions, PublicGoProxy, Request, ResolvedInstallable, SandboxCheck,
    SubstitutionReceipt, check_sandbox, printable_text,
};
use jdix_nix_eval::verified::FlakeClosure;
use jdix_relocate::{Report, SharedObjects};
use jdix_store::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

/// The transport for locked inputs: HTTPS responses streamed as they arrive.
pub type Send = Box<dyn FnMut(&Request<'_>) -> io::Result<SendBody> + std::marker::Send>;

pub(crate) const MAX_RECEIPT: u64 = 32 << 20;
const ID_LEN: usize = 2;

/// Everything a command needs to evaluate and realise.
pub struct Session {
    pub settings: Settings,
    pub report: Box<dyn Reporter>,
    pub(crate) trust: Box<dyn TrustPolicy>,
    #[cfg(feature = "http")]
    pub http: Http,
    transport: Option<Arc<dyn Transport>>,
    pub client: RefCell<Client>,
    pub substituters: RefCell<Vec<String>>,
    /// Applied `nixConfig` of the last flake opened.
    pub applied: RefCell<nix_config::Applied>,
    pub root: PathBuf,
    pub cache: Cache,
    /// Variables `builtins.getEnv` reads, as with `--impure`. `None` keeps
    /// evaluation pure: every name reads as `""`.
    pub environment: Option<BTreeMap<String, String>>,
    /// Refuse local builds; only realised outputs, signed substitutions, and
    /// fixed-output fetches may succeed.
    pub no_build: bool,
    /// Give every local build a prefix with everything it uses, which works
    /// without the rest of [Self::root]. By default builds share the files of their signed
    /// dependencies.
    pub self_contained: bool,
    /// Let evaluation read the outputs of derivations, as Nix does unless
    /// `allow-import-from-derivation` is off: jdix then gets each such output from
    /// a cache, or builds it under the rules of any other local build. A flake
    /// whose own `nixConfig` turns the setting off never gets one. By default this
    /// is off, and evaluation fails with Nix's error.
    pub import_from_derivation: bool,
    /// How many derivations build at the same time. `None` chooses a number
    /// from the CPUs and [Settings::cores](crate::Settings::cores).
    pub max_jobs: Option<crate::MaxJobs>,
    /// In-memory `--override-input <name> <ref>` overrides applied during
    /// `Session::open` without modifying `flake.lock` on disk.
    pub overrides: Vec<(String, String)>,
    /// Resource limits for evaluating every flake this session opens. The
    /// default is [ClosureProfile::Standard]. A NixOS system needs
    /// [ClosureProfile::Nixpkgs], which can use over 4 GiB of memory.
    pub profile: ClosureProfile,
    // Flake URL and input of each skipped input already reported.
    skipped: RefCell<BTreeSet<(String, String)>>,
    // The lines of [Self::report_separate].
    separate: RefCell<BTreeSet<String>>,
    // Derivations that this session fetched, built or took from earlier builds.
    seen: RefCell<BTreeSet<String>>,
    // Why an output that evaluation read could not be had, by the key of
    // [crate::imports], so that no builder fails twice in one session.
    pub(crate) failed_imports: RefCell<BTreeMap<String, String>>,
    // The local builds behind the outputs that evaluation read. A package or
    // shell that needs one too takes it from here, as a second run of the
    // builder can make other bytes.
    pub(crate) finished: RefCell<crate::imports::Finished>,
    // The directories of those, each with a shared lock, so that no collection
    // takes one away before a build has its copy.
    pub(crate) reading: RefCell<BTreeMap<PathBuf, jdix_core::FileLock>>,
    // Saved evaluations of local flakes, opened on first use. None when the
    // directory cannot be used, which only costs evaluations.
    evaluations: OnceCell<Option<ActivationCache>>,
    // With [Session::keep_sources], what this session has read so far.
    kept: Option<Kept>,
    // See [Session::collect_old_builds].
    collects_old_builds: bool,
    // Whether the user knows that this session waits for others.
    said_waiting: Cell<bool>,
    // Whether it was said why a finished build is used, which is long.
    said_no_cache: Cell<bool>,
    // Caches that failed for a fixed output that was asked for itself.
    pub(crate) failing: Failing,
}

/// What a session reads only once.
#[derive(Default)]
struct Kept {
    sources: RefCell<Vec<(FlakeRef, Flake)>>,
    /// The lock that overrides gave a flake, which pins their targets.
    locks: RefCell<BTreeMap<Overridden, String>>,
}

/// The URL and hash of a flake, and the overrides.
type Overridden = (String, String, Vec<(String, String)>);

/// An installable of an open flake, evaluated or reused from an earlier
/// evaluation. See [Session::evaluate].
pub struct Evaluation {
    pub flake: Flake,
    pub resolved: ResolvedInstallable,
    pub(crate) inputs: Inputs,
}

/// What to do about a locked input that cannot be had.
#[derive(Clone, Copy)]
pub(crate) enum Missing {
    /// Stop.
    Refuse,
    /// Stop only once evaluation needs it.
    Record,
}

/// The locked inputs of an open flake. Fetched and verified before it is
/// evaluated, or when a local build after a reused evaluation needs them.
pub(crate) struct Inputs {
    fetched: OnceLock<FetchedSources>,
    missing: Missing,
    /// The settings of this flake, which may not be the last one opened.
    pub applied: nix_config::Applied,
}

impl Inputs {
    pub fn new(applied: nix_config::Applied, missing: Missing) -> Self {
        Self {
            fetched: OnceLock::new(),
            missing,
            applied,
        }
    }

    pub fn fetched(&self) -> Option<&FetchedSources> {
        self.fetched.get()
    }

    /// Apply the session's overrides to `flake` and fetch what its lock then
    /// names. Once only, before evaluating.
    pub fn fetch(
        &self,
        session: &Session,
        report: &dyn Reporter,
        flake: &mut Flake,
    ) -> std::result::Result<&FetchedSources, InputError> {
        session.override_inputs(report, flake)?;
        let inputs = session.fetch_inputs(report, flake, &self.applied, self.missing)?;
        Ok(self.fetched.get_or_init(|| inputs))
    }

    /// The inputs of an evaluated flake, fetched now if nothing needed them.
    pub fn get(
        &self,
        session: &Session,
        flake: &Flake,
    ) -> std::result::Result<&FetchedSources, InputError> {
        if let Some(inputs) = self.fetched() {
            return Ok(inputs);
        }
        let report = &*session.report;
        let inputs = session.fetch_inputs(report, flake, &self.applied, self.missing)?;
        // The build may fail for want of one of these before it can warn.
        for label in inputs.warnings().keys() {
            report.debug(&format!(
                "flake input '{}' is unavailable: {}",
                printable_text(label),
                inputs.unavailable()[*label]
            ));
        }
        Ok(self.fetched.get_or_init(|| inputs))
    }

    /// [Self::get] if that needs no download. None if anything had to be requested, also
    /// if nobody has it. The caller doesn't hold the [Runtime], and only one command at a
    /// time downloads.
    pub(crate) fn present(
        &self,
        session: &Session,
        flake: &Flake,
    ) -> Result<Option<&FetchedSources>> {
        if let Some(inputs) = self.fetched() {
            return Ok(Some(inputs));
        }
        let cache = &session.cache;
        cache.show_damaged();
        let asked = Cell::new(false);
        let ask = || {
            asked.set(true);
            io::Error::new(io::ErrorKind::NotFound, "another jdix is building")
        };
        let caches = session.caches(&self.applied)?;
        let inputs = session.fetch_inputs_with(
            &crate::Quiet,
            flake,
            (&caches.1, self.missing),
            |_| Err::<io::Empty, _>(ask()),
            |_| Err::<io::Empty, _>(ask()),
        );
        // Who downloads an entry again also says that it was damaged.
        let damaged = !cache.hidden_damaged().is_empty();
        if damaged || asked.get() {
            cache.show_damaged();
            cache.take_damaged();
            return Ok(None);
        }
        let inputs = inputs?;
        Ok(Some(self.fetched.get_or_init(|| inputs)))
    }
}

/// Where a build gets the locked inputs of its flake.
#[derive(Clone, Copy)]
enum InputsOf<'a> {
    Fetched(&'a FetchedSources),
    /// Fetched when needed.
    Flake(&'a Inputs, &'a Flake),
}

impl<'a> InputsOf<'a> {
    fn get(self, session: &Session) -> Result<&'a FetchedSources> {
        match self {
            Self::Fetched(inputs) => Ok(inputs),
            Self::Flake(inputs, flake) => Ok(inputs.get(session, flake)?),
        }
    }

    /// See [Inputs::present].
    fn present(self, session: &Session) -> Result<Option<&'a FetchedSources>> {
        match self {
            Self::Fetched(inputs) => Ok(Some(inputs)),
            Self::Flake(inputs, flake) => inputs.present(session, flake),
        }
    }
}

impl Evaluation {
    /// The flake's locked inputs, fetched and verified now if the evaluation
    /// was reused and nothing needed them yet. They come from the caches that
    /// this flake was granted, whatever `session` has opened since. After
    /// [Session::evaluate_available], an input that cannot be had now stays
    /// unavailable to this evaluation.
    pub fn inputs(&self, session: &Session) -> Result<&FetchedSources> {
        Ok(self.inputs.get(session, &self.flake)?)
    }
}

/// Where to save an evaluation, after a lookup there missed.
pub(crate) struct Saving<'a> {
    cache: &'a ActivationCache,
    salt: [u8; 32],
    miss: Miss,
}

/// The outcome of looking for a saved evaluation.
pub(crate) enum Found<'a> {
    Saved(Box<ResolvedInstallable>),
    /// Evaluate, and save the result unless this is `None`.
    Evaluate(Option<Saving<'a>>),
}

/// The lock of `flake` with the inputs given on the command line. A downloaded
/// flake cannot name local paths; the command line can.
fn override_locker(
    flake: &Flake,
    overrides: &[(String, String)],
) -> Result<jdix_nix_build::FlakeLocker> {
    let flake_nix_path = if flake.flake_dir.is_empty() {
        "flake.nix".to_owned()
    } else {
        format!("{}/flake.nix", flake.flake_dir)
    };
    let source = flake.snapshot.source()?;
    let flake_nix = std::str::from_utf8(source.file(&flake_nix_path)?)
        .map_err(|_| Error::msg("flake.nix is not valid UTF-8"))?;
    let mut locker = jdix_nix_build::FlakeLocker::new(flake_nix, Some(flake.snapshot.lock()));
    if flake.is_remote() {
        locker = locker.downloaded_root();
    }
    for (input, reference) in overrides {
        locker = locker.override_input(input, reference);
    }
    Ok(locker)
}

impl Session {
    /// `settings.root` must already be a private directory.
    #[cfg(feature = "http")]
    pub fn new(
        settings: Settings,
        report: Box<dyn Reporter>,
        trust: Box<dyn TrustPolicy>,
    ) -> Result<Self> {
        Self::build(settings, report, trust, None)
    }

    /// Create a session backed by a caller-supplied [`Transport`].
    ///
    /// This constructor is available whether or not the default `http` feature
    /// is enabled, allowing embedders such as `mise` to compile `jdix-flake`
    /// with `default-features = false` and plug in their own HTTP/TLS stack.
    ///
    /// Callers must ensure `transport` performs strict TLS server certificate
    /// and hostname verification (e.g. against the system's root certificates)
    /// for all HTTPS requests, as requests may carry `Authorization` or
    /// `Private-Token` credentials before response hashes or signatures are
    /// checked. See [`Transport`] for the full contract.
    ///
    /// `settings.root` must already be a private directory.
    pub fn with_transport(
        settings: Settings,
        report: Box<dyn Reporter>,
        trust: Box<dyn TrustPolicy>,
        transport: Arc<dyn Transport>,
    ) -> Result<Self> {
        Self::build(settings, report, trust, Some(transport))
    }

    fn build(
        settings: Settings,
        report: Box<dyn Reporter>,
        trust: Box<dyn TrustPolicy>,
        transport: Option<Arc<dyn Transport>>,
    ) -> Result<Self> {
        let keys: Vec<&str> = settings
            .trusted_public_keys
            .iter()
            .map(String::as_str)
            .collect();
        let client = Client::with_keys(&keys)
            .map_err(|err| Error::msg(format!("invalid trusted-public-keys: {err}")))?;
        crate::fs::private_dir(&settings.root)?;
        Ok(Self {
            #[cfg(feature = "http")]
            http: Http {
                offline: settings.offline,
                connect_timeout: settings.connect_timeout,
                proxy: settings.proxy.clone(),
            },
            transport,
            client: RefCell::new(client),
            substituters: RefCell::new(settings.substituters.clone()),
            applied: RefCell::default(),
            root: settings.root.clone(),
            cache: Cache::open(&settings.cache_dir)?,
            environment: None,
            no_build: false,
            self_contained: false,
            import_from_derivation: false,
            max_jobs: None,
            overrides: Vec::new(),
            profile: ClosureProfile::default(),
            skipped: RefCell::default(),
            separate: RefCell::default(),
            seen: RefCell::default(),
            failed_imports: RefCell::default(),
            finished: RefCell::default(),
            reading: RefCell::default(),
            evaluations: OnceCell::new(),
            kept: None,
            collects_old_builds: false,
            said_waiting: Cell::new(false),
            said_no_cache: Cell::new(false),
            failing: Failing::default(),
            settings,
            report,
            trust,
        })
    }

    pub(crate) fn backend(&self) -> Backend {
        if let Some(transport) = &self.transport {
            #[cfg(feature = "http")]
            let (offline, connect_timeout) = (self.http.offline, self.http.connect_timeout);
            #[cfg(not(feature = "http"))]
            let (offline, connect_timeout) = (self.settings.offline, self.settings.connect_timeout);
            return Backend::Custom {
                transport: Arc::clone(transport),
                offline,
                connect_timeout,
            };
        }
        #[cfg(feature = "http")]
        {
            Backend::Default(self.http.clone())
        }
        #[cfg(not(feature = "http"))]
        {
            unreachable!(
                "Session::with_transport always sets transport when the http feature is disabled"
            )
        }
    }

    /// From now on, read the source of each flake only once, and keep it in
    /// memory. What [Session::outputs] lists is then what
    /// [Session::evaluate_packages] evaluates, even if somebody edits the flake
    /// or its branch moves in between. The targets of [Session::overrides] are
    /// pinned once, too. The lock pins all other inputs.
    pub fn keep_sources(&mut self) {
        self.kept.get_or_insert_default();
    }

    /// From now on, let the automatic collection delete old local builds, too: those
    /// that nothing used for the time in [Settings::auto_gc], or the oldest ones while
    /// there is little free space. What a link or a running program uses stays. Going
    /// back to a deleted build builds it again. Without this, a session deletes none.
    pub fn collect_old_builds(&mut self) {
        self.collects_old_builds = true;
    }

    pub fn system(&self) -> String {
        self.settings.system.clone().unwrap_or_else(host_system)
    }

    /// Parse an installable. jdix's own realised paths name their outputs.
    pub fn installable(&self, text: &str) -> Result<crate::flakeref::Installable> {
        if let Some(logical) = crate::store::logical_for(&self.root, text) {
            return Ok(crate::flakeref::Installable::StorePath(logical));
        }
        crate::flakeref::parse_installable(text, self.settings.home.as_deref())
    }

    /// Where large downloads are kept while they are unpacked, and large local sources
    /// while they are used.
    pub fn spool(&self) -> jdix_store::source::Spool {
        self.cache.spool()
    }

    /// A transport for locked inputs and the sources evaluation fetches.
    pub fn sender(&self) -> Send {
        let backend = self.backend();
        let tokens = parse_access_tokens(&self.settings.access_tokens);
        let send = move |request: &Request<'_>, headers: &[(&str, &str)]| match request.hosts {
            Some(hosts) => backend.send_retrying_to(hosts, request.url, headers, request.body),
            None if request.link.is_some() => {
                backend.send_retrying_with_links(request.url, headers, request.body)
            }
            None => backend.send_retrying(request.url, headers, request.body),
        };
        Box::new(move |request: &Request<'_>| {
            let answered = |body: SendBody| {
                if let Some(slot) = request.final_url {
                    let _ = slot.set(body.url().to_owned());
                }
                if let (Some(slot), Some(link)) = (request.link, body.link()) {
                    let _ = slot.set(link.to_owned());
                }
                body
            };
            if let Some(token) = matching_access_token(&tokens, request.url)
                && !has_auth_header(request.headers)
            {
                let (name, value) = token.header();
                let mut headers = Vec::with_capacity(request.headers.len() + 1);
                headers.extend_from_slice(request.headers);
                headers.push((name, value.as_str()));
                return send(request, &headers).map(answered);
            }
            send(request, request.headers).map(answered)
        })
    }

    /// Snapshot a local flake (or fetch a remote flake) and fetch its locked inputs.
    /// Fails if one of them cannot be had.
    pub fn open(&self, flake: &FlakeRef) -> Result<(Flake, FetchedSources)> {
        self.open_with(flake, Missing::Refuse)
    }

    /// Like [Self::open], but only record an input that cannot be had.
    /// Evaluation fails once it needs that input. A downloaded flake whose lock
    /// has a local path is still an error, whether or not that path exists.
    pub fn open_available(&self, flake: &FlakeRef) -> Result<(Flake, FetchedSources)> {
        self.open_with(flake, Missing::Record)
    }

    fn open_with(&self, flake: &FlakeRef, missing: Missing) -> Result<(Flake, FetchedSources)> {
        let (mut flake, applied) = self.open_source(flake)?;
        self.override_inputs(&*self.report, &mut flake)?;
        let inputs = self.fetch_inputs(&*self.report, &flake, &applied, missing)?;
        Ok((flake, inputs))
    }

    /// The part of [Self::open] before the overrides and the locked inputs:
    /// the flake's source and its settings, now applied.
    fn open_source(&self, flake: &FlakeRef) -> Result<(Flake, nix_config::Applied)> {
        let flake = self.read(&*self.report, flake)?;
        let applied = self.trust.decide(&flake, &nix_config::read(&flake))?;
        self.apply(applied.clone())?;
        Ok((flake, applied))
    }

    /// The part of [Self::open] before the trust decision: the flake's own
    /// source. Changes nothing in this session.
    pub(crate) fn read(&self, report: &dyn Reporter, flake: &FlakeRef) -> Result<Flake> {
        let kept = self.kept.as_ref().and_then(|kept| {
            let kept = kept.sources.borrow();
            let (_, source) = kept.iter().find(|(reference, _)| reference == flake)?;
            Some(source.clone())
        });
        if let Some(source) = kept {
            return self.admit(report, source);
        }
        let source = self.source(report, flake)?;
        if let Some(kept) = &self.kept {
            let source = (flake.clone(), source.clone());
            kept.sources.borrow_mut().push(source);
        }
        self.admit(report, source)
    }

    /// The source of a flake for inspection, without its inputs and any check of its
    /// lock. A remote flake can come from the cache, as in [Self::open].
    pub fn open_flake(&self, flake: &FlakeRef) -> Result<Flake> {
        self.source(&*self.report, flake)
    }

    fn source(&self, report: &dyn Reporter, flake: &FlakeRef) -> Result<Flake> {
        let remotes = Remotes::new(&self.settings.cache_dir, &self.cache);
        source::open_kept(
            report,
            self.settings.warn_dirty,
            self.settings.offline,
            flake,
            (&remotes, &self.spool()),
            self.sender(),
        )
    }

    /// Refuse a downloaded flake that names local inputs, before anything
    /// opens them. Every flake comes through here.
    fn admit(&self, report: &dyn Reporter, mut flake: Flake) -> Result<Flake> {
        // With overrides, the locker makes this check for the inputs that they
        // do not replace.
        if flake.is_remote() && self.overrides.is_empty() {
            flake.snapshot.refuse_local_inputs()?;
        }
        // With overrides, [Self::override_inputs] does this for the lock that counts.
        if self.overrides.is_empty() {
            self.accept_replaced(report, &mut flake);
        }
        flake.snapshot = flake.snapshot.with_closure_profile(self.profile);
        Ok(flake)
    }

    /// Accept inputs that are not what their flake declares and say which, if the user
    /// gets to see that. Everything that evaluates a flake, or reuses an evaluation of
    /// it, gets here first.
    fn accept_replaced(&self, report: &dyn Reporter, flake: &mut Flake) {
        // A recorder in `report` keeps the lines for the session's own.
        if !self.report.shows_replaced_inputs() {
            return;
        }
        if self.report.shows_separate_inputs() {
            // [Self::report_separate] says which there are.
            flake.snapshot.accept_separate_inputs();
        }
        let replaced = flake.snapshot.accept_replaced_inputs();
        for line in jdix_nix_build::replaced_input_warnings(&redact::url(&flake.url()), &replaced) {
            report.replaced_input(&line);
        }
    }

    /// Say which inputs the evaluations of this flake took from a pin of their own,
    /// although a flake has them follow another input. Once each. Only an evaluation
    /// finds them, and it is not saved then, so this also says it the next time.
    pub(crate) fn report_separate(&self, flake: &Flake) {
        for separate in flake.snapshot.separate_inputs() {
            let mut line =
                jdix_nix_build::separate_input_warning(&redact::url(&flake.url()), &separate);
            if let Some(command) = self.update_command(flake, &separate.flake) {
                line = format!("{line}. {command}");
            }
            if self.separate.borrow_mut().insert(line.clone()) {
                self.report.replaced_input(&line);
            }
        }
    }

    fn override_inputs(
        &self,
        report: &dyn Reporter,
        flake: &mut Flake,
    ) -> std::result::Result<(), InputError> {
        if self.overrides.is_empty() {
            return Ok(());
        }
        let key = || {
            let hash = flake.snapshot.nar_hash().to_owned();
            (flake.url(), hash, self.overrides.clone())
        };
        let locks = self.kept.as_ref().map(|kept| (&kept.locks, key()));
        let known = locks
            .as_ref()
            .and_then(|(locks, key)| locks.borrow().get(key).cloned());
        let lock = match known {
            Some(lock) => lock,
            None => {
                let mut send = self.sender();
                let locker =
                    override_locker(flake, &self.overrides)?.with_spool(self.cache.spool());
                let outcome =
                    locker.resolve_with_source(&flake.snapshot, |request| send(request))?;
                for warning in outcome.warnings() {
                    report.warn(warning);
                }
                let lock = outcome.lock_to_evaluate().to_owned();
                if let Some((locks, key)) = locks {
                    locks.borrow_mut().insert(key, lock.clone());
                }
                lock
            }
        };
        let overridden = self.overrides.iter().map(|(input, _)| input.clone());
        let overridden = overridden.collect();
        flake.snapshot.set_lock_override(lock, overridden);
        self.accept_replaced(report, flake);
        Ok(())
    }

    /// Fetch and verify the inputs in the lock of an open flake, from the
    /// caches that `applied` allows.
    fn fetch_inputs(
        &self,
        report: &dyn Reporter,
        flake: &Flake,
        applied: &nix_config::Applied,
        missing: Missing,
    ) -> std::result::Result<FetchedSources, InputError> {
        // Another flake may have left some. This fetch finds out by itself.
        self.cache.show_damaged();
        // Only a substituter has the input of some damaged entries. The fetch stops at
        // the first one, which is a miss from then on. Each round finds another one.
        let mut found = BTreeMap::new();
        let result = loop {
            let result = self.fetch_inputs_once(report, flake, applied, missing);
            if self.settings.offline {
                if result.is_err() {
                    // The error says it, and nothing is fetched again.
                    self.cache.take_damaged();
                }
                return result;
            }
            let mut hidden = self.cache.hidden_damaged();
            if let Err(err) = &result {
                hidden.retain(|hash, _| !found.contains_key(hash));
                if let Some(hash) = hidden.into_keys().next() {
                    found.insert(hash, err.error.to_string());
                    continue;
                }
            }
            break result;
        };
        // An input that cannot be had is no reason to go on with the entry there.
        let hidden = self.cache.hidden_damaged();
        let result = if hidden.is_empty() {
            result
        } else {
            let mut reasons = Vec::new();
            for (hash, label) in &hidden {
                reasons.extend(found.remove(hash));
                if let Ok(inputs) = &result
                    && let Some(reason) = inputs.unavailable().get(label)
                {
                    reasons.push(format!("fetching it again: {reason}"));
                }
            }
            if let Err(err) = &result {
                reasons.push(format!("fetching it again: {}", err.error));
            }
            Err(Error::msg(reasons.join("; ")).into())
        };
        self.warn_damaged_inputs(report);
        result
    }

    /// Say which entries of the source cache were damaged, once each.
    fn warn_damaged_inputs(&self, report: &dyn Reporter) {
        for message in self.cache.take_damaged() {
            report.warn(&message);
        }
    }

    fn fetch_inputs_once(
        &self,
        report: &dyn Reporter,
        flake: &Flake,
        applied: &nix_config::Applied,
        missing: Missing,
    ) -> std::result::Result<FetchedSources, InputError> {
        let (substituters, client) = self.caches(applied)?;
        let substitute = |key: &str| self.substitute_reporting(report, &substituters, key);
        self.fetch_inputs_with(report, flake, (&client, missing), substitute, self.sender())
    }

    /// Get the inputs that are not in the cache with `substitute` and `send`.
    fn fetch_inputs_with<S: Read, R: Read>(
        &self,
        report: &dyn Reporter,
        flake: &Flake,
        (client, missing): (&Client, Missing),
        substitute: impl FnMut(&str) -> io::Result<S>,
        send: impl FnMut(&Request<'_>) -> io::Result<R>,
    ) -> std::result::Result<FetchedSources, InputError> {
        let snapshot = &flake.snapshot;
        if let Missing::Refuse = missing {
            snapshot.substitute_paths(&self.cache, client, substitute)?;
            return Ok(snapshot.fetch_with(&self.cache, send)?);
        }
        let absent = snapshot.substitute_available(&self.cache, client, substitute)?;
        let mut inputs = snapshot.fetch_available(&self.cache, send)?;
        inputs.explain(absent);
        let warned = inputs.warnings();
        for (input, reason) in inputs.unavailable() {
            // Reported once evaluation has shown whether it is needed.
            if warned.contains_key(input.as_str()) {
                continue;
            }
            report.debug(&format!(
                "flake input '{}' is unavailable: {reason}",
                printable_text(input)
            ));
        }
        Ok(inputs)
    }

    /// Use the trusted cache settings of a flake for this command.
    pub(crate) fn apply(&self, applied: nix_config::Applied) -> Result<()> {
        let (substituters, client) = self.caches(&applied)?;
        *self.client.borrow_mut() = client;
        *self.substituters.borrow_mut() = substituters;
        *self.applied.borrow_mut() = applied;
        Ok(())
    }

    /// The substituters and trusted keys that a flake's settings leave.
    pub(crate) fn caches(&self, applied: &nix_config::Applied) -> Result<(Vec<String>, Client)> {
        let mut substituters = applied
            .substituters
            .clone()
            .unwrap_or_else(|| self.settings.substituters.clone());
        substituters.extend(applied.extra_substituters.iter().cloned());
        let mut keys = applied
            .trusted_public_keys
            .clone()
            .unwrap_or_else(|| self.settings.trusted_public_keys.clone());
        keys.extend(applied.extra_trusted_public_keys.iter().cloned());
        // An unusable key from a flake trusts nothing and, as upstream, fails
        // nothing either.
        let configured = &self.settings.trusted_public_keys;
        let keys: Vec<&str> = keys
            .iter()
            .map(String::as_str)
            .filter(|key| configured.iter().any(|c| c == key) || Client::with_keys(&[key]).is_ok())
            .collect();
        let client = Client::with_keys(&keys)
            .map_err(|err| Error::msg(format!("invalid trusted-public-keys: {err}")))?;
        Ok((substituters, client))
    }

    pub fn fetches(&self) -> LockedFetches<'_, Send> {
        LockedFetches::new(&self.cache, LockedFetchPolicy::default(), self.sender())
    }

    /// Fetch a key from the configured substituters, in order. A
    /// substituter that fails passes the key to the next. Only a narinfo
    /// that every substituter reports missing is a miss, as is every
    /// narinfo when none is configured; otherwise the first failure is the
    /// error. Offline, a network substituter has nothing, so only local caches
    /// can hit, and the narinfos kept for objects that are here. Callers verify
    /// what comes back.
    pub fn substitute(&self, key: &str) -> io::Result<Box<dyn Read>> {
        let result = self.substitute_reporting(&*self.report, &self.substituters.borrow(), key);
        match result {
            Err(err)
                if (self.settings.offline || self.backend().offline())
                    && err.kind() == io::ErrorKind::NotFound =>
            {
                kept_narinfo(&Narinfos::new(&self.root), &self.client.borrow(), key)
            }
            result => result,
        }
    }

    fn substitute_reporting(
        &self,
        report: &dyn Reporter,
        substituters: &[String],
        key: &str,
    ) -> io::Result<Box<dyn Read>> {
        let mut debug = Vec::new();
        let backend = self.backend();
        let result = substitute_from(substituters, &backend, key, |_, msg| debug.push(msg));
        for msg in debug {
            report.debug(&msg);
        }
        result
    }

    pub(crate) fn substituter(&self) -> Substituter {
        Substituter {
            substituters: self.substituters.borrow().clone(),
            backend: self.backend(),
            debug: Mutex::new(Vec::new()),
            client: self.client.borrow().clone(),
            narinfos: Narinfos::new(&self.root),
            seen: Mutex::default(),
            shortcut: None,
            others_failed: AtomicBool::new(false),
            refused: OnceLock::new(),
        }
    }

    /// Say a missing attribute as upstream does, naming the flake, and for a
    /// lock that disagrees with a flake.nix, how to lock the input again.
    /// For a name that isn't there, also say which one could be meant.
    pub fn flake_error(&self, flake: &Flake, err: jdix_nix_build::BuildError) -> Error {
        let suggestion = flake.snapshot.suggestion(&err);
        match (self.explained_error(flake, err), suggestion) {
            (Error::Msg(text), Some(suggestion)) => Error::msg(format!("{text}\n  {suggestion}")),
            (error, _) => error,
        }
    }

    fn explained_error(&self, flake: &Flake, err: jdix_nix_build::BuildError) -> Error {
        self.report_separate(flake);
        if self.settings.offline {
            // Nothing was fetched again.
            self.cache.take_damaged();
        } else {
            self.warn_damaged_inputs(&*self.report);
        }
        if let jdix_nix_build::BuildError::Eval(inner) = &err {
            if matches!(inner, jdix_nix_eval::Error::MissingAttribute(_)) {
                return Error::msg(format!(
                    "flake '{}' {err}",
                    printable_text(&jdix_core::redact::url(&flake.url()))
                ));
            }
            if let Some(command) = self.relock_command(flake, inner) {
                return Error::msg(format!("{err}\n{command}"));
            }
        }
        err.into()
    }

    // Only for the lock file of a local flake, as it is there. An error inside
    // of an expression is about the lock of another flake.
    fn relock_command(&self, flake: &Flake, err: &jdix_nix_eval::Error) -> Option<String> {
        use jdix_nix_eval::locked_inputs::{Error as InputsError, InputSource};
        let jdix_nix_eval::Error::Inputs(err) = err else {
            return None;
        };
        let InputsError::AtNode { error, .. } = &**err else {
            return None;
        };
        let InputsError::InputMismatch(mismatch) = &**error else {
            return None;
        };
        if !mismatch.relock {
            return None;
        }
        // The locker sees that the root no longer overrides such an input, and
        // keeps the revision of the flake above it.
        let released = mismatch.flake.len() == 1
            && matches!(&mismatch.locked, Some(InputSource::Follows(path))
                if !path.starts_with(&mismatch.flake));
        self.update_command(flake, if released { &[] } else { &mismatch.flake })
    }

    /// How to lock what the flake at this path declares, or the root's `flake.nix` if it
    /// is empty. Only for the lock file of a local flake.
    fn update_command(&self, flake: &Flake, input: &[String]) -> Option<String> {
        if flake.is_remote() || !self.overrides.is_empty() {
            return None;
        }
        let dir = flake.root.join(&flake.flake_dir);
        let dir = dir.canonicalize().unwrap_or(dir);
        let here = source::find_flake_dir(Path::new("."))
            .is_ok_and(|here| here.canonicalize().is_ok_and(|here| here == dir));
        // Any other character could be part of the syntax of a reference.
        let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+".contains(c);
        let place = dir.to_str().filter(|dir| dir.chars().all(plain));
        let (what, command, option) = if input.is_empty() {
            ("To lock it as declared".to_owned(), "lock".to_owned(), "")
        } else {
            let input = input.join("/");
            if !input.chars().all(plain) {
                return None;
            }
            (
                format!("To update '{input}' and lock its inputs as declared"),
                format!("update {input}"),
                "--flake ",
            )
        };
        let place = match (here, place) {
            (true, _) => String::new(),
            (false, Some(place)) => format!(" {option}{place}"),
            (false, None) => return None,
        };
        Some(format!("{what}, run: jdix {command}{place}"))
    }

    pub fn resolve(
        &self,
        flake: &Flake,
        inputs: &FetchedSources,
        installable: Installable<'_>,
        fetches: &LockedFetches<'_, Send>,
    ) -> Result<ResolvedInstallable> {
        let imports = Imports::new(self, flake, inputs, fetches);
        let resolved = evaluate(
            (flake, inputs),
            &self.system(),
            installable,
            fetches,
            self.environment.as_ref(),
            None,
            imports.as_ref().map(|imports| imports as _),
        )
        .map_err(|err| self.evaluation_error(flake, err, imports))?;
        self.warn_skipped(flake, inputs);
        Ok(resolved.0)
    }

    /// Warn about each input that a server answered for with something
    /// unusable, once. Call this only after an evaluation of `inputs`
    /// succeeded, and so did without them. [Self::resolve] does it itself.
    /// After a reused evaluation, the plan of a local build shows it instead.
    pub fn warn_skipped(&self, flake: &Flake, inputs: &FetchedSources) {
        self.report_separate(flake);
        // Of sources that the evaluation itself fetched.
        self.warn_damaged_inputs(&*self.report);
        for (input, warning) in inputs.warnings() {
            let key = (flake.url(), input.to_owned());
            if self.skipped.borrow_mut().insert(key) {
                self.report.warn(&warning);
            }
        }
    }

    /// Open a flake and evaluate one installable, as [Self::open] and
    /// [Self::resolve] do. For a local flake, return the saved evaluation
    /// instead if nothing that it read has changed: then no input is read
    /// or fetched and the evaluator does not start.
    ///
    /// The flake is still snapshotted, its Git state read and its
    /// `nixConfig` decided on first, so a saved evaluation never skips a
    /// warning or a trust question. Evaluations with [Self::environment] or
    /// [Self::overrides], and those of a remote flake whose URL may have a
    /// password, are never saved. So are those of a flake with an input that
    /// cannot be had.
    pub fn evaluate(
        &self,
        flake: &FlakeRef,
        installable: Installable<'_>,
        fetches: &LockedFetches<'_, Send>,
    ) -> Result<Evaluation> {
        self.evaluate_with(flake, installable, fetches, Missing::Refuse)
    }

    /// Like [Self::evaluate], but open the flake as [Self::open_available]
    /// does.
    pub fn evaluate_available(
        &self,
        flake: &FlakeRef,
        installable: Installable<'_>,
        fetches: &LockedFetches<'_, Send>,
    ) -> Result<Evaluation> {
        self.evaluate_with(flake, installable, fetches, Missing::Record)
    }

    pub(crate) fn evaluate_with(
        &self,
        flake: &FlakeRef,
        installable: Installable<'_>,
        fetches: &LockedFetches<'_, Send>,
        missing: Missing,
    ) -> Result<Evaluation> {
        let (mut flake, applied) = self.open_source(flake)?;
        let inputs = Inputs::new(applied, missing);
        let (resolved, reuse) = match self.find(&flake, &inputs.applied, installable, fetches) {
            Found::Saved(resolved) => (*resolved, Some(Reuse::Hit)),
            Found::Evaluate(saving) => {
                let fetched = inputs.fetch(self, &*self.report, &mut flake)?;
                let imports = Imports::new(self, &flake, fetched, fetches);
                let evaluated = evaluate(
                    (&flake, fetched),
                    &self.system(),
                    installable,
                    fetches,
                    self.environment.as_ref(),
                    saving,
                    imports.as_ref().map(|imports| imports as _),
                )
                .map_err(|err| self.evaluation_error(&flake, err, imports))?;
                self.warn_skipped(&flake, fetched);
                evaluated
            }
        };
        self.warn_damaged_inputs(&*self.report);
        self.report_reuse(&flake, reuse.as_ref());
        Ok(Evaluation {
            flake,
            resolved,
            inputs,
        })
    }

    /// Look for the saved evaluation of an installable of an open flake,
    /// before its inputs are fetched. `fetches` is what the evaluation would
    /// get, and then holds every source that a saved one fetched.
    pub(crate) fn find(
        &self,
        flake: &Flake,
        applied: &nix_config::Applied,
        installable: Installable<'_>,
        fetches: &LockedFetches<'_, Send>,
    ) -> Found<'_> {
        if self.never_saved(flake).is_some() {
            return Found::Evaluate(None);
        }
        let Some(cache) = self.evaluations() else {
            return Found::Evaluate(None);
        };
        let (system, salt) = (self.system(), self.evaluation_salt(applied));
        let root = saved_root(flake);
        let key = flake
            .snapshot
            .activation_key(&root, &system, installable, &salt);
        match cache.saved_with_fetches(&key, &flake.snapshot, fetches) {
            Ok(resolved) => Found::Saved(Box::new(resolved)),
            Err(miss) => Found::Evaluate(Some(Saving { cache, salt, miss })),
        }
    }

    /// Why no evaluation of this flake is saved, whatever it reads.
    fn never_saved(&self, flake: &Flake) -> Option<&'static str> {
        if flake.remote.as_ref().is_some_and(may_have_password) {
            Some("its URL may have a password")
        } else if self.environment.is_some() {
            Some("impure")
        } else if !self.overrides.is_empty() {
            Some("has overridden inputs")
        } else {
            None
        }
    }

    /// Say where an evaluation came from. `None` is one that was not to be
    /// saved.
    pub(crate) fn report_reuse(&self, flake: &Flake, reuse: Option<&Reuse>) {
        let url = redact::url(&flake.url());
        let message = match (reuse, self.never_saved(flake)) {
            (Some(Reuse::Hit), _) => format!("reusing the saved evaluation of {url}"),
            (Some(other), _) => format!("evaluated {url}: {other:?}"),
            (None, Some(reason)) => format!("evaluated {url}: not saved, {reason}"),
            // Without a directory to save in, which was reported.
            (None, None) => format!("evaluated {url}"),
        };
        self.report.debug(&message);
    }

    fn evaluations(&self) -> Option<&ActivationCache> {
        self.evaluations
            .get_or_init(|| {
                let dir = self.settings.cache_dir.join("evaluations");
                ActivationCache::open(&dir)
                    .map_err(|err| {
                        self.report.debug(&format!(
                            "not saving evaluations in {}: {err}",
                            dir.display()
                        ));
                    })
                    .ok()
            })
            .as_ref()
    }

    /// The caches, keys and `nixConfig` grants an evaluation could use. They
    /// decide where its inputs may come from, so an evaluation saved under
    /// one set never answers for another. Hashed, because a cache's URL can
    /// hold a password.
    fn evaluation_salt(&self, applied: &nix_config::Applied) -> [u8; 32] {
        let settings = &self.settings;
        Sha256::digest(format!(
            "jdix-flake evaluation 1 {:?}",
            (
                &settings.substituters,
                &settings.trusted_public_keys,
                applied,
            )
        ))
        .into()
    }
}

/// Whether the reference of a remote flake has a password or an unknown parameter, which
/// can be one too. Its branch and its directory can have one in their names.
fn may_have_password(remote: &RemoteInfo) -> bool {
    let attrs = [&remote.original, &remote.resolved];
    let mut attrs = attrs.into_iter().filter_map(|attrs| attrs.as_object());
    attrs.any(|attrs| {
        attrs.iter().any(|(name, value)| {
            value.as_str().is_some_and(|value| match &**name {
                "url" => redact::url_has_secret(value),
                _ => redact::name_has_secret(value),
            })
        })
    })
}

/// What tells the saved evaluations of this flake from those of others: its
/// directory, or its reference if it is remote. An evaluation is compared with the
/// source, so it can still hold after a branch moved.
fn saved_root(flake: &Flake) -> Cow<'_, Path> {
    if !flake.is_remote() {
        return Cow::Borrowed(&flake.root);
    }
    // Relative, so it is no directory of a local flake.
    let name = hex::encode(Sha256::digest(flake.url()));
    Cow::Owned(PathBuf::from(format!("remote-{name}")))
}

/// Why the locked inputs of a flake did not open.
#[derive(Debug)]
pub(crate) struct InputError {
    pub error: Error,
    /// Nothing was refused: a source could not be had, and may be later.
    pub unavailable: bool,
    /// See [Failure].
    pub harmless: bool,
}

impl From<Error> for InputError {
    fn from(error: Error) -> Self {
        Self {
            error,
            unavailable: false,
            harmless: false,
        }
    }
}

impl From<jdix_nix_build::BuildError> for InputError {
    fn from(err: jdix_nix_build::BuildError) -> Self {
        use jdix_nix_build::BuildError;
        // Bytes that do not verify are reported as invalid data.
        let unavailable = match &err {
            BuildError::Fetch { source, .. }
            | BuildError::Io(source)
            | BuildError::Cache(jdix_store::Error::Fetch { source, .. }) => {
                source.kind() != io::ErrorKind::InvalidData
            }
            _ => false,
        };
        Self {
            // An input that isn't supported can be one that is not the right one.
            harmless: crate::failure::is_harmless_build(&err)
                && !crate::failure::is_unsupported(&err),
            error: err.into(),
            unavailable,
        }
    }
}

impl From<InputError> for Error {
    fn from(err: InputError) -> Self {
        err.error
    }
}

/// Evaluate an installable of an open flake, and save the result if a lookup
/// left somewhere to. Any thread can, without `imports`. An evaluation that
/// read an output from there is never saved.
pub(crate) fn evaluate(
    (flake, inputs): (&Flake, &FetchedSources),
    system: &str,
    installable: Installable<'_>,
    fetcher: &dyn LockedFetcher,
    environment: Option<&BTreeMap<String, String>>,
    saving: Option<Saving<'_>>,
    imports: Option<&dyn Import>,
) -> std::result::Result<(ResolvedInstallable, Option<Reuse>), BuildError> {
    let snapshot = &flake.snapshot;
    let Some(Saving { cache, salt, miss }) = saving else {
        let resolved = match imports {
            Some(imports) => snapshot.resolve_with_imports_trusted_with_env(
                inputs,
                system,
                installable,
                (fetcher, environment),
                |producer| imports.import(producer),
            ),
            None => snapshot.resolve_installable_with_env(
                inputs,
                system,
                installable,
                fetcher,
                environment,
            ),
        }?;
        return Ok((resolved, None));
    };
    let root = saved_root(flake);
    let key = snapshot.activation_key(&root, system, installable, &salt);
    let found = cache.resolve_missed_with_fetches(&key, snapshot, miss, || match imports {
        Some(imports) => {
            snapshot.resolve_with_imports_traced(inputs, system, installable, fetcher, |producer| {
                imports.import(producer)
            })
        }
        None => snapshot.resolve_installable_traced(inputs, system, installable, Some(fetcher)),
    })?;
    Ok((found.resolved, Some(found.reuse)))
}

pub(crate) fn is_missing(err: &io::Error) -> bool {
    crate::transport::is_not_found(err)
        || (err.kind() == io::ErrorKind::NotFound && err.get_ref().is_none())
}

/// Only a definite narinfo miss may authorize a local build. Any other
/// failure, including a missing NAR, stops.
fn cache_error(key: &str, err: io::Error) -> io::Error {
    if key.ends_with(".narinfo") && is_missing(&err) {
        return io::ErrorKind::NotFound.into();
    }
    if err.kind() == io::ErrorKind::NotFound {
        // A cache on this machine doesn't have the file.
        return jdix_core::unavailable::error(io::ErrorKind::Other, format!("{key}: {err}"));
    }
    err
}

pub(crate) fn local_cache_file(dir: &Path, key: &str) -> io::Result<File> {
    if key
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(io::Error::other(format!("invalid cache key '{key}'")));
    }
    File::open(dir.join(key))
}

pub fn host_system() -> String {
    let arch = std::env::consts::ARCH;
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    format!("{arch}-{os}")
}

/// A store path's name without its directory and hash, as in `hello-2.12`,
/// for progress labels.
pub fn short_name(store_path: &str) -> &str {
    let base = store_path.rsplit('/').next().unwrap_or(store_path);
    match base.split_once('-') {
        Some((hash, name)) if hash.len() == 32 && !name.is_empty() => name,
        _ => base,
    }
}

/// The narinfo key of a store path.
pub fn narinfo_key(store_path: &str) -> Option<String> {
    const NIX_BASE32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let (hash, name) = store_path.strip_prefix("/nix/store/")?.split_once('-')?;
    if hash.len() != 32 || !hash.bytes().all(|b| NIX_BASE32.contains(&b)) || name.is_empty() {
        return None;
    }
    Some(format!("{hash}.narinfo"))
}

/// A realised output: its logical store path and where it lives.
#[derive(Clone, Debug)]
pub struct Realised {
    pub path: PathBuf,
}

/// The marker a kept prefix holds, for `store gc` and store-path lookups.
/// It never authorizes reuse of the prefix's contents.
#[derive(Serialize, Deserialize)]
pub struct Marker {
    pub logical: String,
    pub path: PathBuf,
}

/// How a prefix keeps its [Marker]. jdix 1.4 and earlier read and wrote only
/// the marker itself.
#[derive(Serialize, Deserialize)]
pub(crate) struct KeptMarker {
    #[serde(flatten)]
    pub(crate) marker: Marker,
    /// The [jdix_relocate::TRANSFORM_VERSION] that made the prefix, or zero in
    /// a marker from before this field.
    #[serde(default)]
    pub(crate) transform_version: u32,
    /// Whether the prefix refers to objects in the shared directory. jdix 1.5
    /// and earlier never do.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) shared: bool,
}

pub const MARKER: &str = "marker.json";

#[derive(Serialize, Deserialize)]
struct Signed {
    #[serde(flatten)]
    receipt: SubstitutionReceipt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prefix: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Local {
    /// Of the receipt. Empty for a development shell, which keeps none.
    pin: String,
    /// The kept prefix that has the build relocated, if a build kept one.
    /// jdix 1.4 and earlier never recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) prefix: Option<String>,
    /// What the build uses from [Runtime::store]. Without this, as for every
    /// build of jdix 1.5 and earlier, its own store has all its objects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) shared: Option<Shared>,
}

impl Local {
    /// That of its receipt, if it is one.
    pub(crate) fn pin(&self) -> Option<[u8; 32]> {
        let mut pin = [0; 32];
        hex::decode_to_slice(&self.pin, &mut pin).ok()?;
        Some(pin)
    }

    /// The record that keeps what a development shell's inputs were built from.
    pub(crate) fn shell(shared: Shared) -> Self {
        Self {
            pin: String::new(),
            prefix: None,
            shared: Some(shared),
        }
    }

    /// The record of outputs that an evaluation read, whose receipt has `pin`.
    pub(crate) fn imported(pin: [u8; 32], shared: Shared) -> Self {
        Self {
            pin: hex::encode(pin),
            prefix: None,
            shared: Some(shared),
        }
    }

    /// The name of the directory in `<root>/local` of an [Self::imported] one.
    pub(crate) fn build(&self) -> Result<&str> {
        let shared = self.shared.as_ref();
        let shared = shared.ok_or_else(|| Error::msg("invalid jdix receipt"))?;
        shared.check_name()?;
        Ok(&shared.build)
    }
}

/// Signed objects in [Runtime::store] that a local build uses. The automatic
/// collection keeps them while the build's directory exists.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Shared {
    /// The name of the build's directory in `<root>/local`.
    pub(crate) build: String,
    /// Their full store paths.
    pub(crate) objects: BTreeSet<String>,
}

impl Shared {
    pub(crate) fn new(build: String, plan: &ClosurePlan) -> Self {
        let objects = plan.signed_objects().map(|o| o.store_path.clone());
        Self {
            build,
            objects: objects.collect(),
        }
    }

    /// Fail unless the name can only be that of a directory in `<root>/local`.
    fn check_name(&self) -> Result<()> {
        if self.build.is_empty()
            || !self
                .build
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(Error::msg("invalid build name in a jdix receipt"));
        }
        Ok(())
    }

    /// Whether the build is still there, in `root`.
    pub(crate) fn is_live(&self, root: &Path) -> Result<bool> {
        self.check_name()?;
        match root.join("local").join(&self.build).symlink_metadata() {
            Ok(meta) => Ok(meta.is_dir()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err.into()),
        }
    }
}

/// An object that is in the shared store with other contents than signed.
struct Damaged {
    /// Its store path.
    path: String,
    there: PathBuf,
    reason: String,
}

impl fmt::Display for Damaged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            path,
            there,
            reason,
        } = self;
        write!(f, "{path} was damaged ({reason}) in {}", there.display())
    }
}

impl Damaged {
    /// What to say if it isn't replaced now.
    fn kept(&self) -> String {
        format!(
            "{} is damaged ({}) in {}. The next build that reaches the binary caches repairs it",
            self.path,
            self.reason,
            self.there.display()
        )
    }
}

/// The object in the shared `store` that made an install or a restore fail.
fn damaged_object(store: &Path, err: &BuildError) -> Option<Damaged> {
    let BuildError::Cache(jdix_store::Error::Store { path, source }) = err else {
        return None;
    };
    let there = store.join(path.strip_prefix("/nix/store/")?);
    let damaged = matches!(
        source.kind(),
        io::ErrorKind::InvalidData | io::ErrorKind::PermissionDenied
    );
    (damaged && there.symlink_metadata().is_ok()).then(|| Damaged {
        path: path.clone(),
        there,
        reason: source.to_string(),
    })
}

/// Whether the object at the store path `path` is no longer in the shared `store`.
fn is_gone(store: &Path, path: &str) -> bool {
    path.strip_prefix("/nix/store/").is_some_and(|name| {
        let found = store.join(name).symlink_metadata();
        found.is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
    })
}

/// The object that a replay needs from the shared `store`, if it is no longer there.
fn gone_object(store: &Path, err: &BuildError) -> Option<String> {
    match err {
        BuildError::Cache(jdix_store::Error::Store { path, .. }) if is_gone(store, path) => {
            Some(path.clone())
        }
        _ => None,
    }
}

/// `err` of building `logical` offline, if all it needed was to be relocated from what was
/// downloaded before, but `gone` is no longer in the shared `store`. Alone, `err` is about
/// a build that nobody asked for.
fn needs_download(err: Error, logical: &str, gone: &str, store: &Path) -> Error {
    Error::msg(format!(
        "{} has to be relocated again, but {gone}, which jdix downloaded for it, is no longer \
         in {}. jdix can't download it offline: run this once without --offline\n\
         It can't be built here instead: {err}",
        short_name(logical),
        store.display()
    ))
}

/// Receipts for one identity, under an exclusive lock on the runtime
/// directory. Open one per process at a time: a second open waits for the
/// first. Use [Self::read_for] and [Self::publish_for] for other records.
pub struct Runtime {
    // Unlocked explicitly, so that a child another thread is just starting
    // doesn't keep it from the automatic collection that follows.
    _guard: FileLock,
    pub store: PathBuf,
    metadata: PathBuf,
}

/// A record, and when it was published, as [Runtime::modified].
type Dated<T> = (T, Option<u64>);

impl Runtime {
    pub fn open(root: &Path, identity: &str) -> Result<Self> {
        let dir = root.join("runtime");
        let guard = FileLock::exclusive(Self::directory(&dir)?)?;
        Self::with_guard(&dir, identity, guard)
    }

    /// [Self::open], telling `report` if this waits for another process, unless `said`.
    pub(crate) fn open_saying(
        root: &Path,
        identity: &str,
        report: &dyn Reporter,
        said: &Cell<bool>,
    ) -> Result<Self> {
        let dir = root.join("runtime");
        let guard = crate::waiting::exclusive(Self::directory(&dir)?, report, said)?;
        Self::with_guard(&dir, identity, guard)
    }

    fn directory(dir: &Path) -> Result<File> {
        crate::fs::private_dir(dir)?;
        Ok(File::options()
            .read(true)
            .custom_flags(rustix::fs::OFlags::DIRECTORY.bits() as i32)
            .open(dir)?)
    }

    fn with_guard(dir: &Path, identity: &str, guard: FileLock) -> Result<Self> {
        let store = dir.join("store");
        crate::fs::private_dir(&store)?;
        let key = hex::encode(Sha256::digest(identity));
        Ok(Self {
            _guard: guard,
            store,
            metadata: dir.join(format!("{key}.json")),
        })
    }

    /// [Self::open], or None if another process has it now.
    fn open_free(root: &Path, identity: &str) -> Result<Option<Self>> {
        let dir = root.join("runtime");
        match crate::waiting::try_exclusive(Self::directory(&dir)?)? {
            Ok(guard) => Self::with_guard(&dir, identity, guard).map(Some),
            Err(_) => Ok(None),
        }
    }

    /// The lock of [Self::open], or None if another process has it. Nothing is
    /// created: without the directory, nobody uses it.
    pub(crate) fn try_lock(root: &Path) -> Result<Option<FileLock>> {
        Self::lock_within(root, None)
    }

    /// [Self::try_lock], waiting for as long as `patience` says.
    pub(crate) fn lock_within(
        root: &Path,
        patience: Option<&Patience<'_>>,
    ) -> Result<Option<FileLock>> {
        let flags = rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::NOFOLLOW;
        let dir = File::options()
            .read(true)
            .custom_flags(flags.bits() as i32)
            .open(root.join("runtime"))?;
        Ok(match patience {
            Some(patience) => patience.exclusive(dir)?,
            None => crate::waiting::try_exclusive(dir)?.ok(),
        })
    }

    /// Read a record in `root`. It is only ever replaced as a whole. But without the
    /// lock, another process can replace it, and remove what it names, at any time.
    pub(crate) fn read_in<T: for<'de> Deserialize<'de>>(
        root: &Path,
        identity: &str,
    ) -> Result<Option<T>> {
        Ok(Self::read_dated(root, identity)?.map(|(value, _)| value))
    }

    /// [Self::read_in], and when that very record was published, as [Self::modified].
    pub(crate) fn read_dated<T: for<'de> Deserialize<'de>>(
        root: &Path,
        identity: &str,
    ) -> Result<Option<Dated<T>>> {
        Self::read_path(&Self::path_in(root, identity))
    }

    /// Where a record in `root` is.
    pub(crate) fn path_in(root: &Path, identity: &str) -> PathBuf {
        let key = hex::encode(Sha256::digest(identity));
        root.join("runtime").join(format!("{key}.json"))
    }

    /// Remove a record in `root`, returning whether one existed. The caller has the lock.
    pub(crate) fn remove_in(root: &Path, identity: &str) -> Result<bool> {
        Self::remove_path(&Self::path_in(root, identity))
    }

    fn record(&self, identity: &str) -> PathBuf {
        let key = hex::encode(Sha256::digest(identity));
        self.metadata.with_file_name(format!("{key}.json"))
    }

    /// When the record was last published, in seconds since the epoch.
    pub fn modified(&self) -> Option<u64> {
        Self::modified_at(&self.metadata.metadata().ok()?)
    }

    fn modified_at(meta: &fs::Metadata) -> Option<u64> {
        Some(
            (meta.modified().ok()?)
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs(),
        )
    }

    pub fn read<T: for<'de> Deserialize<'de>>(&self) -> Result<Option<T>> {
        Ok(Self::read_path(&self.metadata)?.map(|(value, _)| value))
    }

    /// Read another identity's record under the same lock.
    pub fn read_for<T: for<'de> Deserialize<'de>>(&self, identity: &str) -> Result<Option<T>> {
        Ok(Self::read_path(&self.record(identity))?.map(|(value, _)| value))
    }

    /// Publish another identity's record under the same lock.
    pub fn publish_for(&self, identity: &str, value: &impl Serialize) -> Result<()> {
        Ok(self.try_publish_for(identity, value)?)
    }

    /// [Self::publish_for] with an error that says what failed.
    pub(crate) fn try_publish_for(
        &self,
        identity: &str,
        value: &impl Serialize,
    ) -> std::result::Result<(), Failure> {
        Self::publish_path(&self.record(identity), value)
    }

    /// [Self::read], but a damaged record counts as none, and `report` hears of it. What
    /// it was about is then verified or built as if for the first time. The file stays
    /// until a new record replaces it.
    ///
    /// Only for a caller that makes the thing again. Whoever deletes because there is no
    /// record needs [Self::read_in].
    pub(crate) fn usable<T: for<'de> Deserialize<'de>>(
        &self,
        report: &dyn Reporter,
    ) -> Result<Option<T>> {
        Ok(Self::usable_at(&self.metadata, report)?.map(|(value, _)| value))
    }

    /// [Self::usable] for another identity under the same lock.
    pub(crate) fn usable_for<T: for<'de> Deserialize<'de>>(
        &self,
        identity: &str,
        report: &dyn Reporter,
    ) -> Result<Option<T>> {
        Ok(Self::usable_at(&self.record(identity), report)?.map(|(value, _)| value))
    }

    /// [Self::usable] for a record in `root`, without the lock.
    pub(crate) fn usable_in<T: for<'de> Deserialize<'de>>(
        root: &Path,
        identity: &str,
        report: &dyn Reporter,
    ) -> Result<Option<T>> {
        Ok(Self::usable_dated(root, identity, report)?.map(|(value, _)| value))
    }

    /// [Self::usable_in] with the date, as [Self::read_dated].
    pub(crate) fn usable_dated<T: for<'de> Deserialize<'de>>(
        root: &Path,
        identity: &str,
        report: &dyn Reporter,
    ) -> Result<Option<Dated<T>>> {
        Self::usable_at(&Self::path_in(root, identity), report)
    }

    fn usable_at<T: for<'de> Deserialize<'de>>(
        path: &Path,
        report: &dyn Reporter,
    ) -> Result<Option<Dated<T>>> {
        Ok(match Self::look_at(path)? {
            Some(Err(damage)) => {
                let path = path.display();
                report.warn(&format!("ignoring the damaged record {path}: {damage}"));
                None
            }
            Some(Ok(record)) => Some(record),
            None => None,
        })
    }

    /// The record and its date, both from one opened file.
    fn read_path<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<Dated<T>>> {
        let record = Self::look_at(path)?.transpose();
        record.map_err(|damage| Error::msg(format!("cannot read {}: {damage}", path.display())))
    }

    /// A record, or why its text is damaged. An error, which names the file, if it can't
    /// be read at all, or if it is whole but not of a form that this version knows: then
    /// it may be of a newer one, and nothing may replace it.
    fn look_at<T: for<'de> Deserialize<'de>>(
        path: &Path,
    ) -> Result<Option<std::result::Result<Dated<T>, String>>> {
        let unreadable = |err: &dyn std::fmt::Display| {
            Error::msg(format!("cannot read {}: {err}", path.display()))
        };
        let file = match File::options()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(unreadable(&err)),
        };
        let meta = file.metadata().map_err(|err| unreadable(&err))?;
        if !meta.is_file() || meta.len() > MAX_RECEIPT {
            return Err(unreadable(&"invalid jdix receipt"));
        }
        let mut bytes = Vec::new();
        (file.take(MAX_RECEIPT).read_to_end(&mut bytes)).map_err(|err| unreadable(&err))?;
        let err = match serde_json::from_slice(&bytes) {
            Ok(record) => return Ok(Some(Ok((record, Self::modified_at(&meta))))),
            Err(err) => err,
        };
        // A field that doesn't fit can come before the place where the text is cut off.
        match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Err(broken) => Ok(Some(Err(broken.to_string()))),
            Ok(_) => Err(Error::msg(format!(
                "cannot use {}: {err}. A newer jdix may have written it. It can be deleted, \
                 which only costs checking or building again",
                path.display()
            ))),
        }
    }

    pub fn publish(&self, value: &impl Serialize) -> Result<()> {
        Ok(self.try_publish(value)?)
    }

    /// [Self::publish] with an error that says what failed.
    pub(crate) fn try_publish(&self, value: &impl Serialize) -> std::result::Result<(), Failure> {
        Self::publish_path(&self.metadata, value)
    }

    /// Remove this identity's record, returning whether one existed.
    pub fn remove(&self) -> Result<bool> {
        Self::remove_path(&self.metadata)
    }

    /// Remove another identity's record under the same lock, returning whether
    /// one existed.
    pub fn remove_for(&self, identity: &str) -> Result<bool> {
        Self::remove_path(&self.record(identity))
    }

    fn remove_path(path: &Path) -> Result<bool> {
        match fs::remove_file(path) {
            Ok(()) => {
                if let Some(parent) = path.parent() {
                    File::open(parent)?.sync_all()?;
                }
                Ok(true)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    fn publish_path(path: &Path, value: &impl Serialize) -> std::result::Result<(), Failure> {
        // Never keep a record that reading would refuse.
        let bytes = serde_json::to_vec(value).map_err(Error::from)?;
        if bytes.len() as u64 > MAX_RECEIPT {
            return Err(Failure::harmless(Error::msg("jdix receipt is too large")));
        }
        let parent = path.parent().expect("receipt has a parent");
        let temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.as_file().write_all(&bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(path).map_err(|e| e.error)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    }
}

/// Format a fail-closed replay error that names `selection`, notes the receipt
/// was left unchanged, and points to `store forget-receipt`.
pub(crate) fn receipt_replay_error(selection: &str, err: impl std::fmt::Display) -> Error {
    Error::msg(format!(
        "recorded signed receipt for '{selection}' failed to replay: {err}; \
         the receipt was left unchanged. Run `store forget-receipt {selection}` to discard it."
    ))
}

fn receipt_identity(selection: &str) -> Result<String> {
    if let Some(rest) = selection.strip_prefix("devshell:") {
        if !rest.is_empty() {
            return Ok(selection.to_owned());
        }
    } else if let Some(rest) = selection.strip_prefix("output:") {
        if !rest.is_empty() {
            return Ok(selection.to_owned());
        }
    } else if let Some(rest) = selection.strip_prefix("/nix/store/")
        && !rest.is_empty()
    {
        return if selection.ends_with(".drv") {
            Ok(format!("devshell:{selection}"))
        } else {
            Ok(format!("output:{selection}"))
        };
    }
    Err(Error::msg(format!(
        "invalid receipt selection '{selection}': expected 'devshell:<drv>', 'output:<path>', or a /nix/store/ path"
    )))
}

/// Discard the recorded signed receipt for `selection` under `<root>/runtime/`,
/// leaving all other receipts untouched.
///
/// For a `devshell:<drv>` selection (or a `/nix/store/*.drv` path), this also
/// discards the matching `devenv-v2:<drv>` cached environment capture so the
/// next shell entry re-verifies instead of reusing it.
///
/// Accepts `devshell:<drv>`, `output:<path>`, or a `/nix/store/` path (`.drv`
/// selects `devshell:<drv>`, anything else selects `output:<path>`).
/// Returns `true` if a receipt or cached capture was removed, `false` if none
/// was recorded.
pub fn forget_receipt(root: &Path, selection: &str) -> Result<bool> {
    forget_receipt_reporting(root, selection, &crate::Quiet)
}

/// [forget_receipt], telling `report` if this has to wait for another jdix.
pub fn forget_receipt_reporting(
    root: &Path,
    selection: &str,
    report: &dyn Reporter,
) -> Result<bool> {
    let identity = receipt_identity(selection)?;
    if !root.join("runtime").is_dir() {
        return Ok(false);
    }
    let runtime = Runtime::open_saying(root, &identity, report, &Cell::new(false))?;
    let mut removed = runtime.remove()?;
    if let Some(drv) = identity.strip_prefix("devshell:") {
        removed |= runtime.remove_for(&format!("devenv-v2:{drv}"))?;
    }
    Ok(removed)
}

#[cfg(test)]
thread_local! {
    /// Called by [Prefix::retain] with the prefix after syncing its marker.
    static MARKER_SYNCED: std::cell::Cell<fn(&Path) -> io::Result<()>> =
        const { std::cell::Cell::new(|_| Ok(())) };
}

/// A fresh private prefix `<root>/<id>/r`, removed unless kept.
pub struct Prefix {
    pub dir: PathBuf,
    keep: bool,
}

impl Prefix {
    /// Create a prefix, held by this process as [crate::store::hold] says.
    pub fn new(root: &Path) -> Result<Self> {
        Ok(Self::create(root)?)
    }

    /// [Self::new] with an error that says what failed.
    pub(crate) fn create(root: &Path) -> std::result::Result<Self, Failure> {
        let store = crate::store::store_lock(root, rustix::fs::FlockOperation::LockShared)?;
        let dir = tempfile::Builder::new()
            .prefix("")
            .rand_bytes(ID_LEN)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(root)?
            .keep();
        let prefix = Self { dir, keep: false };
        crate::store::hold(&prefix.dir)?;
        drop(store);
        crate::fs::make_private(&prefix.path())?;
        Ok(prefix)
    }

    /// A kept prefix, now held by this process, if it is still there.
    pub fn existing(root: &Path, id: &str) -> Option<Self> {
        Self::existing_by(root, id, false)
    }

    /// [Self::existing], or None if `store gc` has it locked.
    pub(crate) fn try_existing(root: &Path, id: &str) -> Option<Self> {
        Self::existing_by(root, id, true)
    }

    fn existing_by(root: &Path, id: &str, try_only: bool) -> Option<Self> {
        if id.len() != ID_LEN || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        let dir = root.join(id);
        // Without a marker it is another command's, which removes it if it
        // fails.
        let usable = || dir.join("r").is_dir() && dir.join(MARKER).is_file();
        crate::store::hold_if(&dir, try_only, usable).ok()?;
        crate::store::touch_prefix(&dir);
        Some(Self { dir, keep: true })
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join("r")
    }

    pub fn id(&self) -> String {
        self.dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Keep the prefix, so that other commands can use it. They find it by
    /// its marker, which appears complete or not at all. `path` is the output of `logical`,
    /// or a program in it.
    pub fn retain(&mut self, logical: &str, path: &Path) -> Result<()> {
        Ok(self.retain_with(logical, path, false)?)
    }

    /// [Self::retain], saying whether the prefix refers to shared objects.
    pub(crate) fn retain_with(
        &mut self,
        logical: &str,
        path: &Path,
        shared: bool,
    ) -> std::result::Result<(), Failure> {
        let mut marker = tempfile::NamedTempFile::new_in(&self.dir)?;
        serde_json::to_writer(
            &mut marker,
            &KeptMarker {
                marker: Marker {
                    logical: logical.to_owned(),
                    path: crate::store::output_of(&self.dir, path.to_owned()),
                },
                transform_version: jdix_relocate::TRANSFORM_VERSION,
                shared,
            },
        )
        .map_err(io::Error::from)?;
        marker.as_file().sync_all()?;
        #[cfg(test)]
        MARKER_SYNCED.get()(&self.dir)?;
        // Another command may use it from the rename on, even if that
        // reports an error. Collection removes it if nothing does.
        self.keep = true;
        marker
            .persist_noclobber(self.dir.join(MARKER))
            .map_err(|err| err.error)?;
        Ok(())
    }
}

impl Drop for Prefix {
    fn drop(&mut self) {
        if !self.keep && remove_tree(&self.dir).is_ok() {
            // Nothing is left to protect, and the lock needs an open file.
            if let Some(root) = self.dir.parent() {
                crate::store::forget_deleted(root, &self.dir);
            }
        }
    }
}

/// Remove a tree whose directories may be read-only.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    match jdix_core::tree::remove(path) {
        // A command that doesn't wait for this one noted a use of the build in it.
        Err(err) if err.kind() == io::ErrorKind::DirectoryNotEmpty => jdix_core::tree::remove(path),
        result => result,
    }
}

fn selected(report: &Report, logical: &str) -> Result<PathBuf> {
    report
        .objects
        .first()
        .filter(|object| object.source.store_path == logical)
        .map(|object| object.path.clone())
        .ok_or_else(|| Error::msg("unexpected Nix package output"))
}

/// Where `purpose` finds what it wants in the relocated prefix.
fn located(
    purpose: Purpose<'_>,
    report: &Report,
    shared: Option<&SharedObjects>,
    logical: &str,
    prefix: &Path,
) -> Result<PathBuf> {
    match (purpose, shared) {
        (Purpose::Run(app), Some(shared)) => Ok(app.path_beside(report, shared, prefix)?),
        (Purpose::Run(app), None) => Ok(app.path(report, prefix)?),
        (Purpose::Build(_), _) => selected(report, logical),
    }
}

/// How long a command waits for the overdue collection of local builds.
const AUTO_GC_WAITS: std::time::Duration = std::time::Duration::from_secs(10);

/// What a local build is of.
#[derive(Clone, Copy)]
struct Wanted<'a> {
    flake: &'a Flake,
    resolved: &'a ResolvedInstallable,
    purpose: Purpose<'a>,
    fetches: &'a LockedFetches<'a, Send>,
}

/// Whether to download a damaged shared object again.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Repair {
    Yes,
    /// Use only what is there: the caches just failed.
    No,
}

/// Why a finished local build can't be used.
enum Unrestored {
    /// A new build would need the same, or fail in the same way.
    Stop(Error),
    /// Its record vouches for nothing any more. A new build replaces it.
    Stale(Error),
}

impl From<Error> for Unrestored {
    fn from(err: Error) -> Self {
        Self::Stop(err)
    }
}

/// What the realised path is for.
#[derive(Clone, Copy)]
pub enum Purpose<'a> {
    /// Keep the prefix for `result` links and later builds.
    Build(&'a str),
    /// Locate an app's program.
    Run(&'a AppProgram<'a>),
}

impl<'a> Purpose<'a> {
    fn output(self) -> &'a str {
        match self {
            Self::Build(name) => name,
            Self::Run(app) => app.output(),
        }
    }
}

impl Session {
    /// Run opportunistic automatic garbage collection according to
    /// `self.settings.auto_gc`. Errors are reported via debug logging and never
    /// fail the caller's command.
    pub fn maybe_auto_gc(&self) {
        self.auto_gc(false);
    }

    /// [Self::maybe_auto_gc]. After a command that took its time, it can be `patient`: if
    /// others have kept local builds from being collected for a day more than they should, it
    /// waits a moment for its turn.
    fn auto_gc(&self, patient: bool) {
        // Whether objects in the runtime store can have become unused.
        let mut evicted = false;
        let warn = |err: &Error| self.report.warn(&err.to_string());
        match crate::store::auto_gc_warning(&self.root, &self.settings.auto_gc, &warn) {
            Ok(report) if report.deleted > 0 => {
                evicted = true;
                let reason = if report.triggered_by_low_space {
                    " (low free space)"
                } else {
                    ""
                };
                self.report.debug(&format!(
                    "auto-gc: deleted {} store paths, {} freed{reason}",
                    report.deleted,
                    crate::store::human(report.freed_bytes),
                ));
            }
            Ok(_) => {}
            Err(err) => {
                self.report.debug(&format!("auto-gc skipped: {err}"));
            }
        }
        let mut waited = false;
        // From here on, so that the prefixes above use up none of it.
        let patience = Patience::new(AUTO_GC_WAITS, "cleaning up: ", &*self.report);
        let patience = patient.then_some(&patience);
        if self.collects_old_builds {
            let (policy, now) = (&self.settings.auto_gc, std::time::SystemTime::now());
            let available = |_| crate::store::available_bytes(&self.root);
            match crate::old_builds::auto_collect(&self.root, policy, now, &available, patience) {
                Ok(collected) => {
                    waited = collected.late;
                    if collected.deleted > 0 {
                        evicted = true;
                        let reason = match collected.triggered_by_low_space {
                            true => " (low free space)",
                            false => "",
                        };
                        self.report.debug(&format!(
                            "auto-gc: deleted {}, {} freed{reason}",
                            crate::old_builds::count(collected.deleted),
                            crate::store::human(collected.freed_bytes),
                        ));
                    }
                    for err in collected.errors {
                        self.report.debug(&format!("auto-gc: {err}"));
                    }
                }
                Err(err) => {
                    (self.report).warn(&format!("not deleting old local builds: {err}"));
                }
            }
        }
        let warn = |message: &str| self.report.warn(message);
        let policy = &self.settings.auto_gc;
        // Without new garbage the next command can do it.
        let patience = patience.filter(|_| waited && evicted);
        match crate::store::auto_gc_store_with(&self.root, policy, evicted, warn, patience) {
            Ok(report) if report.deleted > 0 => {
                let reason = if report.triggered_by_low_space {
                    " (low free space)"
                } else {
                    ""
                };
                self.report.debug(&format!(
                    "auto-gc: deleted {} store objects, {} freed{reason}",
                    report.deleted,
                    crate::store::human(report.freed_bytes),
                ));
            }
            Ok(_) => {}
            Err(err) => {
                self.report.debug(&format!("auto-gc store skipped: {err}"));
            }
        }
    }

    /// Realise `name` of a resolved package.
    pub fn realise(
        &self,
        flake: &Flake,
        inputs: &FetchedSources,
        resolved: &ResolvedInstallable,
        purpose: Purpose<'_>,
        fetches: &LockedFetches<'_, Send>,
    ) -> Result<Realised> {
        self.realise_with(flake, InputsOf::Fetched(inputs), resolved, purpose, fetches)
    }

    /// [Self::realise] for an [Evaluation]. It fetches the flake's inputs
    /// only if something has to be built here.
    pub fn realise_evaluation(
        &self,
        evaluation: &Evaluation,
        purpose: Purpose<'_>,
        fetches: &LockedFetches<'_, Send>,
    ) -> Result<Realised> {
        self.realise_with(
            &evaluation.flake,
            InputsOf::Flake(&evaluation.inputs, &evaluation.flake),
            &evaluation.resolved,
            purpose,
            fetches,
        )
    }

    /// [Self::realise] for a package from [Self::evaluate_packages]. It
    /// fetches the flake's inputs only if something has to be built here.
    pub fn realise_evaluated(
        &self,
        package: &Evaluated<'_>,
        purpose: Purpose<'_>,
    ) -> Result<Realised> {
        self.realise_with(
            package.flake,
            InputsOf::Flake(package.inputs, package.flake),
            &package.resolved,
            purpose,
            package.fetches,
        )
    }

    /// Keep the narinfos of a receipt that was just replayed, as jdix 1.5 and
    /// earlier have only the receipt. The caller holds the [Runtime].
    pub(crate) fn keep_replayed<'a>(&self, narinfos: impl Iterator<Item = (&'a str, &'a str)>) {
        let narinfos = narinfos.map(|(key, text)| (key, text.as_bytes()));
        let kept = Narinfos::new(&self.root).keep(&self.client.borrow(), narinfos);
        report_kept(kept, &*self.report);
    }

    fn realise_with(
        &self,
        flake: &Flake,
        inputs: InputsOf<'_>,
        resolved: &ResolvedInstallable,
        purpose: Purpose<'_>,
        fetches: &LockedFetches<'_, Send>,
    ) -> Result<Realised> {
        let wanted = Wanted {
            flake,
            resolved,
            purpose,
            fetches,
        };
        let closure = &resolved.closure;
        let name = purpose.output();
        let logical = closure.outputs().get(name).cloned().ok_or_else(|| {
            Error::msg(format!(
                "derivation '{}' does not have wanted outputs '{name}'",
                closure.drv_path
            ))
        })?;
        let identity = format!("output:{logical}");
        let runtime = match self.free_runtime(&identity)? {
            Some(runtime) => runtime,
            None => {
                // Another command builds. A finished result needs nothing of that.
                match self.finished(flake, inputs, resolved, purpose, fetches) {
                    Ok(Some(path)) => {
                        self.maybe_auto_gc();
                        return Ok(Realised { path });
                    }
                    Ok(None) => {}
                    Err(err) => {
                        let said = format!("not using {logical} beside another jdix: {err}");
                        self.report.debug(&said);
                    }
                }
                self.runtime(&identity)?
            }
        };
        let saved = runtime.usable::<Signed>(&*self.report)?;

        // A kept prefix that still verifies is reused as it is.
        if let Some(Signed {
            receipt,
            prefix: Some(id),
        }) = &saved
            && let Some(dir) = Prefix::existing(&self.root, id)
        {
            let task = Task::start(format!("verifying {}", short_name(&logical)));
            match receipt.verify_relocated(
                closure,
                name,
                &self.client.borrow(),
                &runtime.store,
                &dir.path(),
            ) {
                Ok(report) => {
                    task.finish();
                    self.keep_replayed(receipt.narinfos());
                    let path = located(purpose, &report, None, &logical, &dir.path())?;
                    drop(runtime);
                    self.maybe_auto_gc();
                    return Ok(Realised { path });
                }
                Err(err) => {
                    task.fail();
                    self.report.debug(&format!("replaying {logical}: {err}"));
                }
            }
        }

        let mut dir = Prefix::new(&self.root)?;
        let mut prefix = dir.path();
        let mut substituted = None;
        let mut fresh = false;
        let mut damaged = None;
        let mut gone = None;
        // A replay records this version's relocation in the receipt, which
        // the publish below keeps.
        if let Some(mut saved) = saved {
            let task = Task::start(format!("restoring {}", short_name(&logical)));
            match saved.receipt.replay(
                closure,
                name,
                &self.client.borrow(),
                &runtime.store,
                &prefix,
                &prefix,
            ) {
                Ok(report) => {
                    task.finish();
                    self.keep_replayed(saved.receipt.narinfos());
                    substituted = Some((report, saved.receipt));
                }
                // A stale or unverifiable receipt vouches for nothing.
                // Substitute afresh, or build, in a new prefix.
                Err(err) => {
                    task.fail();
                    self.report.debug(&format!("replaying {logical}: {err}"));
                    damaged = damaged_object(&runtime.store, &err);
                    gone = gone_object(&runtime.store, &err);
                    dir = Prefix::new(&self.root)?;
                    prefix = dir.path();
                }
            }
        }
        // A fixed output that no cache has is fetched below. Its pinned hash is
        // checked either way.
        let fixed = is_fixed_output(closure, name);
        let mut refused = None;
        // Whether to ask the caches again if its source fails.
        let mut again = Again::No;
        // What was built or downloaded here comes before any cache.
        let finished = fixed && substituted.is_none() && {
            let key = self.local_key(flake, closure, name)?;
            Runtime::read_in::<Local>(&self.root, &format!("local:{key}"))
                .is_ok_and(|saved| saved.is_some())
                || self.earlier(flake)?.may_have(&logical)
        };
        if finished {
            again = Again::First;
        } else if substituted.is_none() {
            let task = Task::start(format!("substituting {}", short_name(&logical)));
            let shortcut = match fixed {
                true => self.shortcut(&logical),
                false => None,
            };
            let mut stop = Stop::Other;
            let result = self.install_signed(
                closure,
                name,
                &runtime,
                &prefix,
                shortcut.clone(),
                &mut stop,
            );
            let failure = shortcut.map(|shortcut| shortcut.failure());
            let failure = failure.unwrap_or_default();
            if failure.reason.is_some() {
                again = Again::Second;
            }
            refused = failure.reason;
            substituted = match result {
                // Whatever needs a wrong fixed output is built, with the right one.
                Err(err) if fixed || stop == Stop::Wrong => {
                    refused = Some(err.to_string());
                    dir = Prefix::new(&self.root)?;
                    None
                }
                // What was installed from a cache is damaged. An older build of it is no
                // reason to be silent about that.
                Err(err)
                    if stop == Stop::NoCache
                        && let Some(damaged) = &damaged =>
                {
                    return Err(Error::msg(format!("{err}\n{}", damaged.kept())));
                }
                // A cache could not be asked. That must not start a build, but what is
                // finished here is as good as after a miss.
                Err(err) if stop == Stop::NoCache && !self.no_build => {
                    task.fail();
                    drop(runtime);
                    let path = self.without_cache(wanted, inputs, err)?;
                    self.maybe_auto_gc();
                    return Ok(Realised { path });
                }
                result => result?,
            };
            fresh = substituted.is_some();
            if let Some(reason) = refused.as_ref().filter(|_| !fresh) {
                self.warn_refused(&logical, reason, again == Again::No || failure.new);
            }
            // A miss is not a failure: the build below takes over.
            task.finish();
        }
        if let Some(substituted) = substituted {
            let path = self.keep_signed(purpose, &logical, &runtime, dir, substituted)?;
            drop(runtime);
            self.auto_gc(fresh && matches!(purpose, Purpose::Build(_)));
            return Ok(Realised { path });
        }
        let store = runtime.store.clone();
        drop(runtime);
        let offline = self.settings.offline || self.backend().offline();
        let explained = |err, gone: Option<&str>| match gone {
            // A cache on this machine can have sent it since.
            Some(gone) if offline && is_gone(&store, gone) => {
                needs_download(err, &logical, gone, &store)
            }
            _ => err,
        };
        // Fixed-output derivations are fetched by pinned hash rather than built locally.
        if self.no_build && !fixed {
            let err = Error::msg(format!(
                "refusing to build '{}' locally (--no-build, --dry-run or max-jobs = 0) and no binary cache substituted it",
                closure.drv_path
            ));
            return Err(explained(err, gone.as_deref()));
        }
        let built = (inputs.get(self))
            .and_then(|inputs| self.build_locally(wanted, inputs, dir, &mut gone))
            .map_err(|err| explained(err, gone.as_deref()));
        let (path, built) = match built {
            Err(err) if fixed => {
                match self.substitute_after_all(closure, purpose, &logical, again, refused) {
                    Ok(Some(path)) => (path, true),
                    Ok(None) => return Err(err),
                    Err(reason) => return Err(and_no_cache(err, &reason)),
                }
            }
            built => built?,
        };
        self.auto_gc(built && matches!(purpose, Purpose::Build(_)));
        Ok(Realised { path })
    }

    /// The finished local build of what a cache could not be asked for, as `err` says. It
    /// is verified as always. Nothing is built, and no cache is asked again. If there is
    /// none, the error is `err`.
    fn without_cache(
        &self,
        wanted: Wanted<'_>,
        inputs: InputsOf<'_>,
        err: Error,
    ) -> Result<PathBuf> {
        let closure = &wanted.resolved.closure;
        let key = self.local_key(wanted.flake, closure, wanted.purpose.output())?;
        let saved = Runtime::read_in::<Local>(&self.root, &format!("local:{key}"));
        if matches!(saved, Ok(None)) {
            return Err(err);
        }
        let restored = inputs.present(self).and_then(|inputs| {
            let inputs =
                inputs.ok_or_else(|| Error::msg("an input of its flake has to be downloaded"))?;
            let runtime = self.runtime(&format!("local:{key}"))?;
            let mut dir = Prefix::new(&self.root)?;
            self.restore_locally(wanted, inputs, &runtime, &mut dir, Repair::No)
                .map_err(|err| match err {
                    Unrestored::Stop(err) | Unrestored::Stale(err) => err,
                })
        });
        match restored {
            Ok(Some(path)) => {
                let name = wanted.purpose.output();
                let logical = closure.outputs().get(name).unwrap_or(&closure.drv_path);
                let name = short_name(logical);
                let used = format!("a binary cache failed, so using the finished build of {name}");
                self.report.warn(&match self.said_no_cache.replace(true) {
                    true => used,
                    false => format!("{used}: {err}"),
                });
                Ok(path)
            }
            Ok(None) => Err(err),
            Err(reason) => Err(Error::msg(format!(
                "{err}\nThe finished build of it here can't be used instead: {reason}"
            ))),
        }
    }

    /// Install a package from the caches. None if they don't have it.
    fn install_signed(
        &self,
        closure: &FlakeClosure,
        name: &str,
        runtime: &Runtime,
        prefix: &Path,
        shortcut: Option<Shortcut>,
        stop: &mut Stop,
    ) -> Result<Option<(Report, SubstitutionReceipt)>> {
        let substituter = Substituter {
            shortcut,
            ..self.substituter()
        };
        // Around all attempts: a cache can refuse something in one, and be down in the next.
        let (result, wrong) = jdix_core::checks::watch(|| {
            self.repairing(&runtime.store, || {
                ClosurePlan::substitute_recorded_concurrent(
                    closure,
                    name,
                    &self.client.borrow(),
                    &runtime.store,
                    prefix,
                    prefix,
                    |key| substituter.get(key),
                )
                .inspect_err(|err| {
                    *stop = match err {
                        BuildError::Fixed { .. } => Stop::Wrong,
                        err if crate::failure::is_no_cache(err) => Stop::NoCache,
                        _ => Stop::Other,
                    }
                })
            })
        });
        if let Some(wrong) = &wrong {
            // Whoever else watches wants to know it too.
            jdix_core::checks::refused(wrong);
        }
        // A damaged object that was replaced is in `wrong` as well. So whatever a cache
        // refused to send for that needs no look of its own.
        let refused = (substituter.refused.get().cloned())
            .or_else(|| wrong.map(|wrong| printable_text(&wrong)));
        let result = match refused {
            Some(reason) if *stop == Stop::NoCache => {
                *stop = Stop::Other;
                result.map_err(|err| Error::msg(format!("{err}\nThis was also wrong: {reason}")))
            }
            _ => result,
        };
        if result.is_ok() {
            substituter.keep_narinfos(&*self.report);
        }
        substituter.flush_debug(&*self.report);
        result
    }

    /// Keep what [Self::install_signed] installed in `dir`, and return its path.
    fn keep_signed(
        &self,
        purpose: Purpose<'_>,
        logical: &str,
        runtime: &Runtime,
        mut dir: Prefix,
        (report, receipt): (Report, SubstitutionReceipt),
    ) -> Result<PathBuf> {
        let path = located(purpose, &report, None, logical, &dir.path())?;
        dir.retain(logical, &path)?;
        runtime.publish(&Signed {
            receipt,
            prefix: Some(dir.id()),
        })?;
        Ok(path)
    }

    /// The source of the fixed output `logical` failed. If `again` says so, give the caches
    /// their usual attempts, but only once in a session if they fail. The error is why they
    /// can't be used, at first `refused`. None if they just don't have it.
    fn substitute_after_all(
        &self,
        closure: &FlakeClosure,
        purpose: Purpose<'_>,
        logical: &str,
        again: Again,
        refused: Option<String>,
    ) -> std::result::Result<Option<PathBuf>, String> {
        let shortcut = match again {
            Again::Second if !self.failing.gave_up() => None,
            Again::First => self.last_attempt(logical),
            _ => return refused.map_or(Ok(None), Err),
        };
        let ask = || {
            let runtime = self.runtime(&format!("output:{logical}"))?;
            let dir = Prefix::new(&self.root)?;
            let found = self.install_signed(
                closure,
                purpose.output(),
                &runtime,
                &dir.path(),
                shortcut.clone(),
                &mut Stop::Other,
            )?;
            found
                .map(|found| self.keep_signed(purpose, logical, &runtime, dir, found))
                .transpose()
        };
        let found = ask().map_err(|err| {
            self.failing.give_up();
            err.to_string()
        })?;
        match shortcut.and_then(|shortcut| shortcut.failure().reason) {
            Some(reason) if found.is_none() => Err(reason),
            _ => Ok(found),
        }
    }

    /// How to ask the caches for `logical` if they were not asked for it yet and its source
    /// failed. None for the usual attempts. Once those failed in this session, each cache
    /// that didn't fail gets one request.
    pub(crate) fn last_attempt(&self, logical: &str) -> Option<Shortcut> {
        self.failing
            .gave_up()
            .then(|| self.shortcut(logical))
            .flatten()
    }

    /// How to ask the caches for a fixed output that was asked for itself.
    pub(crate) fn shortcut(&self, logical: &str) -> Option<Shortcut> {
        narinfo_key(logical).map(|key| Shortcut::new(key, self.failing.clone()))
    }

    /// Ask the [TrustPolicy] about Go modules during `run`, and prefer its own
    /// error to the library's refusal.
    pub(crate) fn asking_for_go_modules<T>(
        &self,
        flake: &Flake,
        run: impl FnOnce(
            &mut dyn FnMut(
                &[GoProxyRequest],
            ) -> std::result::Result<Option<PublicGoProxy>, BuildError>,
        ) -> std::result::Result<T, BuildError>,
    ) -> std::result::Result<T, Failure> {
        let mut refused = None;
        let result = run(&mut |requests| {
            let chosen = self.trust.go_proxy(flake, requests);
            Ok(chosen.unwrap_or_else(|err| {
                refused = Some(err);
                None
            }))
        });
        match refused {
            Some(err) => Err(err.into()),
            None => Ok(result?),
        }
    }

    /// Decide whether the builds in `plan` may start for `flake`, and announce
    /// them. This and [Self::allow_evaluation_builds] are the one place with the
    /// rules for every local build: of a package, of a development shell's inputs,
    /// and during evaluation. Nothing of `plan` has started, and nothing may
    /// without this.
    pub(crate) fn allow_builds(
        &self,
        flake: &Flake,
        plan: &ClosurePlan,
    ) -> std::result::Result<(), Failure> {
        self.allow(plan, |derivations| {
            self.trust.network_builds(flake, derivations)
        })
    }

    /// [Self::allow_builds] for what evaluation reads. Only the question about
    /// builders with network access differs.
    pub(crate) fn allow_evaluation_builds(&self, flake: &Flake, plan: &ClosurePlan) -> Result<()> {
        self.allow(plan, |derivations| {
            self.trust.network_builds_in_evaluation(flake, derivations)
        })
        .map_err(Error::from)
    }

    /// `network` asks the [TrustPolicy] about the builders that have network
    /// access.
    fn allow(
        &self,
        plan: &ClosurePlan,
        network: impl Fn(&[String]) -> Result<()>,
    ) -> std::result::Result<(), Failure> {
        check_no_build_for_plan(self.no_build, plan.builds()).map_err(Failure::harmless)?;
        check_offline_for_plan(self.settings.offline, plan).map_err(Failure::harmless)?;
        if !plan.network_builds().is_empty() {
            network(plan.network_builds())?;
        }
        check_sandbox_for_plan(plan.builds(), require_sandbox).map_err(Failure::harmless)?;
        announce(&*self.report, plan);
        Ok(())
    }

    /// Say which finished downloads `plan` takes from earlier builds, as the
    /// flake may have wanted new contents under the old hash. One that this
    /// session got itself, for another package, is not worth a word: pass the
    /// result to [Self::remember_got] once `plan` is realized.
    pub(crate) fn announce_reused(&self, plan: &ClosurePlan) -> Vec<String> {
        let mut seen = self.seen.borrow_mut();
        let mut new = Vec::new();
        for drv in plan.reused() {
            if seen.insert(drv.clone()) {
                new.push(short_name(drv));
            }
        }
        if let Some(text) = reused_text(&new) {
            self.report.progress(&text);
        }
        plan.fetches()
            .iter()
            .chain(plan.builds())
            .cloned()
            .collect()
    }

    /// Don't announce these derivations, whose outputs this session got.
    pub(crate) fn remember_got(&self, drvs: Vec<String>) {
        self.seen.borrow_mut().extend(drvs);
    }

    /// [Runtime::open] for this session, which says so if it has to wait.
    pub(crate) fn runtime(&self, identity: &str) -> Result<Runtime> {
        Runtime::open_saying(&self.root, identity, &*self.report, &self.said_waiting)
    }

    /// [Self::runtime], or None if this would have to wait.
    pub(crate) fn free_runtime(&self, identity: &str) -> Result<Option<Runtime>> {
        Runtime::open_free(&self.root, identity)
    }

    /// Whether a build can use `logical` without a cache or a builder:
    /// it is realised, or a recorded substitution can replay it. The
    /// record is not verified here.
    pub fn reusable(&self, logical: &str) -> Result<bool> {
        if crate::store::find_realised(&self.root, logical)?.is_some() {
            return Ok(true);
        }
        let identity = format!("output:{logical}");
        let record = Runtime::usable_in::<Signed>(&self.root, &identity, &*self.report)?;
        Ok(record.is_some())
    }

    /// The finished build that `runtime` has recorded, verified. None if there is none.
    /// Nothing is built, and a cache is only asked for a `repair`. If it is in no prefix
    /// that can be used as it is, it is relocated to `dir`.
    fn restore_locally(
        &self,
        wanted: Wanted<'_>,
        inputs: &FetchedSources,
        runtime: &Runtime,
        dir: &mut Prefix,
        repair: Repair,
    ) -> std::result::Result<Option<PathBuf>, Unrestored> {
        let Wanted {
            flake,
            resolved,
            purpose,
            fetches,
        } = wanted;
        let closure = &resolved.closure;
        let name = purpose.output();
        let logical = &closure.outputs()[name];
        let key = self.local_key(flake, closure, name)?;
        let work = self.root.join("local").join(key);
        let (store, builds) = (work.join("store"), work.join("builds"));
        let usage = crate::projects::Usage::new(flake, &closure.attribute, Some(name));
        let go_proxy = PublicGoProxy::undecided();
        // Not below, where an error means to build again and replace the record.
        let saved = runtime.usable::<Local>(&*self.report)?;
        // A record that no longer restores vouches for nothing: build afresh.
        let mut damage = None;
        let mut replaced = BTreeSet::new();
        let mut restore = |again: &mut bool| {
            let Some(saved) = saved.clone() else {
                return Ok(None);
            };
            let pin = (saved.pin()).ok_or_else(|| Error::msg("invalid jdix receipt"))?;
            let receipt = LocalBuildReceipt::open(&work.join(RECEIPT), pin)?;
            // Restoring sends nothing, so it needs no decision about Go modules.
            let mut options = PlanOptions::new()
                .with_public_go_proxy(&go_proxy)
                .with_fixed_builders()
                .with_inputs(inputs)
                .with_fetches(fetches);
            if saved.shared.is_some() {
                options = options.with_signed_store(&runtime.store);
            }
            let options = self.limited(options);
            let package = receipt.restore_package(
                &flake.snapshot,
                closure,
                name,
                &self.client.borrow(),
                jdix_nix_build::BuildDirs::new(&store, &builds),
                options,
            );
            let package = package.inspect_err(|err| {
                let object = damaged_object(&runtime.store, err);
                if let Some(object) = object.filter(|object| !replaced.contains(&object.path)) {
                    let replaced_now = match repair {
                        Repair::Yes => self.replace(&runtime.store, &object),
                        Repair::No => Err(Error::msg(object.kept())),
                    };
                    match replaced_now {
                        Ok(true) => *again = replaced.insert(object.path),
                        Ok(false) => {}
                        Err(err) => damage = Some(err),
                    }
                }
            })?;
            Ok(Some((package, saved)))
        };
        let restored: Result<_> = loop {
            let mut again = false;
            let restored = restore(&mut again);
            if !again {
                break restored;
            }
        };
        match restored {
            Ok(Some((package, mut saved))) => {
                usage.note(&work, &*self.report);
                self.warn_skipped(flake, inputs);
                if let Some((dir, (report, shared))) =
                    self.kept_local(Some(runtime), &package, &saved, logical)
                {
                    let path = located(purpose, &report, shared.as_ref(), logical, &dir.path())?;
                    return Ok(Some(path));
                }
                // Another build of it can have been changed since, so read every byte.
                let (report, shared) = self.relocate_local(runtime, package, dir, logical, true)?;
                let path = located(purpose, &report, shared.as_ref(), logical, &dir.path())?;
                dir.retain_with(logical, &path, shared.is_some())
                    .map_err(Error::from)?;
                let reusable = self.reusable_prefix(dir);
                if saved.prefix != reusable {
                    saved.prefix = reusable;
                    // The new copy is complete. Without the record, the
                    // next build only relocates again.
                    if let Err(err) = runtime.publish(&saved) {
                        self.report.debug(&format!("recording {logical}: {err}"));
                    }
                }
                Ok(Some(path))
            }
            Ok(None) => Ok(None),
            // A new plan needs the same object. Stop while the finished
            // build is still there for when it is repaired.
            Err(err) => Err(damage.map_or(Unrestored::Stale(err), Unrestored::Stop)),
        }
    }

    /// Relocate a finished build to `dir`.
    fn relocate_local(
        &self,
        runtime: &Runtime,
        package: jdix_nix_build::LocalPackage,
        dir: &Prefix,
        logical: &str,
        again: bool,
    ) -> Result<(Report, Option<SharedObjects>)> {
        let prefix = dir.path();
        let task = Task::start(format!("relocating {}", short_name(logical)));
        let relocated = match self.relocate_shared(runtime, &package, &dir.dir, again)? {
            Some((shared, report)) => (report, Some(shared)),
            None => (package.relocate(&prefix, &prefix)?.relocation, None),
        };
        task.finish();
        let first = relocated.0.objects.first();
        if first.is_none_or(|o| o.source.store_path != logical) {
            return Err(Error::msg("unexpected local build output"));
        }
        Ok(relocated)
    }

    /// Returns whether it had to build, too. If `gone` is None, it becomes an object that a
    /// finished build can't be restored without, if one is no longer in the shared store.
    fn build_locally(
        &self,
        wanted: Wanted<'_>,
        inputs: &FetchedSources,
        mut dir: Prefix,
        gone: &mut Option<String>,
    ) -> Result<(PathBuf, bool)> {
        let Wanted {
            flake,
            resolved,
            purpose,
            fetches,
        } = wanted;
        let closure = &resolved.closure;
        let name = purpose.output();
        let logical = &closure.outputs()[name];
        let key = self.local_key(flake, closure, name)?;
        let runtime = self.runtime(&format!("local:{key}"))?;
        match self.restore_locally(wanted, inputs, &runtime, &mut dir, Repair::Yes) {
            Ok(Some(path)) => return Ok((path, false)),
            Ok(None) => {}
            Err(Unrestored::Stop(err)) => return Err(err),
            Err(Unrestored::Stale(err)) => {
                self.report.debug(&format!("restoring {logical}: {err}"));
                // The package itself from a cache comes first: with that, nothing that the
                // build here needs has to be downloaded.
                if gone.is_none() {
                    // Not from `err`: once a new build has failed, that is about its receipt.
                    let saved = runtime.usable::<Local>(&*self.report);
                    let shared = saved.ok().flatten().and_then(|saved| saved.shared);
                    let mut objects = shared.into_iter().flat_map(|shared| shared.objects);
                    *gone = objects.find(|path| is_gone(&runtime.store, path));
                }
            }
        }
        let work = self.root.join("local").join(&key);
        let (store, builds) = (work.join("store"), work.join("builds"));
        let usage = crate::projects::Usage::new(flake, &closure.attribute, Some(name));
        let go_proxy = PublicGoProxy::undecided();
        if !is_fixed_output(closure, name) {
            require_sandbox()?;
        }
        // An earlier failed attempt leaves nothing to trust. Its downloads are hashed again.
        let kept = crate::devenv::keep_downloads(&work, flake, closure, &*self.report)?;
        crate::fs::private_dir(&work)?;
        // Shows that jdix made it, before anything else is there.
        crate::fs::private_dir(&jdix_store::state_directory(&store)?)?;
        crate::fs::private_dir(&store)?;
        crate::fs::private_dir(&builds)?;
        if !kept {
            crate::projects::record(&work, flake)?;
        }
        usage.note(&work, &*self.report);
        let earlier = self.earlier(flake)?;
        let missing = narinfo_key(logical).ok_or_else(|| Error::msg("invalid output path"))?;
        let task = Task::start(format!("planning the build of {}", short_name(logical)));
        let options = PlanOptions::new()
            .with_public_go_proxy(&go_proxy)
            .with_fixed_builders()
            .with_inputs(inputs)
            .with_fetches(fetches)
            .with_signed_store(&runtime.store)
            .with_earlier_builds(&earlier);
        let options = self.limited(options);
        let substituter = self.substituter();
        let recorded = self.repairing(&runtime.store, || {
            flake.snapshot.plan_recorded_concurrent(
                closure,
                name,
                &self.client.borrow(),
                jdix_nix_build::BuildDirs::new(&store, &builds),
                options,
                |key: &str| {
                    if key == missing {
                        return Err(io::ErrorKind::NotFound.into());
                    }
                    substituter.get(key)
                },
            )
        });
        if let Ok(recorded) = &recorded {
            substituter.keep_narinfos_of(recorded.plan(), &*self.report);
        }
        substituter.flush_debug(&*self.report);
        let mut recorded = recorded?;
        recorded.take_finished(&self.finished.borrow().of(flake))?;
        self.warn_skipped(flake, inputs);
        task.finish();
        warn_damaged(&*self.report, recorded.plan());
        self.warn_refused_by(recorded.plan(), None);
        self.allow_builds(flake, recorded.plan())?;
        let got = self.announce_reused(recorded.plan());
        self.warn_unrelocatable(recorded.plan(), closure, &dir.path());
        let shared = Shared::new(key, recorded.plan());
        let mut send = self.sender();
        let (package, receipt) = self.asking_for_go_modules(flake, |ask| {
            recorded.realize_trusted_choosing(|request| send(request), ask)
        })?;
        self.remember_got(got);
        let (report, shared_objects) =
            self.relocate_local(&runtime, package, &dir, logical, false)?;
        let pin = receipt.publish(&work.join(RECEIPT))?;
        // The new build has what it took from there.
        let _ = remove_tree(&work.join(EARLIER));
        // The record names the prefix only once that is sure to be kept. The
        // build itself is worth recording either way.
        // A program runs from this prefix too; keep it until `store gc`.
        let objects = shared_objects.as_ref();
        let path = located(purpose, &report, objects, logical, &dir.path()).and_then(|path| {
            dir.retain_with(logical, &path, objects.is_some())?;
            Ok(path)
        });
        runtime.publish(&Local {
            pin: hex::encode(pin),
            prefix: (path.is_ok()).then(|| self.reusable_prefix(&dir)).flatten(),
            shared: Some(shared),
        })?;
        Ok((path?, true))
    }

    /// See [crate::projects::earlier]. The caller holds the [Runtime].
    pub(crate) fn earlier(&self, flake: &Flake) -> io::Result<EarlierBuilds> {
        crate::projects::earlier(&self.root, flake, &self.finished.borrow().dirs(flake))
    }

    /// Say why the caches are not used for a fixed output, if that is `new`.
    pub(crate) fn warn_refused(&self, output: &str, reason: &str, new: bool) {
        let text = printable_text(&format!(
            "not using {output} from the binary cache: {reason}"
        ));
        match new {
            true => self.report.warn(&text),
            false => self.report.debug(&text),
        }
    }

    /// [Self::warn_refused] for everything that `plan` doesn't take from the caches but
    /// `except`, whose caller does that.
    pub(crate) fn warn_refused_by(&self, plan: &ClosurePlan, except: Option<&str>) {
        for (output, reason) in plan.refused_from_cache() {
            if Some(output.as_str()) != except {
                self.warn_refused(output, reason, true);
            }
        }
    }

    /// Before a build, say which of its dependencies jdix can't relocate. If the result
    /// refers to one, that would only show once everything is built. `prefix` is the
    /// one for the result.
    fn warn_unrelocatable(&self, plan: &ClosurePlan, closure: &FlakeClosure, prefix: &Path) {
        let known = self.settings.cache_dir.join("unrelocatable.json");
        let refused = |prefix: &Path| -> Result<_> {
            Ok(plan.unrelocatable_inputs(closure, prefix, &known)?)
        };
        let found = refused(prefix).and_then(|mut found| {
            // Shared ones have other names, with which it can work.
            if !found.is_empty() && !self.self_contained {
                let share = self.root.join(crate::share::DIR);
                // As for the first prefix that shares something.
                crate::fs::private_dir(&share)?;
                let shared = refused(&share)?;
                found.retain(|path, _| shared.contains_key(path));
            }
            Ok(found)
        });
        let found = match found {
            Ok(found) => found,
            Err(err) => {
                self.report
                    .debug(&format!("checking the dependencies of the build: {err}"));
                return;
            }
        };
        let Some((path, reason)) = found.first_key_value() else {
            return;
        };
        let others = match found.len() - 1 {
            0 => String::new(),
            1 => " (and one more)".into(),
            more => format!(" (and {more} more)"),
        };
        self.report.warn(&printable_text(&format!(
            "jdix can't relocate {}{others}, a dependency from the binary cache ({reason}). If {} \
             refers to it, the build will fail at the end",
            short_name(path),
            short_name(&closure.drv_path).trim_end_matches(".drv"),
        )));
    }

    /// Run `install`, which installs signed objects into the shared `store`. If
    /// it refuses one there because it is damaged, replace that one and run it
    /// again. The caller holds the [Runtime], which keeps
    /// out every build that could be using the object.
    pub(crate) fn repairing<T>(
        &self,
        store: &Path,
        install: impl FnMut() -> std::result::Result<T, jdix_nix_build::BuildError>,
    ) -> Result<T> {
        Ok(self.try_repairing(store, install)?)
    }

    /// [Self::repairing] with an error that says what failed.
    pub(crate) fn try_repairing<T>(
        &self,
        store: &Path,
        mut install: impl FnMut() -> std::result::Result<T, jdix_nix_build::BuildError>,
    ) -> std::result::Result<T, Failure> {
        let mut repaired = BTreeSet::new();
        loop {
            let err = match install() {
                Err(err) => err,
                result => return result.map_err(Failure::from),
            };
            let object = damaged_object(store, &err);
            let Some(object) = object.filter(|object| !repaired.contains(&object.path)) else {
                return Err(err.into());
            };
            // It was altered, whatever the last try stops at.
            jdix_core::checks::refused(&object);
            // If no cache lists it any more, the next try finds that out, too.
            self.replace(store, &object)?;
            repaired.insert(object.path);
        }
    }

    /// Download a damaged `object` again and return true. The old one stays
    /// until the new one is verified, and on an error, which says what to do.
    /// Offline, only a cache on this machine can send it. False if no cache
    /// that could be asked lists it: online, a build can do without it then.
    fn replace(&self, store: &Path, object: &Damaged) -> Result<bool> {
        let Damaged {
            path,
            there,
            reason,
        } = object;
        let offline = self.settings.offline;
        let local = |base: &String| base.starts_with("file://");
        if !offline || self.substituters.borrow().iter().any(local) {
            let substituter = self.substituter();
            let client = self.client.borrow().clone();
            let mut unlisted = false;
            let replaced = client.replace_damaged(store, path, |key| {
                let body = substituter.get(key);
                unlisted |= key.ends_with(".narinfo") && body.as_ref().is_err_and(is_missing);
                body
            });
            substituter.flush_debug(&*self.report);
            match replaced {
                Ok(replaced) => {
                    self.report.warn(&format!(
                        "{path} was damaged ({reason}); replaced it from a cache"
                    ));
                    if let Some(err) = replaced.unsynced {
                        self.report
                            .warn(&format!("could not sync {}: {err}", store.display()));
                    }
                    return Ok(true);
                }
                Err(err) if offline => self.report.debug(&format!("replacing {path}: {err}")),
                Err(_) if unlisted => return Ok(false),
                Err(err) => {
                    return Err(Error::msg(format!(
                        "{path} is damaged ({reason}) in {}, and jdix could not download it again: {err}",
                        there.display()
                    )));
                }
            }
        }
        Err(Error::msg(format!(
            "{path} is damaged ({reason}) in {}, and jdix can't download it again offline. \
             The next build without --offline repairs it",
            there.display()
        )))
    }

    /// The id of a prefix just written, unless this host makes every later
    /// check of it fail, as it does where it labels new files (SELinux, or
    /// provenance on macOS). Such a check would cost a full comparison and
    /// then a relocation anyway.
    pub(crate) fn reusable_prefix(&self, dir: &Prefix) -> Option<String> {
        match jdix_relocate::check_reusable_tree(&dir.path()) {
            Ok(()) => Some(dir.id()),
            Err(err) => {
                self.report.debug(&format!(
                    "later builds cannot reuse {}: {err}",
                    dir.path().display()
                ));
                None
            }
        }
    }

    /// Relocate `package` into the prefix in `dir`, sharing its signed dependencies
    /// with other builds. None, with the prefix empty again, if it has to hold
    /// them itself.
    fn relocate_shared(
        &self,
        runtime: &Runtime,
        package: &jdix_nix_build::LocalPackage,
        dir: &Path,
        every_byte: bool,
    ) -> Result<Option<(SharedObjects, Report)>> {
        if self.self_contained {
            return Ok(None);
        }
        let package = ("build", package as &dyn crate::share::Sharing);
        let report = &*self.report;
        let root = &self.root;
        Ok(crate::share::try_relocate(
            runtime, root, report, package, dir, every_byte,
        )?)
    }

    /// The name of the directory in `<root>/local` for a build.
    fn local_key(&self, flake: &Flake, closure: &FlakeClosure, name: &str) -> Result<String> {
        Ok(hex::encode(Sha256::digest(serde_json::to_vec(&(
            "jdix-local-v1",
            self.root.as_os_str().as_encoded_bytes(),
            flake.snapshot.nar_hash(),
            &closure.attribute,
            &closure.drv_path,
            name,
            &closure.outputs()[name],
        ))?)))
    }

    fn limited<'a>(&self, mut options: PlanOptions<'a>) -> PlanOptions<'a> {
        if let Some(cores) = self.settings.cores {
            options = options.with_cores(cores);
        }
        if let Some(max_jobs) = self.max_jobs {
            options = options.with_max_jobs(max_jobs);
        }
        options
    }

    /// What `purpose` wants, if it is finished and passes every check that it would
    /// with the [Runtime], which another process has. None or an error means: wait for
    /// that and do it the usual way.
    ///
    /// Nothing of the result is written but the date of the prefix, which counts as its use,
    /// and the note about it in the directory of a local build. Nothing is downloaded.
    /// Checking signed objects does what every install into their store does first: it
    /// makes the store if it is missing, removes abandoned stages, and notes what it
    /// hashed. Many can do that at once, as the store has locks of its own.
    ///
    /// The prefix is held for the rest of this process before the record is read that
    /// names it. From there on no collection removes it, nor the shared objects in its list.
    /// Everything else, the signed objects and the directory of the local build, is only
    /// needed to check the prefix. If any of it is removed or replaced meanwhile, the check
    /// fails, or it has read the right bytes before.
    fn finished(
        &self,
        flake: &Flake,
        inputs: InputsOf<'_>,
        resolved: &ResolvedInstallable,
        purpose: Purpose<'_>,
        fetches: &LockedFetches<'_, Send>,
    ) -> Result<Option<PathBuf>> {
        let closure = &resolved.closure;
        let name = purpose.output();
        let logical = &closure.outputs()[name];
        let store = self.root.join("runtime").join("store");
        let identity = format!("output:{logical}");
        let read = || Runtime::read_in::<Signed>(&self.root, &identity);
        if let Some(saved) = read()? {
            let held = |id: String| Prefix::try_existing(&self.root, &id);
            let (Some(dir), Some(saved)) = (saved.prefix.and_then(held), read()?) else {
                return Ok(None);
            };
            if saved.prefix != Some(dir.id()) {
                return Ok(None);
            }
            let task = Task::start(format!("verifying {}", short_name(logical)));
            let client = self.client.borrow();
            let report =
                (saved.receipt).verify_relocated(closure, name, &client, &store, &dir.path());
            match report.is_ok() {
                true => task.finish(),
                false => task.fail(),
            }
            return located(purpose, &report?, None, logical, &dir.path()).map(Some);
        }

        if self.no_build && !is_fixed_output(closure, name) {
            return Ok(None);
        }
        let key = self.local_key(flake, closure, name)?;
        let identity = format!("local:{key}");
        let read = || Runtime::read_in::<Local>(&self.root, &identity);
        let Some(saved) = read()? else {
            return Ok(None);
        };
        // Its signed objects are in its own store, where checking them would write.
        if saved.shared.is_none() {
            return Err(Error::msg("jdix 1.5 or earlier built it"));
        }
        let Some(pin) = saved.pin() else {
            return Ok(None);
        };
        let work = self.root.join("local").join(&key);
        let receipt = LocalBuildReceipt::open(&work.join(RECEIPT), pin)?;
        let Some(inputs) = inputs.present(self)? else {
            return Err(Error::msg("an input of its flake has to be downloaded"));
        };
        let go_proxy = PublicGoProxy::undecided();
        let options = PlanOptions::new()
            .with_public_go_proxy(&go_proxy)
            .with_fixed_builders()
            .with_inputs(inputs)
            .with_fetches(fetches)
            .with_signed_store(&store)
            .with_present_sources();
        let package = receipt.restore_package(
            &flake.snapshot,
            closure,
            name,
            &self.client.borrow(),
            jdix_nix_build::BuildDirs::new(&work.join("store"), &work.join("builds")),
            self.limited(options),
        )?;
        let Some((dir, (report, shared))) = self.kept_local(None, &package, &saved, logical) else {
            return Ok(None);
        };
        // The prefix is held now. Is it still the one of this build?
        if read()?.is_none_or(|now| now.prefix != Some(dir.id()) || now.pin != saved.pin) {
            return Ok(None);
        }
        let path = located(purpose, &report, shared.as_ref(), logical, &dir.path())?;
        let usage = crate::projects::Usage::new(flake, &closure.attribute, Some(name));
        usage.note_unlocked(&self.root, &work, &*self.report);
        self.warn_skipped(flake, inputs);
        Ok(Some(path))
    }

    /// The prefix that `saved` names, if that is still what this version would
    /// relocate `package` to, byte for byte. Without the `runtime`, only look: change
    /// nothing, and don't wait for a collection.
    fn kept_local(
        &self,
        runtime: Option<&Runtime>,
        package: &jdix_nix_build::LocalPackage,
        saved: &Local,
        logical: &str,
    ) -> Option<(Prefix, (Report, Option<SharedObjects>))> {
        let id = saved.prefix.as_deref()?;
        let dir = match runtime {
            Some(_) => Prefix::existing(&self.root, id)?,
            None => Prefix::try_existing(&self.root, id)?,
        };
        let task = Task::start(format!("verifying {}", short_name(logical)));
        let shared = crate::share::uses(&dir.dir);
        let report = if !crate::store::is_current(&dir.dir) {
            Err(Error::msg("relocated by another version"))
        } else if shared && self.self_contained {
            Err(Error::msg("it refers to shared files"))
        } else if shared {
            let verified = match runtime {
                Some(runtime) => crate::share::verify(runtime, &self.root, package, &dir.dir),
                None => crate::share::verify_only(&self.root, package, &dir.dir),
            };
            (verified.map(|(shared, report)| (report, Some(shared))))
                .map_err(|err| Error::msg(err.to_string()))
        } else {
            let report = package.verify_relocated(&dir.path());
            report.map(|report| (report, None)).map_err(Error::from)
        };
        let verified = report.and_then(|kept| selected(&kept.0, logical).map(|_| kept));
        match verified {
            Ok(kept) => {
                task.finish();
                Some((dir, kept))
            }
            Err(err) => {
                task.fail();
                self.report.debug(&format!(
                    "relocating {logical} again, not using {}: {err}",
                    dir.path().display()
                ));
                None
            }
        }
    }
}

/// Why a package could not be installed from the caches.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// A fixed output that it needs is wrong there.
    Wrong,
    /// They could not be asked, or not to the end.
    NoCache,
    Other,
}

/// Whether the caches can be asked for a fixed output whose source failed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Again {
    /// They don't have it.
    No,
    /// They were not asked, as an earlier build seemed to have it.
    First,
    /// They failed.
    Second,
}

/// `err` of the source of a fixed output, with why no cache could be used instead.
pub(crate) fn and_no_cache(err: Error, reason: &str) -> Error {
    let reason = printable_text(reason);
    let and = |text: String| match text.contains('\n') {
        // The last line can be a command to copy.
        true => format!("{text}\nThe binary cache can't be used either: {reason}"),
        false => format!("{text}; the binary cache can't be used either: {reason}"),
    };
    match err {
        Error::Msg(text) => Error::Msg(and(text)),
        Error::Unsupported(text) => Error::Unsupported(and(text)),
    }
}

pub(crate) fn is_fixed_output(closure: &FlakeClosure, name: &str) -> bool {
    closure
        .derivations
        .get(&closure.drv_path)
        .is_some_and(|drv| drv.json["outputs"][name].get("hash").is_some())
}

fn require_sandbox() -> Result<()> {
    match check_sandbox() {
        Ok(SandboxCheck::Verified) => Ok(()),
        Ok(_) => Err(unverified_sandbox()),
        Err(err) => Err(Error::msg(format!(
            "the build sandbox is unavailable: {err}"
        ))),
    }
}

/// The check doesn't say why it couldn't start its program. A full table of open files is the
/// one reason that comes from jdix itself, and that the user can change. On NixOS jdix can also
/// have refused the program.
pub(crate) fn unverified_sandbox() -> Error {
    // Starting a program opens about as many.
    let opened: io::Result<Vec<_>> = (0..8).map(|_| fs::File::open("/dev/null")).collect();
    let why = match opened {
        Err(err) if err.raw_os_error() == Some(rustix::io::Errno::MFILE.raw_os_error()) => {
            format!(": {err}")
        }
        _ => jdix_core::host_program::refusals(&[jdix_core::host_program::TRUE]),
    };
    Error::msg(format!("could not verify the build sandbox{why}"))
}

fn check_no_build_for_plan(no_build: bool, builds: &[String]) -> Result<()> {
    if no_build && let Some(drv) = builds.first() {
        return Err(Error::msg(format!(
            "refusing to build '{drv}' locally (--no-build, --dry-run or max-jobs = 0) and no binary cache substituted it"
        )));
    }
    Ok(())
}

/// jdix's own requests fail offline, but a builder makes its own.
pub(crate) fn check_offline_for_plan(offline: bool, plan: &ClosurePlan) -> Result<()> {
    check_network_builds(offline, plan.network_builds())
}

fn check_network_builds(offline: bool, builds: &[String]) -> Result<()> {
    match builds.first() {
        Some(drv) if offline => Err(Error::msg(format!(
            "cannot build '{drv}' offline: it is a fixed output whose builder needs the network"
        ))),
        _ => Ok(()),
    }
}

fn check_sandbox_for_plan(builds: &[String], probe: impl FnOnce() -> Result<()>) -> Result<()> {
    if builds.is_empty() {
        return Ok(());
    }
    probe()
}

pub(crate) struct Substituter {
    substituters: Vec<String>,
    backend: Backend,
    debug: Mutex<Vec<String>>,
    client: Client,
    narinfos: Narinfos,
    /// The narinfos that caches sent, by key, for [Self::keep_narinfos].
    seen: Mutex<BTreeMap<String, Vec<u8>>>,
    /// Of a fixed output that was asked for itself. Only its own keys are asked for so.
    pub(crate) shortcut: Option<Shortcut>,
    /// Whether the caches failed for anything else, after the usual attempts.
    others_failed: AtomicBool,
    /// The first thing wrong with a cache other than an outage, such as a wrong
    /// certificate, also if another one answered then.
    refused: OnceLock<String>,
}

impl Substituter {
    pub(crate) fn get(&self, key: &str) -> io::Result<Box<dyn Read>> {
        let debug = |err: &io::Error, msg: String| {
            if !is_missing(err) && !crate::failure::is_outage(err) {
                self.refused.get_or_init(|| msg.clone());
            }
            self.debug
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(msg);
        };
        let shortcut = self.shortcut.as_ref();
        let result = match shortcut.filter(|shortcut| shortcut.is_for(key)) {
            Some(shortcut) => shortcut.ask(&self.substituters, &self.backend, key, debug),
            None => {
                let result = substitute_from(&self.substituters, &self.backend, key, debug);
                if result.as_ref().is_err_and(|err| !is_missing(err)) {
                    self.others_failed.store(true, Ordering::Relaxed);
                }
                result
            }
        };
        if !key.ends_with(".narinfo") {
            return result;
        }
        match result {
            Err(err) if self.backend.offline() && err.kind() == io::ErrorKind::NotFound => {
                kept_narinfo(&self.narinfos, &self.client, key)
            }
            Ok(body) if !self.backend.offline() => {
                let mut bytes = Vec::new();
                // The caller refuses one that is longer.
                body.take(jdix_store::MAX_NARINFO_SIZE + 1)
                    .read_to_end(&mut bytes)
                    // Only a cache that has none may answer NotFound.
                    .map_err(|err| {
                        let message = format!("{key}: {err}");
                        jdix_core::unavailable::reworded(&err, io::ErrorKind::Other, message)
                    })?;
                self.seen
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(key.to_owned(), bytes.clone());
                Ok(Box::new(io::Cursor::new(bytes)))
            }
            result => result,
        }
    }

    pub(crate) fn others_failed(&self) -> bool {
        self.others_failed.load(Ordering::Relaxed)
    }

    /// Keep the narinfos of the objects that were installed, for offline use.
    /// The caller holds the [Runtime]. A failure costs only that.
    pub(crate) fn keep_narinfos(&self, report: &dyn Reporter) {
        self.keep_narinfos_but(&BTreeMap::new(), report);
    }

    /// [Self::keep_narinfos] after `plan`. What it refused stays out: the store can have
    /// the right object from before, and the kept narinfo is for that one.
    pub(crate) fn keep_narinfos_of(&self, plan: &ClosurePlan, report: &dyn Reporter) {
        self.keep_narinfos_but(plan.refused_from_cache(), report);
    }

    fn keep_narinfos_but(&self, refused: &BTreeMap<String, String>, report: &dyn Reporter) {
        let mut seen =
            std::mem::take(&mut *self.seen.lock().unwrap_or_else(PoisonError::into_inner));
        for key in refused.keys().filter_map(|path| narinfo_key(path)) {
            seen.remove(&key);
        }
        let seen = seen.iter().map(|(key, bytes)| (&**key, &**bytes));
        report_kept(self.narinfos.keep(&self.client, seen), report);
    }

    pub(crate) fn flush_debug(self, report: &dyn Reporter) {
        for msg in self
            .debug
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
        {
            report.debug(&msg);
        }
    }
}

fn report_kept(kept: Result<()>, report: &dyn Reporter) {
    if let Err(err) = kept {
        report.debug(&format!("keeping signed metadata for offline use: {err}"));
    }
}

/// The narinfo kept for `key`, or the answer of a cache that has none.
fn kept_narinfo(narinfos: &Narinfos, client: &Client, key: &str) -> io::Result<Box<dyn Read>> {
    let read = narinfos.read(client, key).map_err(|err| {
        // Here, as another one that is only missing can come first.
        jdix_core::checks::judge(key, &err);
        let message = format!("{err}; run this once without --offline to get it again");
        io::Error::new(err.kind(), message)
    });
    match read? {
        Some(text) => Ok(Box::new(io::Cursor::new(text))),
        None => Err(io::ErrorKind::NotFound.into()),
    }
}

/// All of a narinfo that a cache sends.
fn read_narinfo(key: &str, body: impl Read) -> io::Result<Box<dyn Read>> {
    let mut bytes = Vec::new();
    // The caller refuses one that is longer.
    body.take(jdix_store::MAX_NARINFO_SIZE + 1)
        .read_to_end(&mut bytes)
        // Only a cache that has none may answer NotFound.
        .map_err(|err| {
            let message = format!("{key}: {err}");
            let kind = match err.kind() {
                io::ErrorKind::NotFound => io::ErrorKind::Other,
                kind => kind,
            };
            jdix_core::unavailable::reworded(&err, kind, message)
        })?;
    Ok(Box::new(io::Cursor::new(bytes)))
}

fn substitute_from(
    substituters: &[String],
    backend: &Backend,
    key: &str,
    mut on_error: impl FnMut(&io::Error, String),
) -> io::Result<Box<dyn Read>> {
    let narinfo = key.ends_with(".narinfo");
    ask_each(
        substituters,
        |base, retry| {
            let result: io::Result<Box<dyn Read>> = if let Some(dir) = base.strip_prefix("file://")
            {
                local_cache_file(Path::new(dir), key).map(|f| Box::new(f) as Box<dyn Read>)
            } else if backend.offline() {
                Err(io::ErrorKind::NotFound.into())
            } else {
                let url = format!("{base}/{key}");
                backend.attempt(&url, retry)
            };
            let result = result.and_then(|body| match narinfo {
                // Read now, so that another cache is asked if this one breaks off.
                true => read_narinfo(key, body),
                false => Ok(body),
            });
            if let Err(err) = &result
                && !is_missing(err)
            {
                let url = jdix_core::redact::url(&format!("{base}/{key}"));
                on_error(err, format!("{url}: {err}"));
            }
            result
        },
        std::thread::sleep,
    )
    .map_err(|err| cache_error(key, err))
}

/// The first answer `ask` gets from a cache. Every cache is asked once first,
/// so that one with a temporary error does not delay what another one has. If
/// none answers, only those with such an error are asked again. The others
/// keep the answer they gave. A cache that is listed twice is asked once.
fn ask_each<T>(
    substituters: &[String],
    mut ask: impl FnMut(&str, &mut RetryState) -> io::Result<T>,
    mut wait: impl FnMut(Duration),
) -> io::Result<T> {
    let mut answers: Vec<(&str, RetryState, io::Error)> = Vec::with_capacity(substituters.len());
    for base in substituters {
        let base = base.trim_end_matches('/');
        if answers.iter().any(|(asked, ..)| *asked == base) {
            continue;
        }
        let mut retry = RetryState::default();
        match ask(base, &mut retry) {
            Ok(body) => return Ok(body),
            Err(err) => answers.push((base, retry, err)),
        }
    }
    for (base, retry, err) in &mut answers {
        while let Some(asked) = retry.wait() {
            wait(asked);
            match ask(base, retry) {
                Ok(body) => return Ok(body),
                Err(latest) => *err = latest,
            }
        }
    }
    let (missing, failed): (Vec<_>, Vec<_>) = answers
        .into_iter()
        .map(|(_, _, err)| err)
        .partition(is_missing);
    // The first one says what to tell the user. Any can be about more than an outage, such
    // as a wrong certificate.
    if let Some(wrong) = failed.iter().find(|err| !crate::failure::is_harmless(err)) {
        jdix_core::checks::refused(wrong);
    }
    Err(failed
        .into_iter()
        .next()
        .or(missing.into_iter().next_back())
        .unwrap_or_else(|| io::ErrorKind::NotFound.into()))
}

/// The receipt of a finished package build, in its directory.
pub(crate) const RECEIPT: &str = "receipt.json";
/// An empty file in the directory of a development shell whose inputs are built, or of what
/// an evaluation built. Neither has a [RECEIPT] there.
pub(crate) const FINISHED: &str = "finished";
/// In the directory of a local build: the builds of earlier attempts, for their downloads,
/// until one has finished.
pub(crate) const EARLIER: &str = "earlier";

/// An empty file in the directory of a development shell that was opened, so its setup
/// didn't fail.
pub(crate) const OPENED: &str = "opened";

/// Name the downloads of earlier builds without their pinned contents. A build
/// that never finished can have half of one, which is no reason to warn.
pub(crate) fn warn_damaged(report: &dyn Reporter, plan: &ClosurePlan) {
    for path in plan.damaged_downloads() {
        let text = format!("not using the download in {}: it is", path.display());
        if path.ancestors().nth(2).is_none_or(has_finished) {
            report.warn(&format!("{text} incomplete or damaged"));
        } else {
            report.debug(&format!(
                "{text} incomplete or damaged, and the build that it is from was interrupted or failed"
            ));
        }
    }
}

/// Whether the build in `builds`, which is `<root>/local/<build>/builds`, finished. In
/// [EARLIER], which is there instead of `builds`, that has the sign itself. It is only
/// still there next to a finished build if deleting it was interrupted, so it can be
/// incomplete then.
///
/// Also true if nobody can tell: an altered download must not pass for an incomplete one.
pub(crate) fn has_finished(builds: &Path) -> bool {
    let has = |dir: &Path, name| crate::fs::is_there(&dir.join(name));
    let finished = || {
        let is_done = match builds.parent() {
            Some(work) => has(work, RECEIPT)? || has(work, FINISHED)?,
            None => false,
        };
        Ok::<_, io::Error>(match builds.ends_with(EARLIER) {
            true => has(builds, FINISHED)? && !is_done,
            false => is_done,
        })
    };
    finished().unwrap_or(true)
}

/// One line about the downloads `names` from earlier builds, if there are any.
fn reused_text(names: &[&str]) -> Option<String> {
    const NAMED: usize = 3;
    let names: Vec<_> = names
        .iter()
        .map(|name| name.strip_suffix(".drv").unwrap_or(name))
        .map(jdix_nix_build::printable_text)
        .collect();
    let what = match &names[..] {
        [] => return None,
        [name] => format!("the finished download {name}"),
        names if names.len() <= NAMED => {
            format!("{} finished downloads ({})", names.len(), names.join(", "))
        }
        names => format!("{} finished downloads", names.len()),
    };
    Some(format!(
        "reusing {what} from earlier builds; after a lock file change, update the hash in the flake"
    ))
}

/// Say what will be downloaded and built, as upstream does before building.
pub fn announce(report: &dyn Reporter, plan: &ClosurePlan) {
    let (fetches, builds) = (plan.fetches(), plan.builds());
    if !builds.is_empty() {
        if builds.len() == 1 {
            report.progress("this derivation will be built:");
        } else {
            report.progress(&format!(
                "these {} derivations will be built:",
                builds.len()
            ));
        }
        for drv in builds {
            // As in Nix, a fixed output's builder downloads it.
            let network = match plan.network_builds().contains(drv) {
                true => " (with network access)",
                false => "",
            };
            report.progress(&format!("  {drv}{network}"));
        }
    }
    for drv in plan.reused() {
        report.debug(&format!("taking {drv} from an earlier build"));
    }
    if !fetches.is_empty() {
        report.progress(&format!(
            "these {} paths will be fetched by pinned hash:",
            fetches.len()
        ));
        for drv in fetches {
            report.progress(&format!("  {drv}"));
        }
    }
}

/// The outputs an installable selects, sorted by logical store path when
/// there are several, as upstream prints them.
pub fn select_outputs(
    closure: &jdix_nix_build::FlakeClosure,
    outputs: &crate::flakeref::Outputs,
) -> Result<Vec<String>> {
    let all = closure.outputs();
    let mut names: Vec<String> = match outputs {
        crate::flakeref::Outputs::Default => {
            vec![closure.output_name.clone().ok_or_else(|| {
                Error::msg(format!(
                    "derivation '{}' has no usable 'outputName'; select an output with '^'",
                    closure.drv_path
                ))
            })?]
        }
        crate::flakeref::Outputs::All => all.keys().cloned().collect(),
        crate::flakeref::Outputs::Names(names) => names.clone(),
    };
    for name in &names {
        if !all.contains_key(name) {
            return Err(Error::msg(format!(
                "derivation '{}' does not have wanted outputs '{name}'",
                closure.drv_path
            )));
        }
    }
    names.sort_by(|a, b| all[a].cmp(&all[b]));
    names.dedup();
    Ok(names)
}

/// A parsed `access-tokens` credential value and the HTTP header it maps to.
#[derive(Clone, PartialEq, Eq)]
enum AccessTokenHeader {
    Bearer(String),
    PrivateToken(String),
}

impl AccessTokenHeader {
    fn parse(raw: &str) -> Option<Self> {
        let (variant, value): (fn(String) -> Self, &str) =
            if let Some(tok) = raw.strip_prefix("PAT:") {
                (Self::PrivateToken, tok)
            } else if let Some(tok) = raw.strip_prefix("OAuth2:") {
                (Self::Bearer, tok)
            } else {
                (Self::Bearer, raw)
            };
        let value = value.trim();
        if value.is_empty() || value.bytes().any(|b| b.is_ascii_control()) {
            return None;
        }
        Some(variant(value.to_owned()))
    }

    fn header(&self) -> (&'static str, String) {
        match self {
            Self::Bearer(tok) => ("Authorization", format!("Bearer {tok}")),
            Self::PrivateToken(tok) => ("PRIVATE-TOKEN", tok.clone()),
        }
    }
}

impl std::fmt::Debug for AccessTokenHeader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("\"***\"")
    }
}

/// A parsed `host[:port]=token` entry from `access-tokens`.
#[derive(Clone, PartialEq, Eq)]
struct AccessToken {
    host: String,
    port: u16,
    token: AccessTokenHeader,
}

impl std::fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccessToken")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("token", &"***")
            .finish()
    }
}

/// Parse an exact `host[:port]` authority (lowercased host, port defaulting to
/// 443 for HTTPS). Returns `None` for empty hosts, malformed ports, or anything
/// containing scheme/path/query/fragment/userinfo characters.
fn parse_authority(authority: &str) -> Option<(String, u16)> {
    if authority.is_empty()
        || authority
            .bytes()
            .any(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'?' | b'#' | b'@'))
    {
        return None;
    }
    let (host, port_str) = if let Some(rest) = authority.strip_prefix('[') {
        let (addr, tail) = rest.split_once(']')?;
        if addr.is_empty() {
            return None;
        }
        let port = match tail {
            "" => None,
            _ => Some(tail.strip_prefix(':')?),
        };
        (format!("[{}]", addr.to_ascii_lowercase()), port)
    } else if let Some((host, port)) = authority.split_once(':') {
        if host.is_empty() || port.contains(':') {
            return None;
        }
        (host.to_ascii_lowercase(), Some(port))
    } else {
        (authority.to_ascii_lowercase(), None)
    };
    let port = match port_str {
        Some(p) if !p.is_empty() => p.parse::<u16>().ok()?,
        Some(_) => return None,
        None => 443,
    };
    Some((host, port))
}

fn parse_access_tokens(entries: &[String]) -> Vec<AccessToken> {
    let mut parsed = Vec::new();
    for entry in entries {
        let Some((scope, token)) = entry.split_once('=') else {
            continue;
        };
        let scope = scope.trim();
        let Some(token) = AccessTokenHeader::parse(token.trim()) else {
            continue;
        };
        // Only plain exact `host[:port]` scopes are matched; path-scoped
        // entries such as `github.com/org=token` fail closed rather than
        // broadening to the entire host.
        let Some((host, port)) = parse_authority(scope) else {
            continue;
        };
        parsed.push(AccessToken { host, port, token });
    }
    parsed
}

/// Extract the exact `(host, port)` from an `https://` URL, stripping a
/// single valid userinfo component. Rejects ambiguous authorities (such as
/// backslashes, multiple `@`, or control/whitespace characters) so WHATWG URL
/// parsers cannot route a bearer token to a different host.
fn url_authority(url: &str) -> Option<(String, u16)> {
    if url
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return None;
    }
    let rest = url.strip_prefix("https://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.contains('\\') {
        return None;
    }
    let host_port = match authority.split_once('@') {
        Some((_, hp)) if hp.contains('@') => return None,
        Some((_, hp)) => hp,
        None => authority,
    };
    parse_authority(host_port)
}

fn has_auth_header(headers: &[(&str, &str)]) -> bool {
    headers.iter().any(|(name, _)| {
        name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("private-token")
    })
}

/// Return the token whose configured `(host, port)` matches `url` exactly.
fn matching_access_token<'a>(
    tokens: &'a [AccessToken],
    url: &str,
) -> Option<&'a AccessTokenHeader> {
    let (host, port) = url_authority(url)?;
    tokens
        .iter()
        .find(|entry| entry.host == host && entry.port == port)
        .map(|entry| &entry.token)
}

#[cfg(test)]
pub(crate) fn test_session(
    settings: Settings,
    report: Box<dyn Reporter>,
    trust: Box<dyn TrustPolicy>,
) -> Result<Session> {
    #[cfg(feature = "http")]
    {
        Session::new(settings, report, trust)
    }
    #[cfg(not(feature = "http"))]
    {
        struct NoNetwork;
        impl Transport for NoNetwork {
            fn send(
                &self,
                request: &crate::transport::HttpRequest<'_>,
            ) -> io::Result<crate::transport::HttpResponse> {
                Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    format!("unexpected network request to {}", redact::url(request.url)),
                ))
            }
        }
        Session::with_transport(settings, report, trust, Arc::new(NoNetwork))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_to_copy_stays_on_a_line_of_its_own() {
        let and = |text: &str| and_no_cache(Error::msg(text), "HTTP status 503").to_string();
        assert_eq!(
            and("not found"),
            "not found; the binary cache can't be used either: HTTP status 503"
        );
        assert_eq!(
            and("Allow it with:\n  jdix trust /p"),
            "Allow it with:\n  jdix trust /p\nThe binary cache can't be used either: HTTP status 503"
        );
    }

    #[test]
    fn only_a_url_that_can_hold_a_password_is_never_saved() {
        let hidden = |attrs: serde_json::Value| {
            may_have_password(&RemoteInfo {
                original: serde_json::Value::Null,
                resolved: attrs,
                locked: serde_json::Value::Null,
            })
        };
        let github = serde_json::json!({"type": "github", "owner": "o", "repo": "a"});
        assert!(!hidden(github));
        for kind in ["git", "tarball"] {
            for (url, expected) in [
                ("https://example.org/a", false),
                ("https://example.org/a?ref=main&dir=b", false),
                ("https://alice:hunter2@example.org/a", true),
                ("https://hunter2@example.org/a", true),
                ("https://example.org/a?token=hunter2", true),
            ] {
                let attrs = serde_json::json!({"type": kind, "url": url});
                assert_eq!(hidden(attrs), expected, "{kind} {url}");
            }
        }
        // The attributes have no escapes.
        for (value, expected) in [
            ("a/b", false),
            ("packages/@scope/x", false),
            ("@scope/pkg@1.2.3", false),
            ("a:b", false),
            ("a&b;c", false),
            ("a=b", false),
            ("x;tok=hunter2", true),
            ("x&tok=hunter2", true),
        ] {
            for key in ["ref", "dir"] {
                for mut attrs in [
                    serde_json::json!({"type": "github", "owner": "o", "repo": "a"}),
                    serde_json::json!({"type": "git", "url": "https://example.org/a"}),
                ] {
                    attrs[key] = value.into();
                    assert_eq!(hidden(attrs.clone()), expected, "{attrs}");
                }
            }
        }
    }

    /// Ask caches `a` and `b`, which answer their nth request with
    /// `answer(name, n)`: a value, or a status and its `Retry-After`. Returns
    /// the result, and the requests and waits in order. The list names `a`
    /// twice, which must not add requests.
    fn ask_two(
        answer: impl Fn(&str, usize) -> std::result::Result<u8, (u16, Option<u64>)>,
    ) -> (std::result::Result<u8, String>, String) {
        let bases = ["a", "b", "a/"].map(str::to_owned);
        let log = std::cell::RefCell::new(Vec::<String>::new());
        let result = ask_each(
            &bases,
            |base, retry| {
                let n = log.borrow().iter().filter(|entry| *entry == base).count();
                log.borrow_mut().push(base.to_owned());
                answer(base, n).map_err(|(code, after)| {
                    let err = io::Error::other(crate::transport::HttpStatus(code));
                    retry.failed(&err, after.map(Duration::from_secs));
                    err
                })
            },
            |asked| log.borrow_mut().push(asked.as_secs().to_string()),
        );
        (
            result.map_err(|err| err.to_string()),
            log.into_inner().join(" "),
        )
    }

    #[test]
    fn what_is_wrong_with_a_cache_is_noted_also_if_another_one_is_out() {
        let out = || io::Error::other(crate::transport::HttpStatus(503));
        let wrong = || io::Error::other("invalid certificate");
        let ask = |answers: &[&dyn Fn() -> io::Result<u8>]| {
            let bases: Vec<_> = (0..answers.len()).map(|n| n.to_string()).collect();
            let ask = |base: &str, _: &mut RetryState| answers[base.parse::<usize>().unwrap()]();
            jdix_core::checks::watch(|| {
                ask_each(&bases, ask, |_| {}).map_err(|err| err.to_string())
            })
        };
        let (out, wrong) = (|| Err(out()), || Err(wrong()));
        let missing = || Err(io::ErrorKind::NotFound.into());
        let noted = Some("invalid certificate".to_owned());
        // The first one is the error, as the message for the user.
        let first = |of: &dyn Fn() -> io::Result<u8>| of().map_err(|err| err.to_string());
        assert_eq!(ask(&[&out, &wrong]), (first(&out), noted.clone()));
        assert_eq!(ask(&[&wrong, &out]), (first(&wrong), noted.clone()));
        let all: [&dyn Fn() -> io::Result<u8>; 4] = [&missing, &out, &wrong, &missing];
        assert_eq!(ask(&all), (first(&out), noted));
        assert_eq!(ask(&[&out, &missing]), (first(&out), None));
        // What one of them has decides over both.
        assert_eq!(ask(&[&out, &wrong, &|| Ok(1)]), (Ok(1), None));
    }

    #[test]
    fn a_damaged_object_is_never_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let cache = base.join("substituter");
        fs::create_dir(&cache).unwrap();
        // Which has nothing.
        let session = session_with(&base, vec![format!("file://{}", cache.display())], vec![]);
        let store = base.join("store");
        let path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-lib";
        fs::create_dir(&store).unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(store.join(short_base(path)), "altered").unwrap();
        let missing = || {
            BuildError::Cache(jdix_store::Error::Fetch {
                key: "key".into(),
                source: io::ErrorKind::NotFound.into(),
            })
        };
        let damaged = || {
            BuildError::Cache(jdix_store::Error::Store {
                path: path.into(),
                source: io::Error::new(io::ErrorKind::InvalidData, "SHA-256 mismatch"),
            })
        };
        let run = |errors: Vec<BuildError>| {
            let mut errors = errors.into_iter();
            let install = || errors.next().map_or(Ok(()), Err);
            let (result, noted) =
                jdix_core::checks::watch(|| session.try_repairing(&store, install));
            (result.map_err(|failure| failure.harmless), noted)
        };
        assert_eq!(run(vec![missing()]), (Err(true), None));
        let (result, noted) = run(vec![damaged(), missing()]);
        assert_eq!(result, Err(true));
        let noted = noted.unwrap();
        assert!(
            noted.contains(path) && noted.contains("SHA-256 mismatch"),
            "{noted}"
        );
        assert_eq!(run(vec![damaged(), damaged()]).0, Err(false));
        // A build can do without it.
        assert_eq!(run(vec![damaged()]).0, Ok(()));
    }

    fn short_base(path: &str) -> &str {
        path.strip_prefix("/nix/store/").unwrap()
    }

    #[test]
    fn a_prefix_needs_one_open_file_while_it_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let mut prefix = Prefix::new(dir.path()).unwrap();
        prefix.retain("/nix/store/x", &prefix.path()).unwrap();
        let held = |dir: &Path| {
            let held = crate::store::held_prefixes();
            held.iter().filter(|held| *held == dir).count()
        };
        for find in [Prefix::existing, Prefix::try_existing] {
            assert!(find(dir.path(), &prefix.id()).is_some());
            assert_eq!(held(&prefix.dir), 1);
        }
        let is_free = || {
            let file = File::open(&prefix.dir).unwrap();
            crate::waiting::try_exclusive(file).unwrap().is_ok()
        };
        // Whoever drops it doesn't stop using it.
        crate::store::forget_deleted(dir.path(), &prefix.dir);
        assert!(!is_free());
        crate::store::forget_held(&prefix.dir);
        assert!(is_free());

        let unused = Prefix::new(dir.path()).unwrap();
        let path = unused.dir.clone();
        assert_eq!(held(&path), 1);
        drop(unused);
        assert_eq!(held(&path), 0);

        // Another one can get the name before the first one's lock is closed.
        let first = Prefix::new(dir.path()).unwrap();
        let path = first.dir.clone();
        remove_tree(&path).unwrap();
        fs::create_dir(&path).unwrap();
        crate::store::hold(&path).unwrap();
        assert_eq!(held(&path), 2);
        crate::store::forget_deleted(dir.path(), &path);
        assert_eq!(held(&path), 1);
        let lock = crate::waiting::try_exclusive(File::open(&path).unwrap());
        assert!(lock.unwrap().is_err());
    }

    #[test]
    fn a_prefix_found_without_the_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let mut prefix = Prefix::new(dir.path()).unwrap();
        prefix.retain("/nix/store/x", &prefix.path()).unwrap();
        let id = prefix.id();
        let lock = || {
            let file = File::open(&prefix.dir).unwrap();
            crate::waiting::try_exclusive(file).unwrap()
        };
        // As another process would find it.
        crate::store::forget_held(&prefix.dir);
        let collecting = lock().unwrap();
        assert!(Prefix::try_existing(dir.path(), &id).is_none());
        drop(collecting);
        assert!(Prefix::try_existing(dir.path(), &id).is_some());
        assert!(lock().is_err());
        // One that can't be used is not held, however it is looked for.
        crate::store::forget_held(&prefix.dir);
        fs::remove_file(prefix.dir.join(MARKER)).unwrap();
        for find in [Prefix::existing, Prefix::try_existing] {
            assert!(find(dir.path(), &id).is_none());
            assert!(lock().is_ok());
        }
    }

    #[test]
    fn caches_are_asked_once_before_any_retry() {
        // Another cache has it, so nothing waits for the busy one.
        let (result, log) = ask_two(|base, _| if base == "b" { Ok(1) } else { Err((503, None)) });
        assert_eq!((result, log.as_str()), (Ok(1), "a b"));
        // The busy one has it. The other one's answer was final.
        let (result, log) = ask_two(|base, n| match (base, n) {
            ("a", 0) => Err((503, None)),
            ("a", _) => Ok(1),
            _ => Err((404, None)),
        });
        assert_eq!((result, log.as_str()), (Ok(1), "a b 1 a"));
        // Neither a missing file nor a refusal is asked for again.
        for code in [401, 404] {
            assert_eq!(ask_two(|_, _| Err((code, None))).1, "a b");
        }
    }

    #[test]
    fn a_busy_cache_gets_five_requests_in_all() {
        let (result, log) = ask_two(|base, _| Err((if base == "a" { 429 } else { 404 }, None)));
        // Its error is not reported as a missing file.
        assert_eq!(result, Err("HTTP status 429".to_owned()));
        assert_eq!(log, "a b 1 a 2 a 4 a 8 a");
    }

    #[test]
    fn the_first_retry_after_of_a_cache_counts() {
        let busy = |after| {
            ask_two(move |base, n| match (base, n) {
                ("a", 0) => Err((429, Some(after))),
                ("a", _) => Ok(1),
                _ => Err((404, None)),
            })
        };
        assert_eq!(busy(60), (Ok(1), "a b 60 a".to_owned()));
        assert_eq!(
            busy(61),
            (Err("HTTP status 429".to_owned()), "a b".to_owned())
        );
    }

    #[test]
    fn a_retry_keeps_the_final_answers_of_other_caches() {
        // `a` turns out not to have the file, but `b` refused to say.
        let (result, log) = ask_two(|base, n| match (base, n) {
            ("a", 0) => Err((503, None)),
            ("a", _) => Err((404, None)),
            _ => Err((401, None)),
        });
        assert_eq!(result, Err("HTTP status 401".to_owned()));
        assert_eq!(log, "a b 1 a");
    }

    #[test]
    fn reused_downloads_are_one_line() {
        let start = |names: &[&str]| {
            let text = reused_text(names)?;
            assert!(!text.contains('\n'));
            Some(text.split(" from earlier").next().unwrap().to_owned())
        };
        assert_eq!(start(&[]), None);
        assert_eq!(
            start(&["a-1.drv"]).unwrap(),
            "reusing the finished download a-1"
        );
        assert_eq!(
            start(&["a.drv", "b\u{1b}[2J\n.drv"]).unwrap(),
            r"reusing 2 finished downloads (a, b\u{1b}[2J\u{a})"
        );
        assert_eq!(start(&["a"; 4]).unwrap(), "reusing 4 finished downloads");
    }

    #[test]
    fn only_a_build_that_finished_warns() {
        let temp = tempfile::tempdir().unwrap();
        for (build, file) in [("done", RECEIPT), ("shell-1", FINISHED)] {
            let work = temp.path().join(build);
            let (builds, earlier) = (work.join("builds"), work.join(EARLIER));
            fs::create_dir_all(&earlier).unwrap();
            assert!(!has_finished(&builds) && !has_finished(&earlier));
            fs::write(earlier.join(FINISHED), "").unwrap();
            assert!(!has_finished(&builds) && has_finished(&earlier));
            // The new build finished, and deleting the earlier one was interrupted.
            fs::write(work.join(file), "").unwrap();
            assert!(has_finished(&builds) && !has_finished(&earlier));
        }
    }

    #[test]
    fn a_build_that_nobody_can_look_at_may_have_finished() {
        let temp = tempfile::tempdir().unwrap();
        assert!(!has_finished(&temp.path().join("gone/builds")));
        // A link to itself.
        let work = temp.path().join("work");
        std::os::unix::fs::symlink(&work, &work).unwrap();
        for builds in ["builds", EARLIER] {
            assert!(has_finished(&work.join(builds)));
        }
    }

    #[test]
    fn a_damaged_kept_narinfo_is_noted() {
        let root = tempfile::tempdir().unwrap();
        let hash = "0".repeat(32);
        let runtime = root.path().join("runtime");
        fs::create_dir_all(runtime.join("store").join(format!("{hash}-a"))).unwrap();
        fs::create_dir(runtime.join("narinfos")).unwrap();
        let key = format!("{hash}.narinfo");
        let client = Client::with_keys(&[]).unwrap();
        let ask = || {
            let narinfos = Narinfos::new(root.path());
            jdix_core::checks::watch(|| kept_narinfo(&narinfos, &client, &key).err().unwrap())
        };
        let (missing, noted) = ask();
        assert_eq!((missing.kind(), noted), (io::ErrorKind::NotFound, None));
        fs::write(runtime.join("narinfos").join(&key), "half").unwrap();
        assert!(ask().1.unwrap().contains("is damaged"));
    }

    #[test]
    fn short_names_drop_the_store_and_hash() {
        assert_eq!(
            short_name("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-hello-2.12"),
            "hello-2.12"
        );
        assert_eq!(short_name("plain"), "plain");
    }

    // A session without network or caches, below `base`.
    fn offline_session(base: &Path) -> Session {
        session_with(base, Vec::new(), Vec::new())
    }

    // It is offline only without substituters.
    fn session_with(base: &Path, substituters: Vec<String>, keys: Vec<String>) -> Session {
        let root = base.join("root");
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let mut settings = Settings::new(root, base.join("cache"));
        settings.offline = substituters.is_empty();
        settings.substituters = substituters;
        settings.trusted_public_keys = keys;
        test_session(
            settings,
            Box::new(crate::Quiet),
            Box::new(crate::TrustNothing),
        )
        .unwrap()
    }

    // The most memory that this process has had so far.
    #[cfg(target_os = "linux")]
    fn peak() -> usize {
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find_map(|line| line.strip_prefix("VmHWM:"));
        let kib = line.unwrap().trim().trim_end_matches(" kB");
        kib.parse::<usize>().unwrap() << 10
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_large_project_needs_little_memory() {
        const SIZE: usize = 256 << 20;
        const CHILD: &str = "JDIX_TEST_PEAK";
        // The peak is that of a whole process, so use one without other tests.
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .env(CHILD, "1")
                .args(["--exact", "--test-threads=1"])
                .arg(std::thread::current().name().unwrap())
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(stdout.contains("1 passed"), "{stdout}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("project");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("flake.nix"), "{ outputs = _: { }; }").unwrap();
        // It takes no space here, but every byte is read.
        let large = fs::File::create_new(project.join("large")).unwrap();
        large.set_len(SIZE as u64).unwrap();
        let session = offline_session(&base);
        let local = FlakeRef::Local {
            path: project,
            git: None,
            params: Default::default(),
        };
        let before = peak();
        let flake = session.open_flake(&local).unwrap();
        let used = peak() - before;
        assert!(used < SIZE / 2, "{used}");
        assert!(flake.snapshot.source().unwrap().nar_size() > SIZE);
    }

    #[test]
    fn an_answer_that_is_cut_off_is_no_outage() {
        struct Fails(io::ErrorKind);
        impl Read for Fails {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(self.0.into())
            }
        }
        for (kind, outage) in [
            (io::ErrorKind::UnexpectedEof, false),
            (io::ErrorKind::Other, false),
            // Only a cache that has none may answer so.
            (io::ErrorKind::NotFound, false),
            (io::ErrorKind::NetworkUnreachable, true),
            (io::ErrorKind::ConnectionReset, true),
            (io::ErrorKind::TimedOut, true),
        ] {
            let err = read_narinfo("a.narinfo", "half".as_bytes().chain(Fails(kind)));
            let err = err.err().unwrap();
            assert_eq!(crate::failure::is_outage(&err), outage, "{kind:?}");
            assert!(!is_missing(&err), "{kind:?}");
        }
    }

    /// The answer of the second one can still fail, and then the finished build must not be
    /// used as if there had only been an outage.
    #[test]
    fn a_refused_cache_is_remembered_if_another_one_answers() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        fs::write(base.join("a.narinfo"), "answer").unwrap();
        let answers = format!("file://{}", base.display());
        // Refused before any connection, and one where nothing listens.
        for (first, refused) in [("http://127.0.0.1:1", true), ("https://127.0.0.1:1", false)] {
            let home = tempfile::tempdir().unwrap();
            let caches = vec![first.to_owned(), answers.clone()];
            let session = session_with(home.path(), caches, Vec::new());
            let substituter = session.substituter();
            assert!(substituter.get("a.narinfo").is_ok());
            assert_eq!(substituter.refused.get().is_some(), refused);
        }
    }

    #[test]
    fn opening_and_resolving_a_flake_is_reported() {
        use jdix_core::progress::{Outcome, Recorder, outcomes};
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let flake = base.join("flake");
        fs::create_dir(&flake).unwrap();
        fs::write(
            flake.join("flake.nix"),
            format!(
                r#"{{ outputs = {{ self }}: {{ packages.{} = {{ hello = derivation {{
                    name = "hello"; system = "{}"; builder = "/bin/sh";
                }}; }}; }}; }}"#,
                host_system(),
                host_system()
            ),
        )
        .unwrap();
        let session = offline_session(&base);
        let (resolved, events) = Recorder::record(|| {
            let reference = crate::flakeref::parse_flake(flake.to_str().unwrap(), None).unwrap();
            let (flake, inputs) = session.open(&reference).unwrap();
            let fetches = session.fetches();
            session.resolve(&flake, &inputs, Installable::Package("hello"), &fetches)
        });
        resolved.unwrap();
        assert_eq!(
            outcomes(&events),
            [
                ("fetching flake inputs".to_owned(), Outcome::Done),
                ("evaluating hello".to_owned(), Outcome::Done),
            ]
        );
    }

    #[test]
    fn a_kept_source_does_not_change_while_a_session_uses_it() {
        for keep in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().canonicalize().unwrap();
            let flake = base.join("flake");
            fs::create_dir(&flake).unwrap();
            let reference = crate::flakeref::parse_flake(flake.to_str().unwrap(), None).unwrap();
            let mut session = offline_session(&base);
            if keep {
                session.keep_sources();
            }
            let names = || {
                let checks = session.outputs(&reference, crate::outputs::Category::Checks);
                let names = checks.unwrap().into_iter().map(|check| check.name);
                names.collect::<Vec<_>>()
            };
            let write = |checks: &str| {
                let system = session.system();
                let text = format!("{{ outputs = _: {{ checks.{system} = {{ {checks} }}; }}; }}");
                fs::write(flake.join("flake.nix"), text).unwrap();
            };
            write("a = 1;");
            assert_eq!(names(), ["a"]);
            write("a = 1; b = 2;");
            assert_eq!(names(), if keep { vec!["a"] } else { vec!["a", "b"] });
        }
    }

    #[test]
    fn a_kept_source_also_pins_the_targets_of_overrides() {
        for keep in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().canonicalize().unwrap();
            let [flake, dep] = ["flake", "dep"].map(|name| base.join(name));
            fs::create_dir(&flake).unwrap();
            fs::create_dir(&dep).unwrap();
            let text = r#"{ inputs.dep.url = "github:example/dep";
                outputs = { self, dep }: { checks = dep.names; }; }"#;
            fs::write(flake.join("flake.nix"), text).unwrap();
            let mut session = offline_session(&base);
            if keep {
                session.keep_sources();
            }
            session.overrides = vec![("dep".into(), format!("git+file://{}", dep.display()))];
            let reference = crate::flakeref::parse_flake(flake.to_str().unwrap(), None).unwrap();
            let names = || {
                let checks = session.outputs(&reference, crate::outputs::Category::Checks)?;
                let names = checks.into_iter().map(|check| check.name);
                Ok::<_, Error>(names.collect::<Vec<_>>())
            };
            let write = |checks: &str| {
                let system = session.system();
                let text = format!("{{ outputs = _: {{ names.{system} = {{ {checks} }}; }}; }}");
                fs::write(dep.join("flake.nix"), text).unwrap();
                for args in ["init -q", "add -A", "commit -qm c"] {
                    let status = std::process::Command::new("git")
                        .current_dir(&dep)
                        .env("GIT_CONFIG_GLOBAL", "/dev/null")
                        .env("GIT_CONFIG_NOSYSTEM", "1")
                        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                        .args(args.split(' '))
                        .status();
                    assert!(status.unwrap().success());
                }
            };
            write("a = 1;");
            assert_eq!(names().unwrap(), ["a"]);
            write("a = 1; b = 2;");
            let expected = if keep { vec!["a"] } else { vec!["a", "b"] };
            assert_eq!(names().unwrap(), expected);
        }
    }

    #[test]
    fn only_open_available_goes_on_without_an_input() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let flake = base.join("flake");
        fs::create_dir(&flake).unwrap();
        fs::write(
            flake.join("flake.nix"),
            r#"{ inputs.dep.url = "github:example/dep"; outputs = { self, dep }: { }; }"#,
        )
        .unwrap();
        let dep = serde_json::json!({"type": "github", "owner": "example", "repo": "dep"});
        let mut locked = dep.clone();
        locked["rev"] = "1".repeat(40).into();
        locked["narHash"] = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into();
        let lock = serde_json::json!({"version": 7, "root": "root", "nodes": {
            "root": {"inputs": {"dep": "dep"}},
            "dep": {"locked": locked, "original": dep},
        }});
        fs::write(flake.join("flake.lock"), lock.to_string()).unwrap();
        let session = offline_session(&base);
        let reference = crate::flakeref::parse_flake(flake.to_str().unwrap(), None).unwrap();
        assert!(session.open(&reference).is_err());
        let (_, inputs) = session.open_available(&reference).unwrap();
        assert!(inputs.unavailable().contains_key("dep"));
    }

    // Store paths come only from a binary cache. The fetch finds damaged entries in
    // the order of their hashes and stops at each.
    #[test]
    fn one_of_two_damaged_store_paths_cannot_be_had() {
        use base64::prelude::{BASE64_STANDARD, Engine as _};
        use ed25519_dalek::{Signer, SigningKey};
        use jdix_nix_build::SourceCache as _;
        let key = SigningKey::from_bytes(&[7; 32]);
        let public = BASE64_STANDARD.encode(key.verifying_key().as_bytes());
        let mut trees = ["{ outputs = _: { }; }", "{ outputs = _: { v = 2; }; }"].map(|text| {
            let nar = jdix_store::source::nar_from_files([("flake.nix", text.as_bytes(), false)])
                .unwrap();
            (jdix_store::source::nar_hash(&nar), nar)
        });
        trees.sort();
        let paths = trees.each_ref().map(|(hash, nar)| {
            let source = jdix_store::source::LargeSource::verify(nar, hash).unwrap();
            source.source_path().unwrap()
        });
        for (missing, available) in [(Missing::Refuse, 0), (Missing::Refuse, 1)]
            .into_iter()
            .chain([(Missing::Record, 0), (Missing::Record, 1)])
        {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().canonicalize().unwrap();
            let flake = base.join("flake");
            let served = base.join("served");
            fs::create_dir_all(served.join("nar")).unwrap();
            fs::create_dir(&flake).unwrap();
            fs::write(
                flake.join("flake.nix"),
                r#"{ inputs.a.url = "nixpkgs"; inputs.b.url = "nixpkgs"; outputs = _: { }; }"#,
            )
            .unwrap();
            let node = |n: usize| {
                serde_json::json!({
                    "locked": {"type": "path", "path": paths[n], "narHash": trees[n].0, "lastModified": 0},
                    "original": {"type": "indirect", "id": "nixpkgs"},
                })
            };
            let lock = serde_json::json!({"version": 7, "root": "root", "nodes": {
                "root": {"inputs": {"a": "a", "b": "b"}}, "a": node(0), "b": node(1),
            }});
            fs::write(flake.join("flake.lock"), lock.to_string()).unwrap();
            let publish = |n: usize| {
                let (hash, nar) = &trees[n];
                let digest = BASE64_STANDARD.decode(&hash["sha256-".len()..]).unwrap();
                let hash = jdix_store::derivation::FixedHash::Flat(digest.try_into().unwrap());
                let file = format!("nar/{}.nar", hash.encode("nix32").unwrap());
                let hash = format!("sha256:{}", hash.encode("nix32").unwrap());
                let fingerprint = format!("1;{};{hash};{};", paths[n], nar.len());
                let signature = BASE64_STANDARD.encode(key.sign(fingerprint.as_bytes()).to_bytes());
                fs::write(served.join(&file), nar).unwrap();
                let info = format!(
                    "StorePath: {1}\nURL: {file}\nCompression: none\nFileHash: {hash}\nFileSize: {0}\nNarHash: {hash}\nNarSize: {0}\nReferences: \nSig: t:{signature}\n",
                    nar.len(),
                    paths[n]
                );
                let name = &paths[n]["/nix/store/".len()..][..32];
                fs::write(served.join(format!("{name}.narinfo")), info).unwrap();
            };
            publish(available);
            let session = session_with(
                &base,
                vec![format!("file://{}", served.display())],
                vec![format!("t:{public}")],
            );
            let entry = |n: usize| session.cache.entry_path(&trees[n].0).unwrap();
            let spoil = |n: usize| fs::write(entry(n), b"damaged").unwrap();
            let reference = crate::flakeref::parse_flake(flake.to_str().unwrap(), None).unwrap();
            spoil(0);
            spoil(1);
            let gone = 1 - available;
            // A second try in the same session learns nothing from the first.
            for _ in 0..2 {
                let err = session.open_with(&reference, missing).err().unwrap();
                let err = err.to_string();
                let named = |n: usize| err.contains(&entry(n).display().to_string());
                assert!(named(gone) && !named(available), "{err}");
                assert!(err.contains("fetching it again: "), "{err}");
                assert!(err.contains("not in the binary cache"), "{err}");
                assert_eq!(fs::read(entry(gone)).unwrap(), b"damaged");
                // Without the first input, `Refuse` does not get to the second.
                let repaired = matches!(missing, Missing::Record) || available == 0;
                let expected = if repaired {
                    &trees[available].1[..]
                } else {
                    b"damaged"
                };
                assert_eq!(fs::read(entry(available)).unwrap(), expected);
            }
            // With both, one command repairs both.
            publish(gone);
            spoil(available);
            let (flake, _) = session.open_with(&reference, missing).unwrap();
            for n in [0, 1] {
                assert_eq!(fs::read(entry(n)).unwrap(), trees[n].1);
            }
            // While another command downloads, only what is there and intact counts.
            let inputs = || Inputs::new(nix_config::Applied::default(), missing);
            assert!(inputs().present(&session, &flake).unwrap().is_some());
            let lost = inputs();
            fs::remove_file(entry(0)).unwrap();
            assert!(lost.present(&session, &flake).unwrap().is_none());
            assert!(!entry(0).exists() && lost.fetched().is_none());
            spoil(0);
            assert!(lost.present(&session, &flake).unwrap().is_none());
            assert_eq!(fs::read(entry(0)).unwrap(), b"damaged");
            assert!(session.cache.take_damaged().is_empty());
            lost.get(&session, &flake).unwrap();
            assert_eq!(fs::read(entry(0)).unwrap(), trees[0].1);
        }
    }

    #[test]
    fn names_from_a_flake_are_escaped_once() {
        use jdix_nix_eval::Error as EvalError;
        #[derive(Clone, Default)]
        struct Log(std::rc::Rc<RefCell<Vec<String>>>);
        impl Reporter for Log {
            fn debug(&self, message: &str) {
                self.0.borrow_mut().push(message.to_owned());
            }
        }
        // The evaluator refuses control characters in the names of a lock, but not
        // this mark.
        let (mark, name) = ("a\u{202e}b", "a\u{1b}[2J\nerror: \u{202e}b");
        let shown = r"a\u{1b}[2J\u{a}error: \u{202e}b";
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let flake = base.join("flake");
        fs::create_dir(&flake).unwrap();
        let nix =
            format!(r#"{{ inputs."{mark}".url = "github:example/dep"; outputs = _: {{ }}; }}"#);
        fs::write(flake.join("flake.nix"), nix).unwrap();
        let dep = serde_json::json!({"type": "github", "owner": "example", "repo": "dep"});
        let mut locked = dep.clone();
        locked["rev"] = "1".repeat(40).into();
        locked["narHash"] = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into();
        let lock = serde_json::json!({"version": 7, "root": "root", "nodes": {
            "root": {"inputs": {mark: mark}},
            mark: {"locked": locked, "original": dep},
        }});
        fs::write(flake.join("flake.lock"), lock.to_string()).unwrap();
        let log = Log::default();
        let mut session = offline_session(&base);
        session.report = Box::new(log.clone());
        let reference = crate::flakeref::parse_flake(flake.to_str().unwrap(), None).unwrap();
        let (flake, _) = session.open_available(&reference).unwrap();
        let logged = log.0.borrow().join("\n");
        let start = r"flake input 'a\u{202e}b' is unavailable: ";
        assert!(logged.contains(start), "{logged:?}");
        assert!(!logged.contains('\u{202e}'), "{logged:?}");

        let error = |err| {
            session
                .flake_error(&flake, BuildError::Eval(err))
                .to_string()
        };
        let missing = error(EvalError::MissingAttribute(vec![name.into()]));
        let end = format!("' does not provide attribute '{shown}'");
        assert!(missing.ends_with(&end), "{missing:?}");
        assert_eq!(missing.lines().count(), 1);
        assert_eq!(error(EvalError::PureEval(name.into())), shown,);
        assert_eq!(
            error(EvalError::Throw("Too old.\n\n\trun x".into())),
            "Too old.\n\n\trun x"
        );
    }

    #[test]
    fn an_oversized_receipt_is_never_published() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let runtime = Runtime::open(&root, "output:x").unwrap();
        runtime.publish(&"small").unwrap();
        assert_eq!(runtime.read::<String>().unwrap().as_deref(), Some("small"));
        // Serialized, this is two bytes over the limit.
        let big = "a".repeat(MAX_RECEIPT as usize);
        assert!(runtime.publish(&big).is_err());
        assert_eq!(runtime.read::<String>().unwrap().as_deref(), Some("small"));
    }

    #[test]
    fn a_record_is_read_with_its_own_date() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let read = || Runtime::read_dated::<String>(&root, "output:x").unwrap();
        let runtime = Runtime::open(&root, "output:x").unwrap();
        assert_eq!(read(), None);
        runtime.publish(&"old").unwrap();
        let file = File::open(Runtime::path_in(&root, "output:x")).unwrap();
        let date = std::time::UNIX_EPOCH + Duration::from_secs(1000);
        file.set_modified(date).unwrap();
        assert_eq!(read(), Some(("old".to_owned(), Some(1000))));
        assert_eq!(runtime.modified(), Some(1000));
        runtime.publish(&"new").unwrap();
        assert!(matches!(read(), Some((new, Some(date))) if new == "new" && date > 1000));
    }

    /// Some file systems report a full quota only when a file is synced. The
    /// command then removes its prefix, which no other may use yet.
    #[test]
    fn a_prefix_is_not_found_before_it_is_sure_to_be_kept() {
        const LOGICAL: &str = "/nix/store/x";
        fn fail(dir: &Path) -> io::Result<()> {
            let root = dir.parent().unwrap();
            let id = dir.file_name().unwrap().to_str().unwrap();
            assert!(
                crate::store::find_realised(root, LOGICAL)
                    .unwrap()
                    .is_none()
            );
            assert!(Prefix::existing(root, id).is_none());
            Err(rustix::io::Errno::DQUOT.into())
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut prefix = Prefix::new(&root).unwrap();
        let (kept, path) = (prefix.dir.clone(), prefix.path());
        MARKER_SYNCED.set(fail);
        let failed = prefix.retain(LOGICAL, &path);
        MARKER_SYNCED.set(|_| Ok(()));
        assert!(failed.is_err());
        drop(prefix);
        assert!(!kept.exists());
    }

    #[test]
    fn removing_a_tree_leaves_what_its_links_lead_to() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (tree, other) = (dir.path().join("tree"), dir.path().join("other"));
        let link = dir.path().join("link");
        for dir in [tree.join("in"), other.clone()] {
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("file"), "text").unwrap();
        }
        std::os::unix::fs::symlink(&other, tree.join("in/link")).unwrap();
        std::os::unix::fs::symlink(&other, &link).unwrap();
        for dir in [&tree.join("in"), &tree, &other] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        }
        remove_tree(&tree).unwrap();
        remove_tree(&tree).unwrap();
        assert!(!tree.exists());
        remove_tree(&link).unwrap();
        assert!(link.symlink_metadata().is_err());
        let mode = fs::metadata(&other).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o555);
        assert_eq!(fs::read_to_string(other.join("file")).unwrap(), "text");
        fs::set_permissions(&other, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// As a command that uses a finished build notes it, beside one that builds.
    #[test]
    fn a_tree_that_gets_one_more_file_meanwhile_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..200 {
            let tree = dir.path().join("tree");
            fs::create_dir_all(tree.join("in")).unwrap();
            for name in 0..20 {
                fs::write(tree.join(format!("in/{name}")), "").unwrap();
            }
            let opened = File::open(&tree).unwrap();
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    while fs::read_dir(tree.join("in")).is_ok_and(|names| names.count() == 20) {}
                    let flags = rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::CREATE;
                    let mode = rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR;
                    let _ = rustix::fs::openat(&opened, "used", flags, mode);
                });
                remove_tree(&tree).unwrap();
            });
            assert!(!tree.exists());
        }
    }

    #[test]
    fn a_prefix_of_this_version_is_found_before_an_earlier_one() {
        const LOGICAL: &str = "/nix/store/x";
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut prefixes = [(); 3].map(|()| Prefix::new(&root).unwrap());
        for prefix in &mut prefixes {
            let path = prefix.path();
            prefix.retain(LOGICAL, &path).unwrap();
        }
        let find = || {
            let found = crate::store::find_realised(&root, LOGICAL)
                .unwrap()
                .unwrap();
            let outdated = crate::store::is_outdated(&root, &found);
            (found.path, outdated)
        };
        // As jdix 1.4 wrote it, in all but one and then in all.
        for (at, prefix) in prefixes.iter().enumerate() {
            for other in &prefixes {
                let marker = Marker {
                    logical: LOGICAL.into(),
                    path: other.path(),
                };
                let marker = KeptMarker {
                    marker,
                    transform_version: jdix_relocate::TRANSFORM_VERSION,
                    shared: false,
                };
                let mut marker = serde_json::to_value(marker).unwrap();
                if other.id() != prefix.id() {
                    marker.as_object_mut().unwrap().remove("transform_version");
                }
                fs::write(other.dir.join(MARKER), marker.to_string()).unwrap();
            }
            assert_eq!(find(), (prefix.path(), false), "{at}");
        }
        let last = prefixes[2].dir.join(MARKER);
        let marker = Marker {
            logical: LOGICAL.into(),
            path: prefixes[2].path(),
        };
        fs::write(last, serde_json::to_vec(&marker).unwrap()).unwrap();
        assert!(find().1);
    }

    #[test]
    fn a_prefix_stays_when_its_marker_may_be_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut prefix = Prefix::new(&root).unwrap();
        let (kept, path) = (prefix.dir.clone(), prefix.path());
        // The rename fails, as if it had been done and then reported an error.
        fs::write(kept.join(MARKER), "").unwrap();
        assert!(prefix.retain("/nix/store/x", &path).is_err());
        drop(prefix);
        assert!(kept.exists());
        // Nothing but the marker and the output is left in it.
        assert_eq!(fs::read_dir(&kept).unwrap().count(), 2);
    }

    /// Automatic collection runs right after a command closes its runtime. A
    /// child another thread is just starting shares the lock's descriptor
    /// until it execs.
    #[test]
    fn a_child_being_started_does_not_keep_the_runtime_locked() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let runtime = Runtime::open(&root, "output:x").unwrap();
        let _child = runtime._guard.file().try_clone().unwrap();
        drop(runtime);
        let policy = crate::store::AutoGcPolicy::default();
        let report = crate::store::auto_gc_store(&root, &policy, true).unwrap();
        assert!(!report.skipped_busy);
    }

    #[test]
    fn access_tokens_match_exact_host_and_port_only() {
        let tokens = parse_access_tokens(&[
            "github.com=gh-secret".to_owned(),
            "GitLab.Example:8443=gl-secret".to_owned(),
            "[::1]:9443=v6-secret".to_owned(),
            "github.com/org=scoped-secret".to_owned(),
            "bad-entry-without-equals".to_owned(),
            "empty.example=".to_owned(),
            "=missing-host".to_owned(),
        ]);

        // Exact host match (including case-insensitivity and default HTTPS port).
        assert_eq!(
            matching_access_token(&tokens, "https://github.com/org/repo")
                .map(AccessTokenHeader::header),
            Some(("Authorization", "Bearer gh-secret".to_owned()))
        );
        assert_eq!(
            matching_access_token(&tokens, "https://GITHUB.COM/org/repo")
                .map(AccessTokenHeader::header),
            Some(("Authorization", "Bearer gh-secret".to_owned()))
        );
        assert_eq!(
            matching_access_token(&tokens, "https://github.com:443/org/repo")
                .map(AccessTokenHeader::header),
            Some(("Authorization", "Bearer gh-secret".to_owned()))
        );
        assert_eq!(
            matching_access_token(&tokens, "https://github.com?ref=main")
                .map(AccessTokenHeader::header),
            Some(("Authorization", "Bearer gh-secret".to_owned()))
        );
        assert_eq!(
            matching_access_token(&tokens, "https://user:pass@github.com/org/repo")
                .map(AccessTokenHeader::header),
            Some(("Authorization", "Bearer gh-secret".to_owned()))
        );

        // Exact host + port match and IPv6 match.
        assert_eq!(
            matching_access_token(&tokens, "https://gitlab.example:8443/a/b")
                .map(AccessTokenHeader::header),
            Some(("Authorization", "Bearer gl-secret".to_owned()))
        );
        assert_eq!(
            matching_access_token(&tokens, "https://[::1]:9443/repo")
                .map(AccessTokenHeader::header),
            Some(("Authorization", "Bearer v6-secret".to_owned()))
        );

        // Non-matching hosts, suffix/prefix spoofing, subdomains, wrong ports, non-HTTPS.
        for url in [
            "https://evilgithub.com/org/repo",
            "https://evil-github.com/org/repo",
            "https://api.github.com/repos/org/repo",
            "https://github.com.evil.example/org/repo",
            "https://example.org/org/repo",
            "https://github.com:8443/org/repo",
            "https://gitlab.example/a/b",
            "https://gitlab.example:443/a/b",
            "https://gitlab.example:9443/a/b",
            "https://[::1]:8443/repo",
            "http://github.com/org/repo",
            "https://empty.example/a",
        ] {
            assert_eq!(
                matching_access_token(&tokens, url),
                None,
                "token leaked to {url}"
            );
        }

        // Debug representation must never expose token values.
        let debug = format!("{tokens:?}");
        assert!(!debug.contains("gh-secret"));
        assert!(!debug.contains("gl-secret"));
        assert!(!debug.contains("v6-secret"));
        assert!(!debug.contains("scoped-secret"));
    }

    #[test]
    fn access_tokens_map_gitlab_prefixes_to_expected_headers() {
        let tokens = parse_access_tokens(&[
            "gitlab.example=PAT:pat-secret".to_owned(),
            "oauth.example=OAuth2:oauth-secret".to_owned(),
            "bare.example=bare-secret".to_owned(),
            "empty-pat.example=PAT:".to_owned(),
            "empty-oauth.example=OAuth2:".to_owned(),
        ]);

        assert_eq!(
            matching_access_token(
                &tokens,
                "https://gitlab.example/api/v4/projects/1/repository/archive.tar.gz"
            )
            .map(AccessTokenHeader::header),
            Some(("PRIVATE-TOKEN", "pat-secret".to_owned()))
        );
        assert_eq!(
            matching_access_token(
                &tokens,
                "https://oauth.example/api/v4/projects/1/repository/archive.tar.gz"
            )
            .map(AccessTokenHeader::header),
            Some(("Authorization", "Bearer oauth-secret".to_owned()))
        );
        assert_eq!(
            matching_access_token(&tokens, "https://bare.example/org/repo")
                .map(AccessTokenHeader::header),
            Some(("Authorization", "Bearer bare-secret".to_owned()))
        );
        assert_eq!(
            matching_access_token(&tokens, "https://empty-pat.example/a"),
            None
        );
        assert_eq!(
            matching_access_token(&tokens, "https://empty-oauth.example/a"),
            None
        );

        let debug = format!("{tokens:?}");
        assert!(!debug.contains("pat-secret"));
        assert!(!debug.contains("oauth-secret"));
        assert!(!debug.contains("bare-secret"));

        assert!(has_auth_header(&[("Authorization", "Bearer caller")]));
        assert!(has_auth_header(&[("authorization", "Bearer caller")]));
        assert!(has_auth_header(&[("PRIVATE-TOKEN", "caller-pat")]));
        assert!(has_auth_header(&[("private-token", "caller-pat")]));
        assert!(!has_auth_header(&[("Accept", "application/json")]));
    }

    #[test]
    fn access_tokens_reject_path_scoped_entry_instead_of_widening() {
        let tokens = parse_access_tokens(&["github.com/org=org-secret".to_owned()]);
        assert_eq!(
            matching_access_token(&tokens, "https://github.com/org/repo"),
            None
        );
        assert_eq!(
            matching_access_token(&tokens, "https://github.com/other/repo"),
            None
        );
    }

    #[test]
    fn receipt_replay_error_names_selection_and_recovery_command() {
        let drv = "/nix/store/00000000000000000000000000000000-shell.drv";
        let err = receipt_replay_error(drv, "signature mismatch").to_string();
        assert!(err.contains(drv), "missing selection: {err}");
        assert!(
            err.contains("left unchanged"),
            "missing unchanged notice: {err}"
        );
        assert!(
            err.contains(&format!("forget-receipt {drv}")),
            "missing recovery hint: {err}"
        );
        assert!(
            err.contains("signature mismatch"),
            "missing inner error: {err}"
        );
    }

    #[test]
    fn forget_receipt_removes_only_targeted_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();

        let drv = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-shell.drv";
        let out_a = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-pkg-a";
        let out_b = "/nix/store/cccccccccccccccccccccccccccccccc-pkg-b";

        // Absent runtime directory returns false without creating it.
        assert!(!forget_receipt(&root, drv).unwrap());
        assert!(!root.join("runtime").exists());

        // Invalid selections are rejected.
        for bad in [
            "",
            "devshell:",
            "output:",
            "not-a-store-path",
            "/nix/store/",
        ] {
            assert!(forget_receipt(&root, bad).is_err(), "accepted {bad:?}");
        }

        // Publish devshell receipt, its matching devenv-v2 capture, and two
        // unrelated output receipts under runtime/.
        {
            let runtime = Runtime::open(&root, &format!("devshell:{drv}")).unwrap();
            runtime.publish(&"shell-receipt").unwrap();
            runtime
                .publish_for(&format!("devenv-v2:{drv}"), &"shell-capture")
                .unwrap();
            runtime
                .publish_for(&format!("output:{out_a}"), &"pkg-a-receipt")
                .unwrap();
            runtime
                .publish_for(&format!("output:{out_b}"), &"pkg-b-receipt")
                .unwrap();
        }

        // Replay failure leaves the receipt in place.
        let err = receipt_replay_error(drv, "corrupt narinfo");
        assert!(err.to_string().contains("left unchanged"));
        {
            let runtime = Runtime::open(&root, &format!("devshell:{drv}")).unwrap();
            assert_eq!(
                runtime.read::<String>().unwrap().as_deref(),
                Some("shell-receipt")
            );
            assert_eq!(
                runtime
                    .read_for::<String>(&format!("devenv-v2:{drv}"))
                    .unwrap()
                    .as_deref(),
                Some("shell-capture")
            );
        }

        // Forget devshell receipt by raw .drv store path; removes both
        // devshell and devenv-v2 records, while others remain.
        assert!(forget_receipt(&root, drv).unwrap());
        assert!(!forget_receipt(&root, drv).unwrap());
        {
            let runtime = Runtime::open(&root, &format!("devshell:{drv}")).unwrap();
            assert_eq!(runtime.read::<String>().unwrap(), None);
            assert_eq!(
                runtime
                    .read_for::<String>(&format!("devenv-v2:{drv}"))
                    .unwrap(),
                None
            );
            assert_eq!(
                runtime
                    .read_for::<String>(&format!("output:{out_a}"))
                    .unwrap()
                    .as_deref(),
                Some("pkg-a-receipt")
            );
            assert_eq!(
                runtime
                    .read_for::<String>(&format!("output:{out_b}"))
                    .unwrap()
                    .as_deref(),
                Some("pkg-b-receipt")
            );
        }

        // A lone devenv-v2 capture (without a devshell receipt) is also cleared.
        {
            let runtime = Runtime::open(&root, &format!("devenv-v2:{drv}")).unwrap();
            runtime.publish(&"shell-capture-only").unwrap();
        }
        assert!(forget_receipt(&root, &format!("devshell:{drv}")).unwrap());
        assert!(!forget_receipt(&root, &format!("devshell:{drv}")).unwrap());
        {
            let runtime = Runtime::open(&root, &format!("devenv-v2:{drv}")).unwrap();
            assert_eq!(runtime.read::<String>().unwrap(), None);
        }

        // Forget output receipt by explicit `output:` identity; pkg-b remains.
        assert!(forget_receipt(&root, &format!("output:{out_a}")).unwrap());
        {
            let runtime = Runtime::open(&root, &format!("output:{out_a}")).unwrap();
            assert_eq!(runtime.read::<String>().unwrap(), None);
            assert_eq!(
                runtime
                    .read_for::<String>(&format!("output:{out_b}"))
                    .unwrap()
                    .as_deref(),
                Some("pkg-b-receipt")
            );
        }

        // Forget output receipt by raw store path.
        assert!(forget_receipt(&root, out_b).unwrap());
        {
            let runtime = Runtime::open(&root, &format!("output:{out_b}")).unwrap();
            assert_eq!(runtime.read::<String>().unwrap(), None);
        }
    }

    #[test]
    fn sandbox_check_is_skipped_when_plan_has_no_builds() {
        let mut probed = false;
        let result = check_sandbox_for_plan(&[], || {
            probed = true;
            Err(Error::msg("sandbox unavailable"))
        });
        assert!(result.is_ok());
        assert!(!probed);
    }

    #[test]
    fn sandbox_check_fails_closed_when_plan_has_builds() {
        let mut probed = false;
        let builds = vec!["/nix/store/00000000000000000000000000000000-pkg.drv".to_owned()];
        let result = check_sandbox_for_plan(&builds, || {
            probed = true;
            Err(Error::msg("sandbox unavailable"))
        });
        assert!(probed);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("sandbox unavailable")
        );
    }

    #[test]
    fn no_build_allows_fetch_only_plans_and_refuses_non_fixed_builds() {
        let builds = vec!["/nix/store/00000000000000000000000000000000-dep.drv".to_owned()];
        assert!(check_no_build_for_plan(true, &[]).is_ok());
        assert!(check_no_build_for_plan(false, &builds).is_ok());
        assert!(check_network_builds(false, &builds).is_ok());
        assert!(check_network_builds(true, &[]).is_ok());
        let err = check_network_builds(true, &builds).unwrap_err();
        assert!(err.to_string().contains("offline"), "{err}");
        let err = check_no_build_for_plan(true, &builds).unwrap_err();
        assert!(err.to_string().contains("--no-build"), "{err}");
        assert!(err.to_string().contains("dep.drv"), "{err}");
    }

    #[test]
    fn cached_declaration_check_honors_lock_overrides() {
        let tmp = tempfile::tempdir().unwrap();
        let dep = tmp.path().join("dep");
        let app = tmp.path().join("app");
        let root = tmp.path().join("root");
        let cache_dir = tmp.path().join("cache");
        fs::create_dir(&dep).unwrap();
        fs::create_dir(&app).unwrap();
        crate::fs::private_dir(&root).unwrap();

        fs::write(
            dep.join("flake.nix"),
            r#"{ outputs = { self }: { v = 1; }; }"#,
        )
        .unwrap();
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "test@example.invalid"],
            &["config", "user.name", "Test"],
            &["add", "flake.nix"],
            &["commit", "-q", "-m", "init"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .current_dir(&dep)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }

        fs::write(
            app.join("flake.nix"),
            r#"{
  inputs.dep = {
    type = "github";
    owner = "example";
    repo = "unused";
  };
  outputs = { self, dep }: { inherit (dep) v; };
}"#,
        )
        .unwrap();

        let mut settings = Settings::new(root, cache_dir);
        settings.connect_timeout = 5;
        let mut session = test_session(
            settings,
            Box::new(crate::Quiet),
            Box::new(crate::TrustNothing),
        )
        .unwrap();
        session
            .overrides
            .push(("dep".to_owned(), format!("git+file://{}", dep.display())));

        let flakeref = FlakeRef::Local {
            path: app,
            git: None,
            params: Default::default(),
        };
        let (flake, _inputs) = session.open(&flakeref).unwrap();
        flake
            .snapshot
            .check_cached_declarations(&session.cache)
            .expect("cached declaration check should accept overridden inputs");
    }

    #[test]
    fn a_downloaded_flake_cannot_name_local_inputs_beside_an_override() {
        let dir = tempfile::tempdir().unwrap();
        let (app, dep) = (dir.path().join("app"), dir.path().join("dep"));
        for path in [&app, &dep] {
            fs::create_dir(path).unwrap();
        }
        fs::write(dep.join("flake.nix"), "{ outputs = _: { }; }").unwrap();
        let local = format!("path:{}", dep.canonicalize().unwrap().display());
        fs::write(
            app.join("flake.nix"),
            format!(
                r#"{{
  inputs.a.url = "github:example/unused";
  inputs.b.url = "{local}";
  outputs = _: {{ }};
}}"#
            ),
        )
        .unwrap();
        fs::write(
            app.join("flake.lock"),
            r#"{"nodes":{"root":{}},"root":"root","version":7}"#,
        )
        .unwrap();
        let mut flake = Flake {
            snapshot: jdix_nix_build::LocalFlake::snapshot(&app, |_| true).unwrap(),
            root: app,
            flake_dir: String::new(),
            git: None,
            last_modified: 0,
            remote: None,
        };
        let lock = |flake: &Flake, inputs: &[&str]| {
            let overrides: Vec<_> = inputs
                .iter()
                .map(|input| ((*input).to_owned(), local.clone()))
                .collect();
            override_locker(flake, &overrides)
                .unwrap()
                .resolve(|request| -> io::Result<io::Empty> { panic!("{}", request.url) })
        };
        lock(&flake, &["a"]).unwrap();
        flake.remote = Some(crate::source::RemoteInfo {
            original: serde_json::json!({}),
            resolved: serde_json::json!({}),
            locked: serde_json::json!({}),
        });
        let err = lock(&flake, &["a"]).unwrap_err().to_string();
        assert!(err.contains("input 'b'"), "{err}");
        assert!(err.contains("the downloaded flake itself"), "{err}");
        lock(&flake, &["a", "b"]).unwrap();
    }

    // Every command that takes a flake opens it here.
    #[test]
    fn a_downloaded_flake_is_not_opened_with_local_inputs_in_its_lock() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (app, lib, root) = (base.join("app"), base.join("lib"), base.join("root"));
        for path in [&app, &lib, &root] {
            fs::create_dir(path).unwrap();
        }
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(lib.join("flake.nix"), "{ outputs = _: { }; }").unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "flake.nix"],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "x",
            ],
        ] {
            let status = std::process::Command::new("git")
                .current_dir(&lib)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success());
        }
        let url = format!("git+file://{}", lib.display());
        let flake_nix =
            format!(r#"{{ inputs.a.url = "{url}"; inputs.b.url = "{url}"; outputs = _: {{ }}; }}"#);
        fs::write(app.join("flake.nix"), &flake_nix).unwrap();
        let lock = jdix_nix_build::FlakeLocker::new(&flake_nix, None)
            .resolve(|request| -> io::Result<io::Empty> { panic!("{}", request.url) })
            .unwrap();
        fs::write(app.join("flake.lock"), lock.lock()).unwrap();
        let open = |available: bool, downloaded: bool, inputs: &[&str]| {
            let mut settings = Settings::new(root.clone(), base.join("cache"));
            settings.offline = true;
            let mut session = test_session(
                settings,
                Box::new(crate::Quiet),
                Box::new(crate::TrustNothing),
            )
            .unwrap();
            for input in inputs {
                session.overrides.push(((*input).to_owned(), url.clone()));
            }
            let flake = Flake {
                snapshot: jdix_nix_build::LocalFlake::snapshot(&app, |_| true).unwrap(),
                root: app.clone(),
                flake_dir: String::new(),
                git: None,
                last_modified: 0,
                remote: downloaded.then(|| crate::source::RemoteInfo {
                    original: serde_json::json!({}),
                    resolved: serde_json::json!({}),
                    locked: serde_json::json!({}),
                }),
            };
            let missing = if available {
                Missing::Record
            } else {
                Missing::Refuse
            };
            let mut flake = session.admit(&crate::Quiet, flake)?;
            Inputs::new(nix_config::Applied::default(), missing)
                .fetch(&session, &crate::Quiet, &mut flake)
                .map(|_| ())
                .map_err(Error::from)
        };
        let refuses = |(inputs, refused): (&[&str], &str)| {
            for available in [false, true] {
                let err = open(available, true, inputs).unwrap_err().to_string();
                assert!(
                    err.contains(&format!("input '{refused}': the local path")),
                    "{err}"
                );
                assert!(
                    err.contains(&format!("pass --override-input {refused} REFERENCE")),
                    "{err}"
                );
            }
        };
        let cases = [(&[][..], "a"), (&["a"], "b"), (&["b"], "a")];
        for available in [false, true] {
            // The user's own flake, with the same complete lock.
            open(available, false, &[]).unwrap();
            open(available, false, &["a"]).unwrap();
            open(available, true, &["a", "b"]).unwrap();
        }
        // The entries are right and their contents are cached by now.
        cases.into_iter().for_each(refuses);
        // A repository that does not exist is no reason to go on without it.
        fs::rename(&lib, base.join("moved")).unwrap();
        fs::remove_dir_all(base.join("cache")).unwrap();
        refuses(cases[0]);

        // Nor is a kind of local path that cannot be evaluated yet, which the
        // user's own flake can go on without.
        let node = serde_json::json!({"type": "path", "path": lib});
        let mut locked = node.clone();
        locked["narHash"] = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into();
        let node = serde_json::json!({"original": node, "locked": locked});
        let lock = serde_json::json!({"version": 7, "root": "root", "nodes": {
            "root": {"inputs": {"a": "a", "b": "b"}}, "a": node, "b": node,
        }});
        fs::write(app.join("flake.lock"), lock.to_string()).unwrap();
        open(true, false, &[]).unwrap();
        refuses(cases[0]);
        open(false, false, &[]).unwrap_err();
    }

    #[test]
    fn a_relative_flake_of_a_downloaded_flake_is_not_the_users() {
        let dir = tempfile::tempdir().unwrap();
        let (app, dep) = (dir.path().join("app"), dir.path().join("dep"));
        fs::create_dir_all(app.join("sub")).unwrap();
        fs::create_dir(&dep).unwrap();
        fs::write(dep.join("flake.nix"), "{ outputs = _: { }; }").unwrap();
        let local = dep.canonicalize().unwrap();
        fs::write(
            app.join("flake.nix"),
            r#"{ inputs.sub = { type = "path"; path = "./sub"; }; outputs = _: { }; }"#,
        )
        .unwrap();
        fs::write(
            app.join("sub/flake.nix"),
            format!(
                r#"{{ inputs.a.url = "github:o/a"; inputs.a.inputs.b.url = "path:{}"; outputs = _: {{ }}; }}"#,
                local.display()
            ),
        )
        .unwrap();
        let sub = serde_json::json!({ "type": "path", "path": "./sub" });
        let a = serde_json::json!({ "type": "github", "owner": "o", "repo": "a" });
        let b = serde_json::json!({ "type": "path", "path": local });
        let lock = serde_json::json!({ "version": 7, "root": "root", "nodes": {
            "root": { "inputs": { "sub": "sub" } },
            "sub": { "inputs": { "a": "a" }, "original": sub, "locked": sub, "parent": [] },
            "a": { "inputs": { "b": "b" }, "original": a, "locked": a },
            "b": { "original": b, "locked": b },
        }});
        fs::write(app.join("flake.lock"), lock.to_string()).unwrap();
        let mut flake = Flake {
            snapshot: jdix_nix_build::LocalFlake::snapshot(&app, |_| true).unwrap(),
            root: app,
            flake_dir: String::new(),
            git: None,
            last_modified: 0,
            remote: None,
        };
        let update = |flake: &Flake| {
            override_locker(flake, &[])
                .unwrap()
                .update_inputs(["sub/a/b"])
                .resolve_with_source(&flake.snapshot, |request| -> io::Result<io::Empty> {
                    panic!("{}", request.url)
                })
        };
        assert_eq!(update(&flake).unwrap().changes().len(), 1);
        flake.remote = Some(crate::source::RemoteInfo {
            original: serde_json::json!({}),
            resolved: serde_json::json!({}),
            locked: serde_json::json!({}),
        });
        let err = update(&flake).unwrap_err().to_string();
        assert!(err.contains("input 'sub/a/b'"), "{err}");
        assert!(err.contains("the downloaded flake itself"), "{err}");
    }

    #[cfg(feature = "http")]
    #[test]
    fn no_text_shows_the_secret_of_a_cache() {
        let bases = [
            "http://user:SECRET@cache.example".to_owned(),
            "http://cache.example/?token=SECRET".to_owned(),
        ];
        let proxy = jdix_http::Proxy {
            url: "http://user:SECRET@proxy.example:1".into(),
            no_proxy: Vec::new(),
        };
        let backend = Backend::Default(Http {
            offline: false,
            connect_timeout: 1,
            proxy: Some(proxy.clone()),
        });
        let mut shown = Vec::new();
        let result = substitute_from(&bases, &backend, "nix-cache-info", |_, msg| shown.push(msg));
        shown.push(result.err().unwrap().to_string());
        assert!(shown[0].starts_with("http://***@cache.example/nix-cache-info: "));
        assert!(shown[1].starts_with("http://cache.example/?token=***: "));
        let settings = Settings {
            root: "/r".into(),
            cache_dir: "/c".into(),
            substituters: bases.into(),
            trusted_public_keys: Vec::new(),
            offline: false,
            connect_timeout: 1,
            system: None,
            warn_dirty: false,
            proxy: Some(proxy),
            home: None,
            cores: None,
            access_tokens: vec!["h.example=SECRET".into()],
            auto_gc: crate::store::AutoGcPolicy::default(),
        };
        shown.push(format!("{settings:?}"));
        for reference in [
            "https://user:SECRET@h.example/a.tar.gz",
            "ftp://user:SECRET@h.example/a.tar.gz",
            "x:user:SECRET@h.example",
            "github:?token=SECRET",
            "a/b?token=SECRET",
            "a b?token=SECRET",
        ] {
            let error = match crate::flakeref::parse_flake(reference, None) {
                Ok(parsed) => crate::source::open(&crate::Quiet, false, &parsed)
                    .err()
                    .map(|error| error.to_string()),
                Err(error) => Some(error.to_string()),
            };
            shown.push(error.unwrap());
        }
        for text in shown {
            assert!(!text.contains("SECRET"), "{text}");
        }
    }

    #[test]
    fn session_with_custom_transport_substitutes_and_sends_with_auth_and_redirect_policy() {
        use crate::transport::{HttpRequest, HttpResponse};
        use std::io::Cursor;

        struct SeenRequest {
            url: String,
            headers: Vec<(String, String)>,
        }

        struct Scripted {
            seen: Mutex<Vec<SeenRequest>>,
        }

        impl Transport for Scripted {
            fn send(&self, request: &HttpRequest<'_>) -> io::Result<HttpResponse> {
                self.seen.lock().unwrap().push(SeenRequest {
                    url: request.url.to_owned(),
                    headers: request
                        .headers
                        .iter()
                        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                        .collect(),
                });
                match request.url {
                    "https://cache.example/missing.narinfo" => Ok(HttpResponse::new(
                        404,
                        Vec::new(),
                        Box::new(Cursor::new(Vec::new())),
                    )),
                    "https://cache.example/present.narinfo" => Ok(HttpResponse::new(
                        200,
                        Vec::new(),
                        Box::new(Cursor::new(b"StorePath: /nix/store/abc-pkg\n".to_vec())),
                    )),
                    "https://api.example/tarball" => Ok(HttpResponse::new(
                        302,
                        vec![
                            ("Location".into(), "https://cdn.example/tarball.tgz".into()),
                            (
                                "Link".into(),
                                "<https://immutable.example/v1>; rel=\"immutable\"".into(),
                            ),
                        ],
                        Box::new(Cursor::new(Vec::new())),
                    )),
                    "https://cdn.example/tarball.tgz" => Ok(HttpResponse::new(
                        200,
                        Vec::new(),
                        Box::new(Cursor::new(b"archive-bytes".to_vec())),
                    )),
                    other => Err(io::Error::other(format!("unexpected url {other}"))),
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("root");
        crate::fs::private_dir(&root).unwrap();
        let mut settings = Settings::new(root, base.join("cache"));
        settings.substituters = vec!["https://cache.example".into()];
        settings.access_tokens = vec!["api.example=TOKEN123".into()];
        let transport = Arc::new(Scripted {
            seen: Mutex::new(Vec::new()),
        });
        let session = Session::with_transport(
            settings,
            Box::new(crate::Quiet),
            Box::new(crate::TrustNothing),
            transport.clone(),
        )
        .unwrap();

        // 404 narinfo becomes NotFound (authorized cache miss).
        let miss = session.substitute("missing.narinfo").err().unwrap();
        assert_eq!(miss.kind(), io::ErrorKind::NotFound);

        // 200 narinfo streams through the custom transport.
        let mut narinfo = String::new();
        session
            .substitute("present.narinfo")
            .unwrap()
            .read_to_string(&mut narinfo)
            .unwrap();
        assert_eq!(narinfo, "StorePath: /nix/store/abc-pkg\n");

        // sender() attaches access-token on matching host and strips it on redirect.
        let flake_nix = r#"{
            inputs.a = { type = "file"; url = "https://api.example/tarball"; flake = false; };
            outputs = _: { };
        }"#;
        let locked = jdix_nix_build::FlakeLocker::new(flake_nix, None)
            .resolve(session.sender())
            .unwrap();
        assert!(
            locked
                .lock()
                .contains("sha256-F/aPI+VZ0qcHXrBBCTwP8PC/EjVGUEzjr0uYwzajvSw="),
            "expected narHash of redirected bytes in lock: {}",
            locked.lock()
        );

        let seen = transport.seen.lock().unwrap();
        let api_req = seen
            .iter()
            .find(|req| req.url == "https://api.example/tarball")
            .unwrap();
        assert!(
            api_req
                .headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v == "Bearer TOKEN123"),
            "expected bearer auth on matching host: {:?}",
            api_req.headers
        );
        let cdn_req = seen
            .iter()
            .find(|req| req.url == "https://cdn.example/tarball.tgz")
            .unwrap();
        assert!(
            !cdn_req
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("authorization")),
            "bearer auth must not be forwarded across redirects: {:?}",
            cdn_req.headers
        );

        // Backslash and multi-@ smuggling must never match access_tokens.
        let tokens = parse_access_tokens(&["api.example=TOKEN123".into()]);
        assert!(matching_access_token(&tokens, "https://evil.example\\@api.example/x").is_none());
        assert!(matching_access_token(&tokens, "https://a@b@api.example/x").is_none());
        assert!(matching_access_token(&tokens, "https://evil.example\t@api.example/x").is_none());
    }

    #[test]
    fn custom_transport_honors_post_construction_offline_and_connect_timeout() {
        use crate::transport::{HttpRequest, HttpResponse};
        use std::io::Cursor;

        struct Recording {
            timeouts: Mutex<Vec<Option<Duration>>>,
        }

        impl Transport for Recording {
            fn send(&self, request: &HttpRequest<'_>) -> io::Result<HttpResponse> {
                self.timeouts.lock().unwrap().push(request.connect_timeout);
                Ok(HttpResponse::new(
                    200,
                    Vec::new(),
                    Box::new(Cursor::new(b"StorePath: /nix/store/abc-pkg\n".to_vec())),
                ))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("root");
        crate::fs::private_dir(&root).unwrap();
        let mut settings = Settings::new(root, base.join("cache"));
        settings.substituters = vec!["https://cache.example".into()];
        settings.connect_timeout = 5;
        let transport = Arc::new(Recording {
            timeouts: Mutex::new(Vec::new()),
        });
        let mut session = Session::with_transport(
            settings,
            Box::new(crate::Quiet),
            Box::new(crate::TrustNothing),
            transport.clone(),
        )
        .unwrap();

        // Update connect_timeout after construction and verify it reaches Transport.
        #[cfg(feature = "http")]
        {
            session.http.connect_timeout = 42;
        }
        #[cfg(not(feature = "http"))]
        {
            session.settings.connect_timeout = 42;
        }
        let mut out = String::new();
        session
            .substitute("a.narinfo")
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(
            *transport.timeouts.lock().unwrap(),
            vec![Some(Duration::from_secs(42))]
        );

        // Toggle offline after construction and verify no further network requests occur.
        #[cfg(feature = "http")]
        {
            session.http.offline = true;
        }
        #[cfg(not(feature = "http"))]
        {
            session.settings.offline = true;
        }
        let err = session.substitute("b.narinfo").err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(transport.timeouts.lock().unwrap().len(), 1);

        // Kept-narinfo fallback also runs when settings.offline is set while
        // session.http.offline remains false (with a local cache miss).
        #[cfg(feature = "http")]
        {
            let empty_cache = base.join("empty-cache");
            fs::create_dir(&empty_cache).unwrap();
            session.http.offline = false;
            session.settings.offline = true;
            *session.substituters.borrow_mut() = vec![format!("file://{}", empty_cache.display())];
            let err = session.substitute("c.narinfo").err().unwrap();
            assert_eq!(err.kind(), io::ErrorKind::NotFound);
            assert_eq!(transport.timeouts.lock().unwrap().len(), 1);
        }
    }
}
