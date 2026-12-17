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
pub use {
    mise_pkg_relocate::Report,
    mise_pkg_store::{Client, Object, STORE_FORMAT_VERSION, gc},
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use {
    mise_pkg_relocate::{StoreObject, relocate},
    paths::{same_dir, validate_paths, verify_names},
    stage::{Stage, recover_stage},
    std::io::{self, Read},
    std::path::Path,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error(transparent)]
    Cache(#[from] mise_pkg_store::Error),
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
/// When supporting rollback, use separate store directories keyed by
/// [STORE_FORMAT_VERSION] (for example, `store-v2`). Older readers reject
/// objects with links to sibling dependencies. Published copies are independent.
/// The prefix must be stable and short enough for binary relocation.
/// Its filesystem must support exclusive rename (no replacement), directory
/// locks and user extended attributes. Names starting with `@` or
/// `.mise-pkg-install-` are reserved for staging. A one-byte prefix uses
/// the single `@` slot and can contend with other installs in that parent.
/// Retry with the same empty prefix to reclaim an interrupted staging tree.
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
    let closure = installed
        .into_iter()
        .map(|installed| StoreObject {
            store_path: installed.object.store_path,
            nar_hash: installed.object.nar_hash,
        })
        .collect::<Vec<_>>();
    let stage = Stage::create(prefix, marker)?;
    let report = relocate(store, &stage.tree, prefix, &closure)?;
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
        verify_names(&source, &stage.tree.join(local))?;
    }
    // Keep a descriptor open so a replacement cannot reuse the same inode.
    // Rename also refuses to replace a nonempty directory.
    if !same_dir(&reservation.metadata()?, &prefix.symlink_metadata()?) {
        return Err(invalid("reserved prefix changed during installation").into());
    }
    stage.publish(prefix)?;
    Ok(report)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}
