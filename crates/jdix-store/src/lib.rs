//! Verify a Nix binary cache closure rooted at an exact, independently pinned store path.
//!
//! The caller provides a reader for each relative cache key. For HTTPS, keep requests
//! (including redirects) on a trusted origin and set timeouts. Signatures authenticate
//! the store path, NAR digest and size, and references. Callers must independently
//! pin the package-to-path mapping. A transport may change compression or mirrors
//! without changing any of the signed fields.
//!
//! This client accepts zstd, xz and uncompressed archives with SHA-256 hashes. The
//! Linux and macOS installer stages unmodified files under the private store and
//! leaves all embedded Nix paths intact.
//!
//! ```no_run
//! use jdix_store::Client;
//! use std::{fs::File, path::Path};
//! # fn example(root: &str, cache: &Path, private_store: &Path) -> Result<(), jdix_store::Error> {
//! let client = Client::default();
//! let fetch = |key: &str| File::open(cache.join(key));
//! let objects = client.resolve(root, fetch)?;
//! assert_eq!(objects[0].store_path, root);
//! // install also resolves the closure, so the preceding inspection is optional.
//! # #[cfg(any(target_os = "linux", target_os = "macos"))]
//! let installed = client.install(root, private_store, fetch)?;
//! # Ok(())
//! # }
//! ```

pub mod derivation;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod dirs;
pub mod gc;
pub mod identity;
mod metadata;
mod nar;
pub mod source;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod store;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod system;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use store::{
    Installed, InstalledSource, MAX_TEXT, VerifiedGroup, VerifiedObjects,
    forget_verbatim_fingerprints, install_fixed_nar, install_source, install_text, state_directory,
};

use ed25519_dalek::VerifyingKey;
use std::collections::{HashSet, VecDeque};
use std::io::{self, Read};

// Restrict both binary substitutions and source downloads to 64 MiB windows.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const ZSTD_WINDOW_LOG: u32 = 26;

// Per-block decoder memory, including the 64 MiB dictionary of `xz -9`.
const XZ_MEMORY_KIB: u32 = 96 << 10;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid binary cache key")]
    InvalidKey,
    #[error("invalid store path")]
    InvalidPath,
    #[error("cache request {key} failed: {source}")]
    Fetch { key: String, source: io::Error },
    #[error("{path}: {reason}")]
    Metadata { path: String, reason: &'static str },
    #[error("binary cache closure exceeds limits")]
    Limit,
    #[error("private store {path}: {source}")]
    Store { path: String, source: io::Error },
}

/// Upstream identity and transfer information. Only the path, NAR hash, NAR
/// size and references are signed. Hashes use Nix base32 with a sha256: prefix.
/// Installation authenticates the decoded NAR and, as Nix does, accepts a
/// transfer that no longer matches the unsigned file hash and size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub store_path: String,
    pub nar_hash: String,
    pub nar_size: u64,
    /// Full store paths in fingerprint order, including self references.
    pub references: Vec<String>,
    pub url: String,
    pub compression: Compression,
    pub file_hash: String,
    pub file_size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    Zstd,
    Xz,
    None,
}

/// One or more named Ed25519 trust anchors. Defaults to cache.nixos.org-1.
/// A narinfo is accepted when any one of the keys signed it.
pub struct Client {
    keys: Vec<(String, VerifyingKey)>,
}

/// One binary cache transport paired with its independently trusted signing key.
/// The transport receives relative keys for this cache's origin.
pub struct CacheSource<'a, R> {
    client: &'a Client,
    fetch: &'a mut dyn FnMut(&str) -> io::Result<R>,
}

impl<'a, R> CacheSource<'a, R> {
    pub fn new(client: &'a Client, fetch: &'a mut dyn FnMut(&str) -> io::Result<R>) -> Self {
        Self { client, fetch }
    }
}

/// A verified narinfo and the index of its source in the caller's cache list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedObject {
    pub object: Object,
    pub cache_index: usize,
}

impl Default for Client {
    fn default() -> Self {
        Self::new("cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=")
            .expect("built-in cache signing key")
    }
}

impl Client {
    /// Verify every reachable narinfo once, returning the root first in breadth-first
    /// order. The graph may contain cycles. Limits are 4096 paths, 64 KiB per
    /// narinfo and 16 MiB of metadata. A compressed transfer may be up to
    /// 1 GiB and decode to a signed NAR of up to 4 GiB; an uncompressed NAR
    /// may be up to 1 GiB. Signed NAR sizes are limited to 16 GiB per
    /// closure. The unsigned FileSize total is only an estimate checked
    /// against the same 16 GiB here: installation counts the bytes actually
    /// transferred. Installation streams to temporary files in the store.
    /// Allow space for both the NAR and its extracted tree.
    pub fn resolve<R: Read>(
        &self,
        root: &str,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Vec<Object>, Error> {
        self.resolve_roots(&[root], fetch)
    }

    fn resolve_roots<R: Read>(
        &self,
        roots: &[&str],
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Vec<Object>, Error> {
        Ok(require_root(
            roots.first().copied().unwrap_or_default(),
            resolve_caches(roots, &mut [CacheSource::new(self, &mut fetch)])?,
        )?
        .into_iter()
        .map(|record| record.object)
        .collect())
    }

    /// Resolve the closure using the supplied caches in order for each path.
    /// A transport may return [io::ErrorKind::NotFound] for a definite miss.
    /// Only that error when opening narinfo permits trying another cache.
    /// Each cache's own key authenticates its narinfo. The closure limits
    /// described in [Self::resolve] are shared across the caches.
    pub fn resolve_from_caches<R: Read>(
        root: &str,
        caches: &mut [CacheSource<'_, R>],
    ) -> Result<Vec<CachedObject>, Error> {
        require_root(root, resolve_caches(&[root], caches)?)
    }
}

const MAX_INFO: u64 = 64 * 1024;

fn resolve_caches<R: Read>(
    roots: &[&str],
    caches: &mut [CacheSource<'_, R>],
) -> Result<Option<Vec<CachedObject>>, Error> {
    const MAX_PATHS: usize = 4096;
    let mut pending = VecDeque::new();
    let mut seen = HashSet::new();
    for &root in roots {
        metadata::path_hash(root).ok_or(Error::InvalidPath)?;
        if seen.insert(root.to_owned()) {
            if seen.len() > MAX_PATHS {
                return Err(Error::Limit);
            }
            pending.push_back(root.to_owned());
        }
    }
    let mut objects = Vec::new();
    let mut metadata_size = 0;
    let mut file_size = 0;
    let mut nar_size = 0;
    while let Some(path) = pending.pop_front() {
        let hash = metadata::path_hash(&path).ok_or(Error::InvalidPath)?;
        let key = format!("{hash}.narinfo");
        let Some((cache, response)) =
            open_narinfo(&key, caches).map_err(|source| Error::Fetch {
                key: key.clone(),
                source,
            })?
        else {
            return if roots == [path.as_str()] {
                Ok(None)
            } else {
                Err(missing_narinfo(key))
            };
        };
        let mut text = String::new();
        response
            .take(MAX_INFO + 1)
            .read_to_string(&mut text)
            .map_err(|source| Error::Fetch { key, source })?;
        metadata_size += text.len();
        if text.len() as u64 > MAX_INFO || metadata_size > 16 << 20 {
            return Err(Error::Limit);
        }
        let object = caches[cache]
            .client
            .parse(&path, &text)
            .map_err(|reason| Error::Metadata { path, reason })?;
        file_size += object.file_size;
        nar_size += object.nar_size;
        let limit = metadata::MAX_CLOSURE_SIZE;
        if file_size > limit || nar_size > limit {
            return Err(Error::Limit);
        }
        for reference in &object.references {
            if seen.insert(reference.clone()) {
                if seen.len() > MAX_PATHS {
                    return Err(Error::Limit);
                }
                pending.push_back(reference.clone());
            }
        }
        objects.push(CachedObject {
            object,
            cache_index: cache,
        });
    }
    Ok(Some(objects))
}

fn open_narinfo<R>(key: &str, caches: &mut [CacheSource<'_, R>]) -> io::Result<Option<(usize, R)>> {
    for (index, cache) in caches.iter_mut().enumerate() {
        match (cache.fetch)(key) {
            Ok(response) => return Ok(Some((index, response))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

fn missing_narinfo(key: String) -> Error {
    Error::Fetch {
        key,
        source: io::ErrorKind::NotFound.into(),
    }
}

fn require_root<T>(root: &str, result: Option<T>) -> Result<T, Error> {
    if let Some(result) = result {
        return Ok(result);
    }
    let hash = metadata::path_hash(root).ok_or(Error::InvalidPath)?;
    Err(missing_narinfo(format!("{hash}.narinfo")))
}
