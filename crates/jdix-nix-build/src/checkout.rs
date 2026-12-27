//! Whether a Git worktree still is what its HEAD commit checks out to.
//!
//! The rules are those that black-box runs of Nix 2.36 showed. They are Git's but
//! for these: file times count to the nanosecond whatever `core.checkStat` says,
//! a `filter` never runs, and a `working-tree-encoding` is not decoded. Such a
//! file is therefore clean only while its times are the index's. The conversions
//! are those of gitattributes(5): line endings and `$Id$`.
mod attributes;
mod gitconfig;

use attributes::Attributes;
use gix::bstr::ByteSlice;
use gix::index::{self, entry};
use gix::objs::{
    Kind, Tree, WriteTo, compute_hash,
    tree::{Entry as TreeEntry, EntryKind},
};
use gix::{open::Permissions, sec::Permission};
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub use gitconfig::check_own;

/// An error is a message for the user. It never quotes a file of Git.
pub type Result<T> = std::result::Result<T, String>;

/// A file of the worktree, as the caller sees it.
pub enum Found<'a> {
    Link(Cow<'a, [u8]>),
    File {
        size: u64,
        executable: bool,
        read: Box<dyn FnOnce() -> Result<Cow<'a, [u8]>> + 'a>,
    },
}

/// The folders of a worktree that are none of its links, as far as they were asked for.
/// Git takes what is below a linked folder for deleted, whatever the link leads to.
#[derive(Default)]
pub struct Folders(HashSet<PathBuf>);

impl Folders {
    /// Whether every folder above `path`, which is relative to `root`, is a real one.
    pub fn are_real(&mut self, root: &Path, path: &Path) -> bool {
        let parent = path.parent().unwrap_or(Path::new(""));
        if self.0.contains(parent) {
            return true;
        }
        // The outer ones first: below a link, the inner ones look real, too.
        let mut folder = PathBuf::new();
        for name in parent {
            folder.push(name);
            if self.0.contains(&folder) {
                continue;
            }
            let meta = root.join(&folder).symlink_metadata();
            if !meta.is_ok_and(|meta| meta.is_dir()) {
                return false;
            }
            self.0.insert(folder.clone());
        }
        true
    }
}

/// Compare HEAD's tree with the index, and the index with the files at `root`.
/// `find` gives the tracked file at a path, or None if there is none. What it gives must
/// not be newer than the call. `repo` is open with nothing but its own configuration,
/// after [check_own]. `warn` hears of files of Git that can't be read, if converted files
/// depend on them.
pub fn is_clean<'a>(
    repo: &gix::Repository,
    root: &Path,
    index: &index::File,
    head: gix::ObjectId,
    find: &dyn Fn(&[u8]) -> Result<Option<Found<'a>>>,
    warn: &mut dyn FnMut(&str),
) -> Result<bool> {
    if tree_id(index)? != Some(head) {
        return Ok(false);
    }

    let mut skipped = Vec::new();
    let repo = open(root, repo, &mut skipped)?;
    let config = repo.config_snapshot();
    let enabled = |key: &str| config.boolean(key).unwrap_or(true);
    let trust_mode = enabled("core.fileMode");
    let symlinks = enabled("core.symlinks");
    let times = entry::stat::Options {
        trust_ctime: enabled("core.trustctime"),
        check_stat: true,
        use_nsec: true,
        use_stdev: false,
    };
    let mut attributes = None;
    let mut folders = Folders::default();
    for entry in index.entries() {
        if entry.flags.contains(entry::Flags::ASSUME_VALID) {
            continue;
        }
        let path = entry.path(index);
        let on_disk = root.join(gix::path::from_bstr(path).map_err(git)?);
        let gitlink = entry.mode == entry::Mode::COMMIT;
        // Taken before the times, so that times of the index vouch for what was found.
        let found = if gitlink { None } else { find(path.as_ref())? };
        let Ok(meta) = index::fs::Metadata::from_path_no_follow(&on_disk) else {
            // A submodule that isn't checked out.
            if gitlink {
                continue;
            }
            return Ok(false);
        };
        if entry.flags.contains(entry::Flags::SKIP_WORKTREE) {
            if gitlink || folders.are_real(root, &gix::path::from_bstr(path).map_err(git)?) {
                continue;
            }
            return Ok(false);
        }
        if gitlink {
            if meta.is_dir() {
                continue;
            }
            return Ok(false);
        }
        let link = entry.mode == entry::Mode::SYMLINK;
        let size = match &found {
            Some(Found::Link(target)) if link => target.len() as u64,
            Some(Found::File { size, .. }) if link && !symlinks => *size,
            Some(Found::File {
                size, executable, ..
            }) if !link
                && (!trust_mode || *executable == (entry.mode == entry::Mode::FILE_EXECUTABLE)) =>
            {
                *size
            }
            _ => return Ok(false),
        } as u32;
        let stat = entry::Stat::from_fs(&meta).map_err(git)?;
        if size == stat.size
            && entry.stat.matches(&stat, times)
            && !entry.stat.is_racy(index.timestamp(), times)
        {
            continue;
        }
        // An index without sizes has 0 here.
        if entry.stat.size != 0 && entry.stat.size != size {
            return Ok(false);
        }
        let contents = match found {
            Some(Found::Link(target)) => target,
            Some(Found::File { read, .. }) => read()?,
            None => return Ok(false),
        };
        let contents = &*contents;
        let mut converted = Vec::new();
        let mut bytes = contents;
        if !link && (contents.find_byte(b'\r').is_some() || contents.contains_str("$Id:")) {
            let attributes = match &mut attributes {
                Some(attributes) => attributes,
                none => none.insert(Attributes::new(&repo, root, index)?),
            };
            if attributes.convert(path, entry.id, contents, &mut converted)? {
                bytes = &converted;
            }
            // Git and Nix go on without such a file, too.
            for file in skipped.drain(..).chain(attributes.skipped.drain(..)) {
                warn(&format!(
                    "Git's file {} can't be read, so it doesn't count",
                    file.display()
                ));
            }
        }
        let id = compute_hash(gix::hash::Kind::Sha1, Kind::Blob, bytes).map_err(git)?;
        if id != entry.id {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The tree that a commit of the index would have, without reading any object.
/// None for an index that Git can't commit, such as one with a conflict.
fn tree_id(index: &index::File) -> Result<Option<gix::ObjectId>> {
    // The directories that lead to the current entry, the root first.
    let mut open: Vec<(&[u8], Tree)> = vec![(b"", Tree::default())];
    for entry in index.entries() {
        let Some(mode) = entry.mode.to_tree_entry_mode() else {
            return Ok(None);
        };
        if entry.stage_raw() != 0 {
            return Ok(None);
        }
        let mut names: Vec<&[u8]> = entry.path(index).split(|byte| *byte == b'/').collect();
        let filename = names.pop().unwrap_or_default();
        let shared = open[1..]
            .iter()
            .zip(&names)
            .take_while(|((name, _), other)| name == *other)
            .count();
        while open.len() > shared + 1 {
            close(&mut open)?;
        }
        open.extend(names[shared..].iter().map(|name| (*name, Tree::default())));
        if let Some((_, tree)) = open.last_mut() {
            tree.entries.push(TreeEntry {
                mode,
                filename: filename.into(),
                oid: entry.id,
            });
        }
    }
    while open.len() > 1 {
        close(&mut open)?;
    }
    open.pop().map(|(_, root)| hash_tree(root)).transpose()
}

/// Put the innermost directory into the one around it.
fn close(open: &mut Vec<(&[u8], Tree)>) -> Result<()> {
    if let Some((name, tree)) = open.pop() {
        let oid = hash_tree(tree)?;
        if let Some((_, parent)) = open.last_mut() {
            parent.entries.push(TreeEntry {
                mode: EntryKind::Tree.into(),
                filename: name.into(),
                oid,
            });
        }
    }
    Ok(())
}

fn hash_tree(mut tree: Tree) -> Result<gix::ObjectId> {
    tree.entries.sort_unstable();
    let mut bytes = Vec::new();
    tree.write_to(&mut bytes).map_err(git)?;
    compute_hash(gix::hash::Kind::Sha1, Kind::Tree, &bytes).map_err(git)
}

/// The repository with the user's Git configuration, which decides how files are
/// checked out. Nothing here runs a program or takes `GIT_*` variables.
fn open(
    root: &Path,
    repo: &gix::Repository,
    skipped: &mut Vec<PathBuf>,
) -> Result<gix::Repository> {
    let mut permissions = Permissions::isolated();
    permissions.config.system = true;
    permissions.config.git = true;
    permissions.config.user = true;
    permissions.config.includes = true;
    permissions.attributes.system = true;
    permissions.attributes.git = true;
    permissions.env.home = Permission::Allow;
    permissions.env.xdg_config_home = Permission::Allow;
    let invalid = gitconfig::check(repo.git_dir(), repo.common_dir(), skipped)?;
    let options = gix::open::Options::default().permissions(permissions);
    // Not the reason of gix: it can quote the configuration, and so a password.
    gix::open_opts(root, options).map_err(|_| {
        invalid.unwrap_or_else(|| gitconfig::error("a file can't be read, or includes never end"))
    })
}

fn git(err: impl std::fmt::Display) -> String {
    format!("comparing the Git worktree with HEAD: {err}")
}
