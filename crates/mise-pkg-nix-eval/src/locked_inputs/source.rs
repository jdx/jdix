use super::{Error, wire};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Forge {
    Github,
    Gitlab,
    /// A Git tree fetched over HTTPS from GitHub, not a forge archive.
    GithubGit,
    /// A pinned channel archive on releases.nixos.org. The corresponding
    /// download location is [super::Location::Tarball].
    NixosReleases,
    /// A literal full commit GitHub archive without revision metadata.
    GithubTarball,
    /// An immutable nixpkgs-weekly release from api.flakehub.com.
    FlakeHub,
    /// An immutable cached source identified by its verified NAR alone.
    CachedPath,
    /// A raw, non-flake JSON file on GitHub.
    GithubFile,
}

impl Forge {
    pub(super) fn valid_owner(self, owner: &str) -> bool {
        match self {
            Self::Github => component(owner),
            Self::Gitlab => owner
                .split("%2F")
                .flat_map(|s| s.split("%2f"))
                .all(component),
            Self::GithubGit => github_owner(owner),
            Self::NixosReleases
            | Self::GithubTarball
            | Self::FlakeHub
            | Self::CachedPath
            | Self::GithubFile => false, // Release paths have their own grammar.
        }
    }
}

pub(super) fn github_owner(owner: &str) -> bool {
    !owner.is_empty()
        && owner.len() <= 39
        && !owner.starts_with('-')
        && !owner.ends_with('-')
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// A declared source pin, never proof of source contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub forge: Forge,
    /// GitLab subgroup separators stay percent-encoded as supplied by the lock.
    /// For NixOS releases, the channel. For FlakeHub, the organization.
    /// For a cached store path, the indirect registry ID.
    pub owner: String,
    /// For NixOS releases, the release path relative to the host. For
    /// FlakeHub, the versioned key below nixpkgs-weekly. For a cached
    /// store path, the logical store identity. Never open this path.
    /// For raw GitHub files, the exact URL path after the owner.
    pub repo: String,
    /// Full revision from the lock or the GitHub archive URL. Empty
    /// for raw files and cached paths without a revision.
    pub rev: String,
    /// Canonical SHA-256 SRI of the entire expected NAR, including when
    /// `dir` selects a flake below the repository root.
    pub nar_hash: String,
    pub dir: Option<String>,
    pub last_modified: Option<u64>,
    pub rev_count: Option<u64>,
}

impl Source {
    #[cfg(feature = "verified-sources")]
    pub(crate) fn is_github_tree(&self) -> bool {
        self.forge == Forge::Github
            && github_owner(&self.owner)
            && self.repo.len() <= 100
            && component(&self.repo)
            && revision(&self.rev)
            && !self.rev.bytes().all(|b| b == b'0')
            && self.last_modified.is_some_and(|t| i64::try_from(t).is_ok())
            && self.dir.is_none()
            && self.rev_count.is_none()
    }

    pub(super) fn parse(id: &str, node: &wire::Node) -> Result<Self, Error> {
        let invalid = || Error::InvalidSource(id.into());
        let unlocked = || Error::Unlocked(id.into());
        let unsupported = || Error::UnsupportedSource(id.into());
        let attrs = node.locked.as_ref().ok_or_else(unlocked)?;
        let text = |key| attrs.get(key).and_then(|v| v.as_str()).ok_or_else(invalid);
        let number = |key| {
            attrs
                .get(key)
                .map(|v| v.as_u64().ok_or_else(invalid))
                .transpose()
        };
        // Original declarations may be indirect and never supply pin fields.
        if node
            .original
            .as_ref()
            .and_then(|a| a.get("type"))
            .and_then(|v| v.as_str())
            .is_none_or(str::is_empty)
        {
            return Err(Error::InvalidLock);
        }
        let forge = match text("type")? {
            #[cfg(feature = "verified-sources")]
            "path" => return super::cached_path::source(id, node),
            "file" => return super::file::source(id, node),
            "tarball" => return super::archives::source(id, attrs),
            "github" => Forge::Github,
            "gitlab" => Forge::Gitlab,
            "git" => return super::git::source(id, attrs),
            _ => return Err(unsupported()),
        };
        // Do not discard fetcher options that can change the source tree.
        if attrs.keys().any(|key| {
            !matches!(
                key.as_str(),
                "type" | "owner" | "repo" | "rev" | "narHash" | "dir" | "lastModified" | "revCount"
            )
        }) {
            return Err(unsupported());
        }
        if !attrs.contains_key("rev") || !attrs.contains_key("narHash") {
            return Err(unlocked());
        }
        let owner = text("owner")?;
        let repo = text("repo")?;
        let rev = text("rev")?;
        let nar_hash = nar_hash_sri(text("narHash")?).ok_or_else(invalid)?;
        let dir = attrs.get("dir").map(|_| text("dir")).transpose()?;
        if !forge.valid_owner(owner)
            || !component(repo)
            || !revision(rev)
            || dir.is_some_and(|path| !subdirectory(path))
        {
            return Err(invalid());
        }
        Ok(Self {
            forge,
            owner: owner.into(),
            repo: repo.into(),
            rev: rev.into(),
            nar_hash,
            dir: dir.map(String::from),
            last_modified: number("lastModified")?,
            rev_count: number("revCount")?,
        })
    }
}

pub(super) fn component(part: &str) -> bool {
    !matches!(part, "" | "." | "..")
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
}

pub(super) fn revision(rev: &str) -> bool {
    rev.len() == 40
        && rev
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub(super) fn subdirectory(path: &str) -> bool {
    path.split('/').all(component)
}

/// A lock's narHash, in the canonical SRI form that Nix reports and that
/// fetched sources are checked against. Nix 2.36 accepts only SHA-256 SRI
/// here, decoded like its other Base64 digests: up to the first `=`,
/// ignoring leftover bits. So `sha256-<digest>=io` names `sha256-<digest>=`.
/// Without verified sources nothing is checked, and only the canonical
/// form is accepted.
pub(crate) fn nar_hash_sri(hash: &str) -> Option<String> {
    if !hash.starts_with("sha256-") {
        return None;
    }
    #[cfg(feature = "verified-sources")]
    {
        use mise_pkg_store::derivation::FixedHash;
        let hash = FixedHash::parse_sha256(hash, None, Some("recursive")).ok()?;
        Some(hash.sri())
    }
    #[cfg(not(feature = "verified-sources"))]
    sha256_sri(hash).then(|| hash.to_owned())
}

/// A canonical SHA-256 SRI hash, as this library records one.
pub(crate) fn sha256_sri(hash: &str) -> bool {
    let Some(digest) = hash.strip_prefix("sha256-") else {
        return false;
    };
    // 32 bytes encode as 42 full sextets, four bits and one padding byte.
    // The final sextet must have its low two bits clear.
    let bytes = digest.as_bytes();
    bytes.len() == 44
        && bytes[43] == b'='
        && b"AEIMQUYcgkosw048".contains(&bytes[42])
        && bytes[..42]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"+/".contains(b))
}
