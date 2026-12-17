//! Select an authenticated Nix output for a lock on any platform.
//! Installation through the private store is available on Linux and macOS.
//!
//! The caller supplies an independently trusted manifest key, checks snapshot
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

pub use mise_pkg_index::{InstallRecord, Manifest, Shard};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use {
    super::{Client, InstallError, Report, invalid},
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

/// Try opaque concrete versions in provider order. For a lock, supply just
/// its version. Installation failures never cause another selection.
pub fn select<'a, 'v>(
    shard: &'a Shard,
    tool: &str,
    system: &str,
    attr: &str,
    versions: impl IntoIterator<Item = &'v str>,
    output: &str,
) -> Result<Output<'a>, SelectError> {
    let record = shard
        .select_install(attr, versions, output)?
        .ok_or(SelectError::NoMatch)?;
    if record.resolution.tool != tool || record.resolution.system != system {
        return Err(SelectError::WrongTarget);
    }
    Ok(Output(record))
}

impl Output<'_> {
    /// The signed identity and prefix budget, available before reserving a prefix.
    pub fn record(&self) -> &InstallRecord {
        self.0
    }

    /// Install this exact output under the same path and cache requirements
    /// as [super::install]. The first reported object is the selected output.
    /// Even offline installs must provide the original raw narinfo files.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn install<R: Read>(
        &self,
        client: &Client,
        store: &Path,
        prefix: &Path,
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Report, InstallError> {
        if prefix.as_os_str().len() > self.0.max_prefix_bytes {
            return Err(invalid("prefix exceeds the signed catalog limit").into());
        }
        let root = &self.0.resolution.store_path;
        let root_key = crate::narinfo_path(root).ok_or_else(|| invalid("invalid catalog root"))?;
        super::install(
            client,
            root,
            store,
            prefix,
            |key| -> io::Result<Box<dyn Read + '_>> {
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
            },
        )
    }
}
