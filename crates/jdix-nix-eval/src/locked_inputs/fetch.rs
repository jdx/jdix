#[cfg(feature = "verified-sources")]
use super::declarations::Replaced;
use super::source::{component, sha256_sri, subdirectory};
use super::{Error, Forge, at_node, wire};
use std::collections::BTreeMap;

/// Where a locked input's archive can be downloaded. This is a claim made by
/// the lock, never proof of contents. Check the result against
/// [FetchPin::nar_hash].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Location {
    /// Never open a host path or try a download. Use an existing NAR by hash.
    CachedPath,
    /// Fetch literal bytes and authenticate a regular-file NAR.
    File { url: String },
    /// The null device: one empty regular file. Never open a host path or
    /// try a download. [FetchPin::nar_hash] is always that of an empty file.
    EmptyFile,
    /// A full commit on a forge. `host` is `None` for github.com, gitlab.com or git.sr.ht.
    Forge {
        forge: Forge,
        host: Option<String>,
        /// GitLab subgroup separators stay percent-encoded as in the lock.
        owner: String,
        repo: String,
        rev: String,
    },
    /// An HTTPS tarball URL, exactly as locked.
    Tarball { url: String },
    /// A full commit of a Git repository served over smart HTTP(S) or `file://`.
    Git {
        /// The repository URL as locked: HTTPS without credentials, query or
        /// fragment, or an absolute `file://` path without query or fragment.
        /// A `?dir=` that repeats the locked `dir` is left out, because it
        /// selects a flake in the tree and is not part of the request.
        url: String,
        rev: String,
        /// Whether the lock was made from a shallow clone. Nix then records
        /// no `revCount`.
        shallow: bool,
        /// Whether the lock includes recursive git submodules.
        submodules: bool,
        /// The commit's committer time, if locked. Check it against the
        /// fetched commit.
        last_modified: Option<u64>,
        /// The number of commits reachable from `rev`, including itself, if
        /// locked. Never present for a shallow input.
        rev_count: Option<u64>,
    },
}

impl Location {
    /// Construct a [Location::Git] with `shallow` and `submodules` set to
    /// `false` and `last_modified` and `rev_count` unset.
    #[must_use]
    pub fn git(url: impl Into<String>, rev: impl Into<String>) -> Self {
        Self::Git {
            url: url.into(),
            rev: rev.into(),
            shallow: false,
            submodules: false,
            last_modified: None,
            rev_count: None,
        }
    }

    /// Set `shallow` on [Location::Git]. Has no effect on other variants.
    #[must_use]
    pub fn with_shallow(mut self, shallow: bool) -> Self {
        if let Self::Git {
            shallow: ref mut field,
            ..
        } = self
        {
            *field = shallow;
        }
        self
    }

    /// Set `submodules` on [Location::Git]. Has no effect on other variants.
    #[must_use]
    pub fn with_submodules(mut self, submodules: bool) -> Self {
        if let Self::Git {
            submodules: ref mut field,
            ..
        } = self
        {
            *field = submodules;
        }
        self
    }

    /// Set `last_modified` on [Location::Git]. Has no effect on other variants.
    #[must_use]
    pub fn with_last_modified(mut self, last_modified: Option<u64>) -> Self {
        if let Self::Git {
            last_modified: ref mut field,
            ..
        } = self
        {
            *field = last_modified;
        }
        self
    }

    /// Set `rev_count` on [Location::Git]. Has no effect on other variants.
    #[must_use]
    pub fn with_rev_count(mut self, rev_count: Option<u64>) -> Self {
        if let Self::Git {
            rev_count: ref mut field,
            ..
        } = self
        {
            *field = rev_count;
        }
        self
    }
}

/// The download location and expected NAR hash of one locked node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchPin {
    pub location: Location,
    /// Canonical SHA-256 SRI of the entire unpacked archive, including
    /// files outside a selected `dir`.
    pub nar_hash: String,
}

#[cfg(feature = "verified-sources")]
impl FetchPin {
    /// Return the literal HTTPS URL, full revision and committer time for
    /// a supported shallow Git fetchTree pin with a canonical NAR hash.
    /// Validates the shape only. The caller must authenticate the binding.
    pub fn shallow_git_tree(&self) -> Option<(&str, &str, u64)> {
        let Location::Git {
            url,
            rev,
            shallow: true,
            submodules: false,
            last_modified: Some(time),
            rev_count: None,
        } = &self.location
        else {
            return None;
        };
        Self::shallow_request(url, rev, Some(&self.nar_hash))?;
        i64::try_from(*time)
            .ok()
            .map(|_| (url.as_str(), rev.as_str(), *time))
    }

    pub(crate) fn shallow_request(url: &str, rev: &str, hash: Option<&str>) -> Option<()> {
        if url.len() > 4096 || hash.is_some_and(|h| !sha256_sri(h)) {
            return None;
        }
        let (host, path) = url.strip_prefix("https://")?.split_once('/')?;
        let (owner, repo) = path.split_once('/')?;
        let owner = match host {
            "github.com" | "gitlab.com" | "codeberg.org" => owner,
            "git.sr.ht" => owner.strip_prefix('~')?,
            _ => return None,
        };
        (component(owner)
            && component(repo.strip_suffix(".git").unwrap_or(repo))
            && super::source::revision(rev)
            && !rev.bytes().all(|b| b == b'0'))
        .then_some(())
    }

    /// Whether [Self::shallow_request] refuses an HTTPS URL for its host. A
    /// request with credentials, an invalid revision or hash or an overlong
    /// URL has another reason. Only selects an error message.
    pub(crate) fn unsupported_git_host(url: &str, rev: &str, hash: Option<&str>) -> bool {
        let Some(rest) = url.strip_prefix("https://") else {
            return false;
        };
        if url.len() > 4096
            || rest.contains('@')
            || !super::source::revision(rev)
            || rev.bytes().all(|b| b == b'0')
            || hash.is_some_and(|h| !sha256_sri(h))
        {
            return false;
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let host = authority.split(':').next().unwrap_or_default();
        !host.is_empty()
            && !["github.com", "gitlab.com", "codeberg.org", "git.sr.ht"]
                .iter()
                .any(|known| host.eq_ignore_ascii_case(known))
    }
}

/// List the independently pinned sources of a v7 lock, keyed by node
/// label. Relative `path` inputs share the NAR of the flake declaring them
/// and have no independent fetch pin. Unlike [super::resolve], this accepts `github`, `gitlab` and
/// `sourcehut` nodes on any host, `tarball` nodes with an HTTPS URL and `git` nodes with an HTTPS
/// or absolute `file://` URL. `file` nodes need an identical original HTTPS URL and `flake = false`.
/// So does the null device, `file:///dev/null` or `file:/dev/null`, which returns
/// [Location::EmptyFile]. No other local file is accepted.
/// With `verified-sources`, an indirect lock of `nixpkgs`, `nixpkgs-unstable`,
/// `nixos-unstable` or `nixos-unstable-small` pointing to the exact content-addressed store path can return [Location::CachedPath].
/// This never grants filesystem access. Other input types
/// fail with [Error::UnsupportedType]. It does not resolve or check edges.
///
/// The same size and label limits apply as for [super::resolve]. Fetcher
/// attributes that could change the unpacked tree are rejected. A `git` node
/// needs a full `rev`. Its `ref` and `allRefs` are descriptive. `submodules`
/// is supported for HTTPS URLs and rejected for `file://` URLs. Enabled
/// `lfs` or `exportIgnore`, commit signature checks and
/// non-HTTPS or credential-bearing URLs fail with
/// [Error::UnsupportedFeature].
///
/// ```
/// use jdix_nix_eval::locked_inputs::{fetch_pins, Location};
/// let lock = r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{"src":"src"}},
///   "src":{"flake":false,"locked":{"type":"tarball","url":"https://example.com/src.tar.gz",
///   "narHash":"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}}}"#;
/// let pins = fetch_pins(lock).unwrap();
/// assert!(matches!(&pins["src"].location, Location::Tarball { url } if url.ends_with(".tar.gz")));
/// ```
pub fn fetch_pins(lock: &str) -> Result<BTreeMap<String, FetchPin>, Error> {
    let raw = wire::parse(lock)?;
    raw.nodes
        .iter()
        .filter(|(id, node)| **id != raw.root && node.relative().is_none())
        .map(|(id, node)| {
            let pin = parse(id, node)?;
            Ok((id.clone(), pin))
        })
        .collect()
}

/// The nodes of a lock that can and cannot be fetched, by label.
#[cfg(feature = "verified-sources")]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct AvailablePins {
    pub pins: BTreeMap<String, FetchPin>,
    /// Why each other node is unavailable. The labels and messages suit
    /// [AvailableInputs::unavailable](crate::verified::AvailableInputs::unavailable).
    pub unavailable: BTreeMap<String, Error>,
}

/// Like [fetch_pins], but set aside each node that this crate cannot fetch or
/// cannot evaluate, with the reason. So is a node that locks a `rev` without a
/// `narHash`, because nothing could verify its source. Any other malformed or
/// unlocked node still fails the whole lock.
///
/// ```
/// use jdix_nix_eval::locked_inputs::fetch_available_pins;
/// let lock = r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{"src":"src"}},
///   "src":{"flake":false,"locked":{"type":"mercurial","url":"https://example.com/src",
///   "narHash":"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}}}"#;
/// let found = fetch_available_pins(lock).unwrap();
/// assert!(found.pins.is_empty());
/// assert!(found.unavailable["src"].to_string().contains("mercurial"));
/// ```
#[cfg(feature = "verified-sources")]
pub fn fetch_available_pins(lock: &str) -> Result<AvailablePins, Error> {
    fetch_available_pins_with(lock, &[], false)
}

/// Like [fetch_available_pins], for an evaluation with these `overridden_inputs` and
/// this [accept_replaced](crate::verified::AvailableInputs::accept_replaced).
#[cfg(feature = "verified-sources")]
pub fn fetch_available_pins_with(
    lock: &str,
    overridden_inputs: &[String],
    accept_replaced: bool,
) -> Result<AvailablePins, Error> {
    let raw = wire::parse(lock)?;
    let replaced = Replaced {
        all: accept_replaced,
        overridden: overridden_inputs,
        separate: false,
    };
    let refused = std::cell::LazyCell::new(|| super::replaced::refusals(&raw));
    let mut found = AvailablePins::default();
    for (id, node) in &raw.nodes {
        if *id == raw.root || node.relative().is_some() {
            continue;
        }
        if let Some(copy) = super::unhashed(node) {
            match parse(id, &copy) {
                Err(err) if !err.is_unsupported() => return Err(err),
                _ => found
                    .unavailable
                    .insert(id.clone(), Error::Unlocked(id.clone())),
            };
            continue;
        }
        // Some sources can be fetched, but evaluation does not support them.
        let usable = || super::declarations::supported(id, node, replaced.accepts(&raw, id));
        match parse(id, node).and_then(|pin| usable().map(|()| pin)) {
            Ok(pin) => {
                found.pins.insert(id.clone(), pin);
            }
            Err(err) if err.is_unsupported() => {
                let err = match refused.get(id.as_str()) {
                    Some(refused) if !replaced.accepts(&raw, id) => refused.clone(),
                    _ => err,
                };
                found.unavailable.insert(id.clone(), err);
            }
            Err(err) => return Err(err),
        }
    }
    Ok(found)
}

/// A source that evaluated code can also request, with the hash its lock node
/// gives. The node itself has no archive that evaluation may read.
#[cfg(feature = "verified-sources")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeptHash {
    pub source: KeptSource,
    /// The text of the lock. A request for a hash that is not canonical fails.
    pub nar_hash: String,
}

#[cfg(feature = "verified-sources")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KeptSource {
    /// The archive of a commit on github.com.
    GitHub {
        owner: String,
        repo: String,
        rev: String,
    },
    /// The tree of a Git commit. Its ID names the same tree at every URL.
    Git { rev: String, submodules: bool },
}

/// The hashes that `labels` of a lock give for sources which a request without
/// a hash can name. Every other request has a hash of its own. This includes
/// nodes that this crate does not support otherwise.
#[cfg(feature = "verified-sources")]
pub(crate) fn kept_hashes<'l>(
    lock: &str,
    labels: impl Iterator<Item = &'l String>,
) -> Result<Vec<KeptHash>, Error> {
    let raw = wire::parse(lock)?;
    Ok(labels
        .filter_map(|label| raw.nodes.get(label)?.locked.as_ref())
        .filter_map(kept_hash)
        .collect())
}

#[cfg(feature = "verified-sources")]
fn kept_hash(attrs: &wire::Attrs) -> Option<KeptHash> {
    let text = |key| attrs.get(key).and_then(|v| v.as_str());
    let set = |key| attrs.get(key).is_some_and(|v| v.as_bool() != Some(false));
    let github = |owner: &str, repo: &str, rev: &str| KeptSource::GitHub {
        owner: owner.into(),
        repo: repo.into(),
        rev: rev.into(),
    };
    let source = match text("type")? {
        "github" if !attrs.contains_key("host") || text("host") == Some("github.com") => {
            github(text("owner")?, text("repo")?, text("rev")?)
        }
        // The URL that a `github` request downloads.
        "tarball" => {
            let path = text("url")?.strip_prefix("https://github.com/")?;
            let mut parts = path.split('/');
            let (owner, repo) = (parts.next()?, parts.next()?);
            let rev = match (parts.next()?, parts.next()?, parts.next()) {
                ("archive", file, None) => file.strip_suffix(".tar.gz")?,
                _ => return None,
            };
            github(owner, repo, rev)
        }
        // These options select another tree of the same commit.
        "git" if !set("lfs") && !set("exportIgnore") => KeptSource::Git {
            rev: text("rev")?.into(),
            submodules: set("submodules"),
        },
        _ => return None,
    };
    Some(KeptHash {
        source,
        nar_hash: text("narHash")?.into(),
    })
}

fn parse(id: &str, node: &wire::Node) -> Result<FetchPin, Error> {
    let invalid = || Error::InvalidSource(id.into());
    let unlocked = || Error::Unlocked(id.into());
    let attrs = node.locked.as_ref().ok_or_else(unlocked)?;
    let text = |key| attrs.get(key).and_then(|v| v.as_str()).ok_or_else(invalid);
    let kind = text("type")?;
    let allowed: &[&str] = match kind {
        "github" | "gitlab" | "sourcehut" => &["host", "owner", "repo", "rev"],
        "file"
            if node
                .original
                .as_ref()
                .and_then(|o| o.get("type"))
                .and_then(|v| v.as_str())
                == Some("file") =>
        {
            let source = super::file::source(id, node)?;
            return Ok(FetchPin {
                location: if source.forge == Forge::EmptyFile {
                    Location::EmptyFile
                } else {
                    Location::File {
                        url: text("url")?.into(),
                    }
                },
                nar_hash: source.nar_hash,
            });
        }
        "tarball" => &["url", "rev"],
        #[cfg(feature = "verified-sources")]
        "path" if attrs.contains_key("path") => {
            return super::cached_path::source(id, node).map(|source| FetchPin {
                location: Location::CachedPath,
                nar_hash: source.nar_hash,
            });
        }
        "git" => return parse_git(id, attrs),
        _ => return Err(at_node(id, Error::UnsupportedType(kind.into()))),
    };
    // Descriptive fields never change the downloaded tree. Anything else,
    // such as submodules or a narrower export, could.
    if attrs.keys().any(|key| {
        !allowed.contains(&key.as_str())
            && !matches!(
                key.as_str(),
                "type" | "narHash" | "dir" | "lastModified" | "revCount"
            )
    }) {
        return Err(Error::UnsupportedSource(id.into()));
    }
    if !attrs.contains_key("narHash") {
        return Err(unlocked());
    }
    let nar_hash = text("narHash")?;
    let bad_dir = attrs
        .get("dir")
        .is_some_and(|dir| !dir.as_str().is_some_and(subdirectory));
    // `jdix lock` records such a directory of an archive as it is declared. Only
    // what needs that input fails, as [super::archives] has it.
    if bad_dir && kind == "tarball" && attrs["dir"].is_string() {
        return Err(Error::UnsupportedSource(id.into()));
    }
    if !sha256_sri(nar_hash)
        || bad_dir
        || ["lastModified", "revCount"]
            .iter()
            .any(|key| attrs.get(*key).is_some_and(|v| !v.is_u64()))
    {
        return Err(invalid());
    }
    let location = if kind == "tarball" {
        let url = text("url")?;
        if !https_url(url) {
            return Err(Error::UnsupportedSource(id.into()));
        }
        if attrs.get("rev").is_some_and(|rev| !rev.is_string()) {
            return Err(invalid());
        }
        Location::Tarball { url: url.into() }
    } else {
        let (forge, default) = match kind {
            "github" => (Forge::Github, "github.com"),
            "gitlab" => (Forge::Gitlab, "gitlab.com"),
            "sourcehut" => (Forge::Sourcehut, "git.sr.ht"),
            _ => unreachable!(),
        };
        if !attrs.contains_key("rev") {
            return Err(unlocked());
        }
        let owner = text("owner")?;
        let repo = text("repo")?;
        let rev = text("rev")?;
        let host = attrs.get("host").map(|_| text("host")).transpose()?;
        if !forge.valid_owner(owner)
            || !component(repo)
            || rev.len() != 40
            || !rev
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || host.is_some_and(|host| !hostname(host))
        {
            return Err(invalid());
        }
        Location::Forge {
            forge,
            host: host.filter(|host| *host != default).map(String::from),
            owner: owner.into(),
            repo: repo.into(),
            rev: rev.into(),
        }
    };
    Ok(FetchPin {
        location,
        nar_hash: nar_hash.into(),
    })
}

pub(super) fn parse_git(id: &str, attrs: &wire::Attrs) -> Result<FetchPin, Error> {
    let invalid = || Error::InvalidSource(id.into());
    let unsupported = |feature| Error::UnsupportedFeature {
        node: id.into(),
        feature,
    };
    let flag = |key: &str| match attrs.get(key) {
        None => Ok(false),
        Some(value) => value.as_bool().ok_or_else(invalid),
    };
    for key in attrs.keys() {
        match key.as_str() {
            "type" | "url" | "rev" | "ref" | "narHash" | "dir" | "lastModified" | "revCount"
            | "shallow" | "allRefs" | "submodules" | "lfs" | "exportIgnore" => {}
            "verifyCommit" | "keytype" | "publicKey" | "publicKeys" => {
                return Err(unsupported("git commit signature verification"));
            }
            _ => return Err(Error::UnsupportedSource(id.into())),
        }
    }
    if !attrs.contains_key("rev") || !attrs.contains_key("narHash") {
        return Err(Error::Unlocked(id.into()));
    }
    let text = |key| attrs.get(key).and_then(|v| v.as_str()).ok_or_else(invalid);
    let number = |key| {
        attrs
            .get(key)
            .map(|v| v.as_u64().ok_or_else(invalid))
            .transpose()
    };
    let url = text("url")?;
    let rev = text("rev")?;
    let nar_hash = text("narHash")?;
    let shallow = flag("shallow")?;
    let submodules = flag("submodules")?;
    let last_modified = number("lastModified")?;
    let rev_count = number("revCount")?;
    flag("allRefs")?;
    if !super::source::revision(rev)
        || !sha256_sri(nar_hash)
        || attrs.get("ref").is_some_and(|r| !r.is_string())
        || attrs
            .get("dir")
            .is_some_and(|dir| !dir.as_str().is_some_and(subdirectory))
        // Nix rejects a shallow fetch whose result lacks a locked revCount.
        || (shallow && rev_count.is_some())
    {
        return Err(invalid());
    }
    if flag("lfs")? {
        return Err(unsupported("git LFS"));
    }
    if flag("exportIgnore")? {
        return Err(unsupported("git export-ignore filtering"));
    }
    // The server never sees a directory that the URL repeats.
    let dir = attrs.get("dir").and_then(|v| v.as_str());
    let url = super::git::without_directory(url, dir)
        .ok_or_else(|| unsupported("git URL whose dir option differs from the locked dir"))?;
    if !(https_url(url) && !url.contains('?')) && !file_url(url) {
        return Err(unsupported(
            "git URL must be HTTPS or absolute file:// without credentials, query or fragment",
        ));
    }
    if submodules && file_url(url) {
        return Err(unsupported("git+file submodules"));
    }
    Ok(FetchPin {
        location: Location::Git {
            url: url.into(),
            rev: rev.into(),
            shallow,
            submodules,
            last_modified,
            rev_count,
        },
        nar_hash: nar_hash.into(),
    })
}

pub(super) fn hostname(host: &str) -> bool {
    host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

// Require an explicit HTTPS authority without credentials. The caller's
// transport remains responsible for redirects and certificate checks.
pub(super) fn https_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    url.len() <= 4096
        && !authority.is_empty()
        && !authority.contains('@')
        && !url.contains('#')
        && url.bytes().all(|b| b.is_ascii_graphic())
}

// Require an absolute local path without authority, query or fragment.
pub(super) fn file_url(url: &str) -> bool {
    let Some(path) = url.strip_prefix("file://") else {
        return false;
    };
    url.len() <= 4096
        && path.starts_with('/')
        && !url.contains('?')
        && !url.contains('#')
        && !url.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f)
}
