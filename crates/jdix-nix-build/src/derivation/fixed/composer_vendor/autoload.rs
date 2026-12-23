//! The files that `composer install --optimize-autoloader` writes for its
//! autoloader: `vendor/autoload.php` and `vendor/composer/autoload_*.php`.

use super::super::beneath::{Beneath, Found};
use super::super::composer_deps::Context;
use super::classes::{CLASS, Syntax};
use super::platform::{self, Check};
use super::templates::{self, fill};
use super::{Budget, ITEM, Links, LockError, Object, Value, export_string, natural_order};
use crate::BuildError;
use LockError::Unsupported;
use md5::{Digest, Md5};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::rc::Rc;

/// Files and directories to visit in all scans together. The largest project
/// known, with Drupal, has 32,470.
const MAX_VISITED: usize = 2_000_000;
/// The paths of all scans together. A few links back to a directory with many
/// files make a long path for each of them each time.
const MAX_PATHS: usize = 256 << 20;
const MAX_FILE: u64 = 64 << 20;
/// The names of all classes, and their lines in the class map, with [`CLASS`] for
/// each of both. A whole project with Magento has 7.8 MB, and the largest package
/// known, `google/apiclient-services`, 12.7 MB.
const MAX_CLASSES: usize = 64 << 20;
/// Comparisons with the patterns of `exclude-from-classmap`, and of the bytes of
/// classes with the paths that autoload rules have for them. A whole project with
/// Magento takes 35,000,000.
const MAX_STEPS: u64 = 4_000_000_000;

/// What an installed package, or the project, has for the autoloader.
#[derive(Debug)]
pub(super) struct Package<'a> {
    pub(super) name: &'a str,
    /// Its directory from the project's, which has an empty path. A metapackage
    /// has none.
    path: Option<String>,
    rules: Rules<'a>,
    pub(super) requires: BTreeMap<String, String>,
    pub(super) links: &'a Links,
    pub(super) dev: bool,
}

/// The `autoload` section and `include-path` of a `composer.json`.
#[derive(Debug, Default)]
pub(super) struct Rules<'a> {
    /// Namespaces with their directories.
    psr_0: Vec<(&'a str, &'a str)>,
    psr_4: Vec<(&'a str, &'a str)>,
    classmap: Vec<&'a str>,
    files: Vec<&'a str>,
    exclude: Vec<&'a str>,
    include_paths: Vec<&'a str>,
}

/// The items of an array and their keys, if it has any.
fn items(value: &Value) -> impl Iterator<Item = (Option<&str>, &Value)> {
    let (list, object) = match value {
        Value::List(items) => (Some(items), None),
        Value::Object(object) => (None, Some(object)),
        _ => (None, None),
    };
    let list = list.into_iter().flatten().map(|item| (None, item));
    let object = object.into_iter().flat_map(Object::iter);
    list.chain(object.map(|(key, item)| (Some(key), item)))
}

impl<'a> Rules<'a> {
    /// `json` is the `composer.json` of the package with this `name`, or its entry
    /// in a lockfile. Those of the project's `autoload-dev` only count `with_dev`.
    pub(super) fn parse(
        name: &str,
        json: &'a Object,
        with_dev: bool,
        budget: &Budget,
    ) -> Result<Self, LockError> {
        let mut rules = Self::default();
        for (key, used) in [("autoload", true), ("autoload-dev", with_dev)] {
            if used && let Some(autoload) = json.get(key).and_then(Value::as_object) {
                rules.add(name, autoload, budget)?;
            }
        }
        if let Some(Value::List(paths)) = json.get("include-path") {
            for path in paths {
                let path = path
                    .as_str()
                    .ok_or_else(|| unsupported(name, "include-path is not a list of strings"))?;
                budget.keep(ITEM + path.len())?;
                rules.include_paths.push(path);
            }
        }
        Ok(rules)
    }

    /// The package's `name` is for errors.
    fn add(
        &mut self,
        package: &str,
        autoload: &'a Object,
        budget: &Budget,
    ) -> Result<(), LockError> {
        let unsupported = |reason: String| unsupported(package, &reason);
        for (name, value) in autoload.iter() {
            // Composer skips what is not an array.
            for (key, item) in items(value) {
                let single = (!item.is_array()).then_some((None, item));
                for (_, path) in items(item).chain(single) {
                    let path = path
                        .as_str()
                        .ok_or_else(|| unsupported(format!("path in {name} is not a string")))?;
                    let list = match name {
                        "psr-0" | "psr-4" => {
                            let namespace = key
                                .ok_or_else(|| unsupported(format!("{name} without namespaces")))?;
                            if name == "psr-4"
                                && !namespace.is_empty()
                                && !namespace.ends_with('\\')
                            {
                                return Err(unsupported(format!("{name} namespace {namespace:?}")));
                            }
                            // The namespace is compared again for each of its paths.
                            budget.keep(ITEM + namespace.len() + path.len())?;
                            let list = if name == "psr-0" {
                                &mut self.psr_0
                            } else {
                                &mut self.psr_4
                            };
                            list.push((namespace.trim_start_matches('\\'), path));
                            continue;
                        }
                        "classmap" => &mut self.classmap,
                        "files" => &mut self.files,
                        "exclude-from-classmap" => &mut self.exclude,
                        _ => continue,
                    };
                    budget.keep(ITEM + path.len())?;
                    list.push(path);
                }
            }
        }
        Ok(())
    }
}

fn unsupported(package: &str, reason: &str) -> LockError {
    Unsupported(format!("has an autoload of {package}: {reason}"))
}

impl<'a> Package<'a> {
    pub(super) fn new(
        name: &'a str,
        path: Option<String>,
        rules: Rules<'a>,
        links: &'a Links,
        requires: BTreeMap<String, String>,
        dev: bool,
    ) -> Self {
        Self {
            name,
            path,
            rules,
            requires,
            links,
            dev,
        }
    }

    /// The name of the package and of each that it replaces or provides.
    fn names(&self) -> impl Iterator<Item = &str> {
        self.links.names(self.name)
    }
}

/// The settings that the generated files depend on.
#[derive(Debug)]
pub(super) struct Settings {
    /// What makes the names of the generated classes unique.
    suffix: String,
    authoritative: bool,
    use_include_path: bool,
    prepend: bool,
    check: Check,
    composer: [u32; 3],
    syntax: Syntax,
}

impl Settings {
    /// `php` is the version that Composer runs on, if known.
    pub(super) fn parse(
        config: Option<&Object>,
        content_hash: Option<&str>,
        composer: [u32; 3],
        php: Option<[u32; 2]>,
    ) -> Result<Self, LockError> {
        let value = |key: &str| config.and_then(|config| config.get(key));
        let flag = |key: &str, default: bool| match value(key) {
            None => Ok(default),
            Some(Value::Bool(value)) => Ok(*value),
            Some(_) => Err(Unsupported(format!("has {key} that is not a boolean"))),
        };
        if flag("apcu-autoloader", false)? {
            // It has a random prefix.
            return Err(Unsupported("has apcu-autoloader".into()));
        }
        let suffix = match value("autoloader-suffix") {
            None => content_hash,
            Some(suffix) => suffix.as_str(),
        };
        let word = |suffix: &&str| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        };
        let suffix = suffix
            .filter(word)
            .ok_or_else(|| Unsupported("has no autoloader-suffix or content-hash".into()))?;
        let check = match value("platform-check") {
            None => Check::Php,
            Some(Value::Bool(true)) => Check::PhpAndExtensions,
            Some(Value::Bool(false)) => Check::Off,
            Some(value) if value.as_str() == Some("php-only") => Check::Php,
            Some(_) => return Err(Unsupported("has an unknown platform-check".into())),
        };
        let since = |version| php.is_none_or(|php| php >= version);
        Ok(Self {
            suffix: suffix.to_owned(),
            authoritative: flag("classmap-authoritative", false)?,
            use_include_path: flag("use-include-path", false)?,
            prepend: flag("prepend-autoloader", true)?,
            check,
            composer,
            syntax: Syntax {
                attributes: since([8, 0]),
                enums: since([8, 1]),
                checks_backslash: composer >= [2, 7, 8],
            },
        })
    }
}

/// The generated files, by their path in `vendor`. `packages` are the project
/// and all of its installed packages. `src` has the project without its
/// packages, which are in `vendor`. `filter` leaves out what the project does not
/// require.
pub(super) fn dump(
    context: &Context<'_>,
    packages: &[Package<'_>],
    filter: bool,
    settings: &Settings,
    budget: &Budget,
    src: &Beneath,
    out: &Beneath,
) -> Result<Vec<(&'static str, Vec<u8>)>, BuildError> {
    let Settings {
        suffix, composer, ..
    } = settings;
    let (root, installed) = packages
        .split_first()
        .ok_or_else(|| context.unsupported("no project"))?;
    let resolve = |directory: &str, path: &str| resolve(context, budget, directory, path);
    // It is in the names of the generated classes, about 20 times.
    let keep = |len| budget.keep(len).map_err(|error| context.lock_error(error));
    keep(32 * suffix.len())?;
    let mut installed: Vec<_> = installed.iter().collect();
    if filter {
        installed = required(root, installed);
    }
    // The packages that others need are last here, and the project is first.
    let sorted = sort(installed.clone());
    let reversed: Vec<_> = [root]
        .into_iter()
        .chain(sorted.iter().rev().copied())
        .collect();
    let psr_order = if *composer < [2, 8, 5] {
        [root].into_iter().chain(installed).collect()
    } else {
        reversed.clone()
    };
    let psr_0 = namespaces(context, budget, &psr_order, |rules| &rules.psr_0)?;
    let psr_4 = namespaces(context, budget, &psr_order, |rules| &rules.psr_4)?;
    let forward = || sorted.iter().copied().chain([root]);

    let mut files: Vec<(String, String)> = Vec::new();
    let mut identifiers = BTreeSet::new();
    let mut excluded = Vec::new();
    let mut tree = Tree {
        context,
        src,
        out,
        visited: 0,
        paths: 0,
    };
    for package in forward() {
        let Some(directory) = &package.path else {
            continue;
        };
        for path in &package.rules.files {
            let identifier = hex::encode(Md5::digest(format!("{}:{path}", package.name)));
            let path = resolve(directory, path)?;
            if identifiers.insert(identifier.clone()) {
                files.push((identifier, path));
            }
        }
        for pattern in &package.rules.exclude {
            keep(Exclusion::size(directory, pattern))?;
            excluded.extend(Exclusion::parse(&tree, directory, pattern));
        }
    }

    let mut scan = Scan {
        tree: &mut tree,
        syntax: settings.syntax,
        excluded,
        steps: 0,
        parsed: HashMap::new(),
        scanned: HashSet::new(),
        left: MAX_CLASSES,
        classes: BTreeMap::new(),
    };
    for package in reversed {
        let Some(directory) = &package.path else {
            continue;
        };
        for path in &package.rules.classmap {
            scan.classmap(&resolve(directory, path)?)?;
        }
    }
    let names: BTreeSet<_> = psr_0.keys().chain(psr_4.keys()).collect();
    for namespace in names.into_iter().rev() {
        for (paths, psr_4) in [(psr_4.get(namespace), true), (psr_0.get(namespace), false)] {
            for path in paths.into_iter().flatten() {
                scan.namespace(path, namespace, psr_4)?;
            }
        }
    }
    let mut classes = scan.classes;
    classes.insert(
        "Composer\\InstalledVersions".into(),
        "vendor/composer/InstalledVersions.php".into(),
    );

    let code = Code {
        phar_name: *composer >= [2, 8, 7],
    };
    let namespace_lines = |namespaces: &BTreeMap<&str, Vec<String>>| -> String {
        let namespaces = namespaces.iter().rev().map(|(namespace, paths)| {
            let paths: Vec<_> = paths.iter().map(|path| code.of(path)).collect();
            format!(
                "    {} => array({}),\n",
                export_string(namespace),
                paths.join(", ")
            )
        });
        namespaces.collect()
    };
    let line =
        |key: &str, path: &str| format!("    {} => {},\n", export_string(key), code.of(path));
    let class_lines: Vec<u8> = classes
        .iter()
        .flat_map(|(name, path)| {
            [
                b"    ",
                &*export_bytes(name),
                b" => ",
                code.of(path).as_bytes(),
                b",\n",
            ]
            .concat()
        })
        .collect();
    let file_lines: String = files.iter().map(|(id, path)| line(id, path)).collect();
    let mut include_lines = String::new();
    for package in packages {
        let Some(directory) = &package.path else {
            continue;
        };
        for path in &package.rules.include_paths {
            let path = resolve(directory, path.trim_matches('/'))?;
            include_lines += &format!("    {},\n", code.of(&path));
        }
    }

    let mut output = vec![
        (
            "composer/autoload_namespaces.php",
            php_array(
                "autoload_namespaces.php",
                namespace_lines(&psr_0).as_bytes(),
            ),
        ),
        (
            "composer/autoload_psr4.php",
            php_array("autoload_psr4.php", namespace_lines(&psr_4).as_bytes()),
        ),
        (
            "composer/autoload_classmap.php",
            php_array("autoload_classmap.php", &class_lines),
        ),
    ];
    if !include_lines.is_empty() {
        let text = php_array("include_paths.php", include_lines.as_bytes());
        output.push(("composer/include_paths.php", text));
    }
    if !files.is_empty() {
        let text = php_array("autoload_files.php", file_lines.as_bytes());
        output.push(("composer/autoload_files.php", text));
    }
    let mut static_file = code.static_file(suffix, &files, &psr_4, &psr_0, &classes);
    if *composer >= [2, 9, 0] {
        static_file = strip_spaces(&static_file);
    }
    output.push(("composer/autoload_static.php", static_file));
    let check = platform::check(packages, settings.check, *composer)
        .map_err(|reason| context.unsupported(&reason))?;
    output.push((
        "composer/autoload_real.php",
        settings
            .real(
                check.is_some(),
                !include_lines.is_empty(),
                !files.is_empty(),
            )
            .into_bytes(),
    ));
    output.extend(check.map(|text| ("composer/platform_check.php", text.into_bytes())));
    let mut autoload = fill(templates::AUTOLOAD, &[("SUFFIX", suffix)]);
    if *composer < [2, 8, 7] {
        autoload = autoload.replace(
            "throw new RuntimeException($err);",
            "trigger_error(\n        $err,\n        E_USER_ERROR\n    );",
        );
    }
    output.push(("autoload.php", autoload.into_bytes()));
    Ok(output)
}

impl Settings {
    /// `autoload_real.php`.
    fn real(&self, check: bool, include_paths: bool, files: bool) -> String {
        let blocks = [
            (templates::REAL, true),
            (templates::REAL_PLATFORM_CHECK, check),
            (templates::REAL_CLASS_LOADER, true),
            (templates::REAL_INCLUDE_PATHS, include_paths),
            (templates::REAL_STATIC, true),
            (templates::REAL_CLASS_MAP_AUTHORITATIVE, self.authoritative),
            (templates::REAL_USE_INCLUDE_PATH, self.use_include_path),
            (templates::REAL_REGISTER, true),
            (templates::REAL_FILES, files),
            (templates::REAL_END, true),
        ];
        let blocks = blocks.into_iter().filter(|(_, used)| *used);
        let text: String = blocks.map(|(block, _)| block).collect();
        let prepend = if self.prepend { "true" } else { "false" };
        fill(
            &text,
            &[("SUFFIX", &self.suffix), ("PREPEND_AUTOLOADER", prepend)],
        )
    }
}

/// A file that returns `lines`.
fn php_array(name: &str, lines: &[u8]) -> Vec<u8> {
    let start = format!(
        "<?php\n\n// {name} @generated by Composer\n\n\
         $vendorDir = dirname(__DIR__);\n$baseDir = dirname($vendorDir);\n\n\
         return array(\n"
    );
    [start.as_bytes(), lines, b");\n"].concat()
}

/// [`export_string`] of the name of a class, which can be in any encoding.
fn export_bytes(value: &[u8]) -> Vec<u8> {
    let mut text = vec![b'\''];
    for b in value {
        if matches!(b, b'\\' | b'\'') {
            text.push(b'\\');
        }
        text.push(*b);
    }
    text.push(b'\'');
    text
}

/// `text` without the last space of each line.
fn strip_spaces(text: &[u8]) -> Vec<u8> {
    let mut lines = text.split(|b| *b == b'\n').peekable();
    let mut out = Vec::with_capacity(text.len());
    while let Some(line) = lines.next() {
        if lines.peek().is_none() {
            out.extend_from_slice(line);
        } else {
            out.extend_from_slice(line.strip_suffix(b" ").unwrap_or(line));
            out.push(b'\n');
        }
    }
    out
}

/// How PHP code spells the paths of the project.
struct Code {
    /// Whether `.phar` has to be at the end of a name.
    phar_name: bool,
}

impl Code {
    fn phar(&self, path: &str) -> &'static str {
        let phar = if self.phar_name {
            path.split('/').any(|name| name.ends_with(".phar"))
        } else {
            path.contains(".phar")
        };
        if phar { "'phar://' . " } else { "" }
    }

    fn of(&self, path: &str) -> String {
        let phar = self.phar(path);
        match in_vendor(path) {
            Some(rest) => format!("{phar}$vendorDir . {}", export_string(rest)),
            None => format!("{phar}$baseDir . {}", export_string(&format!("/{path}"))),
        }
    }

    /// The same in `autoload_static.php`.
    fn fixed(&self, path: &str) -> String {
        let phar = self.phar(path);
        match in_vendor(path).filter(|rest| !rest.is_empty()) {
            Some(rest) => format!("{phar}__DIR__ . '/..' . {}", export_string(rest)),
            None => {
                let path = export_string(&format!("/{path}"));
                format!("{phar}__DIR__ . '/../..' . {path}")
            }
        }
    }

    fn static_file(
        &self,
        suffix: &str,
        files: &[(String, String)],
        psr_4: &BTreeMap<&str, Vec<String>>,
        psr_0: &BTreeMap<&str, Vec<String>>,
        classes: &BTreeMap<Vec<u8>, Rc<str>>,
    ) -> Vec<u8> {
        // `var_export` of an array at a level of indentation.
        fn array(level: usize, items: impl Iterator<Item = String>) -> String {
            let indent = "    ".repeat(level);
            let items: String = items.map(|item| format!("{indent}    {item},\n")).collect();
            format!("array (\n{items}{indent})")
        }
        let nested = |level: usize, key: &str, value: String| {
            format!("{key} => \n{}{value}", "    ".repeat(level))
        };
        let paths = |level: usize, paths: &[String]| {
            let paths = paths.iter().enumerate();
            array(
                level,
                paths.map(|(index, path)| format!("{index} => {}", self.fixed(path))),
            )
        };
        // The namespaces but the empty one, by their first letter.
        fn letters<'a>(namespaces: &BTreeMap<&'a str, Vec<String>>) -> Vec<(char, Vec<&'a str>)> {
            let names = namespaces.keys().rev().filter(|name| !name.is_empty());
            let mut letters: Vec<(char, Vec<&str>)> = Vec::new();
            for name in names {
                let letter = name.chars().next().unwrap_or_default();
                match letters.last_mut() {
                    Some((last, names)) if *last == letter => names.push(name),
                    _ => letters.push((letter, vec![name])),
                }
            }
            letters
        }
        let mut values = Vec::new();
        if !files.is_empty() {
            let files = files
                .iter()
                .map(|(id, path)| format!("{} => {}", export_string(id), self.fixed(path)));
            values.push(("files", array(1, files)));
        }
        let psr_4_letters = letters(psr_4);
        if !psr_4_letters.is_empty() {
            let lengths = psr_4_letters.iter().map(|(letter, names)| {
                let names = names
                    .iter()
                    .map(|name| format!("{} => {}", export_string(name), name.len()));
                nested(2, &export_string(&letter.to_string()), array(2, names))
            });
            values.push(("prefixLengthsPsr4", array(1, lengths)));
            let names = psr_4_letters.iter().flat_map(|(_, names)| names);
            let directories =
                names.map(|name| nested(2, &export_string(name), paths(2, &psr_4[name])));
            values.push(("prefixDirsPsr4", array(1, directories)));
        }
        if let Some(fallback) = psr_4.get("") {
            values.push(("fallbackDirsPsr4", paths(1, fallback)));
        }
        let psr_0_letters = letters(psr_0);
        if !psr_0_letters.is_empty() {
            let prefixes = psr_0_letters.iter().map(|(letter, names)| {
                let names = names
                    .iter()
                    .map(|name| nested(3, &export_string(name), paths(3, &psr_0[name])));
                nested(2, &export_string(&letter.to_string()), array(2, names))
            });
            values.push(("prefixesPsr0", array(1, prefixes)));
        }
        if let Some(fallback) = psr_0.get("") {
            values.push(("fallbackDirsPsr0", paths(1, fallback)));
        }

        let mut text = fill(templates::STATIC, &[("SUFFIX", suffix)]);
        let mut initializer = String::new();
        for (name, value) in values {
            text += &format!("    public static ${name} = {value};\n\n");
            if name != "files" {
                initializer += &format!(
                    "            $loader->{name} = ComposerStaticInit{suffix}::${name};\n"
                );
            }
        }
        initializer +=
            &format!("            $loader->classMap = ComposerStaticInit{suffix}::$classMap;\n");
        let end = fill(
            templates::STATIC_INITIALIZER,
            &[("INITIALIZER", &initializer)],
        );
        let mut text = (text + "    public static $classMap = array (\n").into_bytes();
        for (name, path) in classes {
            text.extend_from_slice(b"        ");
            text.extend(export_bytes(name));
            text.extend_from_slice(format!(" => {},\n", self.fixed(path)).as_bytes());
        }
        text.extend_from_slice(b"    );\n\n");
        text.extend_from_slice(end.as_bytes());
        text
    }
}

/// The part of a path after `vendor`.
pub(super) fn in_vendor(path: &str) -> Option<&str> {
    path.strip_prefix("vendor")
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// A path without `.`, `..` and empty names. Nothing if it is outside.
pub(super) fn normalize(path: &str) -> Option<String> {
    let mut names = Vec::new();
    for name in path.split(['/', '\\']) {
        match name {
            "" | "." => {}
            ".." => {
                names.pop()?;
            }
            name => names.push(name),
        }
    }
    Some(names.join("/"))
}

/// A path of an autoload rule from the project's directory.
fn resolve(
    context: &Context<'_>,
    budget: &Budget,
    directory: &str,
    path: &str,
) -> Result<String, BuildError> {
    let size = ITEM + directory.len() + path.len();
    budget
        .keep(size)
        .map_err(|error| context.lock_error(error))?;
    let resolved = if directory.is_empty() {
        (!path.starts_with(['/', '\\']))
            .then(|| normalize(path))
            .flatten()
    } else {
        normalize(&format!("{directory}/{path}"))
    };
    resolved.ok_or_else(|| {
        context.unsupported(&format!("autoload path {path:?} is outside of the project"))
    })
}

/// The directories of each namespace.
fn namespaces<'a>(
    context: &Context<'_>,
    budget: &Budget,
    packages: &[&Package<'a>],
    rules: impl for<'r> Fn(&'r Rules<'a>) -> &'r [(&'a str, &'a str)],
) -> Result<BTreeMap<&'a str, Vec<String>>, BuildError> {
    let mut namespaces = BTreeMap::<_, Vec<_>>::new();
    for package in packages {
        let Some(directory) = &package.path else {
            continue;
        };
        for (namespace, path) in rules(&package.rules) {
            if namespace.starts_with(|c: char| !c.is_ascii()) {
                return Err(context.unsupported(&format!("autoload namespace {namespace:?}")));
            }
            namespaces
                .entry(*namespace)
                .or_default()
                .push(resolve(context, budget, directory, path)?);
        }
    }
    Ok(namespaces)
}

/// The packages that the project requires, also through others. Composer
/// leaves the rest out without `--dev`, but only if the lockfile has no packages
/// for development.
fn required<'a, 'b>(
    root: &Package<'_>,
    mut packages: Vec<&'b Package<'a>>,
) -> Vec<&'b Package<'a>> {
    let mut by_name = HashMap::new();
    let mut replaced_by = HashMap::new();
    for package in &packages {
        by_name.insert(package.name, *package);
        for target in package.links.replace.keys() {
            replaced_by.insert(target.as_str(), package.name);
        }
    }
    let mut required = HashSet::new();
    let mut open: Vec<&str> = root.requires.keys().map(String::as_str).collect();
    while let Some(target) = open.pop() {
        let target = replaced_by.get(target).copied().unwrap_or(target);
        if required.insert(target)
            && let Some(package) = by_name.get(target)
        {
            open.extend(package.requires.keys().map(String::as_str));
        }
    }
    packages.retain(|package| package.names().any(|name| required.contains(name)));
    packages
}

/// Sort packages by how much others need them.
fn sort<'a, 'b>(mut packages: Vec<&'b Package<'a>>) -> Vec<&'b Package<'a>> {
    struct Frame<'a> {
        name: &'a str,
        next: usize,
        weight: i64,
    }
    let mut users = HashMap::<&str, Vec<&str>>::new();
    for package in &packages {
        for target in package.requires.keys() {
            users.entry(target).or_default().push(package.name);
        }
    }
    let mut weights = HashMap::<&str, i64>::new();
    for package in &packages {
        // What needs a package is in front of it. The first package of a cycle
        // counts as nothing.
        let mut active = HashSet::new();
        let mut frames = Vec::new();
        let frame = |name| Frame {
            name,
            next: 0,
            weight: 0,
        };
        if !weights.contains_key(package.name) {
            active.insert(package.name);
            frames.push(frame(package.name));
        }
        while let Some(top) = frames.last_mut() {
            let user = users.get(top.name).and_then(|users| users.get(top.next));
            let Some(user) = user.copied() else {
                weights.insert(top.name, top.weight);
                active.remove(top.name);
                frames.pop();
                continue;
            };
            let weight = match weights.get(user) {
                Some(weight) => *weight,
                None if active.contains(user) => 0,
                None => {
                    active.insert(user);
                    frames.push(frame(user));
                    continue;
                }
            };
            top.next += 1;
            top.weight = top.weight.saturating_add(weight).saturating_sub(1);
        }
    }
    packages.sort_by(|a, b| {
        let weight = |package: &Package<'_>| weights.get(package.name).copied().unwrap_or(0);
        weight(a)
            .cmp(&weight(b))
            .then_with(|| natural_case_order(a.name, b.name))
    });
    packages
}

/// `strnatcasecmp` of two package names.
fn natural_case_order(left: &str, right: &str) -> Ordering {
    natural_order(&left.to_ascii_uppercase(), &right.to_ascii_uppercase())
}

/// The project's files, with its packages in `vendor`. Nothing outside of both
/// directories is there.
struct Tree<'a> {
    context: &'a Context<'a>,
    src: &'a Beneath,
    out: &'a Beneath,
    visited: usize,
    /// The bytes in the paths of what is visited.
    paths: usize,
}

impl Tree<'_> {
    /// The file or directory at a path, and its path without links. Nothing if
    /// there is none.
    fn find(&self, path: &str) -> io::Result<Option<(String, Node)>> {
        let vendor = in_vendor(path).is_some();
        let root = if vendor { self.out } else { self.src };
        let (real, node) = match root.find(path)? {
            Found::File(real, file) => (real, Node::File(file)),
            Found::Directory(real, directory) => (real, Node::Directory(directory)),
            Found::Special | Found::Missing | Found::Outside => return Ok(None),
        };
        let real = String::from_utf8(real).ok();
        let real = real.filter(|real| !vendor || in_vendor(real).is_some());
        Ok(real.map(|real| (real, node)))
    }

    /// The path without links. Nothing if there is no such file.
    fn canonical(&self, path: &str) -> Option<String> {
        Some(self.find(path).ok()??.0)
    }

    /// Count a file or directory with a path of `len` bytes, before the path is
    /// stored.
    fn visit(&mut self, len: usize) -> Result<(), BuildError> {
        self.visited += 1;
        if self.visited > MAX_VISITED {
            return Err(self
                .context
                .unsupported("the autoloader covers more than 2,000,000 files"));
        }
        self.keep(len)
    }

    /// Count the bytes of paths before they are stored.
    fn keep(&mut self, len: usize) -> Result<(), BuildError> {
        self.paths += len;
        if self.paths > MAX_PATHS {
            return Err(self
                .context
                .unsupported("the paths of the files for the autoloader exceed 256 MiB"));
        }
        Ok(())
    }

    /// The PHP files in a directory, also through links, as `symfony/finder`
    /// finds them.
    fn files(&mut self, directory: &str, with_vendor: bool) -> Result<Vec<String>, BuildError> {
        const VERSION_CONTROL: [&str; 9] = [
            ".svn",
            "_svn",
            "CVS",
            "_darcs",
            ".arch-params",
            ".monotone",
            ".bzr",
            ".git",
            ".hg",
        ];
        self.visit(directory.len())?;
        let mut files = Vec::new();
        // Whether the directory that a path is in has it as a regular file.
        let mut open = vec![(directory.to_owned(), false)];
        while let Some((path, regular)) = open.pop() {
            let directory = match regular {
                true => None,
                false => match self.find(&path)? {
                    Some((_, Node::Directory(directory))) => Some(directory),
                    Some((_, Node::File(_))) => None,
                    None => continue,
                },
            };
            let Some(directory) = directory else {
                if is_php(&path) {
                    files.push(path);
                }
                continue;
            };
            let prefix = match path.as_str() {
                "" => String::new(),
                path => format!("{path}/"),
            };
            let mut paths = Vec::new();
            for entry in list(&directory)? {
                let (name, regular) = entry?;
                // Also those that are not followed, since a link can lead to them again.
                self.visit(prefix.len() + name.len())?;
                let name = String::from_utf8(name).map_err(|_| {
                    self.context
                        .unsupported(&format!("file name in {path:?} is not UTF-8"))
                })?;
                if !name.starts_with('.') && !VERSION_CONTROL.contains(&name.as_str()) {
                    paths.push((format!("{prefix}{name}"), regular));
                }
            }
            if path.is_empty() && with_vendor {
                paths.push(("vendor".into(), false));
            }
            paths.sort_unstable();
            open.extend(paths.into_iter().rev());
        }
        Ok(files)
    }
}

/// An open file or directory of a [Tree].
enum Node {
    File(File),
    Directory(File),
}

/// The names in a directory, and whether each is a regular file.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn list(directory: &File) -> io::Result<impl Iterator<Item = io::Result<(Vec<u8>, bool)>>> {
    let entries = rustix::fs::Dir::read_from(directory)?;
    Ok(entries.filter_map(|entry| {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => return Some(Err(err.into())),
        };
        let name = entry.file_name().to_bytes();
        let regular = entry.file_type() == rustix::fs::FileType::RegularFile;
        (!matches!(name, b"." | b"..")).then(|| Ok((name.to_vec(), regular)))
    }))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn list(_: &File) -> io::Result<std::iter::Empty<io::Result<(Vec<u8>, bool)>>> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Whether Composer looks for classes in a file.
fn is_php(path: &str) -> bool {
    let extension = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'));
    extension.is_some_and(|(_, extension)| matches!(extension, "php" | "inc" | "hh"))
}

/// A pattern of `exclude-from-classmap`.
#[derive(Debug, PartialEq, Eq)]
struct Exclusion {
    /// Where it applies.
    directory: String,
    pattern: Vec<Token>,
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Text(String),
    /// `*`: at least one character, none of them a slash.
    Name,
    /// `**`: at least one character.
    Path,
}

impl Exclusion {
    /// About the bytes that it takes.
    fn size(directory: &str, pattern: &str) -> usize {
        let wildcards = pattern.bytes().filter(|b| *b == b'*').count();
        // Each can have text after it, which is allocated.
        let tokens = 2 * wildcards + 1;
        ITEM + directory.len() + pattern.len() + tokens * 2 * size_of::<Token>()
    }

    /// Nothing for a pattern in a directory that is not there.
    fn parse(tree: &Tree<'_>, directory: &str, pattern: &str) -> Option<Self> {
        let pattern = pattern.replace('\\', "/");
        let names: Vec<_> = pattern.split('/').filter(|name| !name.is_empty()).collect();
        // Without a slash after it, a dot is part of a name.
        let up = names.iter().take_while(|name| matches!(**name, "." | ".."));
        let up = up.count().min(names.len().saturating_sub(1));
        let directory = normalize(&format!("{directory}/{}", names[..up].join("/")))?;
        let mut tokens = Vec::new();
        let pattern = names[up..].join("/");
        let mut rest = pattern.as_str();
        while !rest.is_empty() {
            let (token, len) = match rest.find('*') {
                Some(0) if rest.starts_with("**") => (Token::Path, 2),
                Some(0) => (Token::Name, 1),
                end => {
                    let end = end.unwrap_or(rest.len());
                    (Token::Text(rest[..end].to_owned()), end)
                }
            };
            tokens.push(token);
            rest = &rest[len..];
        }
        Some(Self {
            directory: tree.canonical(&directory)?,
            pattern: tokens,
        })
    }

    /// Whether it matches `path` or a directory that `path` is in.
    fn matches(&self, path: &str, steps: &mut u64) -> bool {
        let rest = if self.directory.is_empty() {
            Some(path)
        } else {
            path.strip_prefix(self.directory.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
        };
        // For long texts what a comparison takes depends on their length.
        let compare = |len: usize| 1 + (len / 32) as u64;
        *steps += compare(self.directory.len().min(path.len()));
        let Some(rest) = rest.map(str::as_bytes) else {
            return false;
        };
        // Most patterns end here, before anything is allocated.
        let (start, tokens) = match self.pattern.as_slice() {
            [Token::Text(text), tokens @ ..] => {
                *steps += compare(text.len().min(rest.len()));
                if !rest.starts_with(text.as_bytes()) {
                    return false;
                }
                (text.len(), tokens)
            }
            tokens => (0, tokens),
        };
        // Where what is matched so far can end, in order.
        let mut ends = vec![start];
        for token in tokens {
            match token {
                Token::Text(text) => {
                    *steps += ends.len() as u64 * compare(text.len().min(rest.len()));
                    ends.retain(|end| rest[*end..].starts_with(text.as_bytes()));
                    ends.iter_mut().for_each(|end| *end += text.len());
                }
                Token::Name | Token::Path => {
                    *steps += ends.len() as u64;
                    let stop = if *token == Token::Name { b'/' } else { b'\n' };
                    let mut next = Vec::new();
                    for end in ends {
                        // Up to the last match from an earlier end there is no `stop`,
                        // so each byte is only looked at once.
                        let from = next.last().map_or(end, |last| end.max(*last));
                        let run = rest[from..].iter().take_while(|b| **b != stop).count();
                        next.extend(from + 1..=from + run);
                        *steps += run as u64;
                    }
                    ends = next;
                }
            }
            if ends.is_empty() {
                return false;
            }
        }
        ends.iter()
            .any(|end| rest.get(*end).is_none_or(|b| *b == b'/'))
    }
}

/// Whether Composer's optimized class map has a class that is in the file `name`,
/// without its extension, of a directory for `namespace`.
///
/// Composer doesn't compare the namespace: for PSR-4 it only leaves out as many
/// bytes of the class, and for PSR-0 the path has the whole name. So `Bar\X` in
/// `src/X.php` is in the map with `"Foo\\": "src/"`, and leaving it out would
/// change the output.
fn complies(class: &[u8], namespace: &str, name: &str, psr_4: bool) -> bool {
    let separator = |b: &u8| if *b == b'\\' { b'/' } else { *b };
    if psr_4 {
        let class = class.get(namespace.len()..).unwrap_or_default();
        return class.iter().map(separator).eq(name.bytes());
    }
    let start = class.iter().rposition(|b| *b == b'\\');
    let (namespace, class) = class.split_at(start.map_or(0, |end| end + 1));
    let class = class.iter().map(|b| if *b == b'_' { b'/' } else { *b });
    namespace
        .iter()
        .map(separator)
        .chain(class)
        .eq(name.bytes())
}

/// The names of the classes in a file.
struct Names {
    names: Vec<Vec<u8>>,
    /// What comparing all of them once takes.
    steps: u64,
}

/// The class map while it is generated.
struct Scan<'a, 'b> {
    tree: &'a mut Tree<'b>,
    syntax: Syntax,
    excluded: Vec<Exclusion>,
    steps: u64,
    /// The classes in each file, by its path without links.
    parsed: HashMap<String, Rc<Names>>,
    /// The files that no other rule applies to.
    scanned: HashSet<String>,
    /// What is left of [`MAX_CLASSES`].
    left: usize,
    classes: BTreeMap<Vec<u8>, Rc<str>>,
}

impl Scan<'_, '_> {
    /// Add all classes of a file or directory.
    fn classmap(&mut self, path: &str) -> Result<(), BuildError> {
        let context = self.tree.context;
        if self.tree.canonical(path).is_none() {
            let reason = format!("classmap path {path:?}");
            return Err(if path.contains('*') {
                context.unsupported(&format!("{reason} is a pattern"))
            } else {
                context.failed(format!("{reason} is not there"))
            });
        }
        for file in self.tree.files(path, true)? {
            let Some((real, classes)) = self.candidates(&file)? else {
                continue;
            };
            self.scanned.insert(real);
            self.add(&file, classes.names.iter())?;
        }
        Ok(())
    }

    /// Add the classes of a directory that an autoloader finds by their name.
    fn namespace(
        &mut self,
        directory: &str,
        namespace: &str,
        psr_4: bool,
    ) -> Result<(), BuildError> {
        let Ok(Some((_, Node::Directory(_)))) = self.tree.find(directory) else {
            return Ok(());
        };
        for file in self.tree.files(directory, false)? {
            let Some((real, classes)) = self.candidates(&file)? else {
                continue;
            };
            if directory.is_empty() && in_vendor(&real).is_some() {
                continue;
            }
            let name = file[directory.len()..].trim_start_matches('/');
            let name = name.rsplit_once('.').map_or(name, |(name, _)| name);
            // Another rule for the file compares what doesn't comply again.
            self.work(classes.steps, "the autoload rules take too long")?;
            let classes = classes.names.iter();
            let mut classes = classes
                .filter(|class| complies(class, namespace, name, psr_4))
                .peekable();
            if classes.peek().is_some() {
                self.scanned.insert(real);
                self.add(&file, classes)?;
            }
        }
        Ok(())
    }

    /// The path without links and the classes of a file, unless an earlier rule
    /// had it or it is excluded.
    fn candidates(&mut self, file: &str) -> Result<Option<(String, Rc<Names>)>, BuildError> {
        let context = self.tree.context;
        let Some((real, Node::File(text))) = self.tree.find(file)? else {
            return Ok(None);
        };
        if self.scanned.contains(&real) {
            return Ok(None);
        }
        for path in [real.as_str(), file] {
            for exclusion in &self.excluded {
                let matches = exclusion.matches(path, &mut self.steps);
                if self.steps > MAX_STEPS {
                    return Err(context.unsupported("exclude-from-classmap takes too long"));
                }
                if matches {
                    return Ok(None);
                }
            }
            if real == file {
                break;
            }
        }
        if let Some(classes) = self.parsed.get(&real) {
            return Ok(Some((real, classes.clone())));
        }
        let too_large = || context.unsupported(&format!("{file:?} exceeds 64 MiB"));
        if text.metadata()?.len() > MAX_FILE {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        text.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE {
            return Err(too_large());
        }
        let names = self.syntax.classes(&bytes, &mut self.left);
        let names = names.map_err(|reason| context.unsupported(reason))?;
        // Here and in `scanned`. It can be much longer than `file`.
        self.tree.keep(2 * real.len())?;
        let steps = names.iter().map(|name| 1 + name.len() as u64).sum();
        let classes = Rc::new(Names { names, steps });
        self.parsed.insert(real.clone(), classes.clone());
        Ok(Some((real, classes)))
    }

    /// The first file with a class has it.
    fn add<'n>(
        &mut self,
        file: &str,
        classes: impl Iterator<Item = &'n Vec<u8>>,
    ) -> Result<(), BuildError> {
        let file: Rc<str> = file.into();
        for class in classes {
            if !self.classes.contains_key(class) {
                self.spend(CLASS + class.len() + file.len())?;
                self.classes.insert(class.clone(), file.clone());
            }
        }
        Ok(())
    }

    fn spend(&mut self, size: usize) -> Result<(), BuildError> {
        let context = self.tree.context;
        let left = self.left.checked_sub(size);
        self.left = left.ok_or_else(|| context.unsupported("the class map exceeds 64 MiB"))?;
        Ok(())
    }

    /// Count comparisons before they are made.
    fn work(&mut self, steps: u64, reason: &str) -> Result<(), BuildError> {
        self.steps += steps;
        if self.steps > MAX_STEPS {
            return Err(self.tree.context.unsupported(reason));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(pattern: Vec<Token>, path: &str) -> bool {
        let directory = "src".into();
        Exclusion { directory, pattern }.matches(path, &mut 0)
    }

    /// As in the maps that Composer 2.7.7 and 2.8.11 write for such projects.
    #[test]
    fn maps_classes_outside_the_namespace_like_composer() {
        for (class, name, foo, any) in [
            (r"Foo\A", "A", true, false),
            (r"Foo\Sub\H", "Sub/H", true, false),
            // Other namespaces of the same length.
            (r"Bar\B", "B", true, false),
            (r"Bar\Sub\I", "Sub/I", true, false),
            (r"foo\E", "E", true, false),
            ("AbcdD", "D", true, false),
            // Of another length.
            (r"LongName\C", "Name/C", true, false),
            (r"Quuxx\F", "F", false, false),
            ("G", "G", false, true),
        ] {
            let psr_4 = |namespace| complies(class.as_bytes(), namespace, name, true);
            assert_eq!((psr_4(r"Foo\"), psr_4("")), (foo, any), "{class}");
        }
        for (class, name, expected) in [
            (r"Foo\A", "Foo/A", true),
            (r"Bar\B", "Bar/B", true),
            (r"foo\D", "foo/D", true),
            (r"LongName\C", "LongName/C", true),
            (r"FooBar\G", "FooBar/G", true),
            ("Foo_E", "Foo/E", true),
            ("Bar_F", "Bar/F", true),
            ("G", "G", true),
            (r"Foo\H", "H", false),
        ] {
            for namespace in [r"Foo\", "Foo", "Foo_", ""] {
                let found = complies(class.as_bytes(), namespace, name, false);
                assert_eq!(found, expected, "{class} for {namespace:?}");
            }
        }
    }

    /// Links between packages are followed, as `symfony/finder` does.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn finds_no_files_outside() {
        use std::fs;
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let path = |path: &str| dir.path().join(path);
        for directory in ["src", "out/vendor/a/b/d", "out/vendor/a/c", "outside"] {
            fs::create_dir_all(path(directory)).unwrap();
        }
        for file in [
            "out/secret.php",
            "out/vendor/a/b/d/in.php",
            "out/vendor/a/c/other.php",
            "outside/x.php",
        ] {
            fs::write(path(file), "<?php").unwrap();
        }
        let fifo = path("out/vendor/a/b/fifo.php");
        let status = std::process::Command::new("mkfifo").arg(fifo).status();
        assert!(status.unwrap().success());
        for (link, target) in [
            ("file.php", "d/in.php"),
            ("dir", "d"),
            ("package", "../c"),
            ("gone.php", "nothing"),
            ("absolute", "/etc"),
            ("absolute.php", path("outside/x.php").to_str().unwrap()),
            ("outside", "../../../../outside"),
            ("secret.php", "../../../secret.php"),
        ] {
            symlink(target, path("out/vendor/a/b").join(link)).unwrap();
        }
        let context = Context {
            drv: "a.drv",
            hook: "hook",
        };
        let mut tree = Tree {
            context: &context,
            src: &Beneath::open(&path("src")).unwrap(),
            out: &Beneath::open(&path("out")).unwrap(),
            visited: 0,
            paths: 0,
        };
        let files = tree.files("vendor/a/b", false).unwrap();
        // The FIFO is not opened, which would block.
        assert_eq!(
            files,
            ["d/in.php", "dir/in.php", "file.php", "package/other.php"]
                .map(|file| format!("vendor/a/b/{file}"))
        );
        for (file, real) in [
            ("dir/in.php", Some("vendor/a/b/d/in.php")),
            ("package/other.php", Some("vendor/a/c/other.php")),
            ("absolute.php", None),
            ("outside/x.php", None),
            ("secret.php", None),
            ("fifo.php", None),
        ] {
            let found = tree.canonical(&format!("vendor/a/b/{file}"));
            assert_eq!(found.as_deref(), real, "{file}");
        }

        // `a/b` with its 10 names, `c` with 1 and `d` twice with 1.
        tree.visited = MAX_VISITED - 14;
        tree.files("vendor/a/b", false).unwrap();
        assert_eq!(tree.visited, MAX_VISITED);
        // The names of a directory count before they are followed.
        tree.visited = MAX_VISITED - 3;
        let error = tree.files("vendor/a/b", false).unwrap_err();
        assert!(error.to_string().contains("2,000,000 files"), "{error}");
        assert_eq!(tree.visited, MAX_VISITED + 1);
    }

    /// Each link back to a directory gives all its files another, longer path.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn limits_the_bytes_of_paths() {
        use std::fs;
        use std::os::unix::fs::symlink;
        let context = Context {
            drv: "a.drv",
            hook: "hook",
        };
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        let package = dir.path().join("out/vendor/a/b");
        fs::create_dir_all(package.join("long")).unwrap();
        for file in ["x.php", "y.php"] {
            fs::write(package.join(file), "<?php class A {}").unwrap();
        }
        symlink("..", package.join("long/l")).unwrap();
        let src = &Beneath::open(&dir.path().join("src")).unwrap();
        let out = &Beneath::open(&dir.path().join("out")).unwrap();
        let tree = |paths| Tree {
            context: &context,
            src,
            out,
            visited: 0,
            paths,
        };

        // A path can lead through 40 links. The last `l` counts, but leads nowhere.
        let mut all = tree(0);
        let files = all.files("vendor/a/b", false).unwrap();
        assert_eq!(files.len(), 41 * 2);
        let base = "vendor/a/b".len();
        let paths =
            |round: usize| 4 * (base + round * "/long/l".len()) + "/long/long/l/x.php/y.php".len();
        let size = base + (0..=40).map(paths).sum::<usize>();
        assert_eq!(all.paths, size);

        let reason = "the paths of the files for the autoloader exceed 256 MiB";
        tree(MAX_PATHS - size).files("vendor/a/b", false).unwrap();
        let mut limited = tree(MAX_PATHS - size + 1);
        let error = limited.files("vendor/a/b", false).unwrap_err();
        assert!(matches!(&error, BuildError::Unsupported(text) if text.contains(reason)));
        // Nothing is listed after the path that is too much.
        let mut limited = tree(MAX_PATHS - base);
        limited.files("vendor/a/b", false).unwrap_err();
        assert_eq!(limited.visited, 2);

        // The class map keeps the paths without links as well.
        let real = 2 * 2 * "vendor/a/b/x.php".len();
        for (paths, expected) in [(size + real, true), (size + real - 1, false)] {
            let mut tree = tree(MAX_PATHS - paths);
            let mut scan = Scan {
                tree: &mut tree,
                syntax: Syntax {
                    attributes: true,
                    enums: true,
                    checks_backslash: true,
                },
                excluded: Vec::new(),
                steps: 0,
                parsed: HashMap::new(),
                scanned: HashSet::new(),
                left: MAX_CLASSES,
                classes: BTreeMap::new(),
            };
            assert_eq!(scan.classmap("vendor/a/b").is_ok(), expected);
        }
    }

    /// Classes that no rule applies to are compared again for each rule.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn limits_the_comparisons_of_all_rules() {
        let context = Context {
            drv: "a.drv",
            hook: "hook",
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.php"), "<?php class A {} class Bcd {}").unwrap();
        let src = &Beneath::open(dir.path()).unwrap();
        let mut tree = Tree {
            context: &context,
            src,
            out: src,
            visited: 0,
            paths: 0,
        };
        let mut scan = Scan {
            tree: &mut tree,
            syntax: Syntax {
                attributes: true,
                enums: true,
                checks_backslash: true,
            },
            excluded: vec![Exclusion {
                directory: String::new(),
                pattern: vec![Token::Text("y".into())],
            }],
            steps: 0,
            parsed: HashMap::new(),
            scanned: HashSet::new(),
            left: MAX_CLASSES,
            classes: BTreeMap::new(),
        };
        // Both names with one more for each, and the pattern.
        let once = 1 + 1 + 3 + 1 + 2;
        for round in 1..=3 {
            scan.namespace("", "", round == 1).unwrap();
            assert_eq!(scan.steps, round * once);
        }
        let mut fails = |steps: u64, reason: &str| {
            scan.steps = MAX_STEPS - steps;
            let error = scan.namespace("", "", true).unwrap_err();
            assert!(matches!(&error, BuildError::Unsupported(text) if text.contains(reason)));
        };
        fails(once - 1, "the autoload rules take too long");
        fails(1, "exclude-from-classmap takes too long");
        scan.steps = MAX_STEPS - once;
        scan.namespace("", "", true).unwrap();
        assert_eq!(scan.left, MAX_CLASSES - 2 * CLASS - 1 - 3);

        // One pattern too many is the last one that is compared.
        let pattern = || Exclusion {
            directory: String::new(),
            pattern: vec![Token::Text("y".into())],
        };
        scan.excluded = (0..100).map(|_| pattern()).collect();
        scan.steps = MAX_STEPS;
        scan.namespace("", "", true).unwrap_err();
        assert_eq!(scan.steps, MAX_STEPS + 2);
    }

    /// All short patterns and paths, against a matcher that tries everything.
    #[test]
    fn matches_like_a_simple_matcher() {
        fn simple(pattern: &[Token], path: &[u8]) -> bool {
            let any = |stop: u8, rest: &[Token]| {
                let run = path.iter().take_while(|b| **b != stop).count();
                (1..=run).any(|len| simple(rest, &path[len..]))
            };
            match pattern {
                [] => path.first().is_none_or(|b| *b == b'/'),
                [Token::Text(text), rest @ ..] => path
                    .strip_prefix(text.as_bytes())
                    .is_some_and(|path| simple(rest, path)),
                [Token::Name, rest @ ..] => any(b'/', rest),
                [Token::Path, rest @ ..] => any(b'\n', rest),
            }
        }
        let words = |count: usize, len: u32| {
            (0..=len).flat_map(move |len| {
                (0..count.pow(len))
                    .map(move |word| (0..len).map(move |at| word / count.pow(at) % count))
            })
        };
        let paths: Vec<String> = words(3, 5)
            .map(|path| path.map(|index| ['a', '/', '\n'][index]).collect())
            .collect();
        for pattern in words(4, 4) {
            let token = |index| match index {
                0 => Token::Name,
                1 => Token::Path,
                2 => Token::Text("a".into()),
                _ => Token::Text("/".into()),
            };
            let exclusion = Exclusion {
                directory: String::new(),
                pattern: pattern.map(token).collect(),
            };
            for path in &paths {
                let expected = simple(&exclusion.pattern, path.as_bytes());
                let found = exclusion.matches(path, &mut 0);
                assert_eq!(found, expected, "{exclusion:?} {path:?}");
            }
        }
    }

    #[test]
    fn excludes_paths_below_a_match() {
        let text = |text: &str| Token::Text(text.into());
        for (path, name, any) in [
            ("src/A/Tests", true, true),
            ("src/A/Tests/B.php", true, true),
            ("src/A/TestsOther.php", false, false),
            ("src/A/B/Tests/C.php", false, true),
            ("src/Tests/C.php", false, false),
            ("other/A/Tests/C.php", false, false),
        ] {
            assert_eq!(matches(vec![Token::Name, text("/Tests")], path), name);
            assert_eq!(matches(vec![Token::Path, text("/Tests")], path), any);
        }
        // Neither matches nothing, as in `*Test.php` and `**/end.php`.
        for (path, name, any) in [
            ("src/Test.php", false, false),
            ("src/ATest.php", true, true),
            ("src/A/Test.php", false, true),
        ] {
            assert_eq!(matches(vec![Token::Name, text("Test.php")], path), name);
            assert_eq!(matches(vec![Token::Path, text("Test.php")], path), any);
        }
        // Every end of the first pattern counts.
        let pattern = || vec![Token::Name, text("a"), Token::Name, text("b/c")];
        assert!(matches(pattern(), "src/xaaxb/c/d.php"));
        assert!(!matches(pattern(), "src/xa/xb/c/d.php"));
    }

    /// Composer keeps a package that provides what is required, but does not
    /// look at what that package requires. It does for one that replaces it.
    #[test]
    fn follows_requirements_of_replacements_only() {
        let names = |names: &[&str]| -> BTreeMap<String, String> {
            names
                .iter()
                .map(|name| ((*name).to_owned(), "*".to_owned()))
                .collect()
        };
        let none = Links::default();
        let provides = Links {
            provide: names(&["virtual/a"]),
            ..Links::default()
        };
        let replaces = Links {
            replace: names(&["virtual/b"]),
            ..Links::default()
        };
        let package = |name, links, requires| {
            let requires = names(requires);
            Package::new(name, None, Rules::default(), links, requires, false)
        };
        let root = package("acme/app", &none, &["virtual/a", "virtual/b"]);
        let packages = [
            package("acme/a", &provides, &["acme/for-a"]),
            package("acme/b", &replaces, &["acme/for-b"]),
            package("acme/for-a", &none, &[]),
            package("acme/for-b", &none, &[]),
        ];
        let kept = required(&root, packages.iter().collect());
        let kept: Vec<_> = kept.iter().map(|package| package.name).collect();
        assert_eq!(kept, ["acme/a", "acme/b", "acme/for-b"]);
    }

    #[test]
    fn orders_names_with_numbers() {
        let names = [
            "a/x", "a2/x", "A10/x", "b/x-1", "b/x-01", "b/x-2", "b/x-10", "b/y",
        ];
        let mut sorted = names;
        sorted.sort_by(|a, b| natural_case_order(a, b));
        // `01` is less than `1`.
        let expected = [
            "a/x", "a2/x", "A10/x", "b/x-01", "b/x-1", "b/x-2", "b/x-10", "b/y",
        ];
        assert_eq!(sorted, expected);
    }

    #[test]
    fn normalizes_paths() {
        for (path, normalized) in [
            ("./a//b/", Some("a/b")),
            ("a/../b\\c", Some("b/c")),
            ("", Some("")),
            ("a/../../b", None),
        ] {
            assert_eq!(normalize(path).as_deref(), normalized, "{path}");
        }
    }

    #[test]
    fn strips_one_space_of_each_line() {
        assert_eq!(strip_spaces(b"a \nb\n\nc "), b"a\nb\n\nc ");
    }

    #[test]
    fn refuses_an_autoloader_that_is_not_reproducible() {
        for (config, reason) in [
            (r#"{"apcu-autoloader": true}"#, "has apcu-autoloader"),
            (r#"{"autoloader-suffix": "a b"}"#, "no autoloader-suffix"),
            (r#"{"platform-check": "no"}"#, "unknown platform-check"),
            (r#"{"prepend-autoloader": 1}"#, "not a boolean"),
        ] {
            let config: Value = serde_json::from_str(config).unwrap();
            let settings =
                Settings::parse(config.as_object(), Some("0a"), [2, 8, 11], Some([8, 3]));
            assert!(
                matches!(&settings, Err(Unsupported(text)) if text.contains(reason)),
                "{reason}"
            );
        }
        assert!(Settings::parse(None, None, [2, 8, 11], None).is_err());
    }
}
