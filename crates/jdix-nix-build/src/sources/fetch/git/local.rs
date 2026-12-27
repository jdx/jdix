//! Read one commit of a local repository for a `git+file` input. gix only
//! opens the repository in isolated mode and reads objects, references and
//! the index: no Git configuration, filters, hooks or `git` executable.
//! The tree is serialized by the same code as a fetched commit.

use super::super::lock::reference::shown_name;
use super::pack::{Kind, Objects, Oid, object_id};
use super::tree::{self, Node};
use super::{Failure, MAX_HISTORY_OBJECTS, failure, invalid, too_large};
use crate::BuildError;
use jdix_core::git_error;
use jdix_store::source::{LimitExceeded, PinnedArchive, TarballLimits};
use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::Path;

/// A local commit resolved for a lock.
pub(in crate::sources::fetch) struct LocalCommit {
    pub archive: PinnedArchive,
    pub entries: usize,
    pub nar_hash: String,
    pub rev: String,
    /// The full reference name, when the commit was selected by one.
    pub reference: Option<String>,
    pub last_modified: u64,
    /// `None` in a shallow repository or when not asked for.
    pub rev_count: Option<u64>,
}

/// Which commit to read.
pub(in crate::sources::fetch) enum Selector<'a> {
    /// The commit HEAD points to. The worktree, if any, must be clean: a
    /// dirty tree cannot be locked.
    Head,
    /// A branch, tag or full reference name.
    Reference(&'a str),
    /// A full commit ID.
    Rev(&'a str),
}

fn unreadable(label: &str, reason: String) -> BuildError {
    BuildError::Invalid(format!(
        "source node {label:?}: reading the Git repository: {reason}"
    ))
}

/// Read a commit and its tree from the repository at `path`. With
/// `history`, also count the commits it reaches for `revCount`.
pub(in crate::sources::fetch) fn read(
    path: &Path,
    selector: Selector<'_>,
    history: bool,
    limits: TarballLimits,
    label: &str,
) -> Result<LocalCommit, Failure> {
    let fail = |e| failure(label, e);
    let repo = gix::open_opts(path, gix::open::Options::isolated())
        .map_err(|err| unreadable(label, git_error::open_reason(path, &err)))?;
    if repo.object_hash() != gix::hash::Kind::Sha1 {
        return Err(BuildError::Unsupported(format!(
            "source node {label:?}: SHA-256 Git repositories"
        ))
        .into());
    }
    let (id, reference) = match selector {
        Selector::Rev(rev) => {
            let id = tree::hex_id(rev.as_bytes()).ok_or_else(|| {
                BuildError::Invalid(format!("source node {label:?}: invalid git rev"))
            })?;
            (id, None)
        }
        Selector::Reference(name) => {
            let candidates = if name.starts_with("refs/") {
                vec![name.to_owned()]
            } else {
                vec![format!("refs/heads/{name}"), format!("refs/tags/{name}")]
            };
            let mut found = None;
            for candidate in candidates {
                if let Some(mut reference) = repo
                    .try_find_reference(candidate.as_str())
                    .map_err(|err| unreadable(label, git_error::reason(repo.git_dir(), &err)))?
                {
                    let id = reference.peel_to_id().map_err(|err| {
                        unreadable(label, git_error::reason(repo.git_dir(), &err))
                    })?;
                    found = Some(oid(id.detach()));
                    break;
                }
            }
            let id = found.ok_or_else(|| {
                BuildError::Invalid(format!(
                    "source node {label:?}: cannot find Git reference '{}' in '{}'",
                    shown_name(name),
                    path.display()
                ))
            })?;
            (id, Some(name.to_owned()))
        }
        Selector::Head => {
            let head = repo
                .head()
                .map_err(|err| unreadable(label, git_error::reason(repo.git_dir(), &err)))?;
            let reference = head.referent_name().map(|name| name.as_bstr().to_string());
            let id = head.id().ok_or_else(|| {
                BuildError::Invalid(format!(
                    "source node {label:?}: the Git repository '{}' has no commits",
                    path.display()
                ))
            })?;
            (oid(id.detach()), reference)
        }
    };

    let mut objects = Objects::default();
    let find = |id: &Oid| -> Result<(Kind, Vec<u8>), Failure> {
        let object = repo
            .find_object(gix::ObjectId::from_bytes_or_panic(id))
            .map_err(|err| unreadable(label, git_error::reason(repo.git_dir(), &err)))?;
        let kind = match object.kind {
            gix::object::Kind::Commit => Kind::Commit,
            gix::object::Kind::Tree => Kind::Tree,
            gix::object::Kind::Blob => Kind::Blob,
            gix::object::Kind::Tag => Kind::Tag,
        };
        Ok((kind, object.detach().data))
    };
    let (kind, data) = find(&id)?;
    if kind != Kind::Commit {
        return Err(fail(invalid("git rev is not a commit")));
    }
    let commit = tree::commit(&data).map_err(fail)?;
    objects.insert(kind, data);
    let budget = Budget {
        objects: limits.entries.saturating_add(1),
        bytes: limits.nar_bytes.saturating_mul(2).saturating_add(16 << 20),
    };
    let mut used = Budget {
        objects: 0,
        bytes: 0,
    };
    load_tree(
        &mut objects,
        &commit.tree,
        &find,
        &budget,
        &mut used,
        0,
        label,
    )?;
    let (nar, entries) = tree::nar(
        &objects,
        &commit.tree,
        tree::Limits {
            bytes: limits.nar_bytes,
            entries: limits.entries,
        },
    )
    .map_err(fail)?;

    if matches!(selector, Selector::Head)
        && let Some(workdir) = repo.workdir()
    {
        let index = repo
            .index_or_empty()
            .map_err(|err| unreadable(label, git_error::reason(repo.git_dir(), &err)))?;
        if dirty(&objects, &commit.tree, &index, workdir).map_err(fail)? {
            return Err(BuildError::Invalid(format!(
                "cannot lock the dirty Git tree '{}'; commit the changes first",
                path.display()
            ))
            .into());
        }
    }
    drop(objects);

    let rev_count = if !history
        || repo
            .is_shallow()
            .map_err(|err| unreadable(label, git_error::reason(repo.git_dir(), &err)))?
    {
        None
    } else {
        Some(count_history(id, &find, label)?)
    };
    let nar_hash = jdix_store::source::nar_hash(&nar);
    let archive = limits
        .verify_nar(nar, &nar_hash)
        .map_err(|err| Failure::archive(&err, format!("source node {label:?}: {err}")))?;
    Ok(LocalCommit {
        archive,
        entries,
        nar_hash,
        rev: hex::encode(id),
        reference,
        last_modified: commit.time,
        rev_count,
    })
}

fn oid(id: gix::ObjectId) -> Oid {
    let mut out = [0; 20];
    out.copy_from_slice(id.as_slice());
    out
}

struct Budget {
    objects: usize,
    bytes: usize,
}

fn load_tree(
    objects: &mut Objects,
    id: &Oid,
    find: &impl Fn(&Oid) -> Result<(Kind, Vec<u8>), Failure>,
    budget: &Budget,
    used: &mut Budget,
    depth: usize,
    label: &str,
) -> Result<(), Failure> {
    let fail = |e| failure(label, e);
    if depth > 256 {
        return Err(fail(invalid("git tree is too deep")));
    }
    let charge = |used: &mut Budget, data: &[u8]| {
        used.objects += 1;
        used.bytes = used.bytes.saturating_add(data.len());
        if used.objects > budget.objects || used.bytes > budget.bytes {
            return Err(fail(too_large("source archive exceeds size limit")));
        }
        Ok(())
    };
    let (kind, data) = find(id)?;
    if kind != Kind::Tree {
        return Err(fail(invalid("git tree entry has the wrong object type")));
    }
    charge(used, &data)?;
    let children: Vec<(Oid, bool)> = tree::entries(&data, budget.objects)
        .map_err(fail)?
        .into_iter()
        .filter_map(|(_, node)| match node {
            Node::Directory(id) => Some((id, true)),
            Node::Regular(id, _) | Node::Symlink(id) => Some((id, false)),
            Node::Submodule(_) => None,
        })
        .collect();
    objects.insert(kind, data);
    for (child, directory) in children {
        if objects.get(&child).is_some() {
            continue;
        }
        if directory {
            load_tree(objects, &child, find, budget, used, depth + 1, label)?;
        } else {
            let (kind, data) = find(&child)?;
            if kind != Kind::Blob {
                return Err(fail(invalid("git tree entry has the wrong object type")));
            }
            charge(used, &data)?;
            objects.insert(kind, data);
        }
    }
    Ok(())
}

// Commits reachable from `rev`, including itself, as Nix counts revCount.
fn count_history(
    rev: Oid,
    find: &impl Fn(&Oid) -> Result<(Kind, Vec<u8>), Failure>,
    label: &str,
) -> Result<u64, Failure> {
    let fail = |e| failure(label, e);
    let mut seen = HashSet::from([rev]);
    let mut queue = vec![rev];
    while let Some(id) = queue.pop() {
        let commit = match find(&id)? {
            (Kind::Commit, data) => tree::commit(&data).map_err(fail)?,
            _ => return Err(fail(invalid("git history is incomplete"))),
        };
        for parent in commit.parents {
            if seen.insert(parent) {
                if seen.len() > MAX_HISTORY_OBJECTS {
                    return Err(fail(io::Error::new(
                        io::ErrorKind::Unsupported,
                        LimitExceeded::new("git history exceeds the commit limit"),
                    )));
                }
                queue.push(parent);
            }
        }
    }
    Ok(seen.len() as u64)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tracked {
    Regular(Oid, bool),
    Symlink(Oid),
    Gitlink(Oid),
}

// Every non-directory path of a tree, as Git records it.
fn flatten(
    objects: &Objects,
    id: &Oid,
    prefix: &mut Vec<u8>,
    out: &mut BTreeMap<Vec<u8>, Tracked>,
) -> io::Result<()> {
    let Some((Kind::Tree, data)) = objects.get(id) else {
        return Err(invalid("git pack is missing a tree object"));
    };
    for (name, node) in tree::entries(data, usize::MAX)? {
        let start = prefix.len();
        if start > 0 {
            prefix.push(b'/');
        }
        prefix.extend_from_slice(name);
        match node {
            Node::Directory(child) => flatten(objects, &child, prefix, out)?,
            Node::Regular(blob, executable) => {
                out.insert(prefix.clone(), Tracked::Regular(blob, executable));
            }
            Node::Symlink(blob) => {
                out.insert(prefix.clone(), Tracked::Symlink(blob));
            }
            Node::Submodule(commit) => {
                out.insert(prefix.clone(), Tracked::Gitlink(commit));
            }
        }
        prefix.truncate(start);
    }
    Ok(())
}

/// Whether the index or the worktree differs from the commit's tree, as
/// `git status` would report it, ignoring untracked files and the contents
/// of submodules.
fn dirty(
    objects: &Objects,
    tree: &Oid,
    index: &gix::index::State,
    workdir: &Path,
) -> io::Result<bool> {
    let mut committed = BTreeMap::new();
    flatten(objects, tree, &mut Vec::new(), &mut committed)?;
    let mut staged = BTreeMap::new();
    for entry in index.entries() {
        if entry.stage_raw() != 0 {
            return Ok(true);
        }
        let path: &[u8] = entry.path(index).as_ref();
        let id = oid(entry.id);
        let tracked = match entry.mode {
            gix::index::entry::Mode::COMMIT => Tracked::Gitlink(id),
            gix::index::entry::Mode::SYMLINK => Tracked::Symlink(id),
            gix::index::entry::Mode::FILE_EXECUTABLE => Tracked::Regular(id, true),
            gix::index::entry::Mode::FILE => Tracked::Regular(id, false),
            _ => return Ok(true),
        };
        staged.insert(path.to_vec(), tracked);
    }
    if staged != committed {
        return Ok(true);
    }
    let mut directories = HashSet::new();
    for (path, tracked) in &staged {
        let path = std::str::from_utf8(path).map_err(|_| invalid("Git index path is not UTF-8"))?;
        // Git takes everything below a linked directory for deleted, so never
        // look there.
        for (end, _) in path.match_indices('/') {
            if directories.insert(&path[..end])
                && !workdir
                    .join(&path[..end])
                    .symlink_metadata()
                    .is_ok_and(|meta| meta.is_dir())
            {
                return Ok(true);
            }
        }
        let file = workdir.join(path);
        let Ok(meta) = file.symlink_metadata() else {
            return Ok(true);
        };
        let matches = match *tracked {
            // The submodule's own worktree is not compared.
            Tracked::Gitlink(_) => true,
            Tracked::Symlink(id) => {
                meta.file_type().is_symlink() && {
                    use std::os::unix::ffi::OsStrExt;
                    let target = std::fs::read_link(&file)?;
                    object_id(Kind::Blob, target.as_os_str().as_bytes()) == id
                }
            }
            Tracked::Regular(id, executable) => {
                use std::os::unix::fs::PermissionsExt;
                let Some((Kind::Blob, blob)) = objects.get(&id) else {
                    return Err(invalid("git pack is missing a blob object"));
                };
                meta.file_type().is_file()
                    && (meta.permissions().mode() & 0o100 != 0) == executable
                    && meta.len() == blob.len() as u64
                    && same_contents(&file, blob)?
            }
        };
        if !matches {
            return Ok(true);
        }
    }
    Ok(false)
}

// Compare a file with a committed blob in bounded reads, so a file that
// grew is never read whole.
fn same_contents(file: &Path, blob: &[u8]) -> io::Result<bool> {
    use std::io::Read;
    let mut reader = std::fs::File::open(file)?.take(blob.len() as u64 + 1);
    let mut buf = vec![0; (64 << 10).min(blob.len() + 1)];
    let mut offset = 0;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => return Ok(offset == blob.len()),
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if blob.get(offset..offset + n) != Some(&buf[..n]) {
            return Ok(false);
        }
        offset += n;
    }
}
