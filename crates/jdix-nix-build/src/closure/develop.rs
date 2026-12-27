use super::{
    BuildDirs, CachedOutput, ClosureOptions, ClosurePlan, FetchedOutput, FixedOutputNars, Goal,
    LocalBuild, LocalInputs, PlanOptions,
};
use super::{Cache, CacheTransport, Derivations, STORE, Transport, base, object_name, store_dir};
use crate::sources::SourceNar;
use crate::{BuildCache, BuildError, LocalFlake, LocalObject};
use BuildError::{Invalid, Unsupported};
use jdix_nix_eval::verified::FlakeClosure;
use jdix_store::Client;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::Path;

/// The result of [ClosurePlan::execute_dev_shell_trusted].
#[derive(Debug)]
pub struct DevShellInputs {
    /// Every object the shell uses, at its original store path: the outputs
    /// of its input derivations, its sources, the stdenv shell and their
    /// runtime closures. Pass them to [crate::DevShellPlan::new] and keep
    /// them immutable while the plan is used.
    pub objects: Vec<LocalObject>,
    /// Every input derivation output installed from the cache, as in
    /// [crate::ClosureReport::cached].
    pub cached: Vec<CachedOutput>,
    /// Every fixed output downloaded by this execution.
    pub fetched: Vec<FetchedOutput>,
    /// Every derivation output built locally, dependencies first.
    pub built: Vec<LocalBuild>,
}

impl ClosurePlan {
    /// Plan the inputs of a selected development shell as [Self::new]
    /// plans a package: each output the shell uses comes from the signed
    /// cache when it has a narinfo, and the rest are fetched or built in the
    /// sandbox, with the same limits and errors. The shell derivation itself
    /// is never built. Its sources must come from `options` or the cache, and
    /// the stdenv shell, which runs both the builds and the development
    /// command, from the cache. A shell that needs dynamic outputs, or that
    /// [crate::DevShellPlan::new] would reject for its own configuration, fails
    /// here, before anything is fetched or built. One check needs the staged
    /// objects and can still fail after the inputs are realized: the shell's
    /// builder must be in the runtime closure of its inputs.
    ///
    /// As for packages, each cached output is installed on its own, so the
    /// store's size limits apply per output, not to the shell as a whole.
    /// The caller's `fetch` transport owns the aggregate download budget. A
    /// shell the signed cache fully covers is cheaper to stage with
    /// [crate::LocalFlake::dev_shell_recorded], which checks every cache
    /// root against one budget; try that first.
    ///
    /// [Self::output] and [Self::store_path] are empty for such a plan, and
    /// it cannot be relocated. Review [Self::builds] and [Self::fetches], then
    /// call [Self::execute_dev_shell_trusted].
    pub fn for_dev_shell<R: Read>(
        closure: &FlakeClosure,
        client: &Client,
        dirs: BuildDirs<'_>,
        options: ClosureOptions<'_>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        let empty_fixed = FixedOutputNars::default();
        Self::for_goal(
            closure,
            Goal::DevShell,
            client,
            dirs.as_tuple(),
            LocalInputs {
                sources: Cow::Owned(options.source_nars()),
                git: None,
                fixed_nars: options.fixed_nars.unwrap_or(&empty_fixed),
                public_go_proxy: options.public_go_proxy,
                sandboxed: !options.without_sandbox,
                cores: options.cores,
                max_jobs: options.max_jobs,
                fixed_builders: options.fixed_builders,
                recorded: &[],
                signed_store: None,
                shared_inputs: None,
                present: false,
                earlier: None,
                restoring: None,
                refusal: None,
            },
            fetch,
        )
    }

    /// Fetch and build what a [Self::for_dev_shell] plan needs, as
    /// [Self::execute_trusted] does, and return the objects for
    /// [crate::DevShellPlan::new] instead of relocating anything. The same
    /// trust requirements apply: every planned builder runs here.
    pub fn execute_dev_shell_trusted<R: Read>(
        &self,
        cache: &mut BuildCache,
        upstream: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<DevShellInputs, BuildError> {
        self.execute_dev_shell_with_fetcher(cache, super::execute::get_upstream(upstream))
    }

    /// Like [Self::execute_dev_shell_trusted] with a [crate::Request]
    /// transport as for [crate::Fetcher::with_requests].
    pub fn execute_dev_shell_trusted_with_requests<R: Read>(
        &self,
        cache: &mut BuildCache,
        send: impl FnMut(&crate::Request<'_>) -> io::Result<R>,
    ) -> Result<DevShellInputs, BuildError> {
        self.execute_dev_shell_with_fetcher(cache, super::execute::send_upstream(send))
    }

    fn execute_dev_shell_with_fetcher(
        &self,
        cache: &mut BuildCache,
        upstream: impl super::execute::IntoFetcher,
    ) -> Result<DevShellInputs, BuildError> {
        if self.shell_inputs.is_none() {
            return Err(Invalid("expected a development shell plan".into()));
        }
        // Without_sandbox refuses a shell plan; never build its inputs on
        // the host.
        if !self.sandboxed {
            return Err(Invalid(
                "a development shell plan must build in the sandbox".into(),
            ));
        }
        let result = self.realize_with_fetcher(cache, upstream)?;
        Ok(DevShellInputs {
            objects: result.closure,
            cached: result.cached,
            fetched: result.fetched,
            built: result.built,
        })
    }
}

impl LocalFlake {
    /// Plan a development shell's inputs with [ClosurePlan::for_dev_shell],
    /// supplying this snapshot's sources as [Self::plan] does. Pass
    /// [PlanOptions] for evaluation-fetched trees, approved public Go modules,
    /// or demand-verified shallow Git trees. The caller must authenticate the
    /// snapshot and closure. No builder runs here.
    pub fn plan_dev_shell<R: Read>(
        &self,
        closure: &FlakeClosure,
        client: &Client,
        dirs: BuildDirs<'_>,
        options: PlanOptions<'_>,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<ClosurePlan, BuildError> {
        if let Some(trees) = options.shallow_git {
            trees.verify_selection(self, closure, false)?;
        }
        let fetched = options.plan_sources(self, closure)?;
        let mut sources = SourceNar::all(&self.plan_sources(closure)?);
        for (path, nar) in fetched {
            sources.entry(path).or_insert(nar);
        }
        ClosurePlan::for_goal(
            closure,
            Goal::DevShell,
            client,
            dirs.as_tuple(),
            LocalInputs {
                sources: Cow::Owned(sources),
                git: options.shallow_git,
                fixed_nars: &FixedOutputNars::default(),
                public_go_proxy: options.public_go_proxy,
                sandboxed: true,
                cores: options.cores,
                max_jobs: options.max_jobs,
                fixed_builders: options.fixed_builders,
                recorded: &[],
                signed_store: options.signed_store,
                shared_inputs: options.shared_inputs,
                present: options.present,
                earlier: options.earlier,
                restoring: None,
                refusal: options.refusal,
            },
            fetch,
        )
    }
}

/// Stage the inputs of a selected development shell without building anything.
///
/// Pass an authenticated [FlakeClosure] and an existing private directory for
/// verbatim store objects. The requested dependency outputs, sandbox shell and
/// their runtime closures must be available in the signed cache. Neither the
/// shell derivation's own output nor the build inputs of cached dependencies
/// are requested. All signed inputs share one verification pass and the
/// aggregate limits of [Client::resolve]. A missing input fails planning
/// without trying a local build. [ClosurePlan::for_dev_shell] builds what
/// the cache lacks.
///
/// As in [ClosureOptions::with_sources], `sources` maps original source
/// store paths to complete, uncompressed NARs. Only direct source edges may
/// use them. A failed identity check never falls back to the cache. Supply an
/// empty map to require all sources from the cache. The transport returns
/// [io::ErrorKind::NotFound] only for definite misses.
///
/// Staging does not check whether an executor supports the shell itself.
/// Dynamic input paths cannot be staged. Keep the returned verified objects
/// immutable through command execution.
pub fn dev_shell_inputs<R: Read>(
    closure: &FlakeClosure,
    client: &Client,
    store: &Path,
    sources: &BTreeMap<String, &[u8]>,
    fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<Vec<LocalObject>, BuildError> {
    let (cache, _) = stage(closure, client, store, &SourceNar::all(sources), fetch)?;
    Ok(cache.objects.into_values().collect())
}

/// The objects, and the store paths of those that no cache signed.
pub(super) fn stage<'a, R: Read, F: FnMut(&str) -> io::Result<R>>(
    closure: &FlakeClosure,
    client: &'a Client,
    store: &'a Path,
    sources: &BTreeMap<String, SourceNar<'_>>,
    fetch: F,
) -> Result<(Cache<'a, Transport<F>>, BTreeSet<String>), BuildError> {
    stage_with_transport(closure, client, store, sources, Transport::new(fetch))
}

pub(super) fn stage_with_transport<'a, T: CacheTransport>(
    closure: &FlakeClosure,
    client: &'a Client,
    store: &'a Path,
    sources: &BTreeMap<String, SourceNar<'_>>,
    transport: T,
) -> Result<(Cache<'a, T>, BTreeSet<String>), BuildError> {
    store_dir(store)?;
    let root = closure.drv_path.as_str();
    let graph = Derivations::new(closure)?;
    super::validate_source_derivations(closure, &graph.edges)?;
    super::validate_generated_texts(closure)?;
    let edges = &graph.edges[root];
    if let Some(input) = &edges.dynamic {
        return Err(Unsupported(format!(
            "development shell {root} requires dynamic outputs of {input}"
        )));
    }
    let shell = graph.shell(root)?;
    for path in sources.keys() {
        if !closure.sources.contains(path)
            || closure.derivations.contains_key(path)
            || closure.source_derivations.contains_key(path)
            || closure.generated_texts.contains_key(path)
        {
            return Err(Invalid(format!("undeclared local source {path}")));
        }
    }
    let super::SourceTexts {
        items: needed_texts,
        extra_sources,
    } = super::collect_source_texts(closure, &graph.edges, edges.srcs.iter().map(String::as_str))?;
    super::validate_imported_outputs(&closure.imported_outputs)?;

    let mut cache = Cache {
        expected: super::pins::Expected::new(closure, None),
        refused: BTreeMap::new(),
        refusal: None,
        client,
        store,
        signed_store: store,
        shared: None,
        present: false,
        transport,
        objects: BTreeMap::new(),
        verified: Default::default(),
        inputs: None,
    };
    // No speculative probes. The store bounds the whole union before
    // issuing requests and validates each narinfo before reading the next.
    let mut roots = BTreeMap::new();
    for (drv, outputs) in &edges.drvs {
        for output in outputs {
            let path = graph.output(drv, output)?;
            roots.insert(
                path.to_owned(),
                format!("development shell input {drv}:{output} ({path})"),
            );
        }
    }
    let mut local = BTreeSet::new();
    for src in &edges.srcs {
        let path = format!("{STORE}{src}");
        if !closure.sources.contains(&path) {
            return Err(Invalid(format!("undeclared shell source {path}")));
        }
        if closure.derivations.contains_key(&path) || closure.generated_texts.contains_key(&path) {
            continue;
        }
        if sources.contains_key(&path) {
            local.insert(path);
        } else {
            roots.insert(path.clone(), format!("source {path} of {root}"));
        }
    }
    for (owner, src_path) in extra_sources {
        if sources.contains_key(&src_path) {
            local.insert(src_path);
        } else {
            roots
                .entry(src_path.clone())
                .or_insert_with(|| format!("source {src_path} of {owner}"));
        }
    }
    let shell_object = format!("{STORE}{}", object_name(&shell)?);
    roots
        .entry(shell_object)
        .or_insert_with(|| format!("sandbox /bin/sh: {shell}"));
    let paths: Vec<_> = roots.keys().map(String::as_str).collect();
    cache.install_many(&paths).map_err(|error| {
        // Keep diagnostics for direct misses. Transport distinguishes a
        // missing key from a NotFound error while reading the response body.
        if let BuildError::Cache(jdix_store::Error::Fetch { key, source }) = &error
            && source.kind() == io::ErrorKind::NotFound
            && let Some(hash) = key.strip_suffix(".narinfo")
            && let Some((_, input)) = roots.iter().find(|(path, _)| base(path).starts_with(hash))
        {
            return Unsupported(format!("{input} is not in the binary cache"));
        }
        error
    })?;
    let mut local_sources = cache.install_sources(local, sources)?;
    cache.install_source_texts(&needed_texts, closure, &graph.edges, &mut local_sources)?;
    Ok((cache, local_sources))
}
