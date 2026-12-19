//! Select an authenticated Nix output for a lock on any platform.
//! Installation through the private store is available on Linux and macOS.
//!
//! The caller supplies an independently trusted snapshot key, checks snapshot
//! freshness and rollback, and chooses the target system and version order.
//!
//! ```no_run
//! use mise_pkg::nix::catalog;
//! # fn example(shard: &catalog::Shard, store: &std::path::Path, prefix: &std::path::Path,
//! # cache: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
//! let output = catalog::select(shard, "jq", "x86_64-linux", "jq", ["1.8.2"], "bin")?;
//! let record = output.record();
//! let key = mise_pkg::narinfo_path(&record.resolution.store_path).unwrap();
//! # #[cfg(any(target_os = "linux", target_os = "macos"))]
//! # {
//! let report = output.install(&mise_pkg::nix::Client::default(), store, prefix, |key| {
//!     std::fs::File::open(cache.join(key))
//! })?;
//! let root = &report.objects[0].path;
//! # }
//! # Ok(())
//! # }
//! ```

pub use mise_pkg_index::{Bucket, Index, InstallRecord, Shard, feed};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use {
    super::{Client, InstallError, Object, Report, invalid},
    std::io::{self, Read},
    std::path::Path,
};

#[cfg(test)]
mod tests;

#[derive(Debug, thiserror::Error)]
pub enum SelectError {
    #[error(transparent)]
    Index(#[from] mise_pkg_index::Error),
    #[error("no matching version and output in catalog shard")]
    NoMatch,
    #[error("catalog shard does not match the requested tool and system")]
    WrongTarget,
}

/// A root selected from a verified shard. A standalone record cannot authorize
/// installation through this API.
#[derive(Debug)]
pub struct Output<'a>(&'a InstallRecord);

/// Try opaque concrete versions in provider order. For a full installer lock,
/// use [select_locked]. Installation failures never cause another selection.
pub fn select<'a, 'v>(
    shard: &'a Shard,
    tool: &str,
    system: &str,
    attr: &str,
    versions: impl IntoIterator<Item = &'v str>,
    output: &str,
) -> Result<Output<'a>, SelectError> {
    let record = shard
        .select_install(attr, versions, output)
        .ok_or(SelectError::NoMatch)?;
    if record.resolution.tool != tool || record.resolution.system != system {
        return Err(SelectError::WrongTarget);
    }
    Ok(Output(record))
}

/// Resolve one concrete request against an exact record saved from [Output::record].
/// The caller supplies a currently authorized shard and the expected request
/// independently of the lock. The returned output borrows only the shard.
///
/// Publishers must retain supported historical rows in fresh catalogs. If a
/// row disappears or changes, this returns [SelectError::NoMatch] instead of
/// trying a different version or falling back to an expired snapshot.
///
/// After a wait, reopen the accepted shard at the time of use. Perform any
/// required online refresh separately and propagate refresh failures.
///
/// ```no_run
/// # #[cfg(unix)]
/// # fn use_lock(client: &mise_pkg::nix::catalog::feed::Client,
/// #     pin: &mise_pkg::nix::catalog::InstallRecord,
/// #     clock: impl FnMut() -> std::io::Result<u64>,
/// #     install: impl FnOnce(mise_pkg::nix::catalog::Output<'_>) -> Result<(), Box<dyn std::error::Error>>,
/// # ) -> Result<(), Box<dyn std::error::Error>> {
/// use mise_pkg::nix::catalog::select_locked;
/// client.with_cached("jq", "x86_64-linux", clock, |shard| {
///     let output = select_locked(shard, "jq", "x86_64-linux", "jq", "1.8.2", "bin", pin)?;
///     install(output)
/// })?
/// # }
/// ```
pub fn select_locked<'a>(
    shard: &'a Shard,
    tool: &str,
    system: &str,
    attr: &str,
    version: &str,
    output: &str,
    locked: &InstallRecord,
) -> Result<Output<'a>, SelectError> {
    let selected = select(shard, tool, system, attr, [version], output)?;
    if selected.record() != locked {
        return Err(SelectError::NoMatch);
    }
    Ok(selected)
}

impl Output<'_> {
    /// The signed identity and prefix budget, available before reserving a prefix.
    pub fn record(&self) -> &InstallRecord {
        self.0
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Output<'_> {
    /// Verify the upstream closure from local raw narinfos, selected root first.
    /// The reader receives relative `.narinfo` keys only. The exact root bytes
    /// must match the catalog pin. [Client::resolve] bounds reads and verifies
    /// the signed store path, NAR hash, NAR size and references of every object.
    ///
    /// This does not request archives or inspect a store. Reconcile the results
    /// with a complete inventory before using [super::gc::plan].
    pub fn resolve<R: Read>(
        &self,
        client: &Client,
        read_narinfo: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Vec<Object>, InstallError> {
        Ok(client.resolve(
            &self.0.resolution.store_path,
            self.pinned_fetch(read_narinfo)?,
        )?)
    }

    /// Check a prefix against the signed limit without installing. Callers
    /// that install several outputs can check every prefix before writing.
    pub fn check_prefix(&self, prefix: &Path) -> Result<(), InstallError> {
        if prefix.as_os_str().len() > self.0.max_prefix_bytes {
            return Err(invalid("prefix exceeds the signed catalog limit").into());
        }
        Ok(())
    }

    /// Install this exact output under the same path and cache requirements
    /// as [super::install]. The first reported object is the selected output.
    /// Even offline installs must provide the original raw narinfo files.
    pub fn install<R: Read>(
        &self,
        client: &Client,
        store: &Path,
        prefix: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Report, InstallError> {
        self.check_prefix(prefix)?;
        super::install(
            client,
            &self.0.resolution.store_path,
            store,
            prefix,
            self.pinned_fetch(fetch)?,
        )
    }

    fn pinned_fetch<'r, R: Read + 'r>(
        &self,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> io::Result<impl FnMut(&str) -> io::Result<Box<dyn Read + 'r>>> {
        let root_key = crate::narinfo_path(&self.0.resolution.store_path)
            .ok_or_else(|| invalid("invalid catalog root"))?;
        Ok(move |key: &str| -> io::Result<Box<dyn Read + 'r>> {
            let reader = fetch(key)?;
            if key != root_key {
                return Ok(Box::new(reader));
            }
            // Match the store client's 64 KiB metadata limit. Replay only
            // these exact bytes, never a second fetch or a second reader.
            const LIMIT: u64 = 64 * 1024;
            let mut bytes = Vec::new();
            reader.take(LIMIT + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > LIMIT || !self.0.matches_narinfo(&bytes) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "root narinfo does not match the signed catalog",
                ));
            }
            Ok(Box::new(io::Cursor::new(bytes)))
        })
    }
}
