//! Snapshot a local flake. A Git worktree contributes only the files in its
//! index, as upstream does, and the snapshot is bound to HEAD only when the
//! worktree is clean ([checkout]). The index is read with gix in isolated
//! mode: no Git configuration, filters, hooks or `git` executable.
use crate::flakeref::{FlakeRef, percent_decode};
use crate::{Error, Reporter, Result};
use gix::index::entry::Flags;
use jdix_core::{git_error, redact};
use jdix_nix_build::LocalFlake;
use jdix_nix_build::checkout::{self, Folders, Found};
use jdix_store::source::{ContentsReader, Entry, Spool};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct GitInfo {
    pub rev: String,
    pub dirty: bool,
    pub rev_count: Option<u64>,
    pub reference: Option<String>,
}

/// Metadata for a flake fetched from a remote reference.
#[derive(Clone, Debug)]
pub struct RemoteInfo {
    /// Original reference attributes as written (e.g. `indirect` for `nixpkgs`).
    pub original: serde_json::Value,
    /// Resolved reference attributes before locking (e.g. `github:NixOS/nixpkgs/nixpkgs-unstable`).
    pub resolved: serde_json::Value,
    /// Locked attributes including `narHash` and `lastModified`.
    pub locked: serde_json::Value,
}

/// A local or remote flake, snapshotted. Clones share the snapshot.
#[derive(Clone)]
pub struct Flake {
    pub snapshot: LocalFlake,
    /// The snapshot root: the Git worktree or the flake directory. Empty for
    /// remote flakes.
    pub root: PathBuf,
    /// `dir` relative to `root`, slash-separated, or empty.
    pub flake_dir: String,
    pub git: Option<GitInfo>,
    pub last_modified: u64,
    pub remote: Option<RemoteInfo>,
}

impl Flake {
    /// Whether this flake was fetched from a remote reference rather than a
    /// local directory.
    pub fn is_remote(&self) -> bool {
        self.remote.is_some()
    }

    /// The resolved URL, as upstream prints it in messages.
    pub fn url(&self) -> String {
        if let Some(remote) = &self.remote {
            return jdix_nix_build::locked_flake_url(&remote.resolved);
        }
        let dir = if self.flake_dir.is_empty() {
            String::new()
        } else {
            format!("?dir={}", encode(&self.flake_dir))
        };
        format!("{}{dir}", self.base_url())
    }

    /// The original URL as typed (for example `flake:nixpkgs` for `nixpkgs`).
    pub fn original_url(&self) -> String {
        if let Some(remote) = &self.remote {
            return jdix_nix_build::locked_flake_url(&remote.original);
        }
        self.url()
    }

    // `git+file://` or `path:` and the encoded root.
    fn base_url(&self) -> String {
        let root = encode(&self.root.display().to_string());
        match &self.git {
            Some(_) => format!("git+file://{root}"),
            None => format!("path:{root}"),
        }
    }

    /// The locked URL: with `ref` and `rev` for a clean Git tree, with
    /// `lastModified` and `narHash` for a path, or the locked remote URL.
    pub fn locked_url(&self) -> String {
        if let Some(remote) = &self.remote {
            return jdix_nix_build::locked_flake_url(&remote.locked);
        }
        let mut query = Vec::new();
        if !self.flake_dir.is_empty() {
            query.push(format!("dir={}", encode(&self.flake_dir)));
        }
        match &self.git {
            Some(git) if !git.dirty => {
                if let Some(r) = &git.reference {
                    query.push(format!("ref={}", encode(r)));
                }
                query.push(format!("rev={}", git.rev));
            }
            Some(_) => {}
            None => {
                query.push(format!("lastModified={}", self.last_modified));
                query.push(format!(
                    "narHash={}",
                    self.snapshot.nar_hash().replace('=', "%3D")
                ));
            }
        }
        let base = self.base_url();
        if query.is_empty() {
            base
        } else {
            format!("{base}?{}", query.join("&"))
        }
    }

    /// The `locked` attributes of `flake metadata --json`.
    pub fn locked_json(&self) -> serde_json::Value {
        if let Some(remote) = &self.remote {
            let mut m = remote.locked.as_object().cloned().unwrap_or_default();
            m.insert("__final".into(), true.into());
            return sorted(m);
        }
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
        sorted(m)
    }

    /// The `original` attributes.
    pub fn original_json(&self) -> serde_json::Value {
        if let Some(remote) = &self.remote {
            return remote.original.clone();
        }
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
        sorted(m)
    }

    /// The `resolved` attributes.
    pub fn resolved_json(&self) -> serde_json::Value {
        if let Some(remote) = &self.remote {
            return remote.resolved.clone();
        }
        self.original_json()
    }
}

/// A JSON object with sorted keys, also if a crate of the program enables
/// serde_json's `preserve_order`.
pub(crate) fn sorted(map: serde_json::Map<String, serde_json::Value>) -> serde_json::Value {
    let mut value = serde_json::Value::Object(map);
    value.sort_all_objects();
    value
}

/// Percent-encode a path or query value for a flake URL, as upstream's
/// messages show it, so `#`, `?` or `&` stay part of the value.
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/:@".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Snapshot a local flake or fetch a remote flake (including the built-in
/// `nixpkgs` registry name). `warn_dirty` reports a dirty Git tree.
pub fn open_with<R: std::io::Read>(
    report: &dyn Reporter,
    warn_dirty: bool,
    flake: &FlakeRef,
    send: impl FnMut(&jdix_nix_build::Request<'_>) -> std::io::Result<R>,
) -> Result<Flake> {
    let Some(remote_url) = flake.remote_url()? else {
        return open(report, warn_dirty, flake);
    };
    let fetched = jdix_nix_build::fetch_flake(&remote_url, send)?;
    Ok(remote(flake, fetched))
}

/// Like [open_with], but use the source of a remote flake that `remotes` has from an
/// earlier run, and keep a new one there.
pub(crate) fn open_kept<R: std::io::Read>(
    report: &dyn Reporter,
    warn_dirty: bool,
    offline: bool,
    flake: &FlakeRef,
    (remotes, spool): (&dyn jdix_nix_build::ReferenceCache, &Spool),
    send: impl FnMut(&jdix_nix_build::Request<'_>) -> std::io::Result<R>,
) -> Result<Flake> {
    let Some(remote_url) = flake.remote_url()? else {
        return open_spooled(report, warn_dirty, flake, Some(spool));
    };
    let found = jdix_nix_build::fetch_flake_with(&remote_url, remotes, offline, send)?;
    let name = jdix_nix_build::printable_text(&jdix_core::redact::url(&remote_url));
    if let Some(kept) = &found.kept {
        let which = match found.fetched.locked["rev"].as_str() {
            Some(rev) => format!("commit {}", rev.get(..12).unwrap_or(rev)),
            None => format!("the archive with hash {}", found.fetched.nar_hash),
        };
        if offline && !kept.fixed {
            let age = age(kept.checked.elapsed().unwrap_or_default());
            report.warn(&format!(
                "offline: using {which} of '{name}', which was up to date {age}"
            ));
        } else {
            report.debug(&format!("using {which} of '{name}' from the cache"));
        }
    }
    if let Some(err) = &found.not_kept {
        report.debug(&format!("not keeping the source of '{name}': {err}"));
    }
    Ok(remote(flake, found.fetched))
}

fn age(age: std::time::Duration) -> String {
    let minutes = age.as_secs() / 60;
    let (count, unit) = match minutes {
        0 => return "less than a minute ago".into(),
        1..60 => (minutes, "minute"),
        60..1440 => (minutes / 60, "hour"),
        _ => (minutes / 1440, "day"),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural} ago")
}

fn remote(flake: &FlakeRef, fetched: jdix_nix_build::FetchedFlake) -> Flake {
    let original = flake
        .indirect_original_json()
        .unwrap_or_else(|| fetched.original.clone());
    let flake_dir = fetched
        .locked
        .get("dir")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim_matches('/')
        .to_owned();
    let last_modified = fetched
        .locked
        .get("lastModified")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let git = fetched
        .locked
        .get("rev")
        .and_then(serde_json::Value::as_str)
        .map(|rev| GitInfo {
            rev: rev.to_owned(),
            dirty: false,
            rev_count: fetched
                .locked
                .get("revCount")
                .and_then(serde_json::Value::as_u64),
            reference: fetched
                .locked
                .get("ref")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
        });
    Flake {
        snapshot: fetched.flake,
        root: PathBuf::new(),
        flake_dir,
        git,
        last_modified,
        remote: Some(RemoteInfo {
            original,
            resolved: fetched.original,
            locked: fetched.locked,
        }),
    }
}

/// The flake that the `dir` parameter of a local reference selects.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SelectedDir {
    /// The Git worktree, or the directory of a `path:` flake.
    pub root: PathBuf,
    /// The directory of `flake.nix`, at or below `root`. No part of it below
    /// `root` is a symbolic link.
    pub dir: PathBuf,
    pub git: bool,
}

// The directories that a decoded `dir` leads through.
fn dir_names(dir: &str) -> Vec<&str> {
    let mut names = Vec::new();
    for name in dir.split('/') {
        match name {
            "" | "." => {}
            // As in Nix, this stays at the root.
            ".." => {
                names.pop();
            }
            name => names.push(name),
        }
    }
    names
}

/// A decoded `dir` as [selected_dir] reads it: relative to the root, without
/// `.`, `..` and empty parts. Empty for the root.
pub fn normal_dir(dir: &str) -> String {
    dir_names(dir).join("/")
}

/// A directory as the value of a `dir` parameter.
pub fn encode_dir(dir: &str) -> String {
    let mut out = String::with_capacity(dir.len());
    for byte in dir.bytes() {
        if byte.is_ascii_alphanumeric() || b"/._-~".contains(&byte) {
            out.push(byte.into());
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Find the flake that a local reference with a `dir` parameter selects.
/// None if it has no such parameter. Nothing is searched for in `dir`: a
/// missing flake there is an error, as in Nix.
pub fn selected_dir(flake: &FlakeRef) -> Result<Option<SelectedDir>> {
    find_selected_dir(flake).map_err(printable)
}

fn find_selected_dir(flake: &FlakeRef) -> Result<Option<SelectedDir>> {
    let FlakeRef::Local { path, git, params } = flake else {
        return Ok(None);
    };
    check_params(flake)?;
    let Some(param) = params.get("dir") else {
        return Ok(None);
    };
    let decoded = percent_decode(param);
    // Only for messages. Another URL can be here by mistake.
    let mut shown = shown_path(Path::new(&decoded));
    if shown == decoded {
        shown.clone_from(param);
    }
    let start = canonical(path)?;
    let repo_root = git_root(&start);
    let (root, git) = match git {
        Some(true) => {
            if repo_root.as_ref() != Some(&start) {
                return Err(Error::msg(format!(
                    "'{}' is not the top directory of a Git repository, which 'dir={shown}' starts from",
                    start.display()
                )));
            }
            (start, true)
        }
        Some(false) => (start, false),
        // As in Nix, `dir` starts from the flake that is found without it.
        None => {
            let found = search_up(&start, repo_root.as_deref())?;
            let git = repo_root.is_some();
            if repo_root.is_some_and(|root| root != found) {
                return Err(Error::msg(format!(
                    "'dir={shown}' cannot be used with the flake in '{}', which is not at the top of its Git repository",
                    found.display()
                )));
            }
            (found, git)
        }
    };
    let mut dir = root.clone();
    for name in dir_names(&decoded) {
        dir.push(name);
        if dir.is_symlink() {
            return Err(Error::msg(format!(
                "'dir={shown}' leads through the symbolic link '{}'",
                shown_path(&dir)
            )));
        }
    }
    if !dir.join("flake.nix").is_file() {
        return Err(Error::msg(format!(
            "path '{}' does not contain a 'flake.nix'",
            shown_path(&dir)
        )));
    }
    Ok(Some(SelectedDir { root, dir, git }))
}

/// What the parameters of a local reference ask for, apart from `dir`.
#[derive(Default)]
struct Options {
    nar_hash: Option<String>,
    last_modified: Option<u64>,
    shallow: bool,
    // Not a parameter: where a large source goes.
    spool: Option<Spool>,
}

// Every parameter is used or refused here.
fn check_params(flake: &FlakeRef) -> Result<Options> {
    read_params(flake).map_err(printable)
}

// Parameters are decoded, so an error can repeat control characters.
fn printable(err: Error) -> Error {
    match err {
        Error::Msg(text) => Error::Msg(jdix_nix_build::printable_text(&text)),
        Error::Unsupported(text) => Error::Unsupported(jdix_nix_build::printable_text(&text)),
    }
}

fn read_params(flake: &FlakeRef) -> Result<Options> {
    let mut options = Options::default();
    let FlakeRef::Local { path, git, params } = flake else {
        return Ok(options);
    };
    if params.is_empty() {
        return Ok(options);
    }
    let git = match git {
        Some(git) => *git,
        None => git_root(&canonical(path)?).is_some(),
    };
    for (name, value) in params {
        let value = percent_decode(value);
        let invalid = || Error::msg(format!("invalid value '{value}' of the parameter '{name}'"));
        match (name.as_str(), git) {
            ("dir", _) => {}
            ("narHash", _) => options.nar_hash = Some(value),
            // The worktree is read, so a selected ref or rev cannot be honored.
            ("ref" | "rev", _) => {
                return Err(Error::Unsupported(
                    "selecting a ref or rev of a local flake yet; check out that revision instead"
                        .into(),
                ));
            }
            ("lastModified", false) => {
                options.last_modified = Some(value.parse().map_err(|_| invalid())?);
            }
            ("shallow" | "submodules" | "allRefs" | "lfs" | "exportIgnore", true) => {
                match (value.as_str(), name.as_str()) {
                    ("0" | "false", _) => {}
                    ("1" | "true", "shallow") => options.shallow = true,
                    ("1" | "true", _) => {
                        return Err(Error::Unsupported(format!(
                            "the parameter '{name}' of a local flake yet"
                        )));
                    }
                    _ => return Err(invalid()),
                }
            }
            _ => {
                let kind = if git { "Git repository" } else { "directory" };
                return Err(Error::Unsupported(format!(
                    "the parameter '{name}' of a local {kind}"
                )));
            }
        }
    }
    Ok(options)
}

/// Snapshot a local flake. `warn_dirty` reports a dirty Git tree.
pub fn open(report: &dyn Reporter, warn_dirty: bool, flake: &FlakeRef) -> Result<Flake> {
    open_spooled(report, warn_dirty, flake, None)
}

/// Like [open], but keep a large source in a temporary file in `spool`, and not in
/// memory. See [LocalFlake::snapshot_spooled].
pub fn open_spooled(
    report: &dyn Reporter,
    warn_dirty: bool,
    flake: &FlakeRef,
    spool: Option<&Spool>,
) -> Result<Flake> {
    let options = Options {
        spool: spool.cloned(),
        ..check_params(flake)?
    };
    let flake = open_local(report, warn_dirty, flake, &options)?;
    if let Some(reason) = flake.snapshot.kept_in_memory() {
        report.debug(&format!(
            "the source of the flake is in memory and not in a temporary file: {reason}"
        ));
    }
    // Before anything in the source is used.
    if let Some(expected) = options.nar_hash {
        let found = flake.snapshot.nar_hash();
        if jdix_store::source::canonical_nar_hash(&expected).as_deref() != Some(found) {
            return Err(printable(Error::msg(format!(
                "NAR hash mismatch in '{}': expected '{expected}', got '{found}'",
                redact::url(&flake.url())
            ))));
        }
    }
    Ok(flake)
}

fn open_local(
    report: &dyn Reporter,
    warn_dirty: bool,
    flake: &FlakeRef,
    options: &Options,
) -> Result<Flake> {
    let (path, git) = match flake {
        FlakeRef::Local { path, git, .. } => (path, *git),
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
        FlakeRef::Remote(url) => {
            return Err(Error::Unsupported(format!(
                "remote flakes as the installable yet: '{}'; clone it and use a local path",
                super::flakeref::shown(url)
            )));
        }
        FlakeRef::Other(text) => {
            return Err(Error::Unsupported(format!(
                "the flake reference '{}'",
                super::flakeref::shown(text)
            )));
        }
    };
    if let Some(SelectedDir { root, dir, git }) = selected_dir(flake)? {
        return if git {
            open_git(report, warn_dirty, &root, &dir, options)
        } else {
            open_directory(root, &dir, options)
        };
    }
    let start = canonical(path)?;
    let repo_root = git_root(&start);
    let dir = search_up(&start, repo_root.as_deref())?;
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
        open_git(report, warn_dirty, &root, &dir, options)
    } else {
        open_directory(dir.clone(), &dir, options)
    }
}

/// A path that does not exist, for a message. A URL that was mistaken for a
/// local reference can have a password in it.
pub fn shown_path(path: &Path) -> String {
    let text = path.display().to_string();
    let lower = text.to_ascii_lowercase();
    let at = ["@", "%40", "%2540"]
        .iter()
        .filter_map(|at| lower.rfind(at));
    let user = |at: usize| {
        [":", "%3a", "%253a"]
            .iter()
            .any(|c| lower[..at].contains(c))
    };
    if at.max().is_some_and(user) {
        redact::url(&text)
    } else {
        text
    }
}

fn canonical(path: &Path) -> Result<PathBuf> {
    let start = std::path::absolute(path)?;
    start.canonicalize().map_err(|err| {
        Error::msg(format!(
            "getting status of \"{}\": {}",
            shown_path(&start),
            io_reason(&err)
        ))
    })
}

/// The directory of the flake that a plain path names: the nearest one at or
/// above `path` with a `flake.nix`, up to the Git root as [open] searches.
pub fn find_flake_dir(path: &Path) -> Result<PathBuf> {
    let start = canonical(path)?;
    search_up(&start, git_root(&start).as_deref())
}

// Upstream searches parent directories for flake.nix, up to the Git root.
fn search_up(start: &Path, repo_root: Option<&Path>) -> Result<PathBuf> {
    start
        .ancestors()
        .take_while(|dir| repo_root.is_none_or(|root| dir.starts_with(root)))
        .find(|dir| dir.join("flake.nix").is_file())
        .map(Path::to_owned)
        .ok_or_else(|| {
            Error::msg(format!(
                "path '{}' does not contain a 'flake.nix', searching up",
                start.display()
            ))
        })
}

// Every file below `root`, with the flake in `dir`.
fn open_directory(root: PathBuf, dir: &Path, options: &Options) -> Result<Flake> {
    let flake_dir = dir
        .strip_prefix(&root)
        .ok()
        .and_then(Path::to_str)
        .ok_or_else(|| Error::msg("flake directory is not UTF-8"))?
        .to_owned();
    let mut snapshot = LocalFlake::snapshot_spooled(
        &root,
        &flake_dir,
        |_| true,
        &BTreeSet::new(),
        options.spool.as_ref(),
    )?
    .with_archive_source();
    let last_modified = match options.last_modified {
        Some(time) => {
            snapshot = snapshot.with_last_modified(time);
            time
        }
        None => newest_mtime(&root),
    };
    Ok(Flake {
        snapshot,
        root,
        flake_dir,
        git: None,
        last_modified,
        remote: None,
    })
}

/// The project a local path belongs to, as trust grants name it: the Git
/// worktree around it, else the nearest directory at or above it with a
/// `flake.nix`, else the directory itself. This is the [Flake::root] that
/// [open] reports for a flake there.
pub fn project_root(path: &Path) -> Result<PathBuf> {
    let start = std::path::absolute(path)?.canonicalize().map_err(|err| {
        Error::msg(format!(
            "getting status of \"{}\": {}",
            shown_path(path),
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

fn open_git(
    report: &dyn Reporter,
    warn_dirty: bool,
    root: &Path,
    dir: &Path,
    options: &Options,
) -> Result<Flake> {
    let repo = open_repository(root)?;
    let index = repo
        .index_or_empty()
        .map_err(|err| index_error(root, &repo, &err))?;
    if index.is_sparse() {
        return Err(Error::Unsupported("sparse Git indexes".into()));
    }
    let mut tracked = BTreeSet::new();
    let mut gitlinks = BTreeSet::new();
    let mut folders = Folders::default();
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
        }
        // As in Nix, a link in place of a folder with tracked files isn't tracked itself,
        // unless Git was told to assume that nothing changed.
        let assumed = entry.flags.contains(Flags::ASSUME_VALID);
        let present = kind.is_some_and(|k| gitlink || k.is_file() || k.is_symlink());
        if present && (gitlink || assumed || folders.are_real(root, relative)) {
            tracked.extend(relative.ancestors().map(Path::to_owned));
        }
    }
    let flake_dir = dir
        .strip_prefix(root)
        .map_err(|_| Error::msg("flake directory is outside its Git repository"))?
        .to_owned();
    if !tracked.contains(&flake_dir.join("flake.nix")) {
        let untracked = jdix_nix_eval::Error::UntrackedSource {
            path: flake_dir.join("flake.nix").display().to_string(),
            repository: root.to_owned(),
            ignored: false,
        };
        return Err(untracked.into());
    }
    let flake_dir_text = flake_dir
        .to_str()
        .ok_or_else(|| Error::msg("flake directory is not UTF-8"))?
        .to_owned();
    let snapshot = LocalFlake::snapshot_spooled(
        root,
        &flake_dir_text,
        |relative| tracked.contains(relative),
        &gitlinks,
        options.spool.as_ref(),
    )?
    .with_checkout(root.to_owned());

    let head_error = |err: gix::Error| {
        let reason = git_error::reason(repo.git_dir(), &err);
        Error::msg(format!("reading Git HEAD: {reason}"))
    };
    let mut head = repo.head().map_err(head_error)?;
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
            remote: None,
        });
    }
    let commit = head.peel_to_commit().map_err(head_error)?;
    if commit.id.kind() != gix::hash::Kind::Sha1 {
        return Err(Error::Unsupported("SHA-256 Git repositories".into()));
    }
    let rev = commit.id.to_string();
    let last_modified: u64 = commit
        .time()
        .map_err(|err| git(&repo, &err))?
        .seconds
        .try_into()
        .unwrap_or(0);
    let head_tree = commit.tree_id().map_err(|err| git(&repo, &err))?.detach();
    let source = snapshot.source()?;
    // From the snapshot, which is what evaluation gets.
    let files: BTreeMap<&[u8], Entry<'_>> = source.entries().collect();
    let reader = RefCell::new(ContentsReader::new());
    let find = |path: &[u8]| {
        Ok(match files.get(path) {
            Some(Entry::Symlink { target }) => Some(Found::Link((*target).into())),
            Some(Entry::Regular {
                contents,
                executable,
            }) => Some(Found::File {
                size: contents.len() as u64,
                executable: *executable,
                read: Box::new(|| {
                    let mut reader = reader.borrow_mut();
                    reader.read(contents).map_err(|err| err.to_string())
                }),
            }),
            _ => None,
        })
    };
    let mut warn = |message: &str| report.warn(message);
    let clean =
        checkout::is_clean(&repo, root, &index, head_tree, &find, &mut warn).map_err(Error::msg)?;
    drop(files);
    drop(source);
    let (snapshot, git) = if clean {
        // As in Nix, a shallow source has no count.
        let rev_count = match options.shallow {
            true => None,
            false => revision_count(&repo, &commit)?,
        };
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
        remote: None,
    })
}

/// Let Git track a new file without staging its contents, as
/// `git add --intent-to-add` does, so that a snapshot of the worktree at `root`
/// has it. A file that Git tracks already stays as it is, and one that the
/// repository ignores stays untracked.
pub fn track(root: &Path, path: &str) -> Result<()> {
    use gix::index::entry::{Flags, Mode, Stat};
    let git = |err: &dyn std::fmt::Display| {
        Error::msg(format!(
            "adding '{path}' to the Git index at {}: {err}",
            root.display()
        ))
    };
    let repo = open_repository(root)?;
    // As Git does, keep the index usable for a group that shares the repository.
    let shared = repo
        .config_snapshot()
        .string("core.sharedRepository")
        .unwrap_or_else(|| gix::bstr::BStr::new("umask").into());
    let permissions = gix::config::tree::Core::SHARED_REPOSITORY
        .try_into_shared_repository(Some::<&gix::bstr::BStr>(shared.as_ref()))
        .map_err(|_| git(&"core.sharedRepository is invalid"))?;
    // Held from before the index is read, so no other change to it is lost.
    let mut lock = gix::lock::File::acquire(
        repo.index_path(),
        gix::lock::acquire::Fail::Immediately,
        None,
        permissions,
        None,
    )
    .map_err(|err| git(&err))?;
    let (repo, mut index) = open_index(root)?;
    if has_entry(&index, path) || is_ignored(&repo, &index, path)? {
        return Ok(());
    }
    // Git has the empty blob built in, but `git fsck` looks for the object.
    let empty = repo.write_blob([]).map_err(|err| git(&err))?.detach();
    // Git compares a file with its entry when the file is not older than the
    // index. The new index is newer than the old one, so mark those entries for
    // that comparison, as Git does.
    let timestamp = index.timestamp();
    for entry in index.entries_mut() {
        if entry.stat.is_racy(timestamp, Default::default()) {
            entry.stat.size = 0;
        }
    }
    let mode = if root.join(path).is_symlink() {
        Mode::SYMLINK
    } else {
        Mode::FILE
    };
    index.dangerously_push_entry(
        Stat::default(),
        empty,
        Flags::INTENT_TO_ADD | Flags::EXTENDED,
        mode,
        path.into(),
    );
    index.sort_entries();
    let mut out = std::io::BufWriter::new(&mut lock);
    index
        .write_to(&mut out, Default::default())
        .map_err(|err| git(&err))?;
    std::io::Write::flush(&mut out).map_err(|err| git(&err))?;
    drop(out);
    lock.commit().map_err(|err| git(&err.error))?;
    Ok(())
}

fn open_repository(root: &Path) -> Result<gix::Repository> {
    checkout::check_own(root).map_err(Error::msg)?;
    gix::open_opts(root, gix::open::Options::isolated()).map_err(|err| {
        let reason = git_error::open_reason(root, &err);
        Error::msg(format!(
            "opening Git repository {}: {reason}",
            root.display()
        ))
    })
}

fn open_index(root: &Path) -> Result<(gix::Repository, gix::index::File)> {
    let repo = open_repository(root)?;
    let index = repo
        .open_index()
        .map_err(|err| index_error(root, &repo, &err))?;
    if index.is_sparse() {
        return Err(Error::Unsupported("sparse Git indexes".into()));
    }
    Ok((repo, index))
}

fn is_ignored(repo: &gix::Repository, index: &gix::index::State, path: &str) -> Result<bool> {
    let source = gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped;
    Ok(repo
        .excludes(index, None, source)
        .map_err(|err| git(repo, &err))?
        .at_path(path, Some(gix::index::entry::Mode::FILE))
        .map_err(|err| git(repo, &err))?
        .is_excluded())
}

// In any stage: Git knows a file with a merge conflict too.
fn has_entry(index: &gix::index::State, path: &str) -> bool {
    index.entry_range(path.into()).is_some()
}

fn index_error(
    root: &Path,
    repo: &gix::Repository,
    err: &(dyn std::error::Error + 'static),
) -> Error {
    let reason = git_error::reason(repo.git_dir(), err);
    Error::msg(format!("reading Git index at {}: {reason}", root.display()))
}

fn git(repo: &gix::Repository, err: &(dyn std::error::Error + 'static)) -> Error {
    let reason = git_error::reason(repo.git_dir(), err);
    Error::msg(format!("reading the Git repository: {reason}"))
}

fn revision_count(repo: &gix::Repository, commit: &gix::Commit<'_>) -> Result<Option<u64>> {
    if repo.is_shallow().map_err(|err| git(repo, &err))? {
        return Ok(None);
    }
    let mut count = 0u64;
    for info in commit.ancestors().all().map_err(|err| git(repo, &err))? {
        info.map_err(|err| git(repo, &err))?;
        count += 1;
    }
    Ok(Some(count))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Quiet;
    impl Reporter for Quiet {}

    fn local(path: &Path) -> FlakeRef {
        FlakeRef::Local {
            path: path.to_owned(),
            git: None,
            params: BTreeMap::new(),
        }
    }

    #[test]
    fn an_error_about_a_git_file_names_the_line_but_not_the_text() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let flake = FlakeRef::Local {
            path: root.clone(),
            git: None,
            params: Default::default(),
        };
        let git_dir = root.join(".git");
        for (name, text, expected) in [
            ("packed-refs", "# pack-refs with: \nsecret\n", "line 2 of"),
            ("HEAD", "secret\n", "line 1 of"),
            ("commondir", "secret\n", "opening Git repository"),
            ("index", "secret\n", "reading Git index"),
        ] {
            let _ = std::fs::remove_dir_all(&git_dir);
            std::fs::write(root.join("flake.nix"), "{ outputs = _: { }; }").unwrap();
            for args in [&["init", "-q"][..], &["add", "flake.nix"]] {
                let mut git = std::process::Command::new("git");
                git.current_dir(&root).env_clear();
                git.env("PATH", std::env::var_os("PATH").unwrap_or_default());
                assert!(git.args(args).status().unwrap().success());
            }
            std::fs::write(git_dir.join(name), text).unwrap();
            let err = open(&Quiet, false, &flake).err().unwrap().to_string();
            assert!(err.contains(expected), "{name}: {err}");
            assert!(!err.contains("secret"), "{name}: {err}");
        }
    }

    #[test]
    fn local_urls_encode_their_components() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("proj#demo");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("flake.nix"), b"{ outputs = _: { }; }\n").unwrap();
        let flake = open(&Quiet, false, &local(&root)).unwrap();
        let encoded = encode(&root.display().to_string());
        assert!(encoded.ends_with("/proj%23demo"), "{encoded}");
        assert_eq!(flake.url(), format!("path:{encoded}"));
        assert!(
            flake
                .locked_url()
                .starts_with(&format!("path:{encoded}?lastModified=")),
            "{}",
            flake.locked_url()
        );
        let path = root.display().to_string();
        assert_eq!(flake.original_json()["path"], path);
    }

    // As in Nix, only a Git tree is asked for its submodules.
    #[test]
    fn a_plain_directory_ignores_the_submodule_option() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let text = r#"{ inputs.self.submodules = true; outputs = { self }: { packages.x86_64-linux.default = derivation { name = if self ? submodules then "git" else "directory"; system = "x86_64-linux"; builder = "/never"; }; }; }"#;
        std::fs::write(root.join("flake.nix"), text).unwrap();
        let flake = open(&Quiet, false, &local(&root)).unwrap().snapshot;
        let inputs = flake
            .fetch(|_| -> std::io::Result<std::io::Empty> { unreachable!() })
            .unwrap();
        let closure = flake.closure(&inputs, "x86_64-linux", "default").unwrap();
        assert!(closure.drv_path.ends_with("-directory.drv"));
    }

    #[test]
    fn a_staged_gitlink_commit_makes_the_tree_dirty() {
        use gix::objs::{
            Tree,
            tree::{Entry as TreeEntry, EntryKind},
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        gix::init(&root).unwrap();
        let repo = gix::open_opts(&root, gix::open::Options::isolated()).unwrap();
        let contents: &[u8] = b"{ outputs = _: { }; }\n";
        std::fs::write(root.join("flake.nix"), contents).unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        let blob = repo.write_blob(contents).unwrap().detach();
        let tree_with = |link: &str| {
            let mut entries = vec![
                TreeEntry {
                    mode: EntryKind::Blob.into(),
                    filename: "flake.nix".into(),
                    oid: blob,
                },
                TreeEntry {
                    mode: EntryKind::Commit.into(),
                    filename: "sub".into(),
                    oid: gix::ObjectId::from_hex(link.as_bytes()).unwrap(),
                },
            ];
            entries.sort();
            repo.write_object(Tree { entries }).unwrap().detach()
        };
        let stage = |tree: &gix::ObjectId| {
            repo.index_from_tree(tree)
                .unwrap()
                .write(Default::default(), Default::default())
                .unwrap();
        };
        let tree = tree_with("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let signature = gix::actor::SignatureRef {
            name: "T".into(),
            email: "t@example.com".into(),
            time: "1797707685 +0000",
        };
        repo.commit_as(
            signature,
            signature,
            "HEAD",
            "commit",
            tree,
            Vec::<gix::ObjectId>::new(),
        )
        .unwrap();
        stage(&tree);
        let flake = open(&Quiet, false, &local(&root)).unwrap();
        assert!(!flake.git.unwrap().dirty);
        stage(&tree_with("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
        let flake = open(&Quiet, false, &local(&root)).unwrap();
        assert!(flake.git.unwrap().dirty);
    }

    #[test]
    fn a_local_ref_or_rev_is_refused_rather_than_ignored() {
        let flake = FlakeRef::Local {
            path: "/nonexistent".into(),
            git: Some(true),
            params: [("ref".into(), "release".into())].into(),
        };
        assert!(matches!(
            open(&Quiet, false, &flake),
            Err(Error::Unsupported(_))
        ));
    }

    fn commit(root: &Path) {
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["add", "-A"],
            &["commit", "-qm", "c"],
        ] {
            let out = std::process::Command::new("git")
                .current_dir(root)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        }
    }

    // Each case was compared with Nix 2.36.0.
    #[test]
    fn dir_selects_the_flake() {
        let base = tempfile::tempdir().unwrap();
        let base = base.path().canonicalize().unwrap();
        for name in ["git", "plain"] {
            let root = base.join(name);
            for dir in ["", "sub", "a b", "sub/deep", "none"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
                std::fs::write(root.join(dir).join("file"), "").unwrap();
            }
            for dir in ["", "sub", "a b"] {
                std::fs::write(root.join(dir).join("flake.nix"), "{ outputs = _: { }; }").unwrap();
            }
            std::os::unix::fs::symlink("sub", root.join("link")).unwrap();
        }
        let (git, plain) = (base.join("git"), base.join("plain"));
        commit(&git);
        std::fs::create_dir(git.join("untracked")).unwrap();
        std::fs::write(git.join("untracked/flake.nix"), "{ outputs = _: { }; }").unwrap();
        let try_open = |text: &str| {
            let flake = crate::flakeref::parse_flake(text, None).unwrap();
            open(&Quiet, false, &flake).map_err(|err| err.to_string())
        };
        let forms = [
            format!("git+file://{}", git.display()),
            format!("path:{}", git.display()),
            format!("path:{}", plain.display()),
            git.display().to_string(),
            plain.display().to_string(),
            // The flake is found first, as without `dir`.
            git.join("none").display().to_string(),
            plain.join("none").display().to_string(),
        ];
        for (i, form) in forms.iter().enumerate() {
            let root = if form.contains("/plain") {
                &plain
            } else {
                &git
            };
            for (dir, expected) in [
                ("sub", "sub"),
                ("/sub/", "sub"),
                ("./sub/deep/..", "sub"),
                ("a%20b", "a b"),
                ("sub/..", ""),
                ("..", ""),
                ("../sub", "sub"),
                ("", ""),
            ] {
                let text = format!("{form}?dir={dir}");
                let flake = try_open(&text).unwrap_or_else(|err| panic!("{text}: {err}"));
                assert_eq!((&flake.root, &*flake.flake_dir), (root, expected), "{text}");
                let url = flake.url();
                assert_eq!(url.contains("?dir="), !expected.is_empty(), "{url}");
                assert_eq!(url.starts_with("git+file:"), i == 0 || i == 3 || i == 5);
                // The whole source is there, not only the directory.
                flake.snapshot.source().unwrap().file("file").unwrap();
            }
            for (dir, reason) in [
                ("sub/deep", "does not contain a 'flake.nix'"),
                ("none", "does not contain a 'flake.nix'"),
                ("missing", "does not contain a 'flake.nix'"),
                ("link", "symbolic link"),
                ("link/deep/..", "symbolic link"),
            ] {
                let text = format!("{form}?dir={dir}");
                let err = try_open(&text).err().unwrap_or_else(|| panic!("{text}"));
                assert!(err.contains(reason), "{text}: {err}");
            }
        }
        let refused = |text: String, reason: &str| {
            let err = try_open(&text).err().unwrap_or_else(|| panic!("{text}"));
            assert!(err.contains(reason), "{text}: {err}");
        };
        let sub = git.join("sub");
        let git = git.display();
        for text in [
            format!("{git}?dir=untracked"),
            format!("git+file://{git}?dir=untracked"),
        ] {
            refused(text, "not tracked by Git");
        }
        try_open(&format!("path:{git}?dir=untracked")).unwrap();
        // `dir` starts at the top of a Git repository.
        refused(
            format!("git+file://{}?dir=sub", sub.display()),
            "not the top directory",
        );
        refused(format!("{}?dir=deep", sub.display()), "not at the top");
    }

    // No parameter of a local flake is ignored.
    #[test]
    fn parameters_are_used_or_refused() {
        let base = tempfile::tempdir().unwrap();
        let base = base.path().canonicalize().unwrap();
        for name in ["git", "plain"] {
            std::fs::create_dir_all(base.join(name).join("sub")).unwrap();
            for dir in ["", "sub"] {
                let file = base.join(name).join(dir).join("flake.nix");
                std::fs::write(file, "{ outputs = _: { }; }").unwrap();
            }
        }
        let (git, plain) = (base.join("git"), base.join("plain"));
        commit(&git);
        let try_open = |text: &str| {
            let flake = crate::flakeref::parse_flake(text, None)?;
            open(&Quiet, false, &flake)
        };
        for (form, is_git) in [
            (format!("git+file://{}", git.display()), true),
            (git.display().to_string(), true),
            (format!("path:{}", git.display()), false),
            (format!("path:{}", plain.display()), false),
            (plain.display().to_string(), false),
        ] {
            let refused = |query: &str, reason: &str| {
                let text = format!("{form}?{query}");
                let err = try_open(&text).err().unwrap_or_else(|| panic!("{text}"));
                assert!(err.to_string().contains(reason), "{text}: {err}");
            };
            let hash = try_open(&form).unwrap().snapshot.nar_hash().to_owned();
            let encoded = hash.replace('+', "%2B").replace('/', "%2F");
            for query in [
                format!("narHash={hash}"),
                format!("narHash={encoded}"),
                format!("narHash={}", encoded.trim_end_matches('=')),
                format!("dir=sub&narHash={hash}"),
            ] {
                try_open(&format!("{form}?{query}")).unwrap();
            }
            let wrong = format!("sha256-{}=", "A".repeat(43));
            for query in [
                format!("narHash={wrong}"),
                format!("dir=sub&narHash={wrong}"),
                format!("narHash={wrong}&shallow=0"),
                format!("narHash={}", wrong.trim_end_matches('=')),
                "narHash=".to_owned(),
                "narHash=sha256-xx".to_owned(),
            ] {
                let reason = if query.contains("shallow") && !is_git {
                    "does not support"
                } else {
                    "NAR hash mismatch"
                };
                refused(&query, reason);
            }
            refused(&format!("narHash={hash}&narHash={hash}"), "repeated");
            refused("%1b%5b31mX=1", "'\\u{1b}[31mX'");
            refused("narHash=%1b", "'\\u{1b}'");
            for name in ["ref", "rev", "revCount", "submodules", "lfs", "other"] {
                refused(&format!("{name}=1"), "does not support");
            }
            let timed = format!("{form}?lastModified=5");
            let shallow = format!("{form}?shallow=1");
            if is_git {
                refused("lastModified=5", "does not support");
                refused("shallow=x", "invalid value");
                try_open(&format!("{form}?submodules=0")).unwrap();
                let count = |text: &str| try_open(text).unwrap().git.unwrap().rev_count;
                assert_eq!((count(&form), count(&shallow)), (Some(1), None));
            } else {
                refused("shallow=1", "does not support");
                refused("lastModified=x", "invalid value");
                assert_eq!(try_open(&timed).unwrap().last_modified, 5);
            }
        }
    }

    // Only a plain path is searched for first.
    #[test]
    fn dir_needs_no_flake_at_the_top_of_a_url() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().canonicalize().unwrap().join("git");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/flake.nix"), "{ outputs = _: { }; }").unwrap();
        commit(&root);
        for (scheme, found) in [("git+file://", true), ("path:", true), ("", false)] {
            let text = format!("{scheme}{}?dir=sub", root.display());
            let flake = crate::flakeref::parse_flake(&text, None).unwrap();
            assert_eq!(open(&Quiet, false, &flake).is_ok(), found, "{text}");
        }
    }

    fn single_file_tar(prefix: &str, name: &str, body: &[u8], mtime: u64) -> Vec<u8> {
        let mut header = [0u8; 512];
        let path = format!("{prefix}/{name}");
        header[..path.len()].copy_from_slice(path.as_bytes());
        header[100..107].copy_from_slice(b"0000644");
        header[108..115].copy_from_slice(b"0000000");
        header[116..123].copy_from_slice(b"0000000");
        let size = format!("{:011o}", body.len());
        header[124..135].copy_from_slice(size.as_bytes());
        let time = format!("{mtime:011o}");
        header[136..147].copy_from_slice(time.as_bytes());
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        let checksum = format!("{sum:06o}\0 ");
        header[148..156].copy_from_slice(checksum.as_bytes());
        let mut out = Vec::with_capacity(512 + body.len().div_ceil(512) * 512 + 1024);
        out.extend_from_slice(&header);
        out.extend_from_slice(body);
        let pad = (512 - (body.len() % 512)) % 512;
        out.resize(out.len() + pad + 1024, 0);
        out
    }

    #[test]
    fn opens_remote_github_and_builtin_nixpkgs_flakes() {
        let rev = "1111111111111111111111111111111111111111";
        let mtime = 1_700_000_000u64;
        let archive = single_file_tar("repo-rev", "flake.nix", b"{ outputs = _: { }; }\n", mtime);
        let pkt_line = format!("{rev} refs/heads/nixpkgs-unstable\n");
        let ls_refs_resp = format!("{:04x}{pkt_line}0000", pkt_line.len() + 4).into_bytes();
        let info_refs_resp =
            b"001e# service=git-upload-pack\n0000000eversion 2\n000cls-refs\n000afetch\n0000"
                .to_vec();

        let send =
            |req: &jdix_nix_build::Request<'_>| -> std::io::Result<std::io::Cursor<Vec<u8>>> {
                if req.url == format!("https://github.com/o/x/archive/{rev}.tar.gz")
                    || req.url == format!("https://github.com/NixOS/nixpkgs/archive/{rev}.tar.gz")
                {
                    Ok(std::io::Cursor::new(archive.clone()))
                } else if req.url
                    == "https://github.com/NixOS/nixpkgs.git/info/refs?service=git-upload-pack"
                {
                    Ok(std::io::Cursor::new(info_refs_resp.clone()))
                } else if req.url == "https://github.com/NixOS/nixpkgs.git/git-upload-pack" {
                    Ok(std::io::Cursor::new(ls_refs_resp.clone()))
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        req.url.to_owned(),
                    ))
                }
            };

        let gh_ref = crate::flakeref::parse_flake(&format!("github:o/x/{rev}"), None).unwrap();
        let gh = open_with(&Quiet, false, &gh_ref, send).unwrap();
        assert!(gh.is_remote());
        assert_eq!(gh.url(), format!("github:o/x/{rev}"));
        assert_eq!(gh.original_url(), format!("github:o/x/{rev}"));
        assert!(
            gh.locked_url()
                .starts_with(&format!("github:o/x/{rev}?narHash=sha256-"))
        );
        assert_eq!(gh.last_modified, mtime);
        assert_eq!(gh.git.as_ref().unwrap().rev, rev);
        assert!(!gh.git.as_ref().unwrap().dirty);
        let locked = gh.locked_json();
        assert_eq!(locked["__final"], true);
        let mut sorted = locked.clone();
        sorted.sort_all_objects();
        assert_eq!(locked.to_string(), sorted.to_string());

        let np_ref = crate::flakeref::parse_flake("nixpkgs", None).unwrap();
        let np = open_with(&Quiet, false, &np_ref, send).unwrap();
        assert!(np.is_remote());
        assert_eq!(np.original_url(), "flake:nixpkgs");
        assert_eq!(np.url(), "github:NixOS/nixpkgs/nixpkgs-unstable");
        assert!(
            np.locked_url()
                .starts_with(&format!("github:NixOS/nixpkgs/{rev}?narHash=sha256-"))
        );
        assert_eq!(
            np.original_json(),
            serde_json::json!({"id": "nixpkgs", "type": "indirect"})
        );
        assert_eq!(
            np.resolved_json(),
            serde_json::json!({
                "owner": "NixOS",
                "repo": "nixpkgs",
                "ref": "nixpkgs-unstable",
                "type": "github"
            })
        );

        let other_ref = crate::flakeref::parse_flake("other", None).unwrap();
        assert!(matches!(
            open_with(&Quiet, false, &other_ref, send),
            Err(Error::Unsupported(_))
        ));
    }
}
