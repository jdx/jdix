use crate::{BuildError, Installable, ResolvedInstallable};
use mise_pkg_nix_eval::locked_inputs::{self, FetchPin, Forge, Location};
use mise_pkg_nix_eval::verified::{self, FlakeClosure, LocalGitRevision};
use mise_pkg_store::source::{LargeSource, PinnedArchive, TarballLimits, nar_from_tarball};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Read};

// Room for a nixpkgs-sized input next to ordinary ones. Each archive is
// further limited by LargeSource: 256 MiB and 100,000 entries.
const MAX_NAR_BYTES: usize = 1 << 30;
const MAX_ENTRIES: usize = 400_000;

mod cache;
mod git;
pub use cache::SourceCache;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use git::demand::{ShallowGitCache, ShallowGitPolicy, ShallowGitResolution};

/// Uncompressed NARs for every non-root node of a pinned v7 flake lock,
/// downloaded through a caller-supplied transport and checked against each
/// node's `narHash`.
pub struct FetchedSources {
    lock: String,
    downloads: usize,
    // Each distinct input with the narHash it matched.
    nars: Vec<PinnedArchive>,
    labels: BTreeMap<String, usize>,
    git: BTreeMap<String, GitSourceInfo>,
}

/// The locked metadata Nix's git fetcher puts in a `git` input's
/// `sourceInfo`. A download checks `last_modified` and `rev_count` against
/// the fetched commit. A hit takes them from the lock, as Nix does for a
/// store path it already has, but only if the cache held that NAR hash when
/// it was looked up before the fetch's first request. A hash first stored
/// after that, such as another label's download, never counts. Presence is
/// tracked by hash, not by entry: the cache is trusted like the store, and
/// a writer that can publish a matching NAR can always do so before the
/// fetch. Either is `None` when the lock omits it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct GitSourceInfo {
    /// The full commit ID.
    pub rev: String,
    pub shallow: bool,
    /// Committer time of `rev`.
    pub last_modified: Option<u64>,
    /// Commits reachable from `rev`, including itself.
    pub rev_count: Option<u64>,
}

impl GitSourceInfo {
    /// The first seven hex digits of `rev`, as `sourceInfo.shortRev`.
    pub fn short_rev(&self) -> &str {
        &self.rev[..7]
    }
}

/// One HTTPS request made while fetching flake inputs.
///
/// Archive downloads are plain GETs. A `git` input adds the smart HTTP
/// requests of Git's protocol version 2: a GET of `info/refs` and POSTs to
/// `git-upload-pack`, each with the headers given here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Request<'a> {
    /// An HTTPS URL.
    pub url: &'a str,
    /// Headers to send in addition to the transport's own.
    pub headers: &'a [(&'a str, &'a str)],
    /// The body of a POST, or `None` for a GET.
    pub body: Option<&'a [u8]>,
}

impl FetchedSources {
    /// Download and unpack each locked input once, then serialize it as a NAR
    /// and compare it with the lock's `narHash` before returning anything.
    /// Labels whose pins are identical share one download. Supply a trusted
    /// SHA-256 of the exact lock text.
    ///
    /// `fetch` receives an HTTPS URL. Set timeouts, send no credentials and
    /// restrict redirects to trusted origins. Only `github` and `gitlab` nodes
    /// (on any host) and `tarball` nodes are supported. `git` nodes need
    /// [Self::fetch_with]. Other input types fail with
    /// [BuildError::Unsupported] before any request is made. The first
    /// transport, unpacking or hash failure stops the whole set.
    ///
    /// Each archive is limited to 256 MiB of NAR bytes and 100,000 entries,
    /// which fits nixpkgs, and each transfer to its NAR limit plus a quarter
    /// and 1 MiB for archive overhead. Across all labels the limits are
    /// 1 GiB of NAR bytes and 400,000 entries. [super::FlakeSources::verify]
    /// accepts only 64 MiB in total. Gzip, xz and uncompressed tar archives
    /// are accepted. Linux and macOS also support zstd.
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
        Self::fetch_inner(lock, lock_sha256, cache, false, |request: &Request<'_>| {
            fetch(request.url)
        })
    }

    /// Like [Self::fetch_cached] with a transport that can also send the
    /// headers and POST bodies of [Request], which `git` inputs need.
    ///
    /// A `git` node is fetched from its HTTPS URL with Git's smart HTTP
    /// protocol version 2. The server must allow fetching the locked commit
    /// by ID, as protocol version 2 servers do. It requests only the locked
    /// `rev` and, when the server supports it, only that commit
    /// (`deepen 1`). The tree is serialized as Nix 2.36's git fetcher does: no
    /// `.git` directory, executable bits and symlinks kept, submodules as
    /// empty directories. The result must match `narHash`. A `dir` selects
    /// only an entrypoint and does not change the archive. A locked
    /// `lastModified` must equal the commit's committer time. A locked
    /// `revCount` is checked against the commit history, fetched with
    /// `filter tree:0` when the server supports it, limited to 128 MiB and
    /// 2,000,000 objects. See [locked_inputs::fetch_pins] for the git
    /// attributes that are rejected. SHA-256 repositories, protocol version
    /// 0 servers and thin packs are unsupported.
    ///
    /// Send each request's headers and body unchanged, decode any
    /// `Content-Encoding`, and fail on a non-success status. The other
    /// transport requirements of [Self::fetch] apply.
    pub fn fetch_with<R: Read>(
        lock: &str,
        lock_sha256: [u8; 32],
        cache: &dyn SourceCache,
        send: impl FnMut(&Request<'_>) -> io::Result<R>,
    ) -> Result<Self, BuildError> {
        Self::fetch_inner(lock, lock_sha256, cache, true, send)
    }

    /// The `sourceInfo` metadata of a fetched `git` node, or `None` for
    /// other node types.
    pub fn git_source_info(&self, label: &str) -> Option<&GitSourceInfo> {
        self.git.get(label)
    }

    fn fetch_inner<R: Read>(
        lock: &str,
        lock_sha256: [u8; 32],
        cache: &dyn SourceCache,
        git: bool,
        mut send: impl FnMut(&Request<'_>) -> io::Result<R>,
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
            locked_inputs::Error::UnsupportedSource(_)
            | locked_inputs::Error::UnsupportedFeature { .. } => {
                BuildError::Unsupported(format!("flake lock: {err}"))
            }
            _ => BuildError::Invalid(format!("flake lock: {err}")),
        })?;
        // Group labels by the exact download and expected hash.
        let mut unique: BTreeMap<(String, &str), (&FetchPin, Vec<&str>)> = BTreeMap::new();
        let mut infos = BTreeMap::new();
        for (label, pin) in &pins {
            if let Location::Git {
                rev,
                shallow,
                last_modified,
                rev_count,
                ..
            } = &pin.location
            {
                if !git {
                    return Err(BuildError::Unsupported(format!(
                        "source node {label:?}: git inputs need FetchedSources::fetch_with"
                    )));
                }
                infos.insert(
                    label.clone(),
                    GitSourceInfo {
                        rev: rev.clone(),
                        shallow: *shallow,
                        last_modified: *last_modified,
                        rev_count: *rev_count,
                    },
                );
            }
            unique
                .entry((url(label, pin)?, &pin.nar_hash))
                .or_insert_with(|| (pin, Vec::new()))
                .1
                .push(label);
        }
        let mut nar_bytes = MAX_NAR_BYTES;
        let mut entries = MAX_ENTRIES;
        let mut downloads = 0;
        let mut nars = Vec::with_capacity(unique.len());
        let mut labels = BTreeMap::new();
        // A cache hit skips a git pin's lastModified and revCount checks.
        // Allow that only for an entry present before this fetch's first
        // request, so that a NAR this call stores for another label cannot
        // stand in for the checks. Record presence only: each reader is
        // opened again when its group is processed, one at a time.
        let mut groups = Vec::with_capacity(unique.len());
        for (key, (pin, shared)) in unique {
            let claims = matches!(
                &pin.location,
                Location::Git { last_modified, rev_count, .. }
                    if last_modified.is_some() || rev_count.is_some()
            );
            let absent = claims && cache.open(key.1)?.is_none();
            groups.push((key, pin, shared, absent));
        }
        for ((url, nar_hash), pin, shared, absent) in groups {
            let copies = shared.len();
            let limits = TarballLimits {
                nar_bytes: (nar_bytes / copies).min(LargeSource::MAX_NAR),
                entries: entries / copies,
            };
            // A group present at the start that has since gone is downloaded.
            let cached = if absent { None } else { cache.open(nar_hash)? };
            let (archive, count) = if let Some(reader) = cached {
                cache::verify(reader, nar_hash, limits, shared[0])?
            } else {
                let input = match &pin.location {
                    Location::Git {
                        url,
                        rev,
                        last_modified,
                        rev_count,
                        ..
                    } => git::download(
                        &mut send,
                        &git::Pin {
                            url,
                            rev,
                            last_modified: *last_modified,
                            rev_count: *rev_count,
                        },
                        nar_hash,
                        limits,
                        shared[0],
                    )?,
                    _ => download(&mut send, &url, nar_hash, limits, shared[0])?,
                };
                cache.store(nar_hash, input.0.nar())?;
                downloads += 1;
                input
            };
            nar_bytes -= archive.nar().len() * copies;
            entries -= count * copies;
            for label in shared {
                labels.insert(label.to_owned(), nars.len());
            }
            nars.push(archive);
        }
        Ok(Self {
            lock: lock.to_owned(),
            downloads,
            nars,
            labels,
            git: infos,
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
    /// archive is indexed here as a [mise_pkg_store::source::LargeSource],
    /// whose limits can reject an archive that [Self::fetch] accepted: in
    /// particular, symlink targets across the whole archive may total at
    /// most 8 MiB, even outside the selected `dir`. Evaluation supports GitHub and GitLab
    /// inputs on their default hosts and pinned official stable and unstable
    /// nixexprs archives. A supported pin still needs a verified NAR or a
    /// supported archive decoder. See [verified::flake_closure] for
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
        let root = LargeSource::verify(root_nar, root_nar_hash)
            .map_err(|err| BuildError::Invalid(format!("root source: {err}")))?;
        self.resolve_installable_at(&root, "", system, installable, None)
    }

    pub(crate) fn resolve_installable_at(
        &self,
        root: &LargeSource<'_>,
        root_dir: &str,
        system: &str,
        installable: Installable<'_>,
        git: Option<&LocalGitRevision>,
    ) -> Result<ResolvedInstallable, BuildError> {
        let mut sources = BTreeMap::new();
        let mut verified = Vec::with_capacity(self.nars.len());
        for archive in &self.nars {
            verified.push(
                archive
                    .index()
                    .map_err(|err| BuildError::Invalid(format!("source: {err}")))?,
            );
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
            root,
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
            .map(|(label, index)| (label.clone(), self.nars[*index].nar()))
            .collect()
    }

    /// Index a complete, verified input archive for direct evaluation
    /// (for example, a pinned nixpkgs tree). This does not select a flake
    /// subdirectory. The root and unknown labels have no fetched archive.
    /// As in [Self::closure], indexing enforces the evaluation link budget.
    pub fn source(&self, label: &str) -> Result<LargeSource<'_>, BuildError> {
        let index = self
            .labels
            .get(label)
            .ok_or_else(|| BuildError::Invalid(format!("missing source node {label:?}")))?;
        self.nars[*index]
            .index()
            .map_err(|err| BuildError::Invalid(format!("source node {label:?}: {err}")))
    }

    /// The verified NAR of one node label.
    pub fn nar(&self, label: &str) -> Option<&[u8]> {
        self.labels.get(label).map(|index| self.nars[*index].nar())
    }

    /// Number of distinct downloads, excluding cache hits.
    pub fn downloads(&self) -> usize {
        self.downloads
    }
}

fn download<R: Read>(
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    url: &str,
    nar_hash: &str,
    limits: TarballLimits,
    label: &str,
) -> Result<(PinnedArchive, usize), BuildError> {
    // One transfer serves every label sharing the pin. A compressed
    // archive can exceed its NAR through headers, padding and
    // incompressible content, so allow a quarter more plus 1 MiB.
    let max_transfer = limits.nar_bytes + limits.nar_bytes / 4 + (1 << 20);
    let mut archive = Vec::new();
    send(&Request {
        url,
        headers: &[],
        body: None,
    })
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
    let entries = unpacked.archive.entries();
    Ok((unpacked.archive, entries))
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
        // A grouping key only. Requests go to the repository URL. Labels
        // share a download only when every checked claim is identical, so
        // each label's lastModified and revCount are verified.
        Location::Git {
            url,
            rev,
            shallow,
            last_modified,
            rev_count,
        } => format!(
            "git+{url}?rev={rev}&shallow={shallow}&lastModified={last_modified:?}&revCount={rev_count:?}"
        ),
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
