use crate::{BuildError, Installable, ResolvedInstallable};
use mise_pkg_nix_eval::locked_inputs::{self, FetchPin, Forge, Location};
use mise_pkg_nix_eval::verified::{self, FlakeClosure, LocalGitRevision};
use mise_pkg_store::source::{LargeSource, TarballLimits, nar_from_tarball};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Read};

// Room for a nixpkgs-sized input next to ordinary ones. Each archive is
// further limited by LargeSource: 256 MiB and 100,000 entries.
const MAX_NAR_BYTES: usize = 1 << 30;
const MAX_ENTRIES: usize = 400_000;

mod cache;
pub use cache::SourceCache;

/// Uncompressed NARs for every non-root node of a pinned v7 flake lock,
/// downloaded through a caller-supplied transport and checked against each
/// node's `narHash`.
pub struct FetchedSources {
    lock: String,
    downloads: usize,
    // Each distinct input with the narHash it matched.
    nars: Vec<(Vec<u8>, String)>,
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
    /// Each archive is limited to 256 MiB of NAR bytes and 100,000 entries,
    /// which fits nixpkgs, and each transfer to its NAR limit plus a quarter
    /// and 1 MiB for archive overhead. Across all labels the limits are
    /// 1 GiB of NAR bytes and 400,000 entries. [super::FlakeSources::verify]
    /// accepts only 64 MiB in total. Gzip, xz and uncompressed tar archives
    /// are accepted.
    pub fn fetch<R: Read>(
        lock: &str,
        lock_sha256: [u8; 32],
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        Self::fetch_cached(lock, lock_sha256, &cache::Disabled, fetch)
    }

    /// Like [Self::fetch], first looking for each input by its locked NAR
    /// hash. Verify cache hits under the same aggregate budgets. Only a
    /// missing entry permits a download. Return an error from `fetch` to
    /// enforce offline operation. A verified download can be cached even
    /// when a later input fails.
    pub fn fetch_cached<R: Read>(
        lock: &str,
        lock_sha256: [u8; 32],
        cache: &dyn SourceCache,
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
        let mut downloads = 0;
        let mut nars = Vec::with_capacity(unique.len());
        let mut labels = BTreeMap::new();
        for ((url, nar_hash), shared) in unique {
            let copies = shared.len();
            let limits = TarballLimits {
                nar_bytes: (nar_bytes / copies).min(LargeSource::MAX_NAR),
                entries: entries / copies,
            };
            let (nar, count) = if let Some(reader) = cache.open(nar_hash)? {
                cache::verify(reader, nar_hash, limits, shared[0])?
            } else {
                let input = download(&mut fetch, &url, nar_hash, limits, shared[0])?;
                cache.store(nar_hash, &input.0)?;
                downloads += 1;
                input
            };
            nar_bytes -= nar.len() * copies;
            entries -= count * copies;
            for label in shared {
                labels.insert(label.to_owned(), nars.len());
            }
            nars.push((nar, nar_hash.to_owned()));
        }
        Ok(Self {
            lock: lock.to_owned(),
            downloads,
            nars,
            labels,
        })
    }

    /// The lock these sources were fetched for, as authenticated by [Self::fetch].
    pub fn lock(&self) -> &str {
        &self.lock
    }

    /// Evaluate `packages.<system>.<package>` of the root flake, or
    /// `legacyPackages.<system>.<package>` as `nix build` falls back to,
    /// and return every derivation needed to build it with its `.drv`
    /// path, output paths and version 4 JSON, plus every source path.
    /// [FlakeClosure::to_json] uses the format [crate::BuildGraph::from_json]
    /// reads, but the whole closure is not a valid build graph: that graph
    /// holds only derivations to realize locally, with every other output
    /// bound as an external input. It builds structured-attribute derivations
    /// at their store paths, which pre-relocated builds do not support, and
    /// [crate::BuildGraph::execute_trusted_with_fetcher] realizes fixed-output
    /// derivations of the supported fetchers. Bind any other fixed output from
    /// a binary cache, as [crate::ClosurePlan] does.
    ///
    /// `root_nar` is the root flake directory as an uncompressed NAR, and
    /// `root_nar_hash` an independently trusted SHA-256 SRI of it. The
    /// root's `flake.lock` must equal the fetched lock; only a lock without
    /// inputs may be absent. `dir` only selects an entrypoint, as in Nix:
    /// evaluated code can read any file of each verified archive. Each fetched
    /// archive is verified again here as a [mise_pkg_store::source::LargeSource],
    /// whose limits can reject an archive that [Self::fetch] accepted: in
    /// particular, symlink targets across the whole archive may total at
    /// most 8 MiB, even outside the selected `dir`. Only GitHub and GitLab inputs on their
    /// default hosts can be evaluated. See [verified::flake_closure] for
    /// the evaluation, its limits and errors. The closure is an untrusted
    /// description: it grants no permission to run its builders.
    pub fn closure(
        &self,
        root_nar: &[u8],
        root_nar_hash: &str,
        system: &str,
        package: &str,
    ) -> Result<FlakeClosure, BuildError> {
        self.installable_closure(
            root_nar,
            root_nar_hash,
            system,
            Installable::Package(package),
        )
    }

    /// Evaluate a package, development shell or app offline. Supply the same
    /// independently verified root hash as for [Self::closure]. See
    /// [verified::installable_closure] for selection and verification.
    /// This never runs builders or shell hooks.
    pub fn installable_closure(
        &self,
        root_nar: &[u8],
        root_nar_hash: &str,
        system: &str,
        installable: Installable<'_>,
    ) -> Result<FlakeClosure, BuildError> {
        Ok(self
            .resolve_installable(root_nar, root_nar_hash, system, installable)?
            .closure)
    }

    /// As [Self::installable_closure], also return the untrusted logical
    /// program path for [Installable::App]. This never executes a program.
    pub fn resolve_installable(
        &self,
        root_nar: &[u8],
        root_nar_hash: &str,
        system: &str,
        installable: Installable<'_>,
    ) -> Result<ResolvedInstallable, BuildError> {
        self.resolve_installable_at(root_nar, root_nar_hash, "", system, installable, None)
    }

    pub(crate) fn resolve_installable_at(
        &self,
        root_nar: &[u8],
        root_nar_hash: &str,
        root_dir: &str,
        system: &str,
        installable: Installable<'_>,
        git: Option<&LocalGitRevision>,
    ) -> Result<ResolvedInstallable, BuildError> {
        let invalid = |what: &str, err: io::Error| BuildError::Invalid(format!("{what}: {err}"));
        let root = LargeSource::verify(root_nar, root_nar_hash)
            .map_err(|err| invalid("root source", err))?;
        let mut sources = BTreeMap::new();
        let mut verified = Vec::with_capacity(self.nars.len());
        for (nar, nar_hash) in &self.nars {
            verified
                .push(LargeSource::verify(nar, nar_hash).map_err(|err| invalid("source", err))?);
        }
        for (label, &index) in &self.labels {
            sources.insert(label.clone(), &verified[index]);
        }
        let kind = match installable {
            Installable::Package(_) => "package",
            Installable::DevShell(_) => "dev shell",
            Installable::App(_) => "app",
            _ => "installable",
        };
        verified::resolve_installable_at_with_git(
            &self.lock,
            &root,
            root_dir,
            &sources,
            system,
            installable,
            git,
        )
        .map_err(|err| BuildError::Invalid(format!("flake {kind}: {err}")))
    }

    /// One borrowed NAR per non-root node label, as expected by
    /// [super::FlakeSources::verify]. Shared pins borrow the same bytes.
    pub fn archives(&self) -> BTreeMap<String, &[u8]> {
        self.labels
            .iter()
            .map(|(label, index)| (label.clone(), self.nars[*index].0.as_slice()))
            .collect()
    }

    /// The verified NAR of one node label.
    pub fn nar(&self, label: &str) -> Option<&[u8]> {
        self.labels
            .get(label)
            .map(|index| self.nars[*index].0.as_slice())
    }

    /// Number of distinct downloads, excluding cache hits.
    pub fn downloads(&self) -> usize {
        self.downloads
    }
}

fn download<R: Read>(
    fetch: &mut impl FnMut(&str) -> io::Result<R>,
    url: &str,
    nar_hash: &str,
    limits: TarballLimits,
    label: &str,
) -> Result<(Vec<u8>, usize), BuildError> {
    // One transfer serves every label sharing the pin. A compressed
    // archive can exceed its NAR through headers, padding and
    // incompressible content, so allow a quarter more plus 1 MiB.
    let max_transfer = limits.nar_bytes + limits.nar_bytes / 4 + (1 << 20);
    let mut archive = Vec::new();
    fetch(url)
        .and_then(|r| r.take(max_transfer as u64 + 1).read_to_end(&mut archive))
        .map_err(|source| BuildError::Fetch {
            url: url.to_owned(),
            source,
        })?;
    if archive.len() > max_transfer {
        return Err(BuildError::Invalid(format!(
            "source node {:?}: download exceeds the remaining budget",
            label
        )));
    }
    let unpacked = nar_from_tarball(&archive, nar_hash, limits).map_err(|err| {
        let message = format!("source node {:?}: {err}", label);
        match err.kind() {
            io::ErrorKind::Unsupported => BuildError::Unsupported(message),
            _ => BuildError::Invalid(message),
        }
    })?;
    Ok((unpacked.nar, unpacked.entries))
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
