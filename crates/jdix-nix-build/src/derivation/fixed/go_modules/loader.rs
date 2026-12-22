//! Which modules and packages the main module needs, as Go's package loader
//! works them out: <https://go.dev/ref/mod#resolve-pkg-mod> says which module
//! has a package, and <https://go.dev/ref/mod#minimal-version-selection> at
//! which version.

use super::super::go_proxy::{GoModule, MAX_MOD_BYTES, PROXY, Pins, PublicGoProxy};
use super::super::tar::invalid;
use super::super::unzip;
use super::embed::{is_module, join};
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

/// The size of a module's ZIP archive, and that of the files in it, both Go's
/// own limit.
const MAX_MODULE: u64 = 500 << 20;
/// What is downloaded for all modules. The archives are on the disk during the
/// build.
const MAX_DOWNLOADS: u64 = 4 << 30;
/// The files in all archives, whose names are kept in memory.
const MAX_FILES: usize = 1_000_000;

/// Verified files from the public module proxy.
struct Downloads<'a, 'b> {
    policy: &'a PublicGoProxy,
    pins: BTreeMap<GoModule, Pins>,
    upstream: &'a mut Upstream<'b>,
    /// All archives, one after the other.
    archives: Rc<fs::File>,
    len: u64,
    /// How much more may be downloaded, `go.mod` files included.
    left: u64,
    files: usize,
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

    /// A module's `go.mod` file, or `None` if `go.sum` has no hash for it.
    fn module_file(&mut self, module: &GoModule) -> Result<Option<Vec<u8>>, Stop> {
        let Some(pin) = self.pins.get(module).and_then(|pins| pins.module) else {
            return Ok(None);
        };
        let limit = self.left.min(MAX_MOD_BYTES as u64);
        let (url, body) = self.get(module, "mod")?;
        let mut text = Vec::new();
        body.take(limit + 1)
            .read_to_end(&mut text)
            .map_err(|source| BuildError::Fetch {
                url: url.clone(),
                source,
            })?;
        let size = text.len() as u64;
        if size > limit {
            return Err(format!("{url} exceeds the limits for downloads").into());
        }
        self.left -= size;
        if GoModule::file_hash(&text) != pin {
            return Err(format!("{url} does not match its hash in go.sum").into());
        }
        Ok(Some(text))
    }

    fn archive(&mut self, module: &GoModule) -> Result<Archive, Stop> {
        let pin = self.pins.get(module).and_then(|pins| pins.zip);
        let pin = pin.ok_or_else(|| Stop::from(format!("go.sum has no hash for {module}")))?;
        let start = self.len;
        let limit = MAX_MODULE.min(self.left);
        let archives = self.archives.clone();
        let (url, body) = self.get(module, "zip")?;
        let size = io::copy(&mut body.take(limit + 1), &mut &*archives);
        let size = size.map_err(|source| BuildError::Fetch {
            url: url.clone(),
            source,
        })?;
        if size > limit {
            return Err(format!("{url} exceeds the limits for downloads").into());
        }
        self.len += size;
        self.left -= size;
        let section = Section::new(self.archives.clone(), start, size);
        let failed = |error: io::Error| Stop::from(format!("{url}: {error}"));
        let open = unzip::open(BufReader::new(section), MAX_FILES - self.files, false);
        let mut zip = open.map_err(failed)?;
        self.files += zip.len();
        let mut remaining = usize::try_from(MAX_MODULE).unwrap_or(usize::MAX);
        let hash = module.zip_hash(&mut zip, &mut remaining).map_err(failed)?;
        if hash != pin {
            return Err(format!("{url} does not match its hash in go.sum").into());
        }
        Archive::new(zip, &format!("{module}/")).map_err(failed)
    }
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
    main_path: String,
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
    trees: BTreeMap<String, Rc<Tree>>,
}

impl<'a, 'b> Loader<'a, 'b> {
    pub(super) fn new(
        modules: &'a GoModules,
        source: &'a Path,
        policy: &'a PublicGoProxy,
        upstream: &'a mut Upstream<'b>,
        scratch: fs::File,
    ) -> Result<Self, Stop> {
        let dir = modules.dir.as_str();
        let main_tree = Directory::new(source, dir)?
            .ok_or_else(|| Stop::from(format!("src has no directory {dir}")))?;
        let main_tree = Tree::Directory(main_tree);
        if !main_tree.is_file("go.mod")? {
            return Err(format!("src has no {}", join(dir, "go.mod")).into());
        }
        let main = GoMod::parse(&main_tree.read("go.mod")?);
        let main = main.map_err(|reason| format!("go.mod {reason}"))?;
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
        // Go 1.16 does not know what Go 1.17 changed, and goes on.
        if modules.go.is_some_and(|minor| minor < 17) && main.at_least(17) {
            return Err(
                "go.mod is for Go 1.17 or later, but the builder has an older one"
                    .to_owned()
                    .into(),
            );
        }
        // Go before 1.21 chooses a version itself, not always the same one.
        if modules.go.is_some_and(|minor| minor < 21) && main.go.is_none() {
            return Err("go.mod has no go directive".to_owned().into());
        }
        if !modules.ignore_workspace {
            refuse_workspace(source, dir)?;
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
        let mut loader = Self {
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
            },
            files: BTreeMap::new(),
            trees: BTreeMap::new(),
        };
        loader.select()?;
        Ok(loader)
    }

    /// Select a version of each module. Since Go 1.17 `go.mod` lists every
    /// module that has a needed package, before that only what the others'
    /// files do not say.
    fn select(&mut self) -> Result<(), Stop> {
        let transitive = !self.main.at_least(17);
        let mut queue = self.main.require.clone();
        let mut seen = BTreeSet::new();
        while let Some(module) = queue.pop() {
            if module.path == self.main_path
                || self.main.exclude.contains(&module)
                || !seen.insert(module.clone())
            {
                continue;
            }
            if transitive {
                let file = self.require_file(&module)?;
                queue.extend(file.require.iter().cloned());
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
        let actual = self.main.replacement(module).unwrap_or(module).clone();
        let text = if actual.version.is_empty() {
            let tree = self.local(&actual.path)?;
            if !tree.is_file("go.mod")? {
                return Err(format!("the replacement {} has no go.mod", actual.path).into());
            }
            Some(tree.read("go.mod")?)
        } else {
            self.downloads.module_file(&proxied(&actual)?)?
        };
        let file = match text {
            Some(text) => {
                let name = &actual.path;
                let file = GoMod::parse_dependency(&text);
                let file = file.map_err(|reason| format!("go.mod of {name}: {reason}"))?;
                if !actual.version.is_empty() {
                    let declared = file.module.as_deref();
                    if declared != Some(&module.path) && declared != Some(name) {
                        return Err(format!("go.mod of {name} is for {declared:?}").into());
                    }
                }
                Some(Rc::new(file))
            }
            None => None,
        };
        self.files.insert(module.clone(), file.clone());
        Ok(file)
    }

    fn require_file(&mut self, module: &Version) -> Result<Rc<GoMod>, Stop> {
        self.file(module)?.ok_or_else(|| {
            let Version { path, version } = module;
            format!("go.sum has no hash for the go.mod of {path}@{version}").into()
        })
    }

    /// The directory a `replace` directive names.
    fn local(&self, path: &str) -> Result<Tree, Stop> {
        if path.starts_with('/') {
            return Err(format!("the replacement {path} is not in src").into());
        }
        let tree = Directory::new(self.source, &join(self.dir, path))?;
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
        let go = self.go;
        let mut packages = BTreeMap::new();
        let mut queue = self.main_packages()?;
        queue.extend(self.main.tool.iter().cloned());
        let mut seen = BTreeSet::new();
        while let Some(path) = queue.pop() {
            if !seen.insert(path.clone()) {
                continue;
            }
            let Some(package) = self.find(&path)? else {
                continue;
            };
            let tree = self.tree(package.module.as_deref())?;
            let imports = scan(&tree, &package.dir, go)?
                .ok_or_else(|| format!("the package {path} has no Go files that can be built"))?;
            queue.extend(imports.package);
            if package.module.is_none() {
                queue.extend(imports.tests);
            }
            packages.insert(path, package);
        }
        Ok(packages)
    }

    /// The import paths of all packages in the main module, whose own `vendor`
    /// directory is deleted first.
    fn main_packages(&self) -> Result<Vec<String>, Stop> {
        let tree = &self.main_tree;
        let mut packages = Vec::new();
        let mut dirs = vec![String::new()];
        while let Some(dir) = dirs.pop() {
            if scan(tree, &dir, self.go)?.is_some() {
                packages.push(join(&self.main_path, &dir));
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
                    || self.main.ignore.iter().any(|ignore| ignores(ignore, &path))
                    || is_module(tree, &path)?
                {
                    continue;
                }
                dirs.push(path);
            }
        }
        Ok(packages)
    }

    /// Where the package `path` is, or `None` if it is in Go's standard library.
    fn find(&mut self, path: &str) -> Result<Option<Package>, Stop> {
        if !is_import_path(path) {
            return Err(format!("the import path {path:?} is invalid").into());
        }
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

/// With a `go.work` file Go would vendor for the whole workspace.
fn refuse_workspace(source: &Path, dir: &str) -> Result<(), Stop> {
    let tree = Directory::new(source, "")?.map(Tree::Directory);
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
        // An archive has no other modules in it.
        if matches!(tree, Tree::Directory(_)) && is_module(tree, parent)? {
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

/// What the files of a package import.
#[derive(Debug, Default)]
struct Imports {
    package: BTreeSet<String>,
    tests: BTreeSet<String>,
}

/// The imports of all Go files in `dir` that some choice of tags builds, or
/// `None` if there is no such file.
fn scan(tree: &Tree, dir: &str, go: Option<u32>) -> Result<Option<Imports>, Stop> {
    let mut imports = None;
    for (name, kind) in tree.list(dir)?.unwrap_or_default() {
        let path = join(dir, &name);
        if name.starts_with(['.', '_']) || !name.ends_with(".go") || !is_regular(tree, &path, kind)?
        {
            continue;
        }
        let text = tree.read(&path)?;
        let header = source::header(&text);
        let header = header.map_err(|source::Binary| format!("{path} has a NUL byte"))?;
        if !source::can_build(&text, go) {
            continue;
        }
        let imports: &mut Imports = imports.get_or_insert_default();
        let imports = if name.ends_with("_test.go") {
            &mut imports.tests
        } else {
            &mut imports.package
        };
        // cgo, and what App Engine used to provide.
        imports.extend(header.imports.into_iter().filter(|path| {
            let first = path.split('/').next().unwrap_or_default();
            path != "C" && !matches!(first, "appengine" | "appengine_internal")
        }));
    }
    Ok(imports)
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
            left: 2 * text.len() as u64 - 1,
        };
        let limited = |result: Result<(), Stop>| match result {
            Err(Stop::Reason(reason)) => reason.ends_with(" exceeds the limits for downloads"),
            _ => false,
        };
        assert!(downloads.module_file(&module).is_ok());
        assert_eq!((downloads.left, downloads.len), (text.len() as u64 - 1, 0));
        assert!(limited(downloads.module_file(&module).map(drop)));
        assert!(limited(downloads.archive(&module).map(drop)));
    }
}
