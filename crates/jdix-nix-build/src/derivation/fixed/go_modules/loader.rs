//! Which modules and packages the main module needs, as Go's package loader
//! works them out: <https://go.dev/ref/mod#resolve-pkg-mod> says which module
//! has a package, and <https://go.dev/ref/mod#minimal-version-selection> at
//! which version.

use super::super::go_proxy::{GoModule, MAX_MOD_BYTES, PROXY, Pins, PublicGoProxy};
use super::super::tar::invalid;
use super::super::unzip;
use super::budget::{Budget, MAX_PATH, STEP, check_length};
use super::download::{self, Cache};
use super::embed::join;
use super::gomod::{GoMod, Version, compare};
use super::source;
use super::tree::{Archive, Directory, Kind, Section, Tree};
use super::{GoModules, Stop};
use crate::BuildError;
use crate::derivation::fixed::Upstream;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufReader, Read};
use std::path::Path;
use std::rc::Rc;
use zip::ZipArchive;

/// The size of a module's ZIP archive, and that of the files in it, both Go's
/// own limit.
const MAX_MODULE: u64 = 500 << 20;
/// What is downloaded for all modules. The archives are on the disk during the
/// build.
const MAX_DOWNLOADS: u64 = 4 << 30;
/// The files in all archives, whose names are kept in memory, and the lists of
/// them in the archives.
const MAX_FILES: usize = 1_000_000;
const MAX_LISTS: u64 = 256 << 20;
/// What the files in all archives may add up to. Each is read for the hash.
const MAX_UNPACKED: u64 = 32 << 30;
/// A module's metadata, which has a few hundred bytes.
const MAX_INFO: u64 = 64 << 10;

/// Verified files from the public module proxy.
pub(super) struct Downloads<'a, 'b> {
    policy: &'a PublicGoProxy,
    pins: BTreeMap<GoModule, Pins>,
    upstream: &'a mut Upstream<'b>,
    /// All archives, one after the other.
    archives: Rc<fs::File>,
    len: u64,
    /// How much more may be downloaded, `go.mod` files included.
    left: u64,
    files: usize,
    /// How much more the lists of the archives and the files in them may have.
    lists: u64,
    unpacked: u64,
    budget: Rc<Budget>,
    /// Where to write the `go.mod` files, if they are part of the output.
    cache: Option<Cache>,
}

fn too_much(url: &str) -> Stop {
    Stop::Limit(format!("{url} exceeds the limits for downloads"))
}

impl Downloads<'_, '_> {
    fn get(&mut self, module: &GoModule, kind: &str) -> Result<(String, Box<dyn Read + '_>), Stop> {
        if !self.policy.allows(module) {
            return Err(Stop::Unapproved(module.to_string()));
        }
        let url = format!("{PROXY}{}.{kind}", module.proxy_path());
        match self.upstream.get(&url) {
            Ok(body) => Ok((url, body)),
            Err(source) => Err(BuildError::Fetch { url, source }.into()),
        }
    }

    /// A small file that is not verified yet.
    fn text(&mut self, module: &GoModule, kind: &str, max: u64) -> Result<(String, Vec<u8>), Stop> {
        let limit = self.left.min(max);
        let (url, body) = self.get(module, kind)?;
        let mut text = Vec::new();
        body.take(limit + 1)
            .read_to_end(&mut text)
            .map_err(|source| BuildError::Fetch {
                url: url.clone(),
                source,
            })?;
        let size = text.len() as u64;
        if size > limit {
            return Err(too_much(&url));
        }
        self.left -= size;
        Ok((url, text))
    }

    /// A module's `go.mod` file, or `None` if `go.sum` has no hash for it.
    fn module_file(&mut self, module: &GoModule) -> Result<Option<Vec<u8>>, Stop> {
        let Some(pin) = self.pins.get(module).and_then(|pins| pins.module) else {
            return Ok(None);
        };
        if let Some(cache) = &self.cache
            && let Some(text) = cache.read_module_file(module)?
        {
            return Ok(Some(text));
        }
        let (url, text) = self.text(module, "mod", MAX_MOD_BYTES as u64)?;
        if GoModule::file_hash(&text) != pin {
            return Err(format!("{url} does not match its hash in go.sum").into());
        }
        if let Some(cache) = &mut self.cache {
            cache.write_module_file(module, &text)?;
        }
        Ok(Some(text))
    }

    fn archive(&mut self, module: &GoModule) -> Result<Archive, Stop> {
        let (archives, start) = (self.archives.clone(), self.len);
        let Verified { url, zip, .. } = self.verified_zip(module, archives, start)?;
        let archive = Archive::new(zip, &format!("{module}/"), self.budget.clone());
        archive.map_err(|error| Stop::from(format!("{url}: {error}")))
    }

    /// Write a module's archive to the end of `file`, at `start`, and check that
    /// it has its hash in `go.sum`.
    fn verified_zip(
        &mut self,
        module: &GoModule,
        file: Rc<fs::File>,
        start: u64,
    ) -> Result<Verified, Stop> {
        let pin = self.pins.get(module).and_then(|pins| pins.zip);
        let pin = pin.ok_or_else(|| Stop::from(format!("go.sum has no hash for {module}")))?;
        let limit = MAX_MODULE.min(self.left);
        let (url, body) = self.get(module, "zip")?;
        let size = io::copy(&mut body.take(limit + 1), &mut &*file);
        let size = size.map_err(|source| BuildError::Fetch {
            url: url.clone(),
            source,
        })?;
        if size > limit {
            return Err(too_much(&url));
        }
        self.len += size;
        self.left -= size;
        let section = Section::new(file, start, size);
        let failed = |error: io::Error| Stop::from(format!("{url}: {error}"));
        // Reading the list takes a few times its size in memory.
        let max_files = MAX_FILES - self.files;
        let list = unzip::directory(section.clone(), max_files, false).map_err(failed)?;
        let lists = self.lists.checked_sub(list.size);
        self.lists = lists.ok_or_else(|| too_much(&url))?;
        let open = unzip::open(BufReader::new(section), max_files, false);
        let mut zip = open.map_err(failed)?;
        self.files += zip.len();
        // The hash fails if a file has another size than the list says.
        let mut unpacked = 0u64;
        for index in 0..zip.len() {
            let file = zip.by_index_raw(index);
            let file = file.map_err(|error| failed(error.into()))?;
            unpacked = unpacked.saturating_add(file.size());
        }
        if unpacked > MAX_MODULE.min(self.unpacked) {
            return Err(too_much(&url));
        }
        self.unpacked -= unpacked;
        let mut remaining = usize::try_from(MAX_MODULE).unwrap_or(usize::MAX);
        let hash = module.zip_hash(&mut zip, &mut remaining).map_err(failed)?;
        if hash != pin {
            return Err(format!("{url} does not match its hash in go.sum").into());
        }
        Ok(Verified { url, zip, hash })
    }

    /// Write all files of a module that Go downloads for a package.
    fn cache_module(&mut self, module: &Version, go: u32) -> Result<(), Stop> {
        let name = proxied(module)?;
        if self.module_file(&name)?.is_none() {
            return Err(format!("go.sum has no hash for the go.mod of {name}").into());
        }
        let Some(cache) = &self.cache else {
            return Ok(());
        };
        let file = Rc::new(cache.create(&name, "zip")?);
        let hash = self.verified_zip(&name, file, 0)?.hash;
        // It has no hash in go.sum, so nothing here depends on what it says.
        let (url, info) = self.text(&name, "info", MAX_INFO)?;
        let info = download::info(&info, &module.version, go)
            .map_err(|reason| Stop::from(format!("{url} {reason}")))?;
        let cache = self.cache.as_ref().expect("it is still there");
        cache.write(&name, "ziphash", GoModule::sum(&hash).as_bytes())?;
        cache.write(&name, "info", info.as_bytes())?;
        cache.write(&name, "lock", b"")
    }
}

/// A module's archive that has its hash in `go.sum`.
struct Verified {
    url: String,
    zip: ZipArchive<BufReader<Section>>,
    hash: [u8; 32],
}

/// Where a package is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Package {
    /// The path of its module, or `None` for the main module.
    pub(super) module: Option<String>,
    /// Its directory in the module.
    pub(super) dir: String,
}

pub(super) struct Loader<'a, 'b> {
    pub(super) main: GoMod,
    pub(super) main_path: String,
    main_tree: Tree,
    source: &'a Path,
    /// The main module's directory in the source.
    dir: &'a str,
    /// The minor version of Go 1, if it is known.
    go: Option<u32>,
    /// The version of every module that can have packages, by its path.
    selected: BTreeMap<String, String>,
    downloads: Downloads<'a, 'b>,
    files: BTreeMap<Version, Option<Rc<GoMod>>>,
    /// The file of each directory in `source` that replaces modules.
    local_files: BTreeMap<String, Rc<GoMod>>,
    /// What the files that were read last require, if that matters.
    required: Vec<Version>,
    trees: BTreeMap<String, Rc<Tree>>,
    budget: Rc<Budget>,
}

/// The import paths of packages, each once.
struct Queue<'a> {
    budget: &'a Budget,
    next: Vec<String>,
    seen: BTreeSet<String>,
}

impl Queue<'_> {
    fn add(&mut self, path: &str) -> Result<(), Stop> {
        if !self.seen.contains(path) {
            check_length(path)?;
            self.budget.keep(2, 2 * path.len())?;
            self.seen.insert(path.to_owned());
            self.next.push(path.to_owned());
        }
        Ok(())
    }
}

impl<'a, 'b> Loader<'a, 'b> {
    pub(super) fn new(
        modules: &'a GoModules,
        source: &'a Path,
        policy: &'a PublicGoProxy,
        upstream: &'a mut Upstream<'b>,
        scratch: fs::File,
        budget: Rc<Budget>,
    ) -> Result<Self, Stop> {
        let mut loader = Self::open(modules, source, policy, upstream, scratch, budget, None)?;
        loader.select()?;
        Ok(loader)
    }

    /// Read and check only the main module's files. With a `cache`, the `go.mod`
    /// files that are read next are written to it.
    pub(super) fn open(
        modules: &'a GoModules,
        source: &'a Path,
        policy: &'a PublicGoProxy,
        upstream: &'a mut Upstream<'b>,
        scratch: fs::File,
        budget: Rc<Budget>,
        cache: Option<Cache>,
    ) -> Result<Self, Stop> {
        let dir = modules.dir.as_str();
        let main_tree = Directory::new(source, dir, &budget)?
            .ok_or_else(|| Stop::from(format!("src has no directory {dir}")))?;
        let main_tree = Tree::Directory(main_tree);
        if !main_tree.is_file("go.mod")? {
            return Err(format!("src has no {}", join(dir, "go.mod")).into());
        }
        let main = GoMod::parse(&main_tree.read("go.mod")?, &budget);
        let mut main = main.map_err(|stop| stop.in_file("go.mod"))?;
        let path = main
            .module
            .clone()
            .ok_or_else(|| "go.mod names no module".to_owned())?;
        // Go fails here since 1.21. A hook that does not run here may change the
        // directive, so then only the output's hash tells.
        if let (Some(minor @ 21..), Some(go)) = (modules.go, &main.go)
            && modules.hooks.is_empty()
            && main.at_least(minor + 1)
        {
            return Err(
                format!("go.mod requires go >= {go}, but the builder has Go 1.{minor}").into(),
            );
        }
        // Go 1.16 vendors for a newer version as for its own: what depends on the
        // version since then came with Go 1.17.
        if modules.go.is_some_and(|minor| minor < 17) && main.at_least(17) {
            main.go = Some("1.16".to_owned());
        }
        // Go before 1.21 chooses a version itself, not always the same one.
        if modules.go.is_some_and(|minor| minor < 21) && main.go.is_none() {
            return Err("go.mod has no go directive".to_owned().into());
        }
        if !modules.ignore_workspace {
            refuse_workspace(source, dir, &budget)?;
        }
        // The builder checks both too.
        match (main_tree.list("vendor")?.is_some(), modules.delete_vendor) {
            (true, false) => return Err("src has a vendor directory".to_owned().into()),
            (false, true) => {
                let reason = "src has no vendor directory for deleteVendor".to_owned();
                return Err(reason.into());
            }
            (true, true) | (false, false) => {}
        }
        let pins = if main_tree.is_file("go.sum")? {
            let sums = String::from_utf8(main_tree.read("go.sum")?);
            GoModule::pins(&sums.map_err(|_| "go.sum is not UTF-8".to_owned())?, |_| {
                true
            })?
        } else {
            BTreeMap::new()
        };
        Ok(Self {
            main,
            main_path: path,
            main_tree,
            source,
            dir,
            go: modules.go,
            selected: BTreeMap::new(),
            downloads: Downloads {
                policy,
                pins,
                upstream,
                archives: Rc::new(scratch),
                len: 0,
                left: MAX_DOWNLOADS,
                files: 0,
                lists: MAX_LISTS,
                unpacked: MAX_UNPACKED,
                budget: budget.clone(),
                cache,
            },
            files: BTreeMap::new(),
            local_files: BTreeMap::new(),
            required: Vec::new(),
            trees: BTreeMap::new(),
            budget,
        })
    }

    /// Write a module, or what replaces it, to the cache. A directory in the
    /// source is not part of it.
    pub(super) fn cache_module(&mut self, module: &Version, go: u32) -> Result<(), Stop> {
        self.downloads.cache_module(module, go)
    }

    pub(super) fn into_cache(self) -> Option<Cache> {
        self.downloads.cache
    }

    /// Select a version of each module. Since Go 1.17 `go.mod` lists every
    /// module that has a needed package, before that only what the others'
    /// files do not say.
    fn select(&mut self) -> Result<(), Stop> {
        for module in &self.main.require {
            self.budget.keep_version(module, 1)?;
        }
        let mut queue = self.main.require.clone();
        let mut seen = BTreeSet::new();
        while let Some(module) = queue.pop() {
            if module.path == self.main_path
                || self.main.exclude.contains(&module)
                || seen.contains(&module)
            {
                continue;
            }
            self.budget.keep_version(&module, 1)?;
            seen.insert(module.clone());
            if self.is_transitive() {
                self.require_file(&module)?;
                queue.append(&mut self.required);
            }
            match self.selected.entry(module.path) {
                Entry::Vacant(entry) => {
                    entry.insert(module.version);
                }
                Entry::Occupied(mut entry) => {
                    if compare(&module.version, entry.get()).is_gt() {
                        entry.insert(module.version);
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether the modules that others require are only in their files.
    pub(super) fn is_transitive(&self) -> bool {
        !self.main.at_least(17)
    }

    /// The selected version of the module `path`.
    pub(super) fn version(&self, path: &str) -> Version {
        Version {
            path: path.to_owned(),
            version: self.selected.get(path).cloned().unwrap_or_default(),
        }
    }

    /// The `go.mod` file of a module or of its replacement, or `None` if
    /// `go.sum` has no hash for it.
    pub(super) fn file(&mut self, module: &Version) -> Result<Option<Rc<GoMod>>, Stop> {
        if let Some(file) = self.files.get(module) {
            return Ok(file.clone());
        }
        self.budget.keep_version(module, 1)?;
        let actual = self.main.replacement(module).unwrap_or(module).clone();
        let mut local = None;
        let text = if actual.version.is_empty() {
            let dir = self.local_dir(&actual.path)?;
            if let Some(file) = self.local_files.get(&dir) {
                let file = Some(file.clone());
                self.files.insert(module.clone(), file.clone());
                return Ok(file);
            }
            let tree = self.local(&actual.path)?;
            if !tree.is_file("go.mod")? {
                return Err(format!("the replacement {} has no go.mod", actual.path).into());
            }
            local = Some(dir);
            Some(tree.read("go.mod")?)
        } else {
            self.downloads.module_file(&proxied(&actual)?)?
        };
        let file = match text {
            Some(text) => {
                let name = &actual.path;
                // The file and its place in the two maps.
                self.budget.keep(3, local.as_ref().map_or(0, String::len))?;
                let graph = self.downloads.cache.is_some();
                let require = graph || self.is_transitive();
                let file = GoMod::parse_dependency(&text, require, &self.budget);
                let place = format_args!("go.mod of {name}:");
                let mut file = file.map_err(|stop| stop.in_file(place))?;
                if !actual.version.is_empty() {
                    let declared = file.module.as_deref();
                    if declared != Some(&module.path) && declared != Some(name) {
                        return Err(format!("go.mod of {name} is for {declared:?}").into());
                    }
                }
                if !graph {
                    self.required.append(&mut file.require);
                }
                let file = Rc::new(file);
                if let Some(dir) = local {
                    self.local_files.insert(dir, file.clone());
                }
                Some(file)
            }
            None => None,
        };
        self.files.insert(module.clone(), file.clone());
        Ok(file)
    }

    pub(super) fn require_file(&mut self, module: &Version) -> Result<Rc<GoMod>, Stop> {
        self.file(module)?.ok_or_else(|| {
            let Version { path, version } = module;
            format!("go.sum has no hash for the go.mod of {path}@{version}").into()
        })
    }

    /// Where in the source the directory of a `replace` directive is.
    fn local_dir(&self, path: &str) -> Result<String, Stop> {
        if path.starts_with('/') {
            return Err(format!("the replacement {path} is not in src").into());
        }
        Ok(clean(&join(self.dir, path)))
    }

    /// The files of the directory that a `replace` directive names.
    fn local(&self, path: &str) -> Result<Tree, Stop> {
        let tree = Directory::new(self.source, &self.local_dir(path)?, &self.budget)?;
        let tree = tree.ok_or_else(|| format!("the replacement {path} is no directory"))?;
        Ok(Tree::Directory(tree))
    }

    /// The files of a package's module.
    pub(super) fn tree(&mut self, module: Option<&str>) -> Result<TreeRef<'_>, Stop> {
        let Some(path) = module else {
            return Ok(TreeRef::Main(&self.main_tree));
        };
        if let Some(tree) = self.trees.get(path) {
            return Ok(TreeRef::Other(tree.clone()));
        }
        let version = self.version(path);
        // Go also reads the file of each module it takes a package from.
        self.require_file(&version)?;
        let actual = self.main.replacement(&version).unwrap_or(&version).clone();
        // A directory has two paths in the file system.
        self.budget.keep(1, path.len() + 2 * MAX_PATH)?;
        let tree = Rc::new(if actual.version.is_empty() {
            self.local(&actual.path)?
        } else {
            let archive = self.downloads.archive(&proxied(&actual)?)?;
            Tree::Archive(Box::new(archive))
        });
        self.trees.insert(path.to_owned(), tree.clone());
        Ok(TreeRef::Other(tree))
    }

    /// Every package the main module needs, by its import path.
    pub(super) fn packages(&mut self) -> Result<BTreeMap<String, Package>, Stop> {
        let budget = self.budget.clone();
        let go = self.go;
        let mut packages = BTreeMap::new();
        let mut queue = Queue {
            budget: &budget,
            next: Vec::new(),
            seen: BTreeSet::new(),
        };
        self.main_packages(&mut queue)?;
        for path in &self.main.tool {
            queue.add(path)?;
        }
        while let Some(path) = queue.next.pop() {
            let Some(package) = self.find(&path)? else {
                continue;
            };
            let tree = self.tree(package.module.as_deref())?;
            let is_main = package.module.is_none();
            let found = scan(&tree, &package.dir, go, &budget, |import, test| {
                if test && !is_main {
                    return Ok(());
                }
                queue.add(import)
            })?;
            if !found {
                let reason = format!("the package {path} has no Go files that can be built");
                return Err(reason.into());
            }
            // Its path, its directory and that of its module.
            budget.keep(3, 3 * path.len())?;
            packages.insert(path, package);
        }
        Ok(packages)
    }

    /// Add all packages in the main module, whose own `vendor` directory is
    /// deleted first.
    fn main_packages(&self, packages: &mut Queue<'_>) -> Result<(), Stop> {
        let tree = &self.main_tree;
        let ignore = self.main.ignore.iter();
        let ignore = ignore.map(|ignore| STEP + ignore.len() as u64).sum();
        let mut dirs = vec![String::new()];
        while let Some(dir) = dirs.pop() {
            if scan(tree, &dir, self.go, &self.budget, |_, _| Ok(()))? {
                packages.add(&join(&self.main_path, &dir))?;
            }
            if dir == "vendor" || dir.ends_with("/vendor") {
                continue;
            }
            for (name, kind) in tree.list(&dir)?.unwrap_or_default() {
                let path = join(&dir, &name);
                if kind != Kind::Directory
                    || name.starts_with(['.', '_'])
                    || name == "testdata"
                    || path == "vendor"
                {
                    continue;
                }
                self.budget.step(ignore)?;
                if self.main.ignore.iter().any(|ignore| ignores(ignore, &path))
                    || tree.is_module(&path)?
                {
                    continue;
                }
                self.budget.keep(1, path.len())?;
                dirs.push(path);
            }
        }
        Ok(())
    }

    /// Where the package `path` is, or `None` if it is in Go's standard library.
    fn find(&mut self, path: &str) -> Result<Option<Package>, Stop> {
        if !is_import_path(path) {
            return Err(format!("the import path {path:?} is invalid").into());
        }
        // Each parent can be a module, and is compared with some.
        let parents = path.split('/').count() as u64;
        self.budget.step(parents * (STEP + path.len() as u64))?;
        let mut found = Vec::new();
        let mut prefix = path;
        loop {
            let module = (prefix != self.main_path).then_some(prefix);
            if module.is_none() || self.selected.contains_key(prefix) {
                let dir = path[prefix.len()..].trim_start_matches('/');
                if has_package(&*self.tree(module)?, dir)? {
                    found.push(Package {
                        module: module.map(str::to_owned),
                        dir: dir.to_owned(),
                    });
                }
            }
            match prefix.rsplit_once('/') {
                Some((parent, _)) => prefix = parent,
                None => break,
            }
        }
        if found.len() > 1 {
            return Err(format!("more than one module has the package {path}").into());
        }
        let first = path.split('/').next().unwrap_or_default();
        match found.pop() {
            None if first.contains('.') => {
                Err(format!("no required module has the package {path}").into())
            }
            found => Ok(found),
        }
    }
}

/// The files of a module, borrowed or shared.
pub(super) enum TreeRef<'a> {
    Main(&'a Tree),
    Other(Rc<Tree>),
}

impl std::ops::Deref for TreeRef<'_> {
    type Target = Tree;

    fn deref(&self) -> &Tree {
        match self {
            Self::Main(tree) => tree,
            Self::Other(tree) => tree,
        }
    }
}

fn proxied(module: &Version) -> Result<GoModule, Stop> {
    let Version { path, version } = module;
    GoModule::new(path, version)
        .ok_or_else(|| format!("the module {path}@{version} cannot come from the proxy").into())
}

/// `path` without `.` and `name/..`. As in Go, that does not look at links: the
/// system would take `link/..` for the parent of the link's target.
pub(super) fn clean(path: &str) -> String {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match (part, parts.last()) {
            ("" | ".", _) => {}
            ("..", Some(&last)) if last != ".." => _ = parts.pop(),
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

/// With a `go.work` file Go would vendor for the whole workspace.
fn refuse_workspace(source: &Path, dir: &str, budget: &Rc<Budget>) -> Result<(), Stop> {
    let tree = Directory::new(source, "", budget)?.map(Tree::Directory);
    let tree = tree.ok_or_else(|| Stop::from(invalid("src is not a directory")))?;
    let mut dir = dir;
    loop {
        let path = join(dir, "go.work");
        if tree.is_file(&path)? {
            return Err(format!("the workspace {path} is unsupported").into());
        }
        if dir.is_empty() {
            return Ok(());
        }
        dir = dir.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
}

/// Whether an `ignore` directive is for the directory `path`.
fn ignores(ignore: &str, path: &str) -> bool {
    let ignore = ignore.trim_end_matches('/');
    match ignore.strip_prefix("./") {
        Some(ignore) => path == ignore,
        None => path
            .strip_suffix(ignore)
            .is_some_and(|parent| parent.is_empty() || parent.ends_with('/')),
    }
}

/// See <https://go.dev/ref/mod#go-mod-file-ident>.
fn is_import_path(path: &str) -> bool {
    path.split('/').all(|part| {
        !part.is_empty()
            && !part.ends_with('.')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+".contains(&b))
    }) && !path.starts_with(['-', '.'])
}

/// Whether the directory `dir` of a module is a package.
fn has_package(tree: &Tree, dir: &str) -> Result<bool, Stop> {
    let mut parent = dir;
    while !parent.is_empty() {
        if tree.is_module(parent)? {
            return Ok(false);
        }
        parent = parent.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
    for (name, kind) in tree.list(dir)?.unwrap_or_default() {
        if name.ends_with(".go") && is_regular(tree, &join(dir, &name), kind)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn is_regular(tree: &Tree, path: &str, kind: Kind) -> Result<bool, Stop> {
    Ok(kind == Kind::File || (kind == Kind::Link && tree.is_file(path)?))
}

/// Give `add` the imports of all Go files in `dir` that some choice of tags
/// builds, and whether each is in a test. False if there is no such file.
fn scan(
    tree: &Tree,
    dir: &str,
    go: Option<u32>,
    budget: &Budget,
    mut add: impl FnMut(&str, bool) -> Result<(), Stop>,
) -> Result<bool, Stop> {
    let mut found = false;
    for (name, kind) in tree.list(dir)?.unwrap_or_default() {
        let path = join(dir, &name);
        if name.starts_with(['.', '_']) || !name.ends_with(".go") || !is_regular(tree, &path, kind)?
        {
            continue;
        }
        let text = tree.read(&path)?;
        let builds = source::can_build(&text, go);
        let test = name.ends_with("_test.go");
        let header = source::header(&text, |import| {
            budget.step(STEP + import.len() as u64)?;
            // cgo, and what App Engine used to provide.
            let first = import.split('/').next().unwrap_or_default();
            if !builds || import == "C" || matches!(first, "appengine" | "appengine_internal") {
                return Ok(());
            }
            add(import, test)
        })?;
        header.map_err(|source::Binary| format!("{path} has a NUL byte"))?;
        found |= builds;
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn module_files_count_as_downloads() {
        let policy = PublicGoProxy::new([("example.org/a", "v1.0.0")]).unwrap();
        let module = GoModule::new("example.org/a", "v1.0.0").unwrap();
        let text = b"module example.org/a\n";
        let pins = Pins {
            module: Some(GoModule::file_hash(text)),
            zip: Some(GoModule::file_hash(text)),
        };
        let mut upstream = Upstream::Get(Box::new(|_: &str| {
            Ok(Box::new(Cursor::new(text)) as Box<dyn Read>)
        }));
        let mut downloads = Downloads {
            policy: &policy,
            pins: BTreeMap::from([(module.clone(), pins)]),
            upstream: &mut upstream,
            archives: Rc::new(tempfile::tempfile().unwrap()),
            len: 0,
            files: 0,
            lists: MAX_LISTS,
            unpacked: MAX_UNPACKED,
            budget: Rc::new(Budget::new()),
            cache: None,
            left: 2 * text.len() as u64 - 1,
        };
        let limited = |result: Result<(), Stop>| match result {
            Err(Stop::Limit(reason)) => reason.ends_with(" exceeds the limits for downloads"),
            _ => false,
        };
        assert!(downloads.module_file(&module).is_ok());
        assert_eq!((downloads.left, downloads.len), (text.len() as u64 - 1, 0));
        assert!(limited(downloads.module_file(&module).map(drop)));
        assert!(limited(downloads.archive(&module).map(drop)));
    }

    /// Both the list of files, which is kept, and what they add up to, which is
    /// read for the hash.
    #[test]
    fn counts_what_is_in_an_archive_before_it_is_read() {
        use std::io::Write;
        let module = GoModule::new("example.org/a", "v1.0.0").unwrap();
        let policy = PublicGoProxy::new([("example.org/a", "v1.0.0")]).unwrap();
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        let name = "example.org/a@v1.0.0/a.go";
        zip.start_file(name, options).unwrap();
        zip.write_all(&[b' '; 1000]).unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        let list = 46 + name.len() as u64;
        for (lists, unpacked, reason) in [
            // Its hash is wrong here, which is only known at the end.
            (list, 1000, "does not match its hash in go.sum"),
            (list - 1, 1000, "exceeds the limits for downloads"),
            (list, 999, "exceeds the limits for downloads"),
        ] {
            let pins = Pins {
                module: None,
                zip: Some([0; 32]),
            };
            let mut upstream = Upstream::Get(Box::new(|_: &str| {
                Ok(Box::new(Cursor::new(bytes.clone())) as Box<dyn Read>)
            }));
            let mut downloads = Downloads {
                policy: &policy,
                pins: BTreeMap::from([(module.clone(), pins)]),
                upstream: &mut upstream,
                archives: Rc::new(tempfile::tempfile().unwrap()),
                len: 0,
                left: MAX_DOWNLOADS,
                files: 0,
                lists,
                unpacked,
                budget: Rc::new(Budget::new()),
                cache: None,
            };
            let Err(Stop::Reason(stop) | Stop::Limit(stop)) = downloads.archive(&module).map(drop)
            else {
                panic!("{reason}");
            };
            assert!(stop.ends_with(reason), "{stop}");
            if lists == list && unpacked == 1000 {
                assert_eq!((downloads.lists, downloads.unpacked), (0, 0));
            }
        }
    }
}
