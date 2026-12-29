//! Select signed Nix catalog outputs on any platform. Linux and macOS
//! also support installation without invoking Nix or running the package.

pub mod catalog;
#[cfg(all(feature = "nix-eval", any(target_os = "linux", target_os = "macos")))]
pub mod nixpkgs;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod paths;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod stage;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use {
    jdix_relocate::{CopiedNames, StoreObject, relocate},
    paths::{same_dir, validate_paths, verify_names},
    stage::{Stage, recover_stage},
    std::io::{self, Read},
    std::path::Path,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use {
    jdix_relocate::{Report, has_safe_prefix_chars},
    jdix_store::{CacheSource, CachedObject, Client, Installed, Object, gc, system},
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error(transparent)]
    Cache(#[from] jdix_store::Error),
    #[error("cannot publish a private Nix closure: {0}")]
    Local(#[from] io::Error),
}

/// Verify and extract the closure into a reusable store, then publish a
/// relocated copy in one rename. The caller must authenticate the choice of
/// `root`, supply a trusted cache reader and hold exclusive access to the
/// installation paths. A cache key is relative to the caller's trusted origin.
/// If fetching over HTTP, restrict redirects to that origin and set timeouts.
/// The first object in the returned report is the requested output.
///
/// Reserve `prefix` as an empty 0700 directory in a private, writable parent.
/// Use disjoint, canonical absolute paths under trusted parents. The store
/// must be a dedicated private directory or absent with an existing parent.
/// The prefix must be stable and short enough for binary relocation.
/// Its filesystem must support exclusive rename (no replacement), directory
/// locks and user extended attributes. Names starting with `@` or
/// `.mise-pkg-install-` are reserved for staging. A one-byte prefix uses
/// the single `@` slot and can contend with other installs in that parent.
/// Retry with the same empty prefix to reclaim an interrupted staging tree.
///
/// On Linux, a store whose registry has [gc::Registry::enable_links] gets
/// prefixes that hard-link unchanged read-only files where reflinks are
/// unavailable. The closure is leased and recorded first, so collection
/// keeps those objects while any prefix links them. Linking only saves
/// space: if the lease or records cannot be written, or an object's signed
/// identity disagrees with the one the store already holds, those files are
/// copied instead. The lease, when it can be taken, also holds off
/// [gc::Registry::repair] until publication. If it cannot, serialize repair
/// with installs yourself, for example by holding a lease of your own
/// through this call as [gc::Registry::install] does. Remove such a prefix
/// whole, never make its files writable, and repair a damaged object with
/// [gc::Registry::repair] before reinstalling it.
///
/// A successful call replaces the empty directory with the entire closure.
/// On error the reserved prefix stays empty and verified upstream objects
/// remain reusable. Publication is atomic for readers, not crash-durable.
/// Keep the returned report local. Its paths and digests describe the copy.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn install<R: Read>(
    client: &Client,
    root: &str,
    store: &Path,
    prefix: &Path,
    fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<Report, InstallError> {
    let reservation = validate_paths(store, prefix)?;
    let marker = recover_stage(&reservation, prefix, store)?;
    let installed = client.install(root, store, fetch)?;
    let objects = installed
        .into_iter()
        .map(|installed| installed.object)
        .collect::<Vec<_>>();
    let closure = objects
        .iter()
        .map(|object| StoreObject {
            store_path: object.store_path.clone(),
            nar_hash: object.nar_hash.clone(),
        })
        .collect::<Vec<_>>();
    let stage = Stage::create(prefix, marker)?;
    // Links only save space. Without the registry's records, such as in a
    // read-only registry, every file is copied instead. The lease is kept
    // through publication either way: repair waits for any live lease, so
    // it cannot move a source this copy or the final check still reads.
    #[cfg(target_os = "linux")]
    let registry = linking_registry(store).ok().flatten();
    #[cfg(target_os = "linux")]
    let lease = registry
        .as_ref()
        .and_then(|registry| registry.lease(&objects[0]).ok());
    #[cfg(target_os = "linux")]
    let linkable = match (&registry, &lease) {
        (Some(registry), Some(_)) => linkable(registry, &objects).unwrap_or_default(),
        _ => Vec::new(),
    };
    #[cfg(target_os = "linux")]
    let report = if linkable.is_empty() {
        relocate(store, &stage.tree, prefix, &closure)?
    } else {
        jdix_relocate::relocate_linked(store, &stage.tree, prefix, &closure, &linkable)?
    };
    #[cfg(not(target_os = "linux"))]
    let report = relocate(store, &stage.tree, prefix, &closure)?;
    verify_and_publish(store, prefix, &reservation, stage, &report)?;
    Ok(report)
}

/// Verify and install the closure of `root` verbatim into the user's
/// [system] store, `/nix/store` itself, where it is used in place: nothing
/// is relocated, rewritten or signed again, so there is no prefix and no
/// publication step. Returns the requested output first, then its
/// dependencies, each at its original store path.
///
/// Call this only when the user opted in to the system store, which
/// a [system::plan] sets up. It fails before fetching anything unless
/// [system::SystemStore::open] accepts `/nix/store`, so it never writes into
/// a store that Nix manages. The caller authenticates `root` and the cache
/// as for [install]. Objects already in the store are verified again
/// against their signed NAR hashes.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn install_in_system_store<R: Read>(
    client: &Client,
    root: &str,
    fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<Vec<Installed>, InstallError> {
    let store = system::SystemStore::open().map_err(io::Error::from)?;
    Ok(client.install_verbatim(root, &store.path(), fetch)?)
}

// With the closure leased until the published prefix links it, record the
// objects whose signed identity agrees with the store's. Records come
// first, so a crash never leaves an unrecorded link. Returns the store
// paths that may be linked.
#[cfg(target_os = "linux")]
fn linkable<'a>(registry: &gc::Registry, objects: &'a [Object]) -> io::Result<Vec<&'a str>> {
    let recorded = registry.record_links(&objects.iter().collect::<Vec<_>>())?;
    Ok(objects
        .iter()
        .zip(recorded)
        .filter_map(|(object, recorded)| recorded.then_some(object.store_path.as_str()))
        .collect())
}

// The registry of a store that opted in to hard-linked prefixes.
#[cfg(target_os = "linux")]
fn linking_registry(store: &Path) -> io::Result<Option<gc::Registry>> {
    let registry = match gc::Registry::open(store) {
        Ok(registry) => registry,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(registry.links_enabled()?.then_some(registry))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn verify_and_publish(
    store: &Path,
    prefix: &Path,
    reservation: &std::fs::File,
    stage: Stage,
    report: &Report,
) -> io::Result<()> {
    let closure: Vec<_> = report.objects.iter().map(|o| o.source.clone()).collect();
    let copied = CopiedNames::new(prefix, &closure)?;
    for object in &report.objects {
        let upstream = Path::new(&object.source.store_path);
        let source = store.join(
            upstream
                .file_name()
                .ok_or_else(|| invalid("missing store name"))?,
        );
        let local = object
            .path
            .file_name()
            .ok_or_else(|| invalid("missing relocated name"))?;
        let staged = stage.tree.join(local);
        verify_names(&source, &staged, &copied, &object.source.store_path)?;
    }
    // Keep a descriptor open so a replacement cannot reuse the same inode.
    // Rename also refuses to replace a nonempty directory.
    if !same_dir(&reservation.metadata()?, &prefix.symlink_metadata()?) {
        return Err(invalid("reserved prefix changed during installation"));
    }
    stage.publish(prefix)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}
