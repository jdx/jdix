mod copies;

use super::{Bundle, MAX_PATH, Origin, Source, TreeId};
use crate::archive::MAX_MANIFEST;
use crate::{Error, Result, parse};
use jdix_store::source::{Contents, Entry, LargeSource};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, btree_map};
use std::io::ErrorKind;
use std::rc::Rc;

// Imported closures borrow their syntax until evaluation ends. Only populate
// slots on demand. A regular entry always borrows the verified NAR bytes,
// even in a rebased directory. Charge the full text once per canonical path
// and tree, just as for a separately allocated module.
pub(super) struct Archives<'a> {
    trees: Vec<OnceCell<Archive<'a>>>,
    // Plain path lookup must never reveal extra fetchTree inputs or their copies.
    visible_sources: usize,
    first_import: usize,
    // Trees fetched during evaluation take source IDs from here on.
    first_fetched: usize,
    next_fetched: Cell<usize>,
    imports: BTreeMap<(&'a str, &'a str), TreeId>,
    read_outputs: RefCell<BTreeMap<String, String>>,
    // The outputs read through their own context. Two outputs can share a
    // logical path, so this is kept apart from `read_outputs`.
    read_imports: RefCell<BTreeSet<TreeId>>,
    copy_index: Cell<usize>,
    slots: Vec<OnceCell<(Rc<str>, Source<'a>)>>,
    // Symlinks to one canonical path share a slot. A copied root has
    // a distinct tree ID, even when its source bytes are identical.
    canonical: RefCell<BTreeMap<(TreeId, Rc<str>), usize>>,
    bytes: Cell<usize>,
    // Only a verified closure can spend this allowance. The ordinary file
    // and path counters apply even to these few oversized imports.
    large: Option<LargeImports>,
    // Lookup paths cached across all trees, including directories.
    cached: Cell<usize>,
    path_limit: usize,
}

struct LargeImports {
    module_bytes: usize,
    modules: [LargeImport; parse::large::MAX_MODULES],
}

/// A file whose text the ordinary byte budget doesn't pay for.
#[derive(Default)]
struct LargeImport {
    slot: Cell<Option<usize>>,
    charged_as_text: Cell<bool>,
}

impl LargeImports {
    fn find(&self, slot: usize) -> Option<&LargeImport> {
        self.modules.iter().find(|m| m.slot.get() == Some(slot))
    }
}

#[derive(Clone)]
enum Storage<'a> {
    Input(&'a LargeSource<'a>),
    Directory(Rc<LargeSource<'a>>),
}

impl<'a> Storage<'a> {
    fn source(&self) -> &LargeSource<'a> {
        match self {
            Self::Input(input) => input,
            Self::Directory(copy) => copy,
        }
    }
}

struct Archive<'a> {
    // Preserve the input's identity even if another tree has the same
    // bytes and therefore the same store path.
    source: usize,
    storage: Storage<'a>,
    root: String,
    copied: Cell<bool>,
    // A read-only view of a filtered copy. Ordinary copies never share
    // its slot, since the view cannot copy its subdirectories.
    filtered: Option<Rc<crate::eval::FilteredCopy>>,
    // Authenticated store-path references of an imported derivation output,
    // used by `builtins.readFile` to attach `Opaque` string context.
    references: Option<&'a BTreeSet<String>>,
    reference_hashes: OnceCell<HashMap<[u8; 32], &'a str>>,
    // Cache link traversal too. A directory has no file slot.
    paths: RefCell<BTreeMap<String, Option<usize>>>,
}

impl<'a> Bundle<'a> {
    /// True when paths resolve inside verified archives.
    pub(crate) fn is_archive(&self) -> bool {
        self.archive.is_some()
    }

    /// The local root snapshot also backs its registered copies.
    pub(crate) fn is_local_root_tree(&self, tree: TreeId) -> bool {
        self.archive
            .as_ref()
            .and_then(|archives| archives.trees.get(tree.0)?.get())
            .is_some_and(|archive| archive.source == super::ROOT_TREE.0)
    }

    /// True when `tree` is backed by the full local root snapshot itself
    /// (not a mounted subdirectory copy or a filtered view).
    pub(crate) fn is_local_root_snapshot(&self, tree: TreeId) -> bool {
        self.archive
            .as_ref()
            .and_then(|archives| archives.trees.get(tree.0)?.get())
            .is_some_and(|archive| {
                archive.source == super::ROOT_TREE.0 && matches!(archive.storage, Storage::Input(_))
            })
    }

    /// A locked flake input, explicit `fetchTree` grant or tree fetched
    /// during evaluation (anything other than the root or an imported
    /// output). Nothing outside the evaluation holds a copy of it under
    /// another name, so the closure must export each copy it references.
    pub(crate) fn is_locked_input_tree(&self, tree: TreeId) -> bool {
        self.archive.as_ref().is_some_and(|archives| {
            archives
                .trees
                .get(tree.0)
                .and_then(OnceCell::get)
                .is_some_and(|archive| {
                    archive.filtered.is_none()
                        && archive.source != super::ROOT_TREE.0
                        && !(archives.first_import..archives.first_fetched)
                            .contains(&archive.source)
                })
        })
    }

    pub(crate) fn has_imports(&self) -> bool {
        self.archive.as_ref().is_some_and(|a| !a.imports.is_empty())
    }

    // A generated output is available only during evaluation. Its copies
    // must travel with the returned graph, including copies of its root.
    pub(crate) fn is_import_tree(&self, tree: TreeId) -> bool {
        self.archive.as_ref().is_some_and(|archives| {
            archives
                .trees
                .get(tree.0)
                .and_then(OnceCell::get)
                .is_some_and(|archive| {
                    (archives.first_import..archives.first_fetched).contains(&archive.source)
                })
        })
    }

    /// The verified source and logical store path of an archive tree.
    pub(crate) fn archive(&self, tree: TreeId) -> Option<(&LargeSource<'a>, &str)> {
        let archives = self.archive.as_ref()?;
        let archive = archives.trees.get(tree.0)?.get()?;
        Some((archive.storage.source(), archive.root.as_str()))
    }

    /// Authenticated store-path references of an imported output tree, indexed
    /// by their 32-byte Nix base32 store hash. Returns `None` when the tree is
    /// not an imported output or has no references.
    pub(crate) fn archive_references(&self, tree: TreeId) -> Option<&HashMap<[u8; 32], &'a str>> {
        let archives = self.archive.as_ref()?;
        let archive = archives.trees.get(tree.0)?.get()?;
        let references = archive.references.filter(|refs| !refs.is_empty())?;
        Some(archive.reference_hashes.get_or_init(|| {
            references
                .iter()
                .filter_map(|path| {
                    crate::verified::import::store_path_hash(path).map(|hash| (hash, path.as_str()))
                })
                .collect()
        }))
    }

    /// Whether this evaluation already read the imported output through
    /// its context, which is what lets Nix read it as plain text later.
    pub(crate) fn output_was_read(&self, drv: &str, name: &str) -> bool {
        let Some(archives) = self.archive.as_ref() else {
            return false;
        };
        archives
            .imports
            .get(&(drv, name))
            .is_some_and(|tree| archives.read_imports.borrow().contains(tree))
    }

    // This lookup is reserved for context strings whose complete path and
    // output were checked against a freshly evaluated derivation.
    pub(crate) fn imported_output<'t>(
        &self,
        drv: &str,
        name: &str,
        text: &'t str,
    ) -> Result<Option<(TreeId, &'t str)>> {
        let archives = self.archive.as_ref().ok_or(Error::InvalidSourcePath)?;
        let Some(&tree) = archives.imports.get(&(drv, name)) else {
            return Ok(None);
        };
        let archive = archives.tree(tree)?;
        let root = &archive.root;
        let rest = text
            .strip_prefix(root)
            .and_then(|suffix| {
                if suffix.is_empty() {
                    Some("")
                } else {
                    suffix.strip_prefix('/')
                }
            })
            .ok_or(Error::InvalidPackage(
                "incorrect import from derivation path",
            ))?;
        let mut read = archives.read_outputs.borrow_mut();
        let nar_hash = archive.storage.source().nix_nar_hash();
        if let Some(existing) = read.get(root) {
            if existing != &nar_hash {
                return Err(Error::InvalidPackage(
                    "conflicting import from derivation output digest",
                ));
            }
        } else {
            read.insert(root.clone(), nar_hash);
        }
        archives.read_imports.borrow_mut().insert(tree);
        Ok(Some((tree, rest)))
    }

    /// Each imported output path read during evaluation, mapped to the
    /// verified `sha256:<base32>` NAR digest of the archive evaluation read.
    pub(crate) fn take_read_outputs(&self) -> Result<BTreeMap<String, String>> {
        let archives = self.archive.as_ref().ok_or(Error::InvalidSourcePath)?;
        Ok(archives.read_outputs.take())
    }

    /// Find the archive whose logical store path is `text` or a parent of
    /// it, and return the remaining relative path.
    pub(crate) fn archive_tree<'t>(&self, text: &'t str) -> Option<(TreeId, &'t str)> {
        let archives = self.archive.as_ref()?;
        archives
            .trees
            .iter()
            .map_while(OnceCell::get)
            .enumerate()
            .find_map(|(i, archive)| {
                // A filtered view is reachable only through the typed
                // path or context the filter issued, never by its name.
                if archive.source >= archives.visible_sources || archive.filtered.is_some() {
                    return None;
                }
                let rest = text.strip_prefix(archive.root.as_str())?;
                let rest = match rest.strip_prefix('/') {
                    Some(rest) => rest,
                    None if rest.is_empty() => rest,
                    None => return None,
                };
                Some((TreeId(i), rest))
            })
    }

    pub(crate) fn from_archive(
        expression: &str,
        source: &'a LargeSource<'a>,
        limits: &crate::archive::Limits,
    ) -> Result<(Self, parse::Expr)> {
        Self::from_archives(expression, &[source], limits)
    }

    /// The first source is the root tree. Each tree's logical path is
    /// its complete archive copied with Nix's default `source` name.
    pub(crate) fn from_archives(
        expression: &str,
        sources: &[&'a LargeSource<'a>],
        limits: &crate::archive::Limits,
    ) -> Result<(Self, parse::Expr)> {
        Self::from_archives_with_extras(expression, sources, std::iter::empty(), &[], limits, false)
    }

    pub(crate) fn from_archives_with_extras(
        expression: &str,
        sources: &[&'a LargeSource<'a>],
        extras: impl Iterator<Item = &'a LargeSource<'a>>,
        outputs: &[crate::verified::ImportedOutput<'a>],
        limits: &crate::archive::Limits,
        fetches: bool,
    ) -> Result<(Self, parse::Expr)> {
        let bytes = limits
            .bytes
            .checked_sub(expression.len())
            .ok_or(Error::Limit)?;
        let mut state = parse::ParseState::archive(limits.tokens, limits.module_bytes);
        state.large_set = limits.large_set;
        let expr = parse::parse_file(expression, Some(Origin::root()), &state)?;
        let mut trees = Vec::new();
        for source in sources.iter().copied().chain(extras) {
            trees.push(OnceCell::from(Archive {
                copied: Cell::new(false),
                filtered: None,
                references: None,
                reference_hashes: OnceCell::new(),
                source: trees.len(),
                storage: Storage::Input(source),
                root: source.source_path().map_err(|_| Error::InvalidSourcePath)?,
                paths: RefCell::default(),
            }));
        }
        let first_import = trees.len();
        let mut imports = BTreeMap::new();
        for output in outputs {
            let index = trees.len();
            if imports
                .insert((output.drv, output.name), TreeId::archive(index))
                .is_some()
            {
                return Err(Error::InvalidPackage(
                    "duplicate import from derivation output",
                ));
            }
            trees.push(OnceCell::from(Archive {
                copied: Cell::new(false),
                filtered: None,
                references: output.references,
                reference_hashes: OnceCell::new(),
                source: index,
                storage: Storage::Input(output.archive),
                root: output.path.to_owned(),
                paths: RefCell::default(),
            }));
        }
        // One bounded arena for additional lexical roots. Each alias
        // shares its source bytes and spends the same import budgets.
        // Additional file slots do not increase the number of copied
        // roots or distinct lookups that an evaluation can request.
        let first_fetched = trees.len();
        let roots = limits.files.min(1024);
        // Each fetched tree needs a mount, and usually a root copy.
        let fetched = if fetches {
            2 * crate::locked_inputs::MAX_NODES
        } else {
            0
        };
        trees.resize_with(trees.len() + roots + fetched, OnceCell::new);
        Ok((
            Self {
                trees: Vec::new(),
                remaining_files: 0,
                remaining_bytes: 0,
                state,
                ancestor_alias: None,
                local: None,
                archive: Some(Archives {
                    // Bound all on-demand subdirectory indices independently
                    // from the original source set and the shared work limit.
                    copy_index: Cell::new(16 << 20),
                    trees,
                    visible_sources: sources.len(),
                    first_import,
                    first_fetched,
                    next_fetched: Cell::new(first_fetched),
                    imports,
                    read_outputs: RefCell::default(),
                    read_imports: RefCell::default(),
                    canonical: RefCell::default(),
                    slots: (1..limits.files).map(|_| OnceCell::new()).collect(),
                    bytes: Cell::new(bytes),
                    large: limits.large_set.then(|| LargeImports {
                        module_bytes: limits.module_bytes,
                        modules: Default::default(),
                    }),
                    cached: Cell::new(0),
                    path_limit: limits.paths,
                }),
            },
            expr,
        ))
    }
}

impl Bundle<'_> {
    /// Parse another expression string, such as a function to apply, with
    /// this bundle's budgets. Relative paths resolve as in the root
    /// expression. Positions name `file`, such as `«string»`.
    pub(crate) fn parse_expression(&self, text: &str, file: &str) -> Result<parse::Expr> {
        if let Some(local) = &self.local {
            local.charge_bytes(text.len())?;
            return parse::parse_module(text, Some(Origin::local_root()), &self.state, Some(file));
        }
        let archive = self.archive.as_ref().ok_or(Error::InvalidSourcePath)?;
        let bytes = archive
            .bytes
            .get()
            .checked_sub(text.len())
            .ok_or(Error::Limit)?;
        archive.bytes.set(bytes);
        parse::parse_module(text, Some(Origin::root()), &self.state, Some(file))
    }
}

impl<'a> Bundle<'a> {
    /// Mount a tree fetched during evaluation under the store path `name`
    /// gives it, normally `source`. Like an extra fetchTree input, only its
    /// context can reach it. The caller checks the name. Mounts of one
    /// fetch under several names share its verified index.
    pub(crate) fn mount_fetched(&self, source: Rc<LargeSource<'a>>, name: &str) -> Result<TreeId> {
        let root = source
            .named_source_path(name)
            .map_err(|_| Error::InvalidSourcePath)?;
        self.mount_fetched_at(source, &root)
    }

    /// Mount a fetched archive at a caller-computed logical store path, such
    /// as a flat-hashed `builtins.fetchurl` file.
    pub(crate) fn mount_fetched_at(
        &self,
        source: Rc<LargeSource<'a>>,
        root: &str,
    ) -> Result<TreeId> {
        let archives = self.archive.as_ref().ok_or(Error::InvalidSourcePath)?;
        let id = archives.next_fetched.get();
        let index = archives.trees.partition_point(|slot| slot.get().is_some());
        archives.mount(id, Storage::Directory(source), root, None)?;
        archives.next_fetched.set(id + 1);
        Ok(TreeId::archive(index))
    }
}

impl<'a> Archives<'a> {
    fn tree(&self, tree: TreeId) -> Result<&Archive<'a>> {
        self.trees
            .get(tree.0)
            .and_then(OnceCell::get)
            .ok_or(Error::InvalidSourcePath)
    }

    pub(super) fn read(
        &self,
        tree: TreeId,
        path: &str,
        index_catalog: impl FnOnce(&'a str) -> bool,
    ) -> Result<&'a [u8]> {
        self.lookup(tree, path, false, index_catalog)?
            .map(|(_, source)| source.bytes)
            .ok_or_else(|| Error::MissingSource(path.into()))
    }

    pub(super) fn get(
        &self,
        tree: TreeId,
        path: &str,
        import: bool,
    ) -> Result<(&str, &Source<'a>)> {
        match self.lookup(tree, path, import, |_| false)? {
            Some(slot) => Ok(slot),
            None if import => {
                let default = if path.is_empty() {
                    "default.nix".into()
                } else {
                    format!("{path}/default.nix")
                };
                self.lookup(tree, &default, true, |_| false)?
                    .ok_or(Error::MissingSource(default))
            }
            None => Err(Error::MissingSource(path.into())),
        }
    }

    /// The logical store path of a tree, used for source positions.
    pub(super) fn root(&self, tree: TreeId) -> Result<&str> {
        self.trees
            .get(tree.0)
            .and_then(OnceCell::get)
            .map(|archive| archive.root.as_str())
            .ok_or(Error::InvalidSourcePath)
    }

    fn lookup(
        &self,
        tree: TreeId,
        path: &str,
        import: bool,
        index_catalog: impl FnOnce(&'a str) -> bool,
    ) -> Result<Option<(&str, &Source<'a>)>> {
        if path.len() > MAX_PATH {
            return Err(Error::InvalidSourcePath);
        }
        let archive = self.tree(tree)?;
        let mut paths = archive.paths.borrow_mut();
        let index = match paths.get(path) {
            Some(index) => *index,
            None => {
                if self.cached.get() >= self.path_limit {
                    return Err(Error::Limit);
                }
                let (name, entry) = archive.storage.source().resolve(path).map_err(|e| match e
                    .kind()
                {
                    ErrorKind::NotFound => Error::MissingSource(path.into()),
                    _ => Error::InvalidSourcePath,
                })?;
                let index = match entry {
                    Entry::Directory => None,
                    Entry::Regular { contents, .. } => {
                        Some(self.admit(tree, name, contents, import, index_catalog)?)
                    }
                    Entry::Symlink { .. } => return Err(Error::InvalidSourcePath),
                };
                paths.insert(path.into(), index);
                self.cached.set(self.cached.get() + 1);
                index
            }
        };
        let Some(i) = index else {
            return Ok(None);
        };
        let (name, file) = self.slots[i].get().expect("admitted file");
        if let Some(large) = &self.large
            && file.bytes.len() > large.module_bytes
        {
            if import {
                if file.large.get().is_none() {
                    // A readFile already charged this file as ordinary text.
                    let module = self.claim(large, i, file.bytes, true)?;
                    file.large.set(module).map_err(|_| Error::Limit)?;
                }
            } else if let Some(module) = large.find(i) {
                // Importing first must not raise the ordinary readFile budget.
                self.charge_text(module, file.bytes)?;
            }
        }
        Ok(Some((name.as_ref(), file)))
    }

    fn spend(&self, bytes: usize) -> Result<()> {
        let left = self.bytes.get().checked_sub(bytes).ok_or(Error::Limit)?;
        self.bytes.set(left);
        Ok(())
    }

    fn charge_text(&self, module: &LargeImport, bytes: &[u8]) -> Result<()> {
        if !module.charged_as_text.get() {
            self.spend(bytes.len())?;
            module.charged_as_text.set(true);
        }
        Ok(())
    }

    /// Find room for file `i`, a large import, and the fields it shares with
    /// every other import of the same bytes. Those fields are parsed once, so
    /// a copy needs no allowance of its own when none is left. It pays for its
    /// text like an ordinary module, which bounds what it keeps for itself.
    fn claim(
        &self,
        large: &LargeImports,
        i: usize,
        bytes: &[u8],
        charged: bool,
    ) -> Result<Rc<OnceCell<parse::large::Module>>> {
        let holder = |module: &LargeImport| self.slots.get(module.slot.get()?)?.get();
        let mut modules = large.modules.iter();
        let shared = modules
            .find_map(|m| holder(m).filter(|(_, file)| file.bytes == bytes))
            .and_then(|(_, file)| file.large.get());
        let free = large.modules.iter().find(|m| m.slot.get().is_none());
        // Two files that share their fields hold two allowances only while
        // nothing else needs one, so import order makes no difference.
        let duplicate = || {
            large.modules.iter().enumerate().find_map(|(n, module)| {
                let (_, file) = holder(module)?;
                large.modules[..n]
                    .iter()
                    .filter_map(holder)
                    .any(|(_, other)| match (file.large.get(), other.large.get()) {
                        (Some(a), Some(b)) => Rc::ptr_eq(a, b),
                        _ => false,
                    })
                    .then_some((module, file.bytes))
            })
        };
        if let Some(module) = free {
            module.slot.set(Some(i));
            module.charged_as_text.set(charged);
        } else if shared.is_some() {
            if !charged {
                self.spend(bytes.len())?;
            }
        } else {
            let (module, text) = duplicate().ok_or(Error::Limit)?;
            self.charge_text(module, text)?;
            module.slot.set(Some(i));
            module.charged_as_text.set(charged);
        }
        Ok(shared.cloned().unwrap_or_default())
    }

    fn admit(
        &self,
        tree: TreeId,
        name: String,
        contents: Contents<'a>,
        import: bool,
        index_catalog: impl FnOnce(&'a str) -> bool,
    ) -> Result<usize> {
        // resolve() confines the canonical path to this archive. A symlink
        // can name entries that cannot be spelled as a Nix path literal.
        if name.len() > MAX_PATH {
            return Err(Error::InvalidSourcePath);
        }
        let mut canonical = self.canonical.borrow_mut();
        let i = canonical.len();
        let name: Rc<str> = name.into();
        let entry = match canonical.entry((tree, Rc::clone(&name))) {
            btree_map::Entry::Occupied(entry) => return Ok(*entry.get()),
            btree_map::Entry::Vacant(entry) => entry,
        };
        let slot = self.slots.get(i).ok_or(Error::Limit)?;
        let overflow = self
            .large
            .as_ref()
            .filter(|large| import && contents.len() > large.module_bytes);
        let debit = if overflow.is_some() {
            if contents.len() > parse::large::MAX_BYTES {
                return Err(Error::Limit);
            }
            0
        } else {
            contents.len()
        };
        let candidate = !import && self.large.is_some() && contents.len() <= MAX_MANIFEST;
        if debit > self.bytes.get() && !candidate {
            return Err(Error::Limit);
        }
        // Read a body only once its length has passed every limit.
        let contents = contents
            .bytes()
            .map_err(|err| Error::SourceRead(err.to_string()))?;
        // A catalog still spends a path and a file slot. If the data
        // doesn't qualify, readFile retains its ordinary byte limit.
        if !candidate || !std::str::from_utf8(contents).is_ok_and(index_catalog) {
            self.spend(debit)?;
        }
        let large = OnceCell::new();
        if let Some(imports) = overflow {
            let module = self.claim(imports, i, contents, false)?;
            large.set(module).map_err(|_| Error::Limit)?;
        }
        slot.get_or_init(|| {
            (
                name,
                Source {
                    bytes: contents,
                    expr: OnceCell::new(),
                    large,
                },
            )
        });
        entry.insert(i);
        Ok(i)
    }
}

#[test]
fn archive_files_borrow_verified_text_and_charge_once_per_tree() {
    use crate::archive::Limits;
    use jdix_store::source::{nar_from_files, nar_hash};

    let nar = nar_from_files([("mod/default.nix", b"42".as_slice(), false)]).unwrap();
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let bytes = source.file("mod/default.nix").unwrap();
    let mut limits = Limits::verified_closure();
    limits.bytes = 1 + bytes.len();
    let (bundle, _) = Bundle::from_archives("1", &[&source, &source], &limits).unwrap();
    let files = bundle.archive.unwrap();
    let (_, module) = files.get(TreeId(0), "mod", true).unwrap();
    assert!(std::ptr::eq(module.bytes, bytes));
    let (_, reread) = files.get(TreeId(0), "mod/default.nix", false).unwrap();
    assert!(std::ptr::eq(module, reread));
    assert!(matches!(
        files.get(TreeId(1), "mod", true),
        Err(Error::Limit)
    ));
}

#[test]
fn only_verified_closures_get_the_larger_file_and_source_budgets() {
    use crate::archive::{ArchiveProfile, ClosureProfile};

    const CHUNK: usize = 256 * 1024;
    let chunk = vec![b' '; CHUNK];
    for (limits, files, chunks, paths) in [
        (ArchiveProfile::Standard.limits(), 128, 4, 256),
        (ArchiveProfile::Nixpkgs.limits(), 512, 24, 1024),
        (ClosureProfile::Standard.limits(), 2048, 48, 3072),
        (ClosureProfile::Nixpkgs.limits(), 6144, 160, 7168),
    ] {
        // The expression occupies one file and one byte. Both trees
        // spend the remaining allowance together.
        let archives = || {
            Bundle::from_archives("1", &[], &limits)
                .unwrap()
                .0
                .archive
                .unwrap()
        };
        let slots = archives();
        assert_eq!(slots.path_limit, paths);
        assert_eq!(slots.trees.len(), files.min(1024));
        for i in 1..files {
            slots
                .admit(
                    TreeId(i % 2),
                    i.to_string(),
                    b"1".as_slice().into(),
                    true,
                    |_| false,
                )
                .unwrap();
        }
        // A canonical hit remains valid when the last slot is full.
        // The same path in another tree needs a fresh slot.
        assert_eq!(
            slots.admit(TreeId(1), "1".into(), b"1".as_slice().into(), true, |_| {
                false
            }),
            Ok(0)
        );
        assert_eq!(
            slots.admit(TreeId(0), "1".into(), b"1".as_slice().into(), true, |_| {
                false
            }),
            Err(Error::Limit)
        );

        let bytes = archives();
        for i in 0..chunks {
            bytes
                .admit(
                    TreeId(i % 2),
                    i.to_string(),
                    chunk[usize::from(i == 0)..].into(),
                    true,
                    |_| false,
                )
                .unwrap();
        }
        assert_eq!(
            bytes.admit(
                TreeId(0),
                "extra".into(),
                b"1".as_slice().into(),
                true,
                |_| false
            ),
            Err(Error::Limit)
        );
    }
}

#[test]
fn file_capacity_does_not_allow_unbounded_directory_lookups() {
    use crate::archive::ClosureProfile;

    check_path_capacity(ClosureProfile::Standard, 2047, 3072);
    check_path_capacity(ClosureProfile::Nixpkgs, 6143, 7168);
}

#[cfg(test)]
fn check_path_capacity(
    profile: crate::archive::ClosureProfile,
    file_count: usize,
    path_count: usize,
) {
    use jdix_store::source::{nar_from_files, nar_hash};

    // A directory import costs two lookup keys but only one file. Force
    // every slot with near-identical names, then try a new spelling of
    // an already admitted file. Its bytes do not grant a new lookup.
    let dirs = path_count - file_count;
    let names = (0..file_count)
        .map(|i| format!("modules/module-{i:04}/default.nix"))
        .collect::<Vec<_>>();
    let nar = nar_from_files(
        names
            .iter()
            .map(|name| (name.as_str(), b"1".as_slice(), false)),
    )
    .unwrap();
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let (bundle, _) = Bundle::from_archives("1", &[&source], &profile.limits()).unwrap();
    let files = bundle.archive.unwrap();
    for (i, name) in names.iter().enumerate() {
        let path = if i < dirs {
            name.strip_suffix("/default.nix").unwrap()
        } else {
            name
        };
        assert_eq!(files.get(TreeId(0), path, true).unwrap().0, name);
    }
    assert_eq!(files.cached.get(), path_count);
    assert!(files.get(TreeId(0), "modules/module-0000", true).is_ok());
    assert!(matches!(
        files.get(TreeId(0), &format!("modules/module-{dirs:04}"), true),
        Err(Error::Limit)
    ));
    assert!(files.get(TreeId(0), &names[dirs], true).is_ok());
}
