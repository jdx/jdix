#[cfg(feature = "verified-sources")]
mod archive;
#[cfg(feature = "verified-sources")]
mod local;

use crate::parse::{self, Expr};
use crate::{Error, Result};
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

pub(crate) const ROOT: &str = "flake.nix";
pub(crate) const MAX_FILES: usize = 128;
pub(crate) const MAX_PATH: usize = 512;

// The arena owns parsed expressions for one plan. Closures can borrow a file
// even after its import returns. No source or result is shared between callers.
struct Source<'a> {
    bytes: &'a [u8],
    expr: OnceCell<Result<Expr>>,
    // Set when this file is imported as a large module. Files with the same
    // bytes hold the same cell.
    #[cfg(feature = "verified-sources")]
    large: OnceCell<Rc<OnceCell<parse::large::Module>>>,
    // A large import whose text no readFile has paid for.
    #[cfg(feature = "verified-sources")]
    unread: std::cell::Cell<bool>,
}

// A slot is local to this arena. It is never a lock label or a path
// component, so a relative literal cannot name or traverse into another tree.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TreeId(usize);

pub(crate) const ROOT_TREE: TreeId = TreeId(0);

impl TreeId {
    /// The tree of the archive at this position in an archive bundle.
    #[cfg(feature = "verified-sources")]
    pub(crate) const fn archive(index: usize) -> Self {
        Self(index)
    }

    #[cfg(feature = "verified-sources")]
    pub(crate) const fn index(self) -> usize {
        self.0
    }
}

pub(crate) struct Origin {
    tree: TreeId,
    path: String,
    #[cfg(feature = "verified-sources")]
    strict_root: bool,
}

impl Origin {
    pub(crate) fn root() -> Self {
        Self {
            tree: ROOT_TREE,
            path: ROOT.into(),
            #[cfg(feature = "verified-sources")]
            strict_root: false,
        }
    }

    /// The path of a file in the root's own tree.
    #[cfg(feature = "verified-sources")]
    pub(crate) fn root_path(&self) -> Option<&str> {
        (self.tree == ROOT_TREE).then_some(&self.path)
    }

    #[cfg(feature = "verified-sources")]
    pub(crate) fn local_root() -> Self {
        Self {
            tree: ROOT_TREE,
            path: ROOT.into(),
            strict_root: true,
        }
    }

    #[cfg(feature = "verified-sources")]
    pub(crate) fn local_file(path: &str) -> Self {
        Self {
            tree: ROOT_TREE,
            path: path.into(),
            strict_root: true,
        }
    }
}

struct Tree<'a> {
    files: BTreeMap<&'a str, Source<'a>>,
    directories: BTreeSet<&'a str>,
}

pub(crate) struct Bundle<'a> {
    #[cfg(feature = "verified-sources")]
    archive: Option<archive::Archives<'a>>,
    #[cfg(feature = "verified-sources")]
    local: Option<local::LocalDir>,
    trees: Vec<Tree<'a>>,
    remaining_files: usize,
    remaining_bytes: usize,
    state: parse::ParseState,
}

impl<'a> Bundle<'a> {
    pub(crate) fn new(sources: &'a BTreeMap<String, String>) -> Result<Self> {
        let mut bundle = Self {
            #[cfg(feature = "verified-sources")]
            archive: None,
            #[cfg(feature = "verified-sources")]
            local: None,
            trees: Vec::new(),
            remaining_files: MAX_FILES,
            remaining_bytes: parse::MAX_SOURCE,
            state: parse::ParseState::new(),
        };
        bundle.add_tree(sources, true)?;
        Ok(bundle)
    }

    #[cfg(feature = "verified-sources")]
    pub(crate) fn from_local_dir(
        dir: &std::path::Path,
        limits: &crate::archive::Limits,
    ) -> Result<(Self, parse::Expr)> {
        let local = local::LocalDir::open(dir, limits)?;
        let state = parse::ParseState::archive(limits.tokens, limits.module_bytes);
        let root = parse::parse_module("null", Some(Origin::local_root()), &state, None)?;
        let bundle = Self {
            archive: None,
            local: Some(local),
            trees: Vec::new(),
            remaining_files: limits.files,
            remaining_bytes: limits.bytes,
            state,
        };
        Ok((bundle, root))
    }

    #[cfg(feature = "verified-sources")]
    pub(crate) fn has_source_paths(&self) -> bool {
        self.archive.is_some() || self.local.is_some()
    }

    #[cfg(feature = "verified-sources")]
    pub(crate) fn local_root(&self, tree: TreeId) -> Option<&str> {
        if tree == ROOT_TREE {
            self.local.as_ref().map(local::LocalDir::display_root)
        } else {
            None
        }
    }

    // Charge every entry, including unused files. Commit the tree and
    // both counters together only once the whole namespace is valid.
    pub(crate) fn add_tree(
        &mut self,
        sources: &'a BTreeMap<String, String>,
        flake: bool,
    ) -> Result<TreeId> {
        let remaining_files = self
            .remaining_files
            .checked_sub(sources.len())
            .ok_or(Error::Limit)?;
        let mut remaining_bytes = self.remaining_bytes;
        let mut files = BTreeMap::new();
        let mut directories = BTreeSet::new();
        for (path, text) in sources {
            remaining_bytes = remaining_bytes
                .checked_sub(text.len())
                .ok_or(Error::Limit)?;
            if path.len() > MAX_PATH || !valid_name(path) {
                return Err(Error::InvalidSourcePath);
            }
            // A virtual entry cannot be both a file and a directory.
            for (i, _) in path.match_indices('/') {
                let directory = &path[..i];
                if sources.contains_key(directory) {
                    return Err(Error::InvalidSourcePath);
                }
                directories.insert(directory);
            }
            files.insert(
                path.as_str(),
                Source {
                    bytes: text.as_bytes(),
                    expr: OnceCell::new(),
                    #[cfg(feature = "verified-sources")]
                    large: OnceCell::new(),
                    #[cfg(feature = "verified-sources")]
                    unread: std::cell::Cell::new(false),
                },
            );
        }
        if flake && !files.contains_key(ROOT) {
            return Err(Error::MissingSource(ROOT.to_owned()));
        }
        let id = TreeId(self.trees.len());
        self.trees.push(Tree { files, directories });
        self.remaining_files = remaining_files;
        self.remaining_bytes = remaining_bytes;
        Ok(id)
    }

    // Exact file access, without the directory fallback used by import.
    pub(crate) fn read(
        &self,
        tree: TreeId,
        path: &str,
        #[cfg(feature = "verified-sources")] index_catalog: impl FnOnce(&'a str) -> bool,
    ) -> Result<&[u8]> {
        #[cfg(feature = "verified-sources")]
        if let Some(local) = &self.local {
            if tree != ROOT_TREE {
                return Err(Error::InvalidSourcePath);
            }
            return local.read(path);
        }
        #[cfg(feature = "verified-sources")]
        if let Some(archive) = &self.archive {
            return archive.read(tree, path, index_catalog);
        }
        self.trees
            .get(tree.0)
            .and_then(|tree| tree.files.get(path))
            .map(|source| source.bytes)
            .ok_or_else(|| Error::MissingSource(path.to_owned()))
    }

    pub(crate) fn order(&self) -> &parse::IdentifierOrder {
        &self.state.order
    }

    /// Where the user's own flake has the variable or selection at this address.
    #[cfg(feature = "verified-sources")]
    pub(crate) fn use_position(&self, place: usize) -> Option<parse::Position> {
        self.state.uses.position(place)
    }

    pub(crate) fn root(&self) -> Result<&Expr> {
        self.load(ROOT_TREE, ROOT).map(|(_, expr)| expr)
    }

    pub(crate) fn load(&self, tree: TreeId, path: &str) -> Result<(&str, &Expr)> {
        self.load_sized(tree, path)
            .map(|(name, expr, _)| (name, expr))
    }

    /// Like `load`, with the length of the module's source text.
    pub(crate) fn load_sized(&self, tree: TreeId, path: &str) -> Result<(&str, &Expr, usize)> {
        #[cfg(feature = "verified-sources")]
        if let Some(local) = &self.local {
            if tree != ROOT_TREE {
                return Err(Error::InvalidSourcePath);
            }
            return local.load(path, &self.state);
        }
        #[cfg(feature = "verified-sources")]
        if let Some(archive) = &self.archive {
            let (name, source) = archive.get(tree, path, true)?;
            // Positions name the file by its logical store path.
            let file = format!("{}/{name}", archive.root(tree)?);
            let expr = source.parse(tree, name, &file, &self.state)?;
            return Ok((name, expr, source.bytes.len()));
        }
        let index = self.trees.get(tree.0).ok_or(Error::InvalidSourcePath)?;
        let default;
        let path = if path.is_empty() {
            "default.nix"
        } else if index.directories.contains(path) {
            default = format!("{path}/default.nix");
            &default
        } else {
            path
        };
        let (name, source) = index
            .files
            .get_key_value(path)
            .ok_or_else(|| Error::MissingSource(path.to_owned()))?;
        let expr = source.parse(tree, name, name, &self.state)?;
        Ok((name, expr, source.bytes.len()))
    }
}

impl Source<'_> {
    fn parse(
        &self,
        tree: TreeId,
        name: &str,
        file: &str,
        state: &parse::ParseState,
    ) -> Result<&Expr> {
        self.expr
            .get_or_init(|| {
                let origin = Origin {
                    tree,
                    path: name.into(),
                    #[cfg(feature = "verified-sources")]
                    strict_root: false,
                };
                let text = std::str::from_utf8(self.bytes)
                    .map_err(|_| Error::Unsupported("non-UTF-8 source"))?;
                #[cfg(feature = "verified-sources")]
                if let Some(module) = self.large.get() {
                    return parse::large::parse(text, origin, file, &state.order, module);
                }
                parse::parse_module(text, Some(origin), state, Some(file))
            })
            .as_ref()
            .map_err(Clone::clone)
    }
}

// Accept only one canonical suffix. A string alone cannot identify a tree.
pub(crate) fn source_suffix(suffix: &str) -> Result<&str> {
    suffix
        .strip_prefix('/')
        .filter(|path| path.len() <= MAX_PATH && valid_name(path))
        .ok_or(Error::InvalidSourcePath)
}

// The store's rules for a relative path inside an archive: any component
// name it accepts, but never an empty, current or parent component.
#[cfg(feature = "verified-sources")]
fn store_name(path: &str) -> bool {
    path.len() <= MAX_PATH
        && !path.contains(['\0', '\\', ':'])
        && path
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && part.len() <= 255)
}

/// Whether a relative path string has components that [lexical_join]
/// resolves. The empty path names the root itself.
#[cfg(feature = "verified-sources")]
pub(crate) fn needs_lexical_join(path: &str) -> bool {
    !path.is_empty() && path.split('/').any(|part| matches!(part, "" | "." | ".."))
}

/// Append `path` to the archive path `base`, dropping `.` and empty
/// components and letting `..` remove the previous one, as Nix 2.36 does
/// for a path string. `None` if `..` would leave the tree.
#[cfg(feature = "verified-sources")]
pub(crate) fn lexical_join(mut base: String, path: &str) -> Option<String> {
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if base.is_empty() => return None,
            ".." => base.truncate(base.rfind('/').unwrap_or(0)),
            part => {
                if !base.is_empty() {
                    base.push('/');
                }
                base.push_str(part);
            }
        }
    }
    Some(base)
}

fn valid_name(path: &str) -> bool {
    path.split('/').all(|part| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-._".contains(&b))
    })
}

// Validate the literal while parsing its file, without looking up its target.
// Share the importer instead of copying a long directory into every path.
pub(crate) struct SourcePath {
    importer: Rc<Origin>,
    prefix_len: usize,
    tail: String,
}

impl SourcePath {
    // An input can export independent lazy outputs. If a relative literal
    // escapes, retain no target, even if later components would return to
    // the original directory. Still check syntax and length before deferring.
    pub(crate) fn parse(importer: Rc<Origin>, relative: &str) -> Result<Option<Self>> {
        if !relative.contains('/') {
            return Err(Error::InvalidSourcePath);
        }
        // Normalize lexically before lookup. A parent first cancels a literal
        // component, then consumes a directory of the defining file. Never
        // allow even a temporary escape from the bundle.
        let mut slashes = importer.path.rmatch_indices('/');
        let mut prefix_len = slashes.next().map_or(0, |(i, _)| i + 1);
        let mut tail = String::new();
        let mut escaped = false;
        for part in relative.split('/') {
            match part {
                "." => {}
                ".." if !tail.is_empty() => tail.truncate(tail.rfind('/').unwrap_or(0)),
                ".." if prefix_len > 0 => {
                    prefix_len = slashes.next().map_or(0, |(i, _)| i + 1);
                }
                ".." if importer.tree != ROOT_TREE || {
                    #[cfg(feature = "verified-sources")]
                    {
                        importer.strict_root
                    }
                    #[cfg(not(feature = "verified-sources"))]
                    {
                        false
                    }
                } =>
                {
                    escaped = true
                }
                part if valid_name(part) => {
                    if !tail.is_empty() {
                        tail.push('/');
                    }
                    tail.push_str(part);
                }
                _ => return Err(Error::InvalidSourcePath),
            }
        }
        if tail.is_empty() {
            // Drop the separator. The root directory has the empty name.
            prefix_len = prefix_len.saturating_sub(1);
        }
        if prefix_len + tail.len() > MAX_PATH {
            return Err(Error::InvalidSourcePath);
        }
        if escaped {
            return Ok(None);
        }
        Ok(Some(Self {
            importer,
            prefix_len,
            tail,
        }))
    }

    /// Like [Self::append_archive_path] for a child suffix, but resolves
    /// `.`, `..` and empty components lexically, as Nix 2.36 does for a
    /// path string, as in crane's `"${cargoToml}/../src"`. A suffix that
    /// leaves the tree is an error.
    #[cfg(feature = "verified-sources")]
    pub(crate) fn join_lexical(&self, suffix: &str) -> Result<Self> {
        let rest = suffix.strip_prefix('/').ok_or(Error::InvalidSourcePath)?;
        // A bare "/" names the path itself, as Nix drops a trailing slash.
        if !rest.is_empty() && !needs_lexical_join(rest) {
            return self.append_archive_path(suffix);
        }
        let (_, tail) = self.target();
        let tail = lexical_join(tail, rest).ok_or(Error::InvalidSourcePath)?;
        if !tail.is_empty() && !store_name(&tail) {
            return Err(Error::InvalidSourcePath);
        }
        Ok(Self {
            importer: self.importer.clone(),
            prefix_len: 0,
            tail,
        })
    }

    // Nix adds text to the final path component, so ./lib/v + "ersion"
    // names ./lib/version. At the root only a child suffix is safe.
    // Extending the root name itself would name a different store path.
    #[cfg(feature = "verified-sources")]
    pub(crate) fn append_archive_path(&self, suffix: &str) -> Result<Self> {
        let (_, mut tail) = self.target();
        let suffix = if tail.is_empty() {
            suffix.strip_prefix('/').ok_or(Error::InvalidSourcePath)?
        } else {
            suffix
        };
        if tail.len() + suffix.len() > MAX_PATH {
            return Err(Error::InvalidSourcePath);
        }
        tail.push_str(suffix);
        // Check the joined component length and every path segment before
        // performing any lookup, including through a symlink.
        if !store_name(&tail) {
            return Err(Error::InvalidSourcePath);
        }
        Ok(Self {
            importer: self.importer.clone(),
            prefix_len: 0,
            tail,
        })
    }

    /// A path inside an archive tree, named by a verified store path string.
    /// Unlike a path literal, any name the store accepts can be spelled,
    /// such as `hello world.nix`. Parent components are still rejected.
    #[cfg(feature = "verified-sources")]
    pub(crate) fn archive_entry(tree: TreeId, path: &str) -> Result<Self> {
        if !(path.is_empty() || store_name(path)) {
            return Err(Error::InvalidSourcePath);
        }
        Ok(Self {
            importer: Rc::new(Origin {
                tree,
                path: String::new(),
                strict_root: false,
            }),
            prefix_len: 0,
            tail: path.into(),
        })
    }

    #[cfg(feature = "verified-sources")]
    pub(crate) fn archive_parent(&self) -> Option<Self> {
        let (_, mut tail) = self.target();
        if tail.is_empty() {
            return None;
        }
        tail.truncate(tail.rfind('/').unwrap_or(0));
        Some(Self {
            importer: self.importer.clone(),
            prefix_len: 0,
            tail,
        })
    }

    /// The target relative to the directory of the file naming it, in normal
    /// form. Nix 2.36 locks a path literal in a flake's inputs this way.
    pub(crate) fn relative_to_importer(&self) -> String {
        let (_, target) = self.target();
        let split = |path: &str| -> Vec<String> {
            let parts = path.split('/').filter(|part| !part.is_empty());
            parts.map(str::to_owned).collect()
        };
        let mut from = split(&self.importer.path);
        from.pop();
        let to = split(&target);
        let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
        let mut path = vec!["..".to_owned(); from.len() - shared];
        path.extend_from_slice(&to[shared..]);
        if path.is_empty() {
            return ".".into();
        }
        path.join("/")
    }

    /// The module file that `origin` names.
    #[cfg(feature = "verified-sources")]
    pub(crate) fn module(origin: Rc<Origin>) -> Self {
        Self {
            prefix_len: origin.path.len(),
            importer: origin,
            tail: String::new(),
        }
    }

    pub(crate) fn target_len(&self) -> usize {
        self.prefix_len + self.tail.len()
    }

    pub(crate) fn target(&self) -> (TreeId, String) {
        (
            self.importer.tree,
            format!("{}{}", &self.importer.path[..self.prefix_len], self.tail),
        )
    }
}
