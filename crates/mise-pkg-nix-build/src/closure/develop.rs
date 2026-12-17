use super::{Cache, Derivations, STORE, Transport, private_dir};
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
        client,
        store,
        transport: Transport::new(fetch),
        objects: BTreeMap::new(),
    };
    let mut roots = Vec::new();
    for (drv, outputs) in &edges.drvs {
        for output in outputs {
            let path = graph.output(drv, output)?;
            if !cache.probe(path)? {
                return Err(Unsupported(format!(
                    "development shell input {drv}:{output} ({path}) is not in the binary cache"
                )));
            }
            roots.push(path.to_owned());
        }
    }
    let mut local = BTreeSet::new();
    for src in &edges.srcs {
        let path = format!("{STORE}{src}");
        if !closure.sources.contains(&path) {
            return Err(Invalid(format!("undeclared shell source {path}")));
        }
        if cache.source_from_cache(&path, root, sources)? {
            roots.push(path);
        } else {
            local.insert(path);
        }
    }
    cache.finish_inputs(&shell, local, sources, roots)?;
    Ok(cache.objects.into_values().collect())
}
