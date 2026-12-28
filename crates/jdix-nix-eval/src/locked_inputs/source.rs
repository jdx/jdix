use super::{Error, wire};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Forge {
    Github,
    Gitlab,
    Sourcehut,
    /// A Git tree fetched over HTTPS from GitHub, not a forge archive.
    GithubGit,
    /// A Git tree from another HTTPS host or a local `file://` repository.
    Git,
    /// A pinned channel archive on releases.nixos.org. The corresponding
    /// download location is [super::Location::Tarball].
    NixosReleases,
    /// A literal full commit GitHub archive without revision metadata.
    GithubTarball,
    /// An immutable nixpkgs-weekly release from api.flakehub.com.
    FlakeHub,
    /// An immutable link that a server gave for a movable archive, on any
    /// other HTTPS host. The corresponding download location is
    /// [super::Location::Tarball].
    Tarball,
    /// An immutable cached source identified by its verified NAR alone.
    CachedPath,
    /// A raw, non-flake JSON file on GitHub.
    GithubFile,
    /// A non-flake file at any other HTTPS URL. The NAR hash alone pins it.
    File,
    /// The null device as a non-flake file, always empty. Never open it.
    EmptyFile,
}

impl Forge {
    /// Whether the source is one regular file rather than a tree.
    pub fn is_file(self) -> bool {
        matches!(self, Self::GithubFile | Self::File | Self::EmptyFile)
    }

    pub(super) fn valid_owner(self, owner: &str) -> bool {
        match self {
            Self::Github => component(owner),
            Self::Gitlab => owner
                .split("%2F")
                .flat_map(|s| s.split("%2f"))
                .all(component),
            Self::Sourcehut => owner.strip_prefix('~').is_some_and(component),
            Self::GithubGit => github_owner(owner),
            Self::Git
            | Self::NixosReleases
            | Self::GithubTarball
            | Self::FlakeHub
            | Self::Tarball
            | Self::CachedPath
            | Self::GithubFile
            | Self::File
            | Self::EmptyFile => false, // Release paths have their own grammar.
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
    /// The literal GitLab host from the lock, or `None` when the lock has none.
    /// Always `None` for other sources. As in Nix, an explicit `gitlab.com`
    /// is not the same declaration as an omitted host.
    pub host: Option<String>,
    /// GitLab subgroup separators stay percent-encoded as supplied by the lock.
    /// For NixOS releases, the channel. For FlakeHub, the organization.
    /// For a cached store path, the indirect registry ID.
    pub owner: String,
    /// For NixOS releases, the release path relative to the host. For
    /// FlakeHub, `PROJECT/VERSION/UUID/source.tar.gz` below the
    /// organization, without the query Nix may add. For a cached
    /// store path, the logical store identity. Never open this path.
    /// For raw GitHub files, the exact URL path after the owner.
    /// For [Forge::File], the literal URL from the lock.
    /// For the null device, the literal `file:` URL from the lock.
    /// For [Forge::Tarball], the literal URL from the lock.
    /// For [Forge::Git], the repository URL from the lock, without a `?dir=`
    /// that repeats `dir`.
    pub repo: String,
    /// Full revision from the lock or the GitHub archive URL. Empty for cached
    /// paths, and for files and tarballs without a revision.
    pub rev: String,
    /// Canonical SHA-256 SRI of the entire expected NAR, including when
    /// `dir` selects a flake below the repository root.
    pub nar_hash: String,
    /// The directory of the flake below the source, exactly as the lock spells
    /// it. Nix keeps that spelling in `outPath`. See [Source::directory].
    pub dir: Option<String>,
    pub last_modified: Option<u64>,
    pub rev_count: Option<u64>,
    pub submodules: bool,
}

impl Source {
    /// Construct a locked source pin with optional fields unset and
    /// `submodules` set to `false`.
    #[must_use]
    pub fn new(
        forge: Forge,
        owner: impl Into<String>,
        repo: impl Into<String>,
        rev: impl Into<String>,
        nar_hash: impl Into<String>,
    ) -> Self {
        Self {
            forge,
            host: None,
            owner: owner.into(),
            repo: repo.into(),
            rev: rev.into(),
            nar_hash: nar_hash.into(),
            dir: None,
            last_modified: None,
            rev_count: None,
            submodules: false,
        }
    }

    /// Set [Self::host].
    #[must_use]
    pub fn with_host(mut self, host: impl Into<String>) -> Self {
        self.host = Some(host.into());
        self
    }

    /// Set [Self::dir].
    #[must_use]
    pub fn with_dir(mut self, dir: impl Into<String>) -> Self {
        self.dir = Some(dir.into());
        self
    }

    /// Set [Self::last_modified].
    #[must_use]
    pub fn with_last_modified(mut self, last_modified: u64) -> Self {
        self.last_modified = Some(last_modified);
        self
    }

    /// Set [Self::rev_count].
    #[must_use]
    pub fn with_rev_count(mut self, rev_count: u64) -> Self {
        self.rev_count = Some(rev_count);
        self
    }

    /// Set [Self::submodules].
    #[must_use]
    pub fn with_submodules(mut self, submodules: bool) -> Self {
        self.submodules = submodules;
        self
    }

    #[cfg(feature = "verified-sources")]
    pub(crate) fn is_github_tree(&self) -> bool {
        self.forge == Forge::Github
            && self.host.is_none()
            && github_owner(&self.owner)
            && self.repo.len() <= 100
            && component(&self.repo)
            && revision(&self.rev)
            && !self.rev.bytes().all(|b| b == b'0')
            && self.last_modified.is_some_and(|t| i64::try_from(t).is_ok())
            && self.dir.is_none()
            && self.rev_count.is_none()
    }

    /// The normalized path of the flake below the source, empty for its root.
    pub fn directory(&self) -> String {
        // A source without a valid directory cannot be parsed from a lock.
        let dir = self.dir.as_deref().unwrap_or_default();
        flake_directory(dir).unwrap_or_else(|| dir.into())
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
            "sourcehut" => Forge::Sourcehut,
            "git" => return super::git::source(id, attrs),
            _ => return Err(unsupported()),
        };
        // Do not discard fetcher options that can change the source tree.
        // Only GitLab pins carry their host. A GitHub or SourceHut pin is
        // identified by its owner, repository and revision on the default host.
        if attrs.keys().any(|key| match key.as_str() {
            "type" | "owner" | "repo" | "rev" | "narHash" | "dir" | "lastModified" | "revCount" => {
                false
            }
            "host" => forge != Forge::Gitlab,
            _ => true,
        }) {
            return Err(unsupported());
        }
        if !attrs.contains_key("rev") || !attrs.contains_key("narHash") {
            return Err(unlocked());
        }
        let owner = text("owner")?;
        let repo = text("repo")?;
        let rev = text("rev")?;
        let nar_hash = text("narHash")?;
        let dir = attrs.get("dir").map(|_| text("dir")).transpose()?;
        let host = attrs.get("host").map(|_| text("host")).transpose()?;
        if !forge.valid_owner(owner)
            || !component(repo)
            || !revision(rev)
            || !sha256_sri(nar_hash)
            || dir.is_some_and(|path| !subdirectory(path))
            || host.is_some_and(|host| !super::fetch::hostname(host))
        {
            return Err(invalid());
        }
        Ok(Self {
            forge,
            host: host.map(String::from),
            owner: owner.into(),
            repo: repo.into(),
            rev: rev.into(),
            nar_hash: nar_hash.into(),
            dir: dir.map(String::from),
            last_modified: number("lastModified")?,
            rev_count: number("revCount")?,
            submodules: false,
        })
    }
}

pub(super) fn component(part: &str) -> bool {
    !matches!(part, "" | "." | "..")
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
}

/// A revision that can name a commit.
pub(super) fn commit(rev: &str) -> bool {
    revision(rev) && !rev.bytes().all(|b| b == b'0')
}

pub(super) fn revision(rev: &str) -> bool {
    rev.len() == 40
        && rev
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Normalize the directory in a flake reference, as in `?dir=/flakes/tool`.
///
/// Nix 2.36 reads it below the source even with a leading slash, and ignores
/// empty and `.` components. This refuses every `..`, also one that would stay
/// inside the source, and the empty string.
pub fn flake_directory(dir: &str) -> Option<String> {
    if dir.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for part in dir.split('/') {
        match part {
            "" | "." => {}
            part if component(part) => parts.push(part),
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

pub(super) fn subdirectory(path: &str) -> bool {
    flake_directory(path).is_some()
}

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
