//! Demand-driven shallow Git fetchTree resolution outside the evaluator.
use super::{Fetch, Remote, failure, pack, packfile, tree, verify_tree};
use crate::{
    BuildError, FetchedSources, Installable, Request, ResolvedInstallable, ShallowGitSources,
};
use mise_pkg_nix_eval::Error;
use mise_pkg_nix_eval::locked_inputs::FetchPin;
use mise_pkg_nix_eval::verified::{self, SourceOptions};
use mise_pkg_store::source::{LargeSource, PinnedArchive, TarballLimits};
use std::collections::BTreeMap;
use std::io::{self, Read};

const MAX_GRANTS: usize = 32;
const MAX_PACK_BYTES: usize = 64 << 20;
const LABEL: &str = "shallow fetchTree";

/// Untrusted, self-contained Git packs, separate from the NAR cache.
/// Key by the complete pin (e.g. a digest of length-prefixed fields).
/// Never treat URLs or hashes as file names. Packs can contain unrelated
/// objects. Keep them private and never unpack them into a Git repository.
pub trait ShallowGitCache {
    /// Return None only for a miss. Read and verification errors are final.
    fn open(&self, pin: &FetchPin) -> io::Result<Option<Box<dyn Read + '_>>>;

    /// Atomically retain a pack after its pinned snapshot passed verification.
    fn store(&self, pin: &FetchPin, pack: &[u8]) -> io::Result<()>;
}

/// Explicit authority for one root and up to 32 exact non-flake trees.
/// All code evaluated under this root can demand each complete tree.
/// A request may reveal which grants were demanded to the transport.
pub struct ShallowGitPolicy<'a> {
    /// Independently trusted SHA-256 SRI of the whole root, including its lock.
    pub root_nar_hash: &'a str,
    /// Authenticate each literal URL, commit, committer time and NAR SRI
    /// together. Never construct grants from evaluation errors or cache data.
    pub grants: &'a [FetchPin],
    /// Each hit must provide a complete raw PACK, including the commit.
    pub cache: &'a dyn ShallowGitCache,
}

/// A resolved selection and exactly the snapshots demanded during evaluation.
pub struct ShallowGitResolution {
    /// Untrusted build metadata and, for apps, a logical program path.
    pub resolved: ResolvedInstallable,
    snapshots: Vec<(FetchPin, PinnedArchive)>,
}

impl ShallowGitResolution {
    /// Recover the same verified source bytes for [ShallowGitSources::plan_sources].
    pub fn sources(&self) -> Result<ShallowGitSources<'_>, BuildError> {
        let pairs = self
            .snapshots
            .iter()
            .map(|(pin, a)| (pin, a.nar()))
            .collect::<Vec<_>>();
        ShallowGitSources::from_trusted_pins(&pairs)
    }

    /// The subset of the granted pins that was actually used, in demand order.
    pub fn pins(&self) -> impl Iterator<Item = &FetchPin> {
        self.snapshots.iter().map(|(pin, _)| pin)
    }
}

impl FetchedSources {
    /// Resolve a root-level installable, retrying only when a missing shallow
    /// Git fetchTree exactly matches an unused grant. No Git metadata is
    /// inferred for the local root. The normal lock and declaration checks
    /// still apply. This never builds or runs the selected package.
    ///
    /// Each retry runs a fresh pure evaluation. Enforce an external deadline.
    /// At most 32 retries share 64 MiB of packs (including upload-pack
    /// response framing), 64 MiB of NAR bytes and 100,000 entries. Each
    /// capability advertisement has a separate 1 MiB limit. Even offline, verify the commit, timestamp, full tree
    /// and pinned NAR. A NAR cache entry alone cannot prove the binding.
    ///
    /// Only an absent pack permits smart HTTPS through `send`. Supply a
    /// credential-free transport as for [Self::fetch_with], disabling all
    /// redirects and ambient authentication. For offline use return an error
    /// from `send`. No network or host Git configuration is used implicitly.
    pub fn resolve_with_shallow_git<R: Read>(
        &self,
        root: &LargeSource<'_>,
        system: &str,
        installable: Installable<'_>,
        policy: ShallowGitPolicy<'_>,
        mut send: impl FnMut(&Request<'_>) -> io::Result<R>,
    ) -> Result<ShallowGitResolution, BuildError> {
        if policy.root_nar_hash != root.nar_hash() {
            return Err(BuildError::Invalid(
                "shallow Git policy root hash mismatch".into(),
            ));
        }
        if policy.grants.len() > MAX_GRANTS {
            return Err(BuildError::Invalid("too many shallow Git grants".into()));
        }
        let mut pending = BTreeMap::new();
        for pin in policy.grants {
            let (url, rev, time) = pin
                .shallow_git_tree()
                .ok_or_else(|| BuildError::Invalid("invalid shallow Git grant".into()))?;
            let grant = Grant {
                pin,
                url,
                time,
                rev: tree::hex_id(rev.as_bytes())
                    .ok_or_else(|| BuildError::Invalid("invalid git rev".into()))?,
            };
            if pending
                .insert((Box::<str>::from(url), Box::<str>::from(rev)), grant)
                .is_some()
            {
                return Err(BuildError::Invalid("duplicate shallow Git grant".into()));
            }
        }
        let indexed = self
            .nars
            .iter()
            .map(PinnedArchive::index)
            .collect::<io::Result<Vec<_>>>()?;
        let sources = self
            .labels
            .iter()
            .map(|(label, &i)| (label.clone(), &indexed[i]))
            .collect();
        let mut snapshots: Vec<(FetchPin, PinnedArchive)> = vec![];
        let mut packs = MAX_PACK_BYTES;
        let mut limits = TarballLimits::default();
        loop {
            let trees = snapshots
                .iter()
                .map(|(_, archive)| archive.index())
                .collect::<io::Result<Vec<_>>>()?;
            let grants = snapshots
                .iter()
                .zip(&trees)
                .map(|((pin, _), index)| {
                    verified::FetchTree::from_trusted_shallow_git(pin, index)
                        .map_err(|err| BuildError::Invalid(err.to_string()))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let err = match verified::resolve_installable_at_with_sources(
                &self.lock,
                root,
                "",
                &sources,
                system,
                installable,
                SourceOptions {
                    fetch_trees: &grants,
                    ..Default::default()
                },
            ) {
                Ok(resolved) => {
                    return Ok(ShallowGitResolution {
                        resolved,
                        snapshots,
                    });
                }
                Err(err) => err,
            };
            let Error::MissingShallowGit(request) = err.root() else {
                return Err(BuildError::Invalid(err.to_string()));
            };
            let Some(grant) = pending.remove(&(request.url.clone(), request.rev.clone())) else {
                return Err(BuildError::Invalid(err.to_string()));
            };
            if request
                .nar_hash
                .as_deref()
                .is_some_and(|hash| hash != grant.pin.nar_hash)
            {
                return Err(BuildError::Invalid(
                    "builtins.fetchTree narHash mismatch".into(),
                ));
            }
            let archive = load(&grant, policy.cache, &mut send, &mut packs, &mut limits)?;
            snapshots.push((grant.pin.clone(), archive));
        }
    }
}

struct Grant<'a> {
    pin: &'a FetchPin,
    url: &'a str,
    rev: super::Oid,
    time: u64,
}

fn load<R: Read>(
    grant: &Grant<'_>,
    cache: &dyn ShallowGitCache,
    send: &mut impl FnMut(&Request<'_>) -> io::Result<R>,
    packs: &mut usize,
    limits: &mut TarballLimits,
) -> Result<PinnedArchive, BuildError> {
    let Grant {
        pin,
        url,
        rev,
        time,
    } = *grant;
    let fetch = Fetch::snapshot(true, *limits, *packs);
    let fail = |e| failure(LABEL, e);
    let (bytes, downloaded, consumed) = match cache.open(pin)? {
        Some(reader) => {
            let mut bytes = Vec::new();
            reader.take(*packs as u64 + 1).read_to_end(&mut bytes)?;
            let consumed = bytes.len();
            (bytes, false, consumed)
        }
        None => {
            let remote = Remote::connect(send, url, LABEL)?;
            if !remote.caps.shallow {
                return Err(BuildError::Unsupported(
                    "Git server does not support shallow fetch".into(),
                ));
            }
            let response = remote.upload(send, rev, fetch)?;
            (packfile(&response).map_err(fail)?, true, response.len())
        }
    };
    *packs = packs
        .checked_sub(consumed)
        .ok_or_else(|| BuildError::Invalid("shallow Git pack exceeds remaining budget".into()))?;
    let objects = pack::parse(&bytes, fetch.limits).map_err(fail)?;
    let (archive, count) = verify_tree(&objects, rev, Some(time), &pin.nar_hash, *limits, LABEL)?;
    limits.nar_bytes -= archive.nar().len();
    limits.entries -= count;
    if downloaded {
        cache.store(pin, &bytes)?;
    }
    Ok(archive)
}
