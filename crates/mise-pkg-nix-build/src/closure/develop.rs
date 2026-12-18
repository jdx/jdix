use super::{Cache, Derivations, STORE, Transport, base, object_name, private_dir};
use crate::{BuildError, LocalObject};
use BuildError::{Invalid, Unsupported};
use mise_pkg_nix_eval::verified::FlakeClosure;
use mise_pkg_store::Client;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::Path;

/// Stage the inputs of a selected development shell without building anything.
///
/// Pass an authenticated [FlakeClosure] and an existing private directory for
/// verbatim store objects. The requested dependency outputs, sandbox shell and
/// their runtime closures must be available in the signed cache. Neither the
/// shell derivation's own output nor the build inputs of cached dependencies
/// are requested. All signed inputs share one verification pass and the
/// aggregate limits of [Client::resolve]. A missing input fails planning
/// without trying a local build.
///
/// As in [super::ClosurePlan::with_sources], `sources` maps original source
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
    let cache = stage(closure, client, store, sources, fetch)?;
    Ok(cache.objects.into_values().collect())
}

pub(super) fn stage<'a, R: Read, F: FnMut(&str) -> io::Result<R>>(
    closure: &FlakeClosure,
    client: &'a Client,
    store: &'a Path,
    sources: &BTreeMap<String, &[u8]>,
    fetch: F,
) -> Result<Cache<'a, F>, BuildError> {
    private_dir(store)?;
    let root = closure.drv_path.as_str();
    let graph = Derivations::new(closure)?;
    let edges = &graph.edges[root];
    if let Some(input) = &edges.dynamic {
        return Err(Unsupported(format!(
            "development shell {root} requires dynamic outputs of {input}"
        )));
    }
    let shell = graph.shell(root)?;
    for path in sources.keys() {
        if !closure.sources.contains(path) {
            return Err(Invalid(format!("undeclared local source {path}")));
        }
    }

    let mut cache = Cache {
        imported_outputs: closure.imported_outputs.clone(),
        client,
        store,
        transport: Transport::new(fetch),
        objects: BTreeMap::new(),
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
        if sources.contains_key(&path) {
            local.insert(path);
        } else {
            roots.insert(path.clone(), format!("source {path} of {root}"));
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
        if let BuildError::Cache(mise_pkg_store::Error::Fetch { key, source }) = &error
            && source.kind() == io::ErrorKind::NotFound
            && let Some(hash) = key.strip_suffix(".narinfo")
            && let Some((_, input)) = roots.iter().find(|(path, _)| base(path).starts_with(hash))
        {
            return Unsupported(format!("{input} is not in the binary cache"));
        }
        error
    })?;
    cache.install_sources(local, sources)?;
    Ok(cache)
}
