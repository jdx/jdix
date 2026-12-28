//! Fetches that an evaluated expression locks itself, as Nix permits in
//! pure evaluation mode. Nothing is fetched unless the caller supplies a
//! [LockedFetcher], and then only when evaluation forces the call.

use jdix_core::redact;
use std::fmt;

/// A request that pure Nix would fetch. Each one names an immutable source:
/// a full GitHub or Git commit, or an HTTPS tarball or file with a pinned
/// NAR hash.
///
/// Every field comes from evaluated code. Treat the request as untrusted
/// input to a transport: check the URL and bound the transfer. Send a
/// credential only to the exact host and port that the user configured it
/// for, and never forward it on a redirect: an untrusted expression can
/// make any request to that host with it. The evaluator checks the returned
/// NAR against any hash the expression gave before it reads a single file.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum LockedFetch {
    /// `builtins.fetchTree { type = "github"; owner; repo; rev; }`, fetched
    /// from github.com as `https://github.com/<owner>/<repo>/archive/<rev>.tar.gz`.
    /// `rev` is a full lowercase SHA-1 commit. Without `nar_hash` the
    /// commit is the only lock, as in Nix: only HTTPS to github.com
    /// authenticates the archive. `builtins.getFlake` of a full commit and
    /// GitHub inputs in that flake's lock make the same request.
    GitHub {
        owner: String,
        repo: String,
        rev: String,
        nar_hash: Option<String>,
    },
    /// `builtins.fetchTarball { url; sha256; }` or
    /// `builtins.fetchTree { type = "tarball"; url; narHash; }`. The URL is
    /// HTTPS and the hash a SHA-256 SRI of the unpacked tree's NAR.
    /// `builtins.getFlake` of an HTTPS URL with a `narHash` parameter makes
    /// the same request without its `narHash` and `dir` parameters.
    Tarball { url: String, nar_hash: String },
    /// `builtins.fetchTree { type = "file"; url; narHash; }`. The URL is
    /// HTTPS and the hash a SHA-256 SRI of a NAR holding the downloaded
    /// bytes as one non-executable regular file, never unpacked.
    File { url: String, nar_hash: String },
    /// `builtins.fetchurl { url; sha256; }`. The URL is HTTPS and `sha256`
    /// is a SHA-256 SRI of the raw downloaded file bytes (flat hash, not
    /// NAR). The returned [FetchedArchive] wraps those bytes as one
    /// non-executable regular file NAR.
    Url { url: String, sha256: String },
    /// `builtins.fetchTree { type = "git"; url; rev; ref = "HEAD"; shallow = true; }`,
    /// or `builtins.fetchGit` of a full `rev`, for an HTTPS repository on
    /// GitHub.com, GitLab.com, Codeberg.org or git.sr.ht.
    /// Fetch only `rev`, without LFS. Its commit ID authenticates the tree.
    /// `last_modified` is the committer time.
    ///
    /// `submodules` asks for the tree with every submodule checked out,
    /// recursively, at the commit its parent tree names. Those commit IDs
    /// authenticate the submodules. Their URLs come from `.gitmodules`, so
    /// they are as untrusted as this request. Return an error rather than
    /// a tree with a submodule left out.
    Git {
        url: String,
        rev: String,
        nar_hash: Option<String>,
        submodules: bool,
    },
}

impl LockedFetch {
    /// Construct a [LockedFetch::Git] with `nar_hash` unset and `submodules`
    /// set to `false`.
    #[must_use]
    pub fn git(url: impl Into<String>, rev: impl Into<String>) -> Self {
        Self::Git {
            url: url.into(),
            rev: rev.into(),
            nar_hash: None,
            submodules: false,
        }
    }

    /// Set `nar_hash` on [LockedFetch::Git] or [LockedFetch::GitHub]. Has no
    /// effect on other variants.
    #[must_use]
    pub fn with_nar_hash(mut self, nar_hash: Option<String>) -> Self {
        match &mut self {
            Self::Git {
                nar_hash: field, ..
            }
            | Self::GitHub {
                nar_hash: field, ..
            } => *field = nar_hash,
            _ => {}
        }
        self
    }

    /// Set `submodules` on [LockedFetch::Git]. Has no effect on other variants.
    #[must_use]
    pub fn with_submodules(mut self, submodules: bool) -> Self {
        if let Self::Git {
            submodules: field, ..
        } = &mut self
        {
            *field = submodules;
        }
        self
    }

    /// The SHA-256 SRI NAR hash the expression pinned, if any.
    pub fn nar_hash(&self) -> Option<&str> {
        match self {
            Self::GitHub { nar_hash, .. } | Self::Git { nar_hash, .. } => nar_hash.as_deref(),
            Self::Tarball { nar_hash, .. } | Self::File { nar_hash, .. } => Some(nar_hash),
            Self::Url { .. } => None,
        }
    }

    /// The SHA-256 SRI flat file hash the expression pinned, if any.
    pub fn flat_hash(&self) -> Option<&str> {
        match self {
            Self::Url { sha256, .. } => Some(sha256),
            _ => None,
        }
    }

    /// The HTTPS URL Nix 2.36 downloads for this request, or the
    /// repository for Git.
    pub fn url(&self) -> String {
        match self {
            Self::GitHub {
                owner, repo, rev, ..
            } => format!("https://github.com/{owner}/{repo}/archive/{rev}.tar.gz"),
            Self::Tarball { url, .. }
            | Self::File { url, .. }
            | Self::Url { url, .. }
            | Self::Git { url, .. } => url.clone(),
        }
    }
}

/// For messages: what may be a secret in the URL is left out. Two different
/// requests can have the same text.
impl fmt::Display for LockedFetch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GitHub {
                owner, repo, rev, ..
            } => write!(f, "github:{owner}/{repo}/{rev}"),
            Self::Tarball { url, .. } => f.write_str(&redact::url(url)),
            Self::File { url, .. } => write!(f, "file+{}", redact::url(url)),
            Self::Url { url, .. } => write!(f, "url+{}", redact::url(url)),
            Self::Git {
                url,
                rev,
                submodules,
                ..
            } => {
                let submodules = if *submodules { "&submodules=1" } else { "" };
                write!(f, "git+{}?rev={rev}{submodules}", redact::url(url))
            }
        }
    }
}

impl fmt::Debug for LockedFetch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::GitHub { .. } => "GitHub",
            Self::Tarball { .. } => "Tarball",
            Self::File { .. } => "File",
            Self::Url { .. } => "Url",
            Self::Git { .. } => "Git",
        };
        f.debug_struct(name)
            .field("request", &self.to_string())
            .field("nar_hash", &self.nar_hash())
            .field("flat_hash", &self.flat_hash())
            .finish()
    }
}

/// The unpacked tree for one [LockedFetch].
pub struct FetchedArchive<'a> {
    /// The complete uncompressed NAR of the unpacked tree. For
    /// [LockedFetch::File], a NAR of one non-executable regular file.
    pub nar: &'a [u8],
    /// The SHA-256 SRI of `nar`. The evaluator recomputes it.
    pub nar_hash: &'a str,
    /// The newest modification time of any archive entry, in Unix seconds.
    /// Nix reports it as `lastModified` unless a tarball request names one.
    /// For Git, the commit's committer time. Ignored for a file.
    pub last_modified: u64,
}

/// Caller-supplied access to locked sources during evaluation.
///
/// Called at most once per distinct request in an evaluation, only when the
/// call is forced. Return an error to refuse a request or to stay offline.
/// Errors are final: evaluation stops and `builtins.tryEval` cannot catch
/// them. A fetcher must return the same bytes for the same request, and
/// those bytes must stay borrowed for the evaluation's lifetime.
///
/// Evaluation runs on its own worker thread with a larger stack, so `fetch`
/// is called from that thread, not the caller's. Thread-local state such as
/// an async runtime context is not available there; capture what the
/// fetcher needs when it is built.
pub trait LockedFetcher: Sync {
    fn fetch(&self, request: &LockedFetch) -> Result<FetchedArchive<'_>, String>;
}
