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
}

impl Forge {
    pub(super) fn valid_owner(self, owner: &str) -> bool {
        match self {
            Self::Github => component(owner),
            Self::Gitlab => owner
                .split("%2F")
                .flat_map(|s| s.split("%2f"))
                .all(component),
            Self::GithubGit => {
                !owner.is_empty()
                    && owner.len() <= 39
                    && !owner.starts_with('-')
                    && !owner.ends_with('-')
                    && owner
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            }
            Self::NixosReleases => false, // Release paths have their own grammar.
        }
    }
}

/// A declared source pin, never proof of source contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub forge: Forge,
    /// GitLab subgroup separators stay percent-encoded as supplied by the lock.
    /// For [Forge::NixosReleases], the channel name.
    pub owner: String,
    /// For [Forge::NixosReleases], the exact release path relative to the host.
    pub repo: String,
    pub rev: String,
    /// Canonical SHA-256 SRI of the entire expected NAR, including when
    /// `dir` selects a flake below the repository root.
    pub nar_hash: String,
    pub dir: Option<String>,
    pub last_modified: Option<u64>,
    pub rev_count: Option<u64>,
}

impl Source {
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
            "tarball" => return super::release::source(id, attrs),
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
        let nar_hash = text("narHash")?;
        let dir = attrs.get("dir").map(|_| text("dir")).transpose()?;
        if !forge.valid_owner(owner)
            || !component(repo)
            || !revision(rev)
            || !sha256_sri(nar_hash)
            || dir.is_some_and(|path| !subdirectory(path))
        {
            return Err(invalid());
        }
        Ok(Self {
            forge,
            owner: owner.into(),
            repo: repo.into(),
            rev: rev.into(),
            nar_hash: nar_hash.into(),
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

pub(super) fn sha256_sri(hash: &str) -> bool {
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
