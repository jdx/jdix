//! Snapshot a local flake. A Git worktree contributes only the files in its
//! index, as upstream does, and the snapshot is bound to HEAD only when its
//! tree matches HEAD's tree exactly. The index is read with gix in isolated
//! mode: no Git configuration, filters, hooks or `git` executable.
use crate::flakeref::FlakeRef;
use crate::{Error, Reporter, Result};
use gix::objs::{
    Kind, Tree, WriteTo, compute_hash,
    tree::{Entry as GitEntry, EntryKind},
};
use mise_pkg_nix_build::LocalFlake;
use mise_pkg_store::source::{Entry, LargeSource};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct GitInfo {
    pub rev: String,
    pub dirty: bool,
    pub rev_count: Option<u64>,
    pub reference: Option<String>,
}

/// A local flake, snapshotted.
pub struct Flake {
    pub snapshot: LocalFlake,
    /// The snapshot root: the Git worktree or the flake directory.
    pub root: PathBuf,
    /// `dir` relative to `root`, slash-separated, or empty.
    pub flake_dir: String,
    pub git: Option<GitInfo>,
    pub last_modified: u64,
}

impl Flake {
    /// The resolved URL, as upstream prints it in messages.
    pub fn url(&self) -> String {
        let dir = if self.flake_dir.is_empty() {
            String::new()
        } else {
            format!("?dir={}", self.flake_dir)
        };
        match &self.git {
            Some(_) => format!("git+file://{}{dir}", self.root.display()),
            None => format!("path:{}{dir}", self.root.display()),
        }
    }

    /// The locked URL: with `ref` and `rev` for a clean Git tree, with
    /// `lastModified` and `narHash` for a path.
    pub fn locked_url(&self) -> String {
        let mut query = Vec::new();
        match &self.git {
            Some(git) if !git.dirty => {
                if !self.flake_dir.is_empty() {
                    query.push(format!("dir={}", self.flake_dir));
                }
                if let Some(r) = &git.reference {
                    query.push(format!("ref={r}"));
                }
                query.push(format!("rev={}", git.rev));
            }
            Some(_) => {
                if !self.flake_dir.is_empty() {
                    query.push(format!("dir={}", self.flake_dir));
                }
            }
            None => {
                if !self.flake_dir.is_empty() {
                    query.push(format!("dir={}", self.flake_dir));
                }
                query.push(format!("lastModified={}", self.last_modified));
                query.push(format!(
                    "narHash={}",
                    self.snapshot.nar_hash().replace('=', "%3D")
                ));
            }
        }
        let base = match &self.git {
            Some(_) => format!("git+file://{}", self.root.display()),
            None => format!("path:{}", self.root.display()),
        };
        if query.is_empty() {
            base
        } else {
            format!("{base}?{}", query.join("&"))
        }
    }

    /// The `locked` attributes of `flake metadata --json`.
    pub fn locked_json(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("__final".into(), true.into());
        m.insert("lastModified".into(), self.last_modified.into());
        m.insert("narHash".into(), self.snapshot.nar_hash().into());
        match &self.git {
            Some(git) if !git.dirty => {
                if let Some(r) = &git.reference {
                    m.insert("ref".into(), r.clone().into());
                }
                m.insert("rev".into(), git.rev.clone().into());
                if let Some(n) = git.rev_count {
                    m.insert("revCount".into(), n.into());
                }
                m.insert("type".into(), "git".into());
                m.insert(
                    "url".into(),
                    format!("file://{}", self.root.display()).into(),
                );
            }
            Some(git) => {
                m.insert("dirtyRev".into(), format!("{}-dirty", git.rev).into());
                m.insert(
                    "dirtyShortRev".into(),
                    format!("{}-dirty", &git.rev[..7]).into(),
                );
                m.insert("type".into(), "git".into());
                m.insert(
                    "url".into(),
                    format!("file://{}", self.root.display()).into(),
                );
            }
            None => {
                m.insert("path".into(), self.root.display().to_string().into());
                m.insert("type".into(), "path".into());
            }
        }
        if !self.flake_dir.is_empty() {
            m.insert("dir".into(), self.flake_dir.clone().into());
        }
        serde_json::Value::Object(m)
    }

    /// The `original` attributes.
    pub fn original_json(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        if !self.flake_dir.is_empty() {
            m.insert("dir".into(), self.flake_dir.clone().into());
        }
        match &self.git {
            Some(_) => {
                m.insert("type".into(), "git".into());
                m.insert(
                    "url".into(),
                    format!("file://{}", self.root.display()).into(),
                );
            }
            None => {
                m.insert("path".into(), self.root.display().to_string().into());
                m.insert("type".into(), "path".into());
            }
        }
        serde_json::Value::Object(m)
    }
}

/// Find and snapshot a local flake.
/// Snapshot a local flake. `warn_dirty` reports a dirty Git tree.
pub fn open(report: &dyn Reporter, warn_dirty: bool, flake: &FlakeRef) -> Result<Flake> {
    let (path, git) = match flake {
        FlakeRef::Local { path, git } => (path, *git),
        FlakeRef::Indirect { id, .. } => {
            return Err(Error::Unsupported(format!(
                "flake registry lookups yet: '{id}'"
            )));
        }
        FlakeRef::GitHub { owner, repo, .. } => {
            return Err(Error::Unsupported(format!(
                "remote flakes as the installable yet: 'github:{owner}/{repo}'; clone it and use a local path"
            )));
        }
        FlakeRef::Other(text) => {
            return Err(Error::Unsupported(format!("the flake reference '{text}'")));
        }
    };
    let start = std::path::absolute(path)?;
    let start = start.canonicalize().map_err(|err| {
        Error::msg(format!(
            "getting status of \"{}\": {}",
            start.display(),
            io_reason(&err)
        ))
    })?;
    let repo_root = git_root(&start);
    // Upstream searches parent directories for flake.nix, up to the Git root.
    let mut dir = start.clone();
    while !dir.join("flake.nix").is_file() {
        let at_limit = repo_root.as_deref() == Some(dir.as_path());
        match dir.parent() {
            Some(parent) if !at_limit => dir = parent.to_owned(),
            _ => {
                return Err(Error::msg(format!(
                    "path '{}' does not contain a 'flake.nix', searching up",
                    start.display()
                )));
            }
        }
    }
    let use_git = match git {
        Some(git) => git,
        None => repo_root.is_some(),
    };
    if use_git {
        let root = repo_root.ok_or_else(|| {
            Error::msg(format!(
                "'{}' is not part of a Git repository",
                dir.display()
            ))
        })?;
        open_git(report, warn_dirty, &root, &dir)
    } else {
        let snapshot = LocalFlake::snapshot(&dir, |_| true)?;
        let last_modified = newest_mtime(&dir);
        Ok(Flake {
            snapshot,
            root: dir,
            flake_dir: String::new(),
            git: None,
            last_modified,
        })
    }
}

/// The project a local path belongs to, as trust grants name it: the Git
/// worktree around it, else the nearest directory at or above it with a
/// `flake.nix`, else the directory itself. This is the [Flake::root] that
/// [open] reports for a flake there.
pub fn project_root(path: &Path) -> Result<PathBuf> {
    let start = std::path::absolute(path)?.canonicalize().map_err(|err| {
        Error::msg(format!(
            "getting status of \"{}\": {}",
            path.display(),
            io_reason(&err)
        ))
    })?;
    if let Some(root) = git_root(&start) {
        return Ok(root);
    }
    Ok(start
        .ancestors()
        .find(|dir| dir.join("flake.nix").is_file())
        .unwrap_or(&start)
        .to_owned())
}

fn io_reason(err: &std::io::Error) -> String {
    match err.kind() {
        std::io::ErrorKind::NotFound => "No such file or directory".into(),
        std::io::ErrorKind::PermissionDenied => "Permission denied".into(),
        _ => err.to_string(),
    }
}

fn git_root(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_owned)
}

fn newest_mtime(dir: &Path) -> u64 {
    fn walk(dir: &Path, newest: &mut u64, depth: u32) {
        if depth > 64 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.path().symlink_metadata() else {
                continue;
            };
            if let Ok(modified) = meta.modified()
                && let Ok(since) = modified.duration_since(std::time::UNIX_EPOCH)
            {
                *newest = (*newest).max(since.as_secs());
            }
            if meta.is_dir() {
                walk(&entry.path(), newest, depth + 1);
            }
        }
    }
    let mut newest = 0;
    walk(dir, &mut newest, 0);
    newest
}

fn open_git(report: &dyn Reporter, warn_dirty: bool, root: &Path, dir: &Path) -> Result<Flake> {
    let repo = gix::open_opts(root, gix::open::Options::isolated())
        .map_err(|err| Error::msg(format!("opening Git repository {}: {err}", root.display())))?;
    let index = repo
        .index_or_empty()
        .map_err(|err| Error::msg(format!("reading Git index at {}: {err}", root.display())))?;
    if index.is_sparse() {
        return Err(Error::Unsupported("sparse Git indexes".into()));
    }
    let mut tracked = BTreeSet::new();
    let mut gitlinks = BTreeSet::new();
    let mut replaced_gitlink = false;
    for entry in index.entries() {
        let bytes: &[u8] = entry.path(&index).as_ref();
        let relative = Path::new(
            std::str::from_utf8(bytes)
                .map_err(|_| Error::msg("Git index contains a path that is not UTF-8"))?,
        );
        let kind = root
            .join(relative)
            .symlink_metadata()
            .ok()
            .map(|m| m.file_type());
        let gitlink = entry.mode == gix::index::entry::Mode::COMMIT;
        if gitlink {
            gitlinks.insert(relative.to_owned());
            replaced_gitlink |= kind.is_some_and(|k| !k.is_dir());
        }
        if kind.is_some_and(|k| gitlink || k.is_file() || k.is_symlink()) {
            tracked.extend(relative.ancestors().map(Path::to_owned));
        }
    }
    let flake_dir = dir
        .strip_prefix(root)
        .map_err(|_| Error::msg("flake directory is outside its Git repository"))?
        .to_owned();
    if !tracked.contains(&flake_dir.join("flake.nix")) {
        return Err(Error::msg(format!(
            "Path '{}' in the repository \"{}\" is not tracked by Git.\nTo make it visible to Nix, run:\n\ngit -C \"{}\" add \"{}\"",
            flake_dir.join("flake.nix").display(),
            root.display(),
            root.display(),
            flake_dir.join("flake.nix").display()
        )));
    }
    let flake_dir_text = flake_dir
        .to_str()
        .ok_or_else(|| Error::msg("flake directory is not UTF-8"))?
        .to_owned();
    let snapshot = LocalFlake::snapshot_at_with_gitlinks(
        root,
        &flake_dir_text,
        |relative| tracked.contains(relative),
        &gitlinks,
    )?;

    let mut head = repo
        .head()
        .map_err(|err| Error::msg(format!("reading Git HEAD: {err}")))?;
    let reference = head.referent_name().map(|name| name.as_bstr().to_string());
    if head.is_unborn() {
        // No commit yet: the tree is necessarily dirty, with no revision.
        let last_modified = 0;
        if warn_dirty {
            report.warn(&format!("Git tree '{}' is dirty", root.display()));
        }
        return Ok(Flake {
            snapshot,
            root: root.to_owned(),
            flake_dir: flake_dir_text,
            git: None,
            last_modified,
        });
    }
    let commit = head
        .peel_to_commit()
        .map_err(|err| Error::msg(format!("reading Git HEAD: {err}")))?;
    if commit.id.kind() != gix::hash::Kind::Sha1 {
        return Err(Error::Unsupported("SHA-256 Git repositories".into()));
    }
    let rev = commit.id.to_string();
    let last_modified: u64 = commit
        .time()
        .map_err(|err| Error::msg(err.to_string()))?
        .seconds
        .try_into()
        .unwrap_or(0);
    let mut links = BTreeMap::new();
    if !gitlinks.is_empty() {
        let tree = commit.tree().map_err(git)?;
        for path in &gitlinks {
            if let Some(oid) = head_gitlink(&tree, path)? {
                links.insert(path.as_os_str().as_encoded_bytes().to_vec(), oid);
            }
        }
    }
    let head_tree = commit
        .tree_id()
        .map_err(|e| Error::msg(e.to_string()))?
        .detach();
    let source = snapshot.source()?;
    let clean = !replaced_gitlink && tree_id(&source, &links)? == head_tree;
    drop(source);
    let (snapshot, git) = if clean {
        let rev_count = revision_count(&repo, &commit)?;
        (
            snapshot.with_git_revision(&rev, last_modified, rev_count)?,
            GitInfo {
                rev,
                dirty: false,
                rev_count,
                reference,
            },
        )
    } else {
        if warn_dirty {
            report.warn(&format!("Git tree '{}' is dirty", root.display()));
        }
        (
            snapshot.with_dirty_git_revision(&rev, last_modified)?,
            GitInfo {
                rev,
                dirty: true,
                rev_count: None,
                reference,
            },
        )
    };
    Ok(Flake {
        snapshot,
        root: root.to_owned(),
        flake_dir: flake_dir_text,
        git: Some(git),
        last_modified,
    })
}

fn git(err: impl std::fmt::Display) -> Error {
    Error::msg(format!("reading the Git repository: {err}"))
}

// A staged change can turn a submodule into the parent of another gitlink.
// Its commit lives in a separate object database, so descend through trees.
fn head_gitlink(root: &gix::Tree<'_>, path: &Path) -> Result<Option<gix::ObjectId>> {
    let mut parent = None;
    let mut components = path.iter().peekable();
    while let Some(name) = components.next() {
        let tree = parent.as_ref().unwrap_or(root);
        let Some(entry) = tree.lookup_entry_by_path(name).map_err(git)? else {
            return Ok(None);
        };
        let kind = entry.mode().kind();
        if components.peek().is_none() {
            return Ok((kind == EntryKind::Commit).then(|| entry.object_id()));
        }
        if kind != EntryKind::Tree {
            return Ok(None);
        }
        parent = Some(entry.object().map_err(git)?.try_into_tree().map_err(git)?);
    }
    Ok(None)
}

fn revision_count(repo: &gix::Repository, commit: &gix::Commit<'_>) -> Result<Option<u64>> {
    if repo.is_shallow().map_err(git)? {
        return Ok(None);
    }
    let mut count = 0u64;
    for info in commit.ancestors().all().map_err(git)? {
        info.map_err(git)?;
        count += 1;
    }
    Ok(Some(count))
}

// Fold the snapshot into a Git tree id, from the leaves up, without reading
// the host filesystem again.
fn tree_id(
    source: &LargeSource<'_>,
    links: &BTreeMap<Vec<u8>, gix::ObjectId>,
) -> Result<gix::ObjectId> {
    let hash = gix::hash::Kind::Sha1;
    let err = |e: &dyn std::fmt::Display| Error::msg(format!("hashing the Git tree: {e}"));
    let mut pending = BTreeMap::<Vec<u8>, Tree>::new();
    let mut entries: BTreeMap<Vec<u8>, Entry<'_>> = source
        .entries()
        .skip(1)
        .map(|(path, entry)| (path.to_vec(), entry))
        .collect();
    for path in links.keys() {
        let mut missing = path.clone();
        while !missing.is_empty() && !entries.contains_key(&missing) {
            entries.insert(missing.clone(), Entry::Directory);
            match missing.iter().rposition(|b| *b == b'/') {
                Some(i) => missing.truncate(i),
                None => break,
            }
        }
    }
    for (path, node) in entries.into_iter().rev() {
        let (parent, filename) = match path.iter().rposition(|&b| b == b'/') {
            Some(i) => (path[..i].to_vec(), path[i + 1..].to_vec()),
            None => (Vec::new(), path.clone()),
        };
        let (kind, oid) = match node {
            Entry::Directory if links.contains_key(&path) => (EntryKind::Commit, links[&path]),
            Entry::Directory => (
                EntryKind::Tree,
                hash_tree(pending.remove(&path).unwrap_or_default(), hash)?,
            ),
            Entry::Symlink { target } => (
                EntryKind::Link,
                compute_hash(hash, Kind::Blob, target).map_err(|e| err(&e))?,
            ),
            Entry::Regular {
                contents,
                executable,
            } => (
                if executable {
                    EntryKind::BlobExecutable
                } else {
                    EntryKind::Blob
                },
                compute_hash(hash, Kind::Blob, contents.bytes()?).map_err(|e| err(&e))?,
            ),
        };
        pending.entry(parent).or_default().entries.push(GitEntry {
            mode: kind.into(),
            filename: filename.into(),
            oid,
        });
    }
    hash_tree(pending.remove(&Vec::new()).unwrap_or_default(), hash)
}

fn hash_tree(mut tree: Tree, hash: gix::hash::Kind) -> Result<gix::ObjectId> {
    tree.entries.sort_unstable();
    let mut bytes = Vec::new();
    tree.write_to(&mut bytes)
        .map_err(|e| Error::msg(format!("hashing the Git tree: {e}")))?;
    compute_hash(hash, Kind::Tree, &bytes)
        .map_err(|e| Error::msg(format!("hashing the Git tree: {e}")))
}
