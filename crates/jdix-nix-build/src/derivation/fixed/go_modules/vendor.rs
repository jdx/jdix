//! Write the `vendor` directory of a module, see
//! <https://go.dev/ref/mod#go-mod-vendor>.

use super::embed::{self, Work, join};
use super::gomod::{Version, compare};
use super::loader::{Loader, Package, is_regular};
use super::source;
use super::tree::{Kind, Tree};
use super::{GoModules, Stop};
use crate::derivation::fixed::Upstream;
use crate::derivation::fixed::go_proxy::PublicGoProxy;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

/// The most files in the output, and their size. A store path of more entries
/// is refused later.
const MAX_FILES: usize = 400_000;
const MAX_BYTES: u64 = 16 << 30;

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
    let parent = out.parent().unwrap_or(out);
    let scratch = tempfile::tempfile_in(parent)?;
    let mut loader = Loader::new(modules, source, policy, upstream, scratch)?;
    let mut packages = BTreeMap::<Version, BTreeMap<String, Package>>::new();
    for (path, package) in loader.packages()? {
        if let Some(module) = &package.module {
            let module = loader.version(module);
            packages.entry(module).or_default().insert(path, package);
        }
    }
    // An unknown Go is taken for a recent one.
    let recent = modules.go.is_none_or(|minor| minor >= 22);
    let list = list(&mut loader, &packages, recent)?;
    if list.is_empty() {
        return Err("there are no dependencies to vendor".to_owned().into());
    }
    let mut output = Output {
        root: out,
        files: BTreeSet::new(),
        bytes: 0,
        visited: BTreeSet::new(),
        work: Work::new(),
        strip_module_files: loader.main.at_least(17),
        embed_tests: !(recent && loader.main.at_least(22)),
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
) -> Result<String, Stop> {
    let annotate = loader.main.go.is_some() && loader.main.at_least(14);
    let mut explicit = BTreeSet::new();
    if annotate {
        explicit.extend(loader.main.require.iter().cloned());
    }
    let mut modules: Vec<_> = explicit.iter().chain(packages.keys()).cloned().collect();
    modules.sort_by(in_order);
    modules.dedup();
    let mut text = String::new();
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
            (true, Some(go)) => _ = writeln!(text, "## explicit; go {go}"),
            (true, None) => text.push_str("## explicit\n"),
            (false, Some(go)) => _ = writeln!(text, "## go {go}"),
            (false, None) => {}
        }
        for path in packages.get(module).into_iter().flat_map(BTreeMap::keys) {
            _ = writeln!(text, "{path}");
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
    Ok(text)
}

fn module_line(
    text: &mut String,
    module: &Version,
    replacement: Option<&Version>,
) -> Result<(), Stop> {
    let name = |text: &mut String, module: &Version| {
        text.push_str(&module.path);
        if !module.version.is_empty() {
            text.push(' ');
            text.push_str(&module.version);
        }
    };
    text.push_str("# ");
    name(text, module);
    if let Some(new) = replacement {
        let mut parts = new
            .path
            .split('/')
            .filter(|part| !matches!(*part, "" | "."));
        if parts.next() == Some("vendor") {
            return Err(format!("the replacement {} is inside vendor", new.path).into());
        }
        text.push_str(" => ");
        name(text, new);
    }
    text.push('\n');
    Ok(())
}

struct Output<'a> {
    root: &'a Path,
    /// What was written, by its path in the output.
    files: BTreeSet<String>,
    bytes: u64,
    /// Modules and directories in the output that have their metadata.
    visited: BTreeSet<(String, String)>,
    /// What the embed patterns of all packages may still cost.
    work: Work,
    /// Whether to leave out `go.mod` and `go.sum` files.
    strip_module_files: bool,
    /// Whether to copy the files that tests embed.
    embed_tests: bool,
}

impl Output<'_> {
    /// Copy the package `path`, which is in the directory `dir` of its module.
    fn package(&mut self, tree: &Tree, module: &str, path: &str, dir: &str) -> Result<(), Stop> {
        let entries = tree.list(dir)?.unwrap_or_default();
        self.directory(path)?;
        let mut patterns = BTreeSet::new();
        for (name, kind) in entries {
            let from = join(dir, &name);
            let test = name.ends_with("_test.go");
            let mut keep = kind == Kind::File
                && !test
                && !(self.strip_module_files && matches!(name.as_str(), "go.mod" | "go.sum"));
            if name.ends_with(".go") && is_regular(tree, &from, kind)? {
                let text = tree.read(&from)?;
                let header = source::header(&text);
                keep &= header.is_err() || source::can_build(&text);
                if let Ok(header) = header
                    && !name.starts_with(['.', '_'])
                    && (self.embed_tests || !test)
                    && header.package != "documentation"
                    && header.imports.iter().any(|path| path == "embed")
                {
                    embed::add(&mut patterns, dir, source::embeds(&text))?;
                }
            }
            if keep {
                self.copy(tree, &from, &join(path, &name))?;
            }
        }
        self.metadata(tree, module, path, dir)?;
        let mut embedded = BTreeSet::new();
        for pattern in patterns {
            embedded.extend(embed::resolve(tree, dir, &pattern, &mut self.work)?);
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
        while self.visited.insert((module.to_owned(), path.to_owned())) {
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

    fn directory(&self, path: &str) -> Result<(), Stop> {
        Ok(fs::create_dir_all(self.root.join(path))?)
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
            return Err("the vendored files exceed the size limit".to_owned().into());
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
        } else if self.files.len() == MAX_FILES {
            return Err(format!("more than {MAX_FILES} files").into());
        }
        self.files.insert(to.to_owned());
        Ok(dest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_the_list_of_modules_in_the_output() {
        let dir = tempfile::tempdir().unwrap();
        let output = |files: usize, bytes| Output {
            root: dir.path(),
            files: (0..files).map(|i| i.to_string()).collect(),
            bytes,
            visited: BTreeSet::new(),
            work: Work::new(),
            strip_module_files: true,
            embed_tests: false,
        };
        let list = dir.path().join("modules.txt");
        for (files, bytes, reason) in [
            (MAX_FILES, 0, "more than 400000 files"),
            (0, MAX_BYTES - 3, "the vendored files exceed the size limit"),
        ] {
            let stop = output(files, bytes).write("modules.txt", "list");
            let Err(Stop::Reason(stop)) = stop else {
                panic!("{stop:?}");
            };
            assert_eq!(stop, reason);
            assert!(!list.exists());
        }
        let mut output = output(MAX_FILES - 1, MAX_BYTES - 4);
        output.write("modules.txt", "list").unwrap();
        assert_eq!((output.files.len(), output.bytes), (MAX_FILES, MAX_BYTES));
        assert_eq!(fs::read_to_string(list).unwrap(), "list");
    }
}
