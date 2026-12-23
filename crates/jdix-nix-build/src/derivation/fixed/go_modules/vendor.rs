//! Write the `vendor` directory of a module, see
//! <https://go.dev/ref/mod#go-mod-vendor>.

use super::budget::{Budget, STEP};
use super::embed::{self, Listed, Work, join};
use super::gomod::{Version, compare};
use super::loader::{Loader, Package, clean, is_regular};
use super::source;
use super::tree::{Kind, Tree};
use super::{GoModules, Stop};
use crate::derivation::fixed::Upstream;
use crate::derivation::fixed::go_proxy::PublicGoProxy;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// The most files and directories in the output, without its root, and the size
/// of the files.
const MAX_ENTRIES: usize = 400_000;
const MAX_BYTES: u64 = 16 << 30;
/// The size of `modules.txt`, which is held in memory. It has the path of a
/// replacement for each version that is replaced.
const MAX_LIST: usize = 64 << 20;

/// How the names of files start that vendoring copies from the parents of a
/// package.
const METADATA: [&str; 9] = [
    "AUTHORS",
    "CONTRIBUTORS",
    "COPYLEFT",
    "COPYING",
    "COPYRIGHT",
    "LEGAL",
    "LICENSE",
    "NOTICE",
    "PATENTS",
];

pub(super) fn vendor(
    modules: &GoModules,
    source: &Path,
    out: &Path,
    policy: &PublicGoProxy,
    upstream: &mut Upstream<'_>,
) -> Result<(), Stop> {
    vendor_within(modules, source, out, policy, upstream, Budget::new().into())
}

pub(super) fn vendor_within(
    modules: &GoModules,
    source: &Path,
    out: &Path,
    policy: &PublicGoProxy,
    upstream: &mut Upstream<'_>,
    budget: Rc<Budget>,
) -> Result<(), Stop> {
    let parent = out.parent().unwrap_or(out);
    let scratch = tempfile::tempfile_in(parent)?;
    let mut loader = Loader::new(modules, source, policy, upstream, scratch, budget.clone())?;
    let mut packages = BTreeMap::<Version, BTreeMap<String, Package>>::new();
    for (path, package) in loader.packages()? {
        if let Some(module) = &package.module {
            let module = loader.version(module);
            budget.keep_version(&module, 1)?;
            packages.entry(module).or_default().insert(path, package);
        }
    }
    // An unknown Go is taken for a recent one.
    let recent = modules.go.is_none_or(|minor| minor >= 22);
    let list = list(&mut loader, &packages, recent, &budget)?;
    if list.is_empty() {
        return Err("there are no dependencies to vendor".to_owned().into());
    }
    let mut output = Output {
        root: out,
        files: BTreeSet::new(),
        directories: 0,
        bytes: 0,
        visited: BTreeSet::new(),
        budget,
        work: Work::new(),
        strip_module_files: loader.main.at_least(17),
        embed_tests: !(recent && loader.main.at_least(22)),
        go: modules.go,
    };
    fs::create_dir(out)?;
    let mut order: Vec<_> = packages.into_iter().collect();
    order.sort_by(|(a, _), (b, _)| in_order(a, b));
    for (module, packages) in order {
        let tree = loader.tree(Some(&module.path))?;
        for (path, package) in packages {
            output.package(&tree, &module.path, &path, &package.dir)?;
        }
    }
    output.write("modules.txt", &list)
}

fn in_order(a: &Version, b: &Version) -> std::cmp::Ordering {
    let versions = || compare(&a.version, &b.version);
    a.path.cmp(&b.path).then_with(versions)
}

/// The text of `modules.txt`.
fn list(
    loader: &mut Loader<'_, '_>,
    packages: &BTreeMap<Version, BTreeMap<String, Package>>,
    recent: bool,
    budget: &Budget,
) -> Result<String, Stop> {
    let annotate = loader.main.go.is_some() && loader.main.at_least(14);
    for module in loader.main.require.iter().chain(packages.keys()) {
        budget.keep_version(module, 2)?;
    }
    let mut explicit = BTreeSet::new();
    if annotate {
        explicit.extend(loader.main.require.iter().cloned());
    }
    let mut modules: Vec<_> = explicit.iter().chain(packages.keys()).cloned().collect();
    modules.sort_by(in_order);
    modules.dedup();
    let mut text = List(String::new());
    for module in &modules {
        module_line(&mut text, module, loader.main.replacement(module))?;
        let go = if loader.main.at_least(17) {
            let selected = loader.version(&module.path);
            let file = if selected.version.is_empty() {
                None
            } else {
                loader.file(&selected)?
            };
            file.and_then(|file| file.go.clone())
        } else {
            None
        };
        match (explicit.contains(module), go) {
            (true, Some(go)) => text.line(&["## explicit; go ", &go])?,
            (true, None) => text.line(&["## explicit"])?,
            (false, Some(go)) => text.line(&["## go ", &go])?,
            (false, None) => {}
        }
        for path in packages.get(module).into_iter().flat_map(BTreeMap::keys) {
            text.line(&[path])?;
        }
    }
    if annotate {
        // What Go cannot tell from the lines above: replacements without
        // packages, and those for any version.
        let mut written: BTreeSet<&Version> = if recent {
            modules.iter().collect()
        } else {
            packages.keys().collect()
        };
        for replace in &loader.main.replace {
            if written.contains(&replace.old) {
                continue;
            }
            if recent {
                written.insert(&replace.old);
            }
            module_line(&mut text, &replace.old, Some(&replace.new))?;
        }
    }
    Ok(text.0)
}

struct List(String);

impl List {
    /// Add a line, unless the list gets too long.
    fn line(&mut self, parts: &[&str]) -> Result<(), Stop> {
        let len = parts.iter().map(|part| part.len()).sum::<usize>() + 1;
        if self.0.len() + len > MAX_LIST {
            let limit = MAX_LIST >> 20;
            return Err(Stop::Limit(format!("modules.txt exceeds {limit} MiB")));
        }
        self.0.extend(parts.iter().copied());
        self.0.push('\n');
        Ok(())
    }
}

fn module_line(
    text: &mut List,
    module: &Version,
    replacement: Option<&Version>,
) -> Result<(), Stop> {
    fn name(module: &Version) -> [&str; 3] {
        let space = if module.version.is_empty() { "" } else { " " };
        [&module.path, space, &module.version]
    }
    let [path, space, version] = name(module);
    if let Some(new) = replacement {
        // As in Go, `./vendor/../local` is not, and is written as it is.
        if clean(&new.path).split('/').next() == Some("vendor") {
            return Err(format!("the replacement {} is inside vendor", new.path).into());
        }
        let [new, new_space, new_version] = name(new);
        let old = ["# ", path, space, version];
        let new = [" => ", new, new_space, new_version];
        text.line(&[old, new].concat())
    } else {
        text.line(&["# ", path, space, version])
    }
}

struct Output<'a> {
    root: &'a Path,
    /// What was written, by its path in the output.
    files: BTreeSet<String>,
    /// How many directories were created below `root`.
    directories: usize,
    bytes: u64,
    /// Modules and directories in the output that have their metadata.
    visited: BTreeSet<(String, String)>,
    budget: Rc<Budget>,
    /// What the embed patterns of all packages may still cost.
    work: Work,
    /// Whether to leave out `go.mod` and `go.sum` files.
    strip_module_files: bool,
    /// Whether to copy the files that tests embed.
    embed_tests: bool,
    /// The minor version of Go 1, if it is known.
    go: Option<u32>,
}

impl Output<'_> {
    /// Copy the package `path`, which is in the directory `dir` of its module.
    fn package(&mut self, tree: &Tree, module: &str, path: &str, dir: &str) -> Result<(), Stop> {
        let entries = tree.list(dir)?.unwrap_or_default();
        self.directory(path)?;
        let mut patterns = BTreeSet::new();
        let mut copied = BTreeSet::new();
        for (name, kind) in entries {
            let from = join(dir, &name);
            let test = name.ends_with("_test.go");
            let mut keep = kind == Kind::File
                && !test
                && !(self.strip_module_files && matches!(name.as_str(), "go.mod" | "go.sum"));
            if name.ends_with(".go") && is_regular(tree, &from, kind)? {
                let text = tree.read(&from)?;
                // Go does not look for packages in files with these names.
                let hidden = name.starts_with(['.', '_']);
                if !hidden
                    && self.go.is_some_and(|minor| minor < 17)
                    && source::only_go_build(&text)
                {
                    let file = join(path, &name);
                    return Err(format!("Go 1.16 needs a // +build line in {file}").into());
                }
                let mut embeds = false;
                let package = source::header(&text, |import| {
                    embeds |= import == "embed";
                    self.budget.step(STEP + import.len() as u64)
                })?;
                keep &= package.is_err() || source::can_build(&text, self.go);
                if let Ok(package) = package
                    && !hidden
                    && (self.embed_tests || !test)
                    && package != b"documentation"
                    && embeds
                {
                    source::embeds(&text, |pattern| {
                        self.budget.step(STEP + pattern.len() as u64)?;
                        embed::add(&mut patterns, dir, pattern)
                    })?;
                }
            }
            if keep {
                self.copy(tree, &from, &join(path, &name))?;
                copied.insert(name);
            }
        }
        self.metadata(tree, module, path, dir)?;
        let mut embedded = BTreeSet::new();
        let mut listed = Listed::default();
        for pattern in patterns {
            for file in embed::resolve(tree, dir, &pattern, &mut listed, &mut self.work)? {
                if !copied.contains(&file) && !embedded.contains(&file) {
                    self.budget.keep(1, file.len())?;
                    embedded.insert(file);
                }
            }
        }
        for file in embedded {
            let to = join(path, &file);
            if let Some((parent, _)) = to.rsplit_once('/') {
                self.directory(parent)?;
            }
            self.copy(tree, &join(dir, &file), &to)?;
        }
        Ok(())
    }

    /// Copy licenses and the like from the parents of the package in its module.
    fn metadata(&mut self, tree: &Tree, module: &str, path: &str, dir: &str) -> Result<(), Stop> {
        let (mut path, mut dir) = (path, dir);
        let mut parent = false;
        loop {
            let place = (module.to_owned(), path.to_owned());
            if self.visited.contains(&place) {
                break;
            }
            self.budget.keep(1, module.len() + path.len())?;
            self.visited.insert(place);
            if parent {
                for (name, kind) in tree.list(dir)?.unwrap_or_default() {
                    if kind == Kind::File && METADATA.iter().any(|start| name.starts_with(start)) {
                        self.copy(tree, &join(dir, &name), &join(path, &name))?;
                    }
                }
            }
            if path == module {
                break;
            }
            parent = true;
            path = path.rsplit_once('/').map_or("", |(parent, _)| parent);
            dir = dir.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
        Ok(())
    }

    /// Create the directory `path` and its parents. Each counts, as a short list
    /// of files can have very many.
    fn directory(&mut self, path: &str) -> Result<(), Stop> {
        let mut missing = Vec::new();
        let mut next = Some(path).filter(|path| !path.is_empty());
        while let Some(path) = next {
            self.budget.step(STEP + path.len() as u64)?;
            match fs::symlink_metadata(self.root.join(path)) {
                Ok(_) => break,
                Err(error) if error.kind() == io::ErrorKind::NotFound => missing.push(path),
                Err(error) => return Err(error.into()),
            }
            next = path.rsplit_once('/').map(|(parent, _)| parent);
        }
        for path in missing.into_iter().rev() {
            self.check_entries()?;
            fs::create_dir(self.root.join(path))?;
            self.directories += 1;
        }
        Ok(())
    }

    /// Whether the output can have one more file or directory.
    fn check_entries(&self) -> Result<(), Stop> {
        if self.files.len() + self.directories >= MAX_ENTRIES {
            let reason = format!("more than {MAX_ENTRIES} files and directories");
            return Err(Stop::Limit(reason));
        }
        Ok(())
    }

    /// Copy a file, over what another module may have had there.
    fn copy(&mut self, tree: &Tree, from: &str, to: &str) -> Result<(), Stop> {
        let dest = self.reserve(to)?;
        self.bytes += tree.copy(from, &dest, MAX_BYTES - self.bytes)?;
        Ok(())
    }

    /// Write a file that is in no module.
    fn write(&mut self, to: &str, text: &str) -> Result<(), Stop> {
        let bytes = self.bytes.saturating_add(text.len() as u64);
        if bytes > MAX_BYTES {
            let reason = "the vendored files exceed the size limit";
            return Err(Stop::Limit(reason.to_owned()));
        }
        let dest = self.reserve(to)?;
        fs::write(dest, text)?;
        self.bytes = bytes;
        Ok(())
    }

    /// Count the file `to`, and return where to create it.
    fn reserve(&mut self, to: &str) -> Result<PathBuf, Stop> {
        let dest = self.root.join(to);
        if self.files.contains(to) {
            fs::remove_file(&dest)?;
        } else {
            self.check_entries()?;
            self.budget.keep(1, to.len())?;
            self.files.insert(to.to_owned());
        }
        Ok(dest)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tree::Directory;
    use super::*;

    fn output(root: &Path, files: usize, directories: usize, bytes: u64) -> Output<'_> {
        Output {
            root,
            files: (0..files).map(|i| i.to_string()).collect(),
            directories,
            bytes,
            visited: BTreeSet::new(),
            budget: Rc::new(Budget::new()),
            work: Work::new(),
            strip_module_files: true,
            embed_tests: false,
            go: None,
        }
    }

    fn reason(result: Result<(), Stop>) -> String {
        match result {
            Err(Stop::Limit(reason)) => reason,
            other => panic!("{other:?}"),
        }
    }

    const ENTRIES: &str = "more than 400000 files and directories";

    #[test]
    fn counts_the_list_of_modules_in_the_output() {
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("modules.txt");
        for (files, directories, bytes, expected) in [
            (MAX_ENTRIES, 0, 0, ENTRIES),
            (1, MAX_ENTRIES - 1, 0, ENTRIES),
            (
                0,
                0,
                MAX_BYTES - 3,
                "the vendored files exceed the size limit",
            ),
        ] {
            let mut output = output(dir.path(), files, directories, bytes);
            assert_eq!(reason(output.write("modules.txt", "list")), expected);
            assert!(!list.exists());
        }
        let mut output = output(dir.path(), 1, MAX_ENTRIES - 2, MAX_BYTES - 4);
        output.write("modules.txt", "list").unwrap();
        assert_eq!((output.files.len(), output.bytes), (2, MAX_BYTES));
        assert_eq!(fs::read_to_string(list).unwrap(), "list");
    }

    /// A file that is copied with its package is not copied again because a
    /// pattern names it. What another module puts in its place counts.
    #[test]
    fn copies_an_embedded_file_once() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        let text = "package p\n\nimport _ \"embed\"\n\n//go:embed a.txt go.mod d\nvar p string\n";
        write("one/p.go", text);
        write("one/a.txt", "one");
        write("one/go.mod", "module m\n");
        write("one/d/b.txt", "below");
        write("two/a.txt", "other");
        let root = dir.path().join("out");
        fs::create_dir(&root).unwrap();
        let mut output = output(&root, 0, 0, 0);
        let budget = Rc::new(Budget::new());
        let tree = |name| {
            let tree = Directory::new(&dir.path().join(name), "", &budget);
            Tree::Directory(tree.unwrap().unwrap())
        };
        output.package(&tree("one"), "m", "m", "").unwrap();
        // `go.mod` is only there because it is embedded.
        let once = (text.len() + "one".len() + "module m\n".len() + "below".len()) as u64;
        assert_eq!((output.files.len(), output.bytes), (4, once));
        let read = || fs::read_to_string(root.join("m/a.txt")).unwrap();
        assert_eq!(read(), "one");
        output.package(&tree("two"), "m", "m", "").unwrap();
        assert_eq!((output.files.len(), output.bytes), (4, once + 5));
        assert_eq!(read(), "other");
    }

    /// One path can have very many directories.
    #[test]
    fn counts_directories_before_they_are_created() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let deep = "d/".repeat(50);
        fs::create_dir_all(source.join("p/tree").join(&deep)).unwrap();
        fs::write(source.join("p/tree").join(&deep).join("file"), "").unwrap();
        let text = "package p\n\nimport _ \"embed\"\n\n//go:embed tree\nvar tree string\n";
        fs::write(source.join("p/p.go"), text).unwrap();
        let budget = Rc::new(Budget::new());
        let tree = Tree::Directory(Directory::new(&source, "", &budget).unwrap().unwrap());

        // `m`, `m/p`, `p.go`, `tree`, those below it and the file.
        let entries = 3 + 1 + 50 + 1;
        let root = dir.path().join("whole");
        fs::create_dir(&root).unwrap();
        let mut whole = output(&root, 0, MAX_ENTRIES - entries, 0);
        whole.package(&tree, "m", "m/p", "p").unwrap();
        // What is there already does not count again.
        whole.directory("m/p/tree/d").unwrap();
        assert_eq!(whole.files.len() + whole.directories, MAX_ENTRIES);
        assert_eq!(reason(whole.directory("m/q")), ENTRIES);
        assert!(!root.join("m/q").exists());

        let root = dir.path().join("part");
        fs::create_dir(&root).unwrap();
        let mut part = output(&root, 0, MAX_ENTRIES - 10, 0);
        assert_eq!(reason(part.package(&tree, "m", "m/p", "p")), ENTRIES);
        // Six below `tree`, and none after them.
        assert!(root.join("m/p/tree").join("d/".repeat(6)).exists());
        assert!(!root.join("m/p/tree").join("d/".repeat(7)).exists());
    }
}
