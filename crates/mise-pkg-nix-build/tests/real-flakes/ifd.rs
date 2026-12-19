//! Import from derivation for `eval`, with `REAL_FLAKES_IFD=<dir>`: realize
//! the outputs evaluation reads from the cache.nixos.org mirror and local
//! builds, then replay the evaluation offline from the receipts. Linux only,
//! as `DerivationImports` builds in Bubblewrap.
use super::realize;
use mise_pkg_nix_build::{
    BuildError, DerivationImports, FetchedSources, Installable, LocalFlake, LockedFetches,
    Request, ResolvedInstallable,
};
use mise_pkg_store::Client;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// The store and build directories under `work`. Failing here is a setup
/// error: evaluation has not started.
pub(crate) fn prepare(work: &Path) -> io::Result<(PathBuf, PathBuf)> {
    Ok((
        realize::private_dir(&work.join("s"))?,
        realize::private_dir(&work.join("b"))?,
    ))
}

pub(crate) fn resolve<F, R>(
    root: &LocalFlake,
    inputs: &FetchedSources,
    system: &str,
    selected: Installable<'_>,
    fetches: &LockedFetches<'_, F>,
    (store, builds): (&Path, &Path),
    online: bool,
    report: &mut Value,
) -> Result<ResolvedInstallable, BuildError>
where
    F: FnMut(&Request<'_>) -> io::Result<R> + Send,
    R: Read,
{
    let mirror = std::env::var_os("REAL_FLAKES_MIRROR").expect("REAL_FLAKES_MIRROR");
    let mirror = RefCell::new(realize::Mirror {
        dir: mirror.into(),
        online,
        requests: 0,
        downloads: 0,
    });
    let client = Client::default();
    let directories = (store, builds);
    let start = Instant::now();
    let mut imports = DerivationImports::realize(
        &client,
        directories,
        |key| mirror.borrow_mut().cache(key),
        |url| mirror.borrow_mut().get("upstream", url, url),
    )
    .with_fetches(fetches);
    let resolved =
        root.resolve_with_derivation_imports(inputs, system, selected, &mut imports);
    let receipts = imports.into_receipts();
    *report = json!({
        "realize_ms": start.elapsed().as_millis(),
        "outputs": receipts.iter().map(|r| json!({
            "drv": r.drv_path(),
            "output": r.output(),
            "store_path": r.store_path(),
            "built": r.built().iter().map(|b| &b.drv).collect::<BTreeSet<_>>(),
            "fetched": r.fetched().len(),
        })).collect::<Vec<_>>(),
    });
    let resolved = resolved?;
    if receipts.is_empty() {
        return Ok(resolved);
    }
    // Offline: no cache request, download or builder, only the receipts.
    let start = Instant::now();
    let mut replay =
        DerivationImports::replay(&client, directories, &receipts).with_fetches(fetches);
    report["replay"] =
        match root.resolve_with_derivation_imports(inputs, system, selected, &mut replay) {
            Ok(again) if again.closure.to_json() == resolved.closure.to_json() => json!("ok"),
            Ok(again) => json!(format!("replay selected {}", again.closure.drv_path)),
            Err(err) => json!(err.to_string()),
        };
    report["replay_ms"] = json!(start.elapsed().as_millis());
    Ok(resolved)
}
