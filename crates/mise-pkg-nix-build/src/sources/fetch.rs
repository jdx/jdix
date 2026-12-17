use crate::BuildError;
use mise_pkg_nix_eval::locked_inputs::{self, FetchPin, Forge, Location};
use mise_pkg_store::source::{TarballLimits, nar_from_tarball};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Read};

// The aggregate limits of FlakeSources::verify, which charges every label.
const MAX_NAR_BYTES: usize = 64 << 20;
const MAX_ENTRIES: usize = 100_000;

/// Uncompressed NARs for every non-root node of a pinned v7 flake lock,
/// downloaded through a caller-supplied transport and checked against each
/// node's `narHash`.
pub struct FetchedSources {
    nars: Vec<Vec<u8>>,
    labels: BTreeMap<String, usize>,
}

impl FetchedSources {
    /// Download and unpack each locked input once, then serialize it as a NAR
    /// and compare it with the lock's `narHash` before returning anything.
    /// Labels whose pins are identical share one download. Supply a trusted
    /// SHA-256 of the exact lock text.
    ///
    /// `fetch` receives an HTTPS URL. Set timeouts, send no credentials and
    /// restrict redirects to trusted origins. Only `github` and `gitlab` nodes
    /// (on any host) and `tarball` nodes are supported. Other input types fail
    /// with [BuildError::Unsupported] before any request is made. The first
    /// transport, unpacking or hash failure stops the whole set.
    ///
    /// Each transfer is bounded by the remaining NAR budget plus a quarter and
    /// 1 MiB for archive overhead. Across all labels the
    /// limits are those of [super::FlakeSources::verify]: 64 MiB of NAR bytes
    /// and 100,000 entries. `FlakeSources::verify` separately limits indexed
    /// paths. Gzip, xz and uncompressed tar archives are accepted.
    pub fn fetch<R: Read>(
        lock: &str,
        lock_sha256: [u8; 32],
        mut fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        if lock.len() > 256 * 1024 {
            return Err(BuildError::Invalid("flake lock exceeds 256 KiB".into()));
        }
        if Sha256::digest(lock)[..] != lock_sha256 {
            return Err(BuildError::Invalid("flake lock digest mismatch".into()));
        }
        let pins = locked_inputs::fetch_pins(lock).map_err(|err| match err {
            locked_inputs::Error::AtNode { ref error, .. }
                if matches!(**error, locked_inputs::Error::UnsupportedType(_)) =>
            {
                BuildError::Unsupported(format!("flake lock: {err}"))
            }
            locked_inputs::Error::UnsupportedSource(_) => {
                BuildError::Unsupported(format!("flake lock: {err}"))
            }
            _ => BuildError::Invalid(format!("flake lock: {err}")),
        })?;
        // Group labels by the exact download and expected hash.
        let mut unique: BTreeMap<(String, &str), Vec<&str>> = BTreeMap::new();
        for (label, pin) in &pins {
            unique
                .entry((url(label, pin)?, &pin.nar_hash))
                .or_default()
                .push(label);
        }
        let mut nar_bytes = MAX_NAR_BYTES;
        let mut entries = MAX_ENTRIES;
        let mut nars = Vec::with_capacity(unique.len());
        let mut labels = BTreeMap::new();
        for ((url, nar_hash), shared) in unique {
            let copies = shared.len();
            let limits = TarballLimits {
                nar_bytes: nar_bytes / copies,
                entries: entries / copies,
            };
            // One transfer serves every label sharing the pin. A compressed
            // archive can exceed its NAR through headers, padding and
            // incompressible content, so allow a quarter more plus 1 MiB.
            let max_transfer = nar_bytes + nar_bytes / 4 + (1 << 20);
            let mut archive = Vec::new();
            fetch(&url)
                .and_then(|r| r.take(max_transfer as u64 + 1).read_to_end(&mut archive))
                .map_err(|source| BuildError::Fetch {
                    url: url.clone(),
                    source,
                })?;
            if archive.len() > max_transfer {
                return Err(BuildError::Invalid(format!(
                    "source node {:?}: download exceeds the remaining budget",
                    shared[0]
                )));
            }
            let unpacked = nar_from_tarball(&archive, nar_hash, limits).map_err(|err| {
                let message = format!("source node {:?}: {err}", shared[0]);
                match err.kind() {
                    io::ErrorKind::Unsupported => BuildError::Unsupported(message),
                    _ => BuildError::Invalid(message),
                }
            })?;
            nar_bytes -= unpacked.nar.len() * copies;
            entries -= unpacked.entries * copies;
            for label in shared {
                labels.insert(label.to_owned(), nars.len());
            }
            nars.push(unpacked.nar);
        }
        Ok(Self { nars, labels })
    }

    /// One borrowed NAR per non-root node label, as expected by
    /// [super::FlakeSources::verify]. Shared pins borrow the same bytes.
    pub fn archives(&self) -> BTreeMap<String, &[u8]> {
        self.labels
            .iter()
            .map(|(label, index)| (label.clone(), self.nars[*index].as_slice()))
            .collect()
    }

    /// The verified NAR of one node label.
    pub fn nar(&self, label: &str) -> Option<&[u8]> {
        self.labels
            .get(label)
            .map(|index| self.nars[*index].as_slice())
    }

    /// Number of distinct downloads.
    pub fn downloads(&self) -> usize {
        self.nars.len()
    }
}

/// The archive URL Nix's fetchers use for a pin.
fn url(label: &str, pin: &FetchPin) -> Result<String, BuildError> {
    Ok(match &pin.location {
        Location::Forge {
            forge: Forge::Github,
            host: None,
            owner,
            repo,
            rev,
        } => format!("https://github.com/{owner}/{repo}/archive/{rev}.tar.gz"),
        // GitHub Enterprise serves archives through its REST API.
        Location::Forge {
            forge: Forge::Github,
            host: Some(host),
            owner,
            repo,
            rev,
        } => format!("https://{host}/api/v3/repos/{owner}/{repo}/tarball/{rev}"),
        Location::Forge {
            forge: Forge::Gitlab,
            host,
            owner,
            repo,
            rev,
        } => format!(
            "https://{}/api/v4/projects/{owner}%2F{repo}/repository/archive.tar.gz?sha={rev}",
            host.as_deref().unwrap_or("gitlab.com")
        ),
        Location::Tarball { url } => url.clone(),
        // Forge and Location are non-exhaustive.
        _ => {
            return Err(BuildError::Unsupported(format!(
                "source node {label:?}: unsupported location"
            )));
        }
    })
}

#[cfg(test)]
mod tests;
