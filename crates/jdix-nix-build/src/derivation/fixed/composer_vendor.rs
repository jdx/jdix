//! Native realization of the fixed-output derivation with the dependencies of
//! nixpkgs' `php.buildComposerProject2` (`*-composer-vendor-*.drv`), without
//! running a builder or giving any sandbox network access.
//!
//! The output has `composer.json`, `composer.lock` and what `composer install`
//! leaves in `vendor`: the unpacked `dist` archive of each package, and in
//! `vendor/composer` Composer's own record of them. That is `installed.json` with
//! the lockfile's entries as Composer rewrites them, `installed.php` with their
//! versions, and `InstalledVersions.php`, a file from Composer's own sources.
//!
//! There are two versions of the hook, and their store paths have the same name.
//! nixpkgs since December 2025 passes `--no-autoloader` and removes `vendor/bin`.
//! Before, it passed `--optimize-autoloader`, so its output also has the
//! autoloader with a map of all classes, and a proxy in `vendor/bin` for each
//! binary. The pinned `outputHash` tells which one it was: the additional files
//! are only written if it does not match without them.
//!
//! Nothing but the pinned hash covers an archive from GitHub or a file of
//! Composer. The caller checks it at the end.

mod autoload;
mod classes;
mod order;
mod platform;
mod proxy;
mod templates;

use super::composer_deps::{
    Archives, COMPOSER_JSON, COMPOSER_LOCK, ComposerDeps, Context, LockError, Package, bind,
    has_hook, parse,
};
use super::npm_deps::{Attributes, read_file, write_file};
use super::php::{self, Object, Value, export_string, natural_order};
use super::{Json, Kind, Method, Recipe, STORE, SourceInput, check_name, set_mode, stdenv_script};
use crate::derivation::store::Pool;
use crate::{BuildError, Input};
use LockError::{Invalid as BadLock, Unsupported as UnsupportedLock};
use serde::Deserialize;
use serde_json::Map;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::path::Path;

const HOOK: &str = "composerVendorHook";
/// The largest file from Composer's sources has about 17 KiB.
const MAX_SOURCE_FILE: u64 = 1 << 20;

/// What `composerVendorHook` reads.
#[derive(Debug)]
pub(super) struct ComposerVendor {
    deps: ComposerDeps,
    /// Composer's own version, which decides on the files it writes.
    composer: [u32; 3],
    /// The version of PHP that runs it, if known.
    php: Option<[u32; 2]>,
    /// `COMPOSER_ROOT_VERSION`, if any.
    version: String,
    /// `composerNoPlugins`: do not load Composer plugins.
    no_plugins: bool,
    /// `composerNoScripts`: do not run the project's scripts.
    no_scripts: bool,
}

impl ComposerVendor {
    pub(super) fn sources(&self) -> Vec<&SourceInput> {
        self.deps.sources()
    }
}

/// Recognize nixpkgs' `mkComposerVendor`, with or without structured
/// attributes: a stdenv derivation with `composerVendorHook` among its
/// `nativeBuildInputs`. Its phases only run hooks. Anything that could alter
/// the source or `$out` then fails closed.
pub(super) fn recipe(
    json: &Json,
    structured: Option<&Map<String, serde_json::Value>>,
    method: Method,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Option<Result<Recipe, String>> {
    stdenv_script(json, "-default-builder.sh", inputs)?;
    let attrs = Attributes {
        env: &json.env,
        structured,
    };
    has_hook(&attrs, "-composer-vendor-hook.sh").then(|| {
        let deps = parse(&attrs, HOOK, method, inputs, input_outputs)?;
        let tools = attrs.get("nativeBuildInputs")?;
        Ok(Recipe {
            urls: Vec::new(),
            mirrors: None,
            kind: Kind::ComposerVendor(Box::new(ComposerVendor {
                deps,
                php: php_version(&tools),
                composer: composer_version(&tools)
                    .ok_or_else(|| format!("{HOOK} requires a release of Composer 2"))?,
                version: attrs.get("version")?,
                no_plugins: !attrs.get("composerNoPlugins")?.is_empty(),
                no_scripts: !attrs.get("composerNoScripts")?.is_empty(),
            })),
            fallback: false,
        })
    })
}

/// The versions in the store paths of `tools` with one of the given names.
fn versions<'a>(tools: &'a str, names: &'a [&str]) -> impl Iterator<Item = &'a str> {
    tools.split_ascii_whitespace().filter_map(|path| {
        let name = path.strip_prefix(STORE)?;
        check_name(name).ok()?;
        let name = name.split_once('-')?.1;
        let version = names.iter().find_map(|prefix| name.strip_prefix(prefix))?;
        version
            .starts_with(|c: char| c.is_ascii_digit())
            .then_some(version)
    })
}

/// The version of the only Composer among `tools`.
fn composer_version(tools: &str) -> Option<[u32; 3]> {
    let mut versions = versions(tools, &["composer-"]);
    let version = versions.next().filter(|_| versions.next().is_none())?;
    let parts: Vec<u32> = version
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    // Only the canonical spelling is a tag of Composer.
    let parts: [u32; 3] = parts.try_into().ok()?;
    (parts[0] == 2 && dotted(parts) == version).then_some(parts)
}

fn dotted([major, minor, patch]: [u32; 3]) -> String {
    format!("{major}.{minor}.{patch}")
}

/// The major and minor version of the only PHP among `tools`.
fn php_version(tools: &str) -> Option<[u32; 2]> {
    let mut versions = versions(tools, &["php-with-extensions-", "php-"]);
    let version = versions.next().filter(|_| versions.next().is_none())?;
    let mut parts = version.split('.').map(|part| part.parse().ok());
    Some([parts.next()??, parts.next()??])
}

/// Realize the output at `out_path`. `matches` tells whether a directory has the
/// pinned hash.
pub(super) fn realize(
    drv: &str,
    vendor: &ComposerVendor,
    pool: &Pool,
    out_path: &Path,
    matches: &dyn Fn(&Path) -> Result<bool, BuildError>,
    upstream: &mut super::Upstream<'_>,
) -> Result<(), BuildError> {
    let context = Context { drv, hook: HOOK };
    let bound = bind(&context, &vendor.deps, pool)?;
    let src = &bound.src;
    if fs::symlink_metadata(src.join("vendor")).is_ok() {
        return Err(context.unsupported("src already has a vendor directory"));
    }
    let project = read_file(&src.join(COMPOSER_JSON), COMPOSER_JSON, drv)?
        .ok_or_else(|| context.failed(format!("src has no {COMPOSER_JSON}")))?;
    let root = Root::parse(&project, vendor).map_err(|error| match error {
        UnsupportedLock(reason) => context.unsupported(&format!("{COMPOSER_JSON} {reason}")),
        BadLock(reason) => context.failed(format!("invalid {COMPOSER_JSON}: {reason}")),
    })?;
    let installed = Installed::parse(&bound.lock, &bound.packages, vendor)
        .map_err(|error| context.lock_error(error))?;

    let archives = bound.packages.iter().filter(|p| p.archive.is_some());
    let dirs = archives.map(|package| format!("vendor/{}", package.name));
    let mut archives = Archives::new(&context, out_path, dirs)?;
    fs::create_dir(out_path)?;
    let copy = |name: &str, bytes: &[u8], from: Option<&Path>| {
        let path = out_path.join(name);
        write_file(&path, bytes)?;
        match from {
            Some(from) if is_executable(&fs::metadata(from)?) => set_mode(&path, 0o555),
            _ => Ok(()),
        }
    };
    copy(COMPOSER_JSON, &project, Some(&src.join(COMPOSER_JSON)))?;
    let lock_path = src.join(COMPOSER_LOCK);
    // The hook installs `composerLock` with mode 644.
    let lock_path = vendor.deps.lock.is_none().then_some(lock_path.as_path());
    copy(COMPOSER_LOCK, &bound.lock, lock_path)?;

    let vendor_dir = out_path.join("vendor");
    let composer_dir = vendor_dir.join("composer");
    fs::create_dir_all(&composer_dir)?;
    let installed_json = installed.json(!vendor.deps.no_dev).to_json() + "\n";
    write_file(
        &composer_dir.join("installed.json"),
        installed_json.as_bytes(),
    )?;
    let order::Order { packages, recorded } = order::installed(&installed.packages)
        .ok_or_else(|| context.unsupported(&format!("{COMPOSER_LOCK} has too many links")))?;
    let installed_php = installed.php(&recorded, &root, !vendor.deps.no_dev, vendor.composer);
    write_file(
        &composer_dir.join("installed.php"),
        installed_php.as_bytes(),
    )?;
    let installed_versions = composer_file(
        &context,
        vendor.composer,
        "src/Composer/InstalledVersions.php",
        upstream,
    )?;
    write_file(
        &composer_dir.join("InstalledVersions.php"),
        &installed_versions,
    )?;

    for package in &bound.packages {
        if let Some(archive) = &package.archive {
            archives.install(&context, archive, &vendor_dir.join(&package.name), upstream)?;
        }
    }
    archives.finish(&context)?;
    let binaries = binaries(&context, &packages, &vendor_dir)?;
    // Nixpkgs had the newer version of the hook, which generates no autoloader,
    // before Composer 2.10.
    if vendor.composer >= [2, 10, 0] || matches(out_path)? {
        return Ok(());
    }

    for (name, path) in [
        ("ClassLoader.php", "src/Composer/Autoload/ClassLoader.php"),
        ("LICENSE", "LICENSE"),
    ] {
        let text = composer_file(&context, vendor.composer, path, upstream)?;
        write_file(&composer_dir.join(name), &text)?;
    }
    for (name, text) in
        installed.autoloader(&packages, &context, &root, vendor, src, &vendor_dir)?
    {
        write_file(&vendor_dir.join(name), &text)?;
    }
    if root.bin_dir {
        write_proxies(&context, &binaries, vendor.composer, &vendor_dir)?;
    }
    Ok(())
}

fn is_executable(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o100 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

/// The binaries of all packages, by their name in `vendor/bin` with their path
/// in `vendor`. Composer makes them executable. It ignores missing ones and
/// those with the name of an earlier one.
fn binaries(
    context: &Context<'_>,
    packages: &[&Entry],
    vendor_dir: &Path,
) -> Result<BTreeMap<String, String>, BuildError> {
    let mut binaries = BTreeMap::new();
    for entry in packages {
        let Some(package) = entry.path() else {
            continue;
        };
        let directory = vendor_dir.join(package);
        for bin in &entry.binaries {
            // A binary can be a link.
            let real = match directory.join(bin).canonicalize() {
                Ok(path) => path,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    continue;
                }
                Err(err) => return Err(err.into()),
            };
            let inside = real.starts_with(directory.canonicalize()?);
            let Some(path) = autoload::normalize(bin).filter(|_| inside) else {
                return Err(context.failed(format!("binary {bin:?} is outside of its package")));
            };
            let name = path.rsplit('/').next().unwrap_or_default();
            if real.is_file() && !binaries.contains_key(name) {
                set_mode(&real, 0o555)?;
                binaries.insert(name.to_owned(), format!("{package}/{path}"));
            }
        }
    }
    Ok(binaries)
}

/// Write `vendor/bin`.
fn write_proxies(
    context: &Context<'_>,
    binaries: &BTreeMap<String, String>,
    composer: [u32; 3],
    vendor_dir: &Path,
) -> Result<(), BuildError> {
    let directory = vendor_dir.join("bin");
    if !binaries.is_empty() {
        fs::create_dir_all(&directory)?;
    }
    for (name, path) in binaries {
        let mut head = Vec::new();
        fs::File::open(vendor_dir.join(path))?
            .take(proxy::HEAD)
            .read_to_end(&mut head)?;
        let text = proxy::proxy(path, &head, composer).ok_or_else(|| {
            context.unsupported(&format!("{COMPOSER_LOCK} has the binary {path:?}"))
        })?;
        let path = directory.join(name);
        write_file(&path, text.as_bytes())?;
        set_mode(&path, 0o555)?;
    }
    Ok(())
}

/// A file that Composer copies from its own sources.
fn composer_file(
    context: &Context<'_>,
    composer: [u32; 3],
    path: &str,
    upstream: &mut super::Upstream<'_>,
) -> Result<Vec<u8>, BuildError> {
    let url = format!(
        "https://raw.githubusercontent.com/composer/composer/{}/{path}",
        dotted(composer)
    );
    let body = upstream.get(&url).map_err(|source| BuildError::Fetch {
        url: url.clone(),
        source,
    })?;
    let mut text = Vec::new();
    body.take(MAX_SOURCE_FILE + 1).read_to_end(&mut text)?;
    if text.len() as u64 > MAX_SOURCE_FILE {
        return Err(context.failed(format!("{url}: exceeds 1 MiB")));
    }
    Ok(text)
}

/// What Composer writes for any number in the version of a branch.
const ANY: &str = "9999999";

/// The project itself, from its `composer.json`.
#[derive(Debug)]
struct Root {
    name: String,
    pretty_version: String,
    version: String,
    kind: String,
    links: Links,
    json: Object,
    /// Whether the binaries of packages are in `vendor/bin`. They are not in the
    /// output otherwise.
    bin_dir: bool,
}

/// Another version of a package, which only `installed.php` has.
#[derive(Debug)]
struct Alias {
    pretty_version: String,
    /// The package's links with this version filled in.
    links: Links,
}

impl Alias {
    /// Whether it is the one of a default branch without another alias.
    fn is_default(&self) -> bool {
        self.pretty_version.strip_suffix("-dev") == Some(ANY)
    }
}

/// The packages that a package replaces and provides, with their versions.
#[derive(Debug, Default)]
struct Links {
    replace: BTreeMap<String, String>,
    provide: BTreeMap<String, String>,
}

impl Links {
    fn of(package: &Object, name: &str, pretty_version: &str) -> Self {
        Self {
            replace: Self::to(package, "replace", name, pretty_version),
            provide: Self::to(package, "provide", name, pretty_version),
        }
    }

    /// The name of the package and of each that it replaces or provides.
    fn names<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        let links = self.replace.keys().chain(self.provide.keys());
        [name].into_iter().chain(links.map(String::as_str))
    }

    /// One kind of links with the package's own version filled in.
    fn to(
        package: &Object,
        key: &str,
        name: &str,
        pretty_version: &str,
    ) -> BTreeMap<String, String> {
        let mut links = links(package, key, name);
        for version in links.values_mut() {
            if version == "self.version" {
                pretty_version.clone_into(version);
            }
        }
        links
    }
}

impl Root {
    fn parse(text: &[u8], vendor: &ComposerVendor) -> Result<Self, LockError> {
        let json: Value = serde_json::from_slice(text).map_err(|err| BadLock(err.to_string()))?;
        let json = json
            .as_object()
            .ok_or_else(|| BadLock("not an object".into()))?;
        let nested = |outer: &str, inner: &str| {
            let value = json.get(outer).and_then(Value::as_object)?.get(inner)?;
            (!value.is_empty()).then_some(value)
        };
        if nested("config", "vendor-dir").is_some_and(|dir| dir.as_str() != Some("vendor")) {
            return Err(UnsupportedLock("has another vendor-dir".into()));
        }
        let bin_dir = match nested("config", "bin-dir").map(Value::as_str) {
            None => true,
            Some(dir) => {
                let dir = dir.map(|dir| dir.replace("{$vendor-dir}", "vendor"));
                // An absolute path, or a variable or home directory in it.
                let dir = dir.filter(|dir| !dir.starts_with(['/', '~', '$']) && !dir.contains('{'));
                match dir.and_then(|dir| autoload::normalize(&dir)).as_deref() {
                    Some("vendor/bin") => true,
                    Some(dir) if !dir.is_empty() && autoload::in_vendor(dir).is_none() => false,
                    _ => return Err(UnsupportedLock("has an unusual bin-dir".into())),
                }
            }
        };
        // Composer also writes a `.bat` file for each binary then.
        if nested("config", "bin-compat").is_some_and(|value| value.as_str() == Some("full")) {
            return Err(UnsupportedLock("has bin-compat full".into()));
        }
        if json.get("target-dir").is_some() {
            return Err(UnsupportedLock("has a target-dir".into()));
        }
        // The hook copies these, and Composer does if it loads plugins.
        if nested("extra", "installer-paths").is_some() {
            return Err(UnsupportedLock("has installer-paths".into()));
        }
        if !vendor.no_scripts && json.get("scripts").is_some_and(|value| !value.is_empty()) {
            return Err(UnsupportedLock(
                "has scripts without composerNoScripts".into(),
            ));
        }
        let text = |key: &str| json.get(key).and_then(Value::as_str);
        let name = text("name").unwrap_or("__root__").to_lowercase();
        let pretty_version = text("version").unwrap_or(&vendor.version).to_owned();
        Ok(Self {
            version: normalize(&pretty_version)
                .ok_or_else(|| UnsupportedLock(format!("has version {pretty_version:?}")))?,
            kind: text("type").unwrap_or("library").to_lowercase(),
            links: Links::of(json, &name, &pretty_version),
            pretty_version,
            name,
            json: json.clone(),
            bin_dir,
        })
    }
}

/// The packages of a lockfile as Composer records them.
#[derive(Debug)]
struct Installed {
    packages: Vec<Entry>,
    /// The lockfile's hash of the `composer.json` it is for.
    content_hash: Option<String>,
    /// Whether the lockfile has packages for development, even if they are left out.
    has_dev: bool,
}

#[derive(Debug)]
struct Entry {
    /// The package's entry in `installed.json`.
    json: Object,
    name: String,
    pretty_version: String,
    version: String,
    kind: String,
    reference: Option<String>,
    /// Whether it has files. A metapackage has none.
    has_files: bool,
    dev: bool,
    binaries: Vec<String>,
    links: Links,
    /// The version that a branch is also known as.
    alias: Option<Alias>,
    /// The names that it requires, in the lockfile's order.
    requires: Vec<String>,
    /// A plugin that Composer installs before all other plugins.
    modifies_downloads: bool,
}

impl Installed {
    /// `packages` are the ones of `lock` in the same order.
    fn parse(
        lock: &[u8],
        packages: &[Package],
        vendor: &ComposerVendor,
    ) -> Result<Self, LockError> {
        #[derive(Deserialize)]
        struct Lock {
            packages: Vec<php::Value>,
            #[serde(default, rename = "packages-dev")]
            packages_dev: Option<Vec<php::Value>>,
            #[serde(default)]
            aliases: Vec<php::Value>,
            #[serde(default, rename = "content-hash")]
            content_hash: Option<String>,
        }
        let lock: Lock = serde_json::from_slice(lock).map_err(|err| BadLock(err.to_string()))?;
        if !lock.aliases.is_empty() {
            return Err(UnsupportedLock("has aliases".into()));
        }
        let dev = lock.packages_dev.unwrap_or_default();
        let has_dev = !dev.is_empty();
        let dev = dev.iter().filter(|_| !vendor.deps.no_dev);
        let entries = lock.packages.iter().map(|entry| (entry, false));
        let packages = entries
            .chain(dev.map(|entry| (entry, true)))
            .zip(packages)
            .map(|((entry, dev), package)| {
                let object = entry
                    .as_object()
                    .ok_or_else(|| BadLock(format!("{} is not an object", package.name)))?;
                let entry = Entry::parse(object, package, dev, vendor.composer)?;
                // A plugin could install packages elsewhere.
                if !vendor.no_plugins && entry.kind == "composer-plugin" {
                    return Err(UnsupportedLock(format!(
                        "has the plugin {} without composerNoPlugins",
                        package.name
                    )));
                }
                Ok(entry)
            })
            .collect::<Result<_, LockError>>()?;
        Ok(Self {
            packages,
            content_hash: lock.content_hash,
            has_dev,
        })
    }

    /// The files of the autoloader, by their path in `vendor`. `installed` are
    /// the packages in Composer's order.
    fn autoloader(
        &self,
        installed: &[&Entry],
        context: &Context<'_>,
        root: &Root,
        vendor: &ComposerVendor,
        src: &Path,
        vendor_dir: &Path,
    ) -> Result<Vec<(&'static str, Vec<u8>)>, BuildError> {
        let dev = !vendor.deps.no_dev;
        let parse = || {
            let config = root.json.get("config").and_then(Value::as_object);
            let content_hash = self.content_hash.as_deref();
            let settings =
                autoload::Settings::parse(config, content_hash, vendor.composer, vendor.php)?;
            let requires = Links::to(&root.json, "require", &root.name, &root.pretty_version);
            let mut packages = vec![autoload::Package::new(
                &root.name,
                Some(String::new()),
                &root.json,
                &root.links,
                requires,
                false,
                dev,
            )?];
            for entry in installed {
                let requires =
                    Links::to(&entry.json, "require", &entry.name, &entry.pretty_version);
                packages.push(autoload::Package::new(
                    &entry.name,
                    entry.path().map(|path| format!("vendor/{path}")),
                    &entry.json,
                    &entry.links,
                    requires,
                    entry.dev,
                    false,
                )?);
            }
            Ok((packages, settings))
        };
        let (packages, settings) = parse().map_err(|error| context.lock_error(error))?;
        // The lockfile tells what is only for development if there is any of it.
        let filter = !dev && !self.has_dev;
        autoload::dump(context, &packages, filter, &settings, src, vendor_dir)
    }

    /// `vendor/composer/installed.json`.
    fn json(&self, dev: bool) -> Value {
        let mut packages: Vec<_> = self.packages.iter().map(|entry| &entry.json).collect();
        let name = |object: &Object| {
            object
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        packages.sort_by_cached_key(|object| name(object));
        let packages: Vec<Value> = packages
            .into_iter()
            .map(|object| Value::Object(object.clone()))
            .collect();
        let dev_names: BTreeSet<_> = self
            .packages
            .iter()
            .filter(|entry| entry.dev)
            .map(|entry| entry.name.as_str())
            .collect();
        let mut json = Object::default();
        json.push("packages", packages);
        json.push("dev", dev);
        json.push(
            "dev-package-names",
            dev_names.into_iter().map(Value::from).collect::<Vec<_>>(),
        );
        json.into()
    }

    /// `vendor/composer/installed.php`.
    ///
    /// The lists of what others replace and provide have the order in which
    /// Composer `recorded` the packages. It sorts them since version 2.8.4.
    fn php(
        &self,
        recorded: &[(&Links, &Entry)],
        root: &Root,
        dev: bool,
        composer: [u32; 3],
    ) -> String {
        /// Versions with their place.
        type List = BTreeMap<String, usize>;
        /// What a version of a package is recorded for.
        #[derive(Default)]
        struct Version {
            /// The lines of a package that is there.
            package: String,
            dev: Option<bool>,
            replaced: List,
            provided: List,
        }
        let line = |level: usize, key: &str, value: &str| {
            format!("{}'{key}' => {value},\n", "    ".repeat(level))
        };
        let string = |value: &str| export_string(value);
        let nullable = |value: Option<&str>| value.map_or_else(|| "null".into(), export_string);
        let flag = |value: bool| if value { "true" } else { "false" };
        let root_path = "__DIR__ . '/../../'";

        let list = |key: &str, items: &[&str]| {
            let mut php = format!("            '{key}' => array(\n");
            for (index, item) in items.iter().enumerate() {
                php += &format!("                {index} => {},\n", export_string(item));
            }
            php + "            ),\n"
        };

        let mut versions = BTreeMap::<&str, Version>::new();
        for entry in &self.packages {
            let path = if entry.has_files {
                let name = entry.json.get("name").and_then(Value::as_str);
                let name = name.unwrap_or_default();
                format!("__DIR__ . {}", export_string(&install_path(name, "/")))
            } else {
                "null".into()
            };
            let package = [
                line(3, "pretty_version", &string(&entry.pretty_version)),
                line(3, "version", &string(&entry.version)),
                line(3, "reference", &nullable(entry.reference.as_deref())),
                line(3, "type", &string(&entry.kind)),
                line(3, "install_path", &path),
                match &entry.alias {
                    Some(alias) => list("aliases", &[&alias.pretty_version]),
                    None => line(3, "aliases", "array()"),
                },
            ]
            .concat();
            versions.insert(
                &entry.name,
                Version {
                    package,
                    dev: Some(entry.dev),
                    ..Version::default()
                },
            );
        }
        versions.insert(
            &root.name,
            Version {
                package: [
                    line(3, "pretty_version", &string(&root.pretty_version)),
                    line(3, "version", &string(&root.version)),
                    line(3, "reference", "null"),
                    line(3, "type", &string(&root.kind)),
                    line(3, "install_path", root_path),
                    line(3, "aliases", "array()"),
                ]
                .concat(),
                dev: Some(false),
                ..Version::default()
            },
        );
        let links = recorded.iter().map(|(links, entry)| (*links, entry.dev));
        for (links, dev) in links.chain([(&root.links, false)]) {
            for (links, replaced) in [(&links.replace, true), (&links.provide, false)] {
                for (target, version) in links.iter().filter(|(target, _)| !is_platform(target)) {
                    let entry = versions.entry(target).or_default();
                    entry.dev = Some(entry.dev.unwrap_or(true) && dev);
                    let list = if replaced {
                        &mut entry.replaced
                    } else {
                        &mut entry.provided
                    };
                    let place = list.len();
                    list.entry(version.clone()).or_insert(place);
                }
            }
        }

        let mut php = String::from("<?php return array(\n    'root' => array(\n");
        php += &[
            line(2, "name", &string(&root.name)),
            line(2, "pretty_version", &string(&root.pretty_version)),
            line(2, "version", &string(&root.version)),
            line(2, "reference", "null"),
            line(2, "type", &string(&root.kind)),
            line(2, "install_path", root_path),
            line(2, "aliases", "array()"),
            line(2, "dev", flag(dev)),
        ]
        .concat();
        php += "    ),\n    'versions' => array(\n";
        for (name, version) in versions {
            php += &format!("        {} => array(\n", export_string(name));
            php += &version.package;
            php += &line(3, "dev_requirement", flag(version.dev.unwrap_or_default()));
            for (key, items) in [
                ("replaced", &version.replaced),
                ("provided", &version.provided),
            ] {
                if items.is_empty() {
                    continue;
                }
                let mut items: Vec<_> = items.iter().collect();
                items.sort_by_key(|(_, place)| **place);
                if composer >= [2, 8, 4] {
                    items.sort_by(|(a, _), (b, _)| natural_order(a, b));
                }
                let items: Vec<_> = items.iter().map(|(item, _)| item.as_str()).collect();
                php += &list(key, &items);
            }
            php += "        ),\n";
        }
        php += "    ),\n);\n";
        php
    }
}

/// A package's directory relative to `vendor/composer`.
fn install_path(name: &str, start: &str) -> String {
    match name.strip_prefix("composer/") {
        Some(name) => format!("{start}./{name}"),
        None => format!("{start}../{name}"),
    }
}

impl Entry {
    /// Its name and each that it replaces or provides.
    fn names(&self) -> impl Iterator<Item = &str> {
        self.links.names(&self.name)
    }

    /// Its directory in `vendor`. A metapackage has none.
    fn path(&self) -> Option<&str> {
        self.json
            .get("name")
            .and_then(Value::as_str)
            .filter(|_| self.has_files)
    }

    /// What `ArrayLoader` reads of a lockfile's entry and `ArrayDumper` writes.
    fn parse(
        entry: &Object,
        package: &Package,
        dev: bool,
        composer: [u32; 3],
    ) -> Result<Self, LockError> {
        let invalid = |what: &str| BadLock(format!("{}: {what}", package.name));
        let name = package.name.to_lowercase();
        let pretty_version = &package.version;
        let unsupported =
            |version: &str| UnsupportedLock(format!("has version {version:?} of {}", package.name));
        let version =
            normalize_package(pretty_version).ok_or_else(|| unsupported(pretty_version))?;
        // Composer prefers the normalized version of a lockfile that has one, unless
        // it is the one with which Composer 1 marked a default branch.
        let given = entry.get("version_normalized").and_then(Value::as_str);
        let version = match given.filter(|given| *given != "9999999-dev") {
            Some(given) if normalize_package(given).as_deref() == Some(given) => given.to_owned(),
            Some(given) => return Err(unsupported(given)),
            None => version,
        };
        if entry.get("target-dir").is_some() {
            return Err(UnsupportedLock(format!(
                "has a target-dir of {}",
                package.name
            )));
        }
        let mut json = Object::default();
        json.push("name", package.name.as_str());
        json.push("version", pretty_version.as_str());
        json.push("version_normalized", version.as_str());

        let mut references = [None, None];
        for (key, reference) in ["source", "dist"].into_iter().zip(&mut references) {
            let Some(value) = entry.get(key) else {
                continue;
            };
            let value = value.as_object().ok_or_else(|| invalid(key))?;
            let mut origin = Object::default();
            for field in ["type", "url", "reference", "shasum", "mirrors"] {
                match value.get(field) {
                    None if matches!(field, "type" | "url") => return Err(invalid(key)),
                    Some(value) if field != "mirrors" && value.as_str().is_none() => {
                        return Err(invalid(key));
                    }
                    Some(_) if field == "shasum" && key == "source" => {}
                    Some(Value::List(mirrors)) if mirrors.is_empty() => {}
                    Some(value) => origin.push(field, value.clone()),
                    None => {}
                }
            }
            *reference = value
                .get("reference")
                .and_then(Value::as_str)
                .filter(|reference| !reference.is_empty())
                .map(str::to_owned);
            json.push(key, origin);
        }
        let [source, dist] = references;

        for key in ["require", "conflict", "provide", "replace", "require-dev"] {
            let links = links(entry, key, &name);
            if !links.is_empty() {
                let links = links
                    .into_iter()
                    .map(|(key, value)| (key, value.as_str().into()));
                json.push(key, links.collect::<Object>());
            }
        }
        if let Some(suggest) = entry.get("suggest").and_then(Value::as_object) {
            let suggest: BTreeMap<_, _> = suggest.iter().collect();
            let suggest = suggest.into_iter().map(|(key, reason)| {
                let own = reason.as_str().map(str::trim) == Some("self.version");
                let reason = if own {
                    pretty_version.as_str().into()
                } else {
                    reason.clone()
                };
                (key.to_owned(), reason)
            });
            push(
                &mut json,
                "suggest",
                Some(suggest.collect::<Object>().into()),
            );
        }
        for (key, since) in [("time", [2, 0, 0]), ("published-time", [2, 11, 0])] {
            if let Some(time) = entry.get(key).filter(|_| composer >= since) {
                let time = time.as_str().filter(|time| is_rfc3339(time));
                let time = time.ok_or_else(|| {
                    UnsupportedLock(format!("has an unusual {key} of {}", package.name))
                })?;
                json.push(key, time);
            }
        }
        if entry.get("default-branch") == Some(&Value::Bool(true)) {
            json.push("default-branch", true);
        }
        let kind = entry.get("type").map_or(Some("library"), Value::as_str);
        let kind = kind.ok_or_else(|| invalid("type"))?.to_lowercase();
        let array = |key: &str| entry.get(key).filter(|value| value.is_array()).cloned();
        let filled = |key: &str| entry.get(key).filter(|value| !value.is_empty()).cloned();
        let text = |key: &str| filled(key).filter(|value| value.as_str().is_some());
        let binaries = entry.get("bin").map(list).unwrap_or_default();
        let binaries = binaries
            .iter()
            .map(|bin| {
                bin.as_str()
                    .map(|bin| bin.trim_start_matches('/').to_owned())
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| invalid("bin"))?;
        let bin: Vec<Value> = binaries.iter().map(|bin| bin.as_str().into()).collect();
        push(&mut json, "bin", Some(bin.into()));
        json.push("type", kind.as_str());
        push(&mut json, "extra", array("extra"));

        let has_files = package.archive.is_some();
        if has_files {
            json.push("installation-source", "dist");
        }
        for key in ["autoload", "autoload-dev"] {
            push(&mut json, key, array(key));
        }
        push(&mut json, "notification-url", filled("notification-url"));
        for key in ["include-path", "php-ext"] {
            push(&mut json, key, array(key));
        }
        if let Some(value) = entry.get("archive").and_then(Value::as_object) {
            let mut archive = Object::default();
            for key in ["name", "exclude"] {
                let value = value.get(key).filter(|value| !value.is_empty());
                push(&mut archive, key, value.cloned());
            }
            push(&mut json, "archive", Some(archive.into()));
        }
        if let Some(scripts) = entry.get("scripts").and_then(Value::as_object) {
            let scripts = scripts
                .iter()
                .map(|(event, listeners)| (event.to_owned(), list(listeners).into()));
            push(
                &mut json,
                "scripts",
                Some(scripts.collect::<Object>().into()),
            );
        }
        let license = filled("license").map(|license| {
            if license.is_array() {
                license
            } else {
                vec![license].into()
            }
        });
        push(&mut json, "license", license);
        push(&mut json, "authors", array("authors"));
        push(&mut json, "description", text("description"));
        push(&mut json, "homepage", text("homepage"));
        if let Some(Value::List(mut keywords)) = filled("keywords") {
            keywords.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
            json.push("keywords", keywords);
        }
        push(&mut json, "support", array("support"));
        push(&mut json, "funding", array("funding"));
        if let Some(abandoned) = filled("abandoned") {
            let replacement = abandoned.as_str().map(Value::from);
            json.push("abandoned", replacement.unwrap_or(Value::Bool(true)));
        }
        push(&mut json, "transport-options", array("transport-options"));
        json.push(
            "install-path",
            if has_files {
                install_path(&package.name, "").as_str().into()
            } else {
                Value::Null
            },
        );

        // Composer prefers the reference of what it installed.
        let reference = if has_files {
            dist.or(source)
        } else {
            source.or(dist)
        };
        let requires = entry.get("require").and_then(Value::as_object);
        let requires = requires
            .into_iter()
            .flat_map(Object::iter)
            .map(|(target, _)| target.to_lowercase())
            .filter(|target| *target != name)
            .collect();
        let modifies_downloads = kind == "composer-plugin"
            && entry
                .get("extra")
                .and_then(Value::as_object)
                .and_then(|extra| extra.get("plugin-modifies-downloads"))
                == Some(&Value::Bool(true));
        let alias = branch_alias(entry, pretty_version).map(|pretty_version| Alias {
            links: Links::of(entry, &name, &pretty_version),
            pretty_version,
        });
        Ok(Self {
            alias,
            links: Links::of(entry, &name, pretty_version),
            requires,
            modifies_downloads,
            json,
            name,
            pretty_version: pretty_version.clone(),
            version,
            kind,
            reference,
            has_files,
            dev,
            binaries,
        })
    }
}

/// Add a value unless it is null or an empty array, as `ArrayDumper` does.
fn push(json: &mut Object, key: &str, value: Option<Value>) {
    if let Some(value) = value
        && !(value.is_array() && value.is_empty())
    {
        json.push(key, value);
    }
}

/// PHP's `(array)` of a value.
fn list(value: &Value) -> Vec<Value> {
    match value {
        Value::List(items) => items.clone(),
        value => vec![value.clone()],
    }
}

/// The links of a package to others, by their name in lower case.
fn links(package: &Object, key: &str, name: &str) -> BTreeMap<String, String> {
    let links = package.get(key).and_then(Value::as_object);
    links
        .into_iter()
        .flat_map(Object::iter)
        .filter_map(|(target, version)| Some((target.to_lowercase(), version.as_str()?.to_owned())))
        .filter(|(target, _)| target != name)
        .collect()
}

/// Whether Composer takes a name for PHP itself, an extension or a library.
fn is_platform(name: &str) -> bool {
    matches!(
        name,
        "php"
            | "php-64bit"
            | "php-ipv6"
            | "php-zts"
            | "php-debug"
            | "hhvm"
            | "composer"
            | "composer-plugin-api"
            | "composer-runtime-api"
    ) || (!name.contains('/') && (name.starts_with("ext-") || name.starts_with("lib-")))
}

/// `YYYY-MM-DDTHH:MM:SS+HH:MM`, which Composer writes.
fn is_rfc3339(time: &str) -> bool {
    let shape: String = time
        .chars()
        .map(|c| if c.is_ascii_digit() { '0' } else { c })
        .collect();
    matches!(
        shape.as_str(),
        "0000-00-00T00:00:00+00:00" | "0000-00-00T00:00:00-00:00"
    )
}

/// Whether Composer takes this for a date: a year, one to six numbers of two
/// digits, and up to two more of one to three, each with or without a dot before.
fn is_date(numbers: &str) -> bool {
    fn rest(text: &str, pairs: usize, more: usize) -> bool {
        let part = text.strip_prefix('.').unwrap_or(text);
        let digits = part.bytes().take_while(u8::is_ascii_digit).count();
        text.is_empty() && pairs > 0
            || pairs < 6 && more == 0 && digits >= 2 && rest(&part[2..], pairs + 1, 0)
            || pairs > 0
                && more < 2
                && (1..=digits.min(3)).any(|len| rest(&part[len..], pairs, more + 1))
    }
    let year = numbers.bytes().take_while(u8::is_ascii_digit).count();
    year >= 4 && rest(&numbers[4..], 0, 0)
}

/// The version without its build metadata. Nothing if that is empty.
fn without_build(version: &str) -> Option<&str> {
    let Some((version, build)) = version.split_once('+') else {
        return Some(version);
    };
    let is_space = |c: char| c.is_ascii_whitespace() || c == '\x0b';
    let is_valid = !build.is_empty() && !version.ends_with(is_space) && !build.contains(is_space);
    is_valid.then_some(version)
}

/// `VersionParser::normalize` for a release or prerelease. Nothing for the
/// version of a branch.
fn normalize(version: &str) -> Option<String> {
    let version = without_build(version.trim())?.to_ascii_lowercase();
    let version = version.strip_prefix('v').unwrap_or(&version);
    let end = version
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(version.len());
    let (numbers, suffix) = version.split_at(end);
    // A separator before the suffix.
    let (numbers, dotted) = match numbers.strip_suffix('.') {
        Some(numbers) => (numbers, true),
        None => (numbers, false),
    };
    let mut parts: Vec<_> = numbers.split('.').collect();
    if parts.iter().any(|part| part.is_empty()) || (dotted && suffix.is_empty()) {
        return None;
    }
    let mut normalized = if parts[0].len() <= 5 && parts.len() <= 4 {
        parts.resize(4, "0");
        parts.join(".")
    } else if parts[0].len() >= 6 && is_date(numbers) {
        numbers.to_owned()
    } else {
        return None;
    };
    let suffix = match suffix.strip_prefix(['_', '-']) {
        Some(_) if dotted => return None,
        Some("") => return None,
        Some(rest) => rest,
        None => suffix,
    };
    if suffix.is_empty() {
        return Some(normalized);
    }
    let end = suffix
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(suffix.len());
    let (stability, number) = suffix.split_at(end);
    let stability = match stability {
        "stable" => "",
        "alpha" | "a" => "-alpha",
        "beta" | "b" => "-beta",
        "rc" => "-RC",
        "patch" | "pl" | "p" => "-patch",
        _ => return None,
    };
    // Digits, with at most one separator before each run of them.
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let digits = |number: &str| number.split(['.', '-']).all(digits);
    let number = match number.strip_prefix(['.', '-']) {
        Some(number) if digits(number) => number,
        None if number.is_empty() || digits(number) => number,
        _ => return None,
    };
    if !stability.is_empty() {
        normalized += stability;
        normalized += number;
    }
    Some(normalized)
}

/// `VersionParser::normalize` for a package, whose version can also be a branch.
fn normalize_package(version: &str) -> Option<String> {
    let version = version.trim();
    let prefix = version.get(..4).unwrap_or_default();
    if prefix.eq_ignore_ascii_case("dev-") {
        return Some(format!("dev-{}", &version[4..]));
    }
    let version = without_build(version)?.to_ascii_lowercase();
    let Some(branch) = version.strip_suffix("dev") else {
        return normalize(&version);
    };
    let branch = branch.strip_suffix(['.', '-']).unwrap_or(branch);
    let version = match normalize(branch) {
        // Composer ignores what follows `stable`.
        Some(_) if branch.contains("stable") => return None,
        Some(version) => version,
        None => numeric_branch(branch)?.join("."),
    };
    Some(version + "-dev")
}

/// The parts of the version for a branch like `1.2.x`, as `VersionParser::normalizeBranch`
/// finds them. Nothing for a branch with a name.
fn numeric_branch(branch: &str) -> Option<[&str; 4]> {
    let branch = branch.trim();
    let mut version = [ANY; 4];
    let mut parts = branch.strip_prefix(['v', 'V']).unwrap_or(branch).split('.');
    for (index, part) in parts.by_ref().take(4).enumerate() {
        match part {
            "x" | "X" | "*" if index > 0 => {}
            _ if is_number(part) => version[index] = part,
            _ => return None,
        }
    }
    parts.next().is_none().then_some(version)
}

fn is_number(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())
}

/// The version that a package's branch is also known as, from
/// `ArrayLoader::getBranchAlias`, in the form for users.
fn branch_alias(package: &Object, version: &str) -> Option<String> {
    /// The numbers of a branch like `1.2.x-dev`, with a dot after each, from
    /// `VersionParser::parseNumericAliasPrefix`. Other forms, like `1.x.x-dev`,
    /// `1.*-dev` or `v1.x-dev`, have none.
    fn numbers(branch: &str) -> Option<String> {
        let branch = branch.to_ascii_lowercase();
        let branch = branch.strip_suffix("-dev")?;
        let branch = branch.strip_suffix(".x").unwrap_or(branch);
        branch
            .split('.')
            .all(is_number)
            .then(|| format!("{branch}."))
    }
    if !version.starts_with("dev-") && !version.ends_with("-dev") {
        return None;
    }
    let default = || format!("{ANY}-dev");
    let aliases = package
        .get("extra")
        .and_then(Value::as_object)
        .and_then(|extra| extra.get("branch-alias"))
        .and_then(Value::as_object);
    for (branch, alias) in aliases.into_iter().flat_map(Object::iter) {
        let Some(alias) = alias
            .as_str()
            .filter(|_| version.eq_ignore_ascii_case(branch))
        else {
            continue;
        };
        let pretty = if alias == default() {
            default()
        } else {
            let Some(parts) = alias.strip_suffix("-dev").and_then(numeric_branch) else {
                continue;
            };
            // Composer looks for these digits, not for whole parts.
            let any = format!(".{ANY}");
            let mut version = parts.join(".");
            while version.contains(&any.repeat(2)) {
                version = version.replace(&any.repeat(2), &any);
            }
            version.replace(&any, ".x") + "-dev"
        };
        // A branch with numbers can only be a version of its own.
        if let (Some(branch), Some(alias)) = (numbers(branch), numbers(alias))
            && !alias.starts_with(&branch)
        {
            continue;
        }
        return Some(pretty);
    }
    let is_default = package.get("default-branch") == Some(&Value::Bool(true));
    let branch = version.strip_prefix('v').unwrap_or(version);
    (is_default && numbers(branch).is_none()).then(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    impl ComposerVendor {
        pub(super) fn for_tests() -> Self {
            let input = Input::Source("src".into());
            let name = String::new();
            Self {
                deps: ComposerDeps {
                    src: SourceInput { input, name },
                    lock: None,
                    no_dev: true,
                },
                composer: [2, 8, 11],
                php: Some([8, 3]),
                version: "1.0.0".into(),
                no_plugins: true,
                no_scripts: true,
            }
        }
    }

    #[test]
    fn keeps_the_publication_time_since_composer_2_11() {
        let time = "2026-01-02T03:04:05+00:00";
        let package = serde_json::json!({
            "name": "a/b", "version": "1.0", "type": "metapackage", "published-time": time,
        });
        let lock = serde_json::json!({ "packages": [package] }).to_string();
        let packages = super::super::composer_deps::packages(lock.as_bytes(), true, &().into());
        let packages = packages.expect("packages of the lock");
        for (composer, kept) in [([2, 10, 3], false), ([2, 11, 0], true)] {
            let mut vendor = ComposerVendor::for_tests();
            vendor.composer = composer;
            let installed = Installed::parse(lock.as_bytes(), &packages, &vendor).expect("a lock");
            assert_eq!(installed.json(false).to_json().contains(time), kept);
        }
    }

    /// The lists that Composer 2.7.9 and 2.8.12 write for these packages.
    #[test]
    fn orders_the_versions_that_packages_provide() {
        let metapackage = |name: &str, version: &str| {
            serde_json::json!({
                "name": name,
                "version": version,
                "type": "metapackage",
                "provide": { "y/y": "self.version" },
            })
        };
        let provided = |composer: [u32; 3], packages: &[serde_json::Value]| {
            let lock = serde_json::json!({ "packages": packages }).to_string();
            let packages = super::super::composer_deps::packages(lock.as_bytes(), true, &().into());
            let packages = packages.expect("packages of the lock");
            let mut vendor = ComposerVendor::for_tests();
            vendor.composer = composer;
            let installed = Installed::parse(lock.as_bytes(), &packages, &vendor).expect("a lock");
            let root = Root::parse(b"{}", &vendor).expect("a project");
            let order = order::installed(&installed.packages).expect("few links");
            let php = installed.php(&order.recorded, &root, false, composer);
            let (_, list) = php.split_once("'provided' => array(").expect("a list");
            let (list, _) = list.split_once(')').expect("its end");
            let items = list.lines().filter_map(|line| line.split('\'').nth(1));
            items.map(str::to_owned).collect::<Vec<_>>()
        };
        let installed = [
            "1.010", "1.9", "1.09", "1.10", "1.01", "1.1", "0.9.0", "0.10.0", "1.2.03", "1.2.3",
            "01.2", "1.9",
        ];
        let packages: Vec<_> = (10..)
            .zip(&installed)
            .map(|(n, version)| metapackage(&format!("z/p{n}"), version))
            .collect();
        for composer in [[2, 7, 9], [2, 8, 3]] {
            assert_eq!(provided(composer, &packages), installed[..11]);
        }
        let sorted = [
            "0.9.0", "0.10.0", "1.01", "1.010", "1.09", "1.1", "01.2", "1.2.03", "1.2.3", "1.9",
            "1.10",
        ];
        for composer in [[2, 8, 4], [2, 8, 12]] {
            assert_eq!(provided(composer, &packages), sorted);
        }

        // The alias of a default branch also provides the branch itself, so that
        // comes before a metapackage, which needs no unpacking.
        let default_branch = |more: serde_json::Value| {
            let mut package = serde_json::json!({
                "name": "a/a",
                "version": "dev-main",
                "type": "library",
                "default-branch": true,
                "dist": {
                    "type": "zip", "url": "https://example.invalid/a.zip", "shasum": "",
                },
                "provide": { "y/y": "self.version" },
            });
            package["extra"] = more;
            [package, metapackage("b/b", "2.0")]
        };
        let packages = default_branch(serde_json::json!({}));
        let installed = ["9999999-dev", "dev-main", "2.0"];
        assert_eq!(provided([2, 7, 9], &packages), installed);
        assert_eq!(provided([2, 8, 3], &packages), installed);
        let sorted = ["2.0", "9999999-dev", "dev-main"];
        assert_eq!(provided([2, 8, 4], &packages), sorted);
        assert_eq!(provided([2, 9, 2], &packages), sorted);
        let packages = default_branch(serde_json::json!({
            "branch-alias": { "dev-main": "2.1.x-dev" },
        }));
        let installed = ["2.1.x-dev", "2.0", "dev-main"];
        assert_eq!(provided([2, 7, 9], &packages), installed);
    }

    /// As Composer 2.7.9 to 2.11.4 do. Without development packages they leave
    /// the rules of a package that nothing requires out, but not its include
    /// paths. Files with other extensions have no classes, listed or not.
    #[test]
    fn maps_the_files_and_include_paths_that_composer_does() {
        let package = |name: &str, autoload: serde_json::Value| {
            serde_json::json!({
                "name": name,
                "version": "1.0",
                "type": "library",
                "dist": {
                    "type": "zip", "url": "https://example.invalid/a.zip", "shasum": "",
                },
                "autoload": autoload,
                "include-path": ["lib/"],
            })
        };
        let files = [
            "one.php",
            "two.inc",
            "three.hh",
            "four.txt",
            "five",
            "six.phtml",
            "seven.PHP",
            ".eight.php",
            ".php",
            "d/nine.txt",
            "d/ten.php",
        ];
        let listed = [&files[..9], &["d"]].concat();
        let lock = serde_json::json!({
            "content-hash": "0a",
            "packages": [
                package("a/map", serde_json::json!({ "classmap": listed })),
                package("a/unused", serde_json::json!({ "classmap": ["src"] })),
            ],
        });
        let lock = lock.to_string();
        let vendor = ComposerVendor::for_tests();
        let project = br#"{ "require": { "a/map": "*" } }"#;
        let root = Root::parse(project, &vendor).expect("a project");
        let packages = super::super::composer_deps::packages(lock.as_bytes(), true, &().into());
        let packages = packages.expect("packages of the lock");
        let installed = Installed::parse(lock.as_bytes(), &packages, &vendor).expect("a lock");
        let order = order::installed(&installed.packages).expect("few links");
        let packages = order.packages;

        let dir = tempfile::tempdir().expect("a directory");
        let (src, vendor_dir) = (dir.path().join("src"), dir.path().join("vendor"));
        fs::create_dir(&src).expect("src");
        let paths = files.iter().map(|file| format!("a/map/{file}"));
        for (n, path) in paths.chain(["a/unused/src/c.php".into()]).enumerate() {
            let path = vendor_dir.join(path);
            fs::create_dir_all(path.parent().expect("a parent")).expect("a directory");
            fs::write(path, format!("<?php class C{n:02} {{}}")).expect("a file");
        }
        let context = Context {
            drv: "a.drv",
            hook: HOOK,
        };
        let output = installed
            .autoloader(&packages, &context, &root, &vendor, &src, &vendor_dir)
            .expect("an autoloader");
        let paths = |name: &str| {
            let (_, text) = output.iter().find(|(path, _)| *path == name).expect(name);
            let text = String::from_utf8_lossy(text).into_owned();
            let paths = text.lines().filter_map(|line| {
                let (_, path) = line.split_once("$vendorDir . '/a/")?;
                Some(path.trim_end_matches("',").to_owned())
            });
            paths.collect::<Vec<_>>()
        };
        assert_eq!(
            paths("composer/autoload_classmap.php"),
            [
                "map/one.php",
                "map/two.inc",
                "map/three.hh",
                "map/.eight.php",
                "map/.php",
                "map/d/ten.php",
            ]
        );
        assert_eq!(
            paths("composer/include_paths.php"),
            ["map/lib", "unused/lib"]
        );
    }

    #[test]
    fn normalizes_versions() {
        for (version, normalized) in [
            ("1", "1.0.0.0"),
            ("v2.10.3", "2.10.3.0"),
            ("1.2.3.4+build.5", "1.2.3.4"),
            ("1.0.0-RC1", "1.0.0.0-RC1"),
            ("1.0.0.beta.2", "1.0.0.0-beta2"),
            ("1.0a", "1.0.0.0-alpha"),
            ("2.0.0-pl3", "2.0.0.0-patch3"),
            ("1.0-stable", "1.0.0.0"),
            ("20240102", "20240102"),
            ("20240102.1", "20240102.1"),
            ("123456789012345", "123456789012345"),
        ] {
            assert_eq!(normalize(version).as_deref(), Some(normalized), "{version}");
        }
        for version in [
            "",
            "dev-main",
            "1.x-dev",
            "1.0.0-dev",
            "1..0",
            "1.0-",
            "1.0-x",
            "1.0-beta-",
            "1.0-beta.",
            "1.0-beta--1",
            "1234567.1.2",
            "20240102.1.2.3",
            "1.0-beta1-",
            "1.0-beta1.-2",
        ] {
            assert_eq!(normalize(version), None, "{version}");
        }
    }

    #[test]
    fn normalizes_branches() {
        for (version, normalized) in [
            ("1.2.3", "1.2.3.0"),
            ("dev-main", "dev-main"),
            ("DEV-Feature/a+b", "dev-Feature/a+b"),
            ("5.2.x-dev", "5.2.9999999.9999999-dev"),
            ("v3.X-dev", "3.9999999.9999999.9999999-dev"),
            ("2.*-dev", "2.9999999.9999999.9999999-dev"),
            ("1.0.0-dev", "1.0.0.0-dev"),
            ("5-dev", "5.0.0.0-dev"),
            ("1.0.0-beta2-dev", "1.0.0.0-beta2-dev"),
            ("1.0+build-dev", "1.0.0.0"),
            ("1.0+b-dev+c", "1.0.0.0"),
            ("dev-main+build", "dev-main+build"),
            ("1.x-dev+build", "1.9999999.9999999.9999999-dev"),
            ("v2.X-DEV+B.1", "2.9999999.9999999.9999999-dev"),
            ("1.x-dev+a+b-dev", "1.9999999.9999999.9999999-dev"),
            ("1.0-dev+build", "1.0.0.0-dev"),
            ("1.0-beta2-dev+b", "1.0.0.0-beta2-dev"),
        ] {
            let found = normalize_package(version);
            assert_eq!(found.as_deref(), Some(normalized), "{version}");
        }
        for version in [
            "",
            "dev",
            "main-dev",
            "x.1-dev",
            "1.2.3.4.x-dev",
            "1.0-stable-dev",
            "1.0+",
            "1.0-dev+",
            "1.x-dev+",
            "1.x-dev+a b",
            "1.x-dev +b",
            "1.x+build",
            "1.x+build-dev",
            "main-dev+b",
            "1.0-dev-+b",
            "dev+b",
            "+b",
        ] {
            assert_eq!(normalize_package(version), None, "{version}");
        }
    }

    #[test]
    fn finds_the_alias_of_a_branch() {
        let alias = |version: &str, more: serde_json::Value| {
            let package: Value = serde_json::from_value(more).expect("a package");
            branch_alias(package.as_object().expect("an object"), version)
        };
        let extra = |branch: &str, alias: &str| {
            let aliases = Map::from_iter([(branch.to_owned(), alias.into())]);
            serde_json::json!({"extra": {"branch-alias": aliases}, "default-branch": true})
        };
        for (version, branch, target, expected) in [
            ("dev-main", "dev-main", "2.1.x-dev", Some("2.1.x-dev")),
            ("dev-main", "dev-MAIN", "2.1-dev", Some("2.1.x-dev")),
            ("dev-main", "dev-main", "3.x-dev", Some("3.x-dev")),
            ("dev-main", "dev-main", "9999999-dev", Some("9999999-dev")),
            // Not an alias of this branch, or no version of a branch.
            ("dev-main", "dev-other", "2.1.x-dev", Some("9999999-dev")),
            ("dev-main", "dev-main", "2.1.x", Some("9999999-dev")),
            ("dev-main", "dev-main", "next-dev", Some("9999999-dev")),
            ("2.x-dev", "2.x-dev", "2.3.x-dev", Some("2.3.x-dev")),
            ("2.x-dev", "2.x-dev", "3.0.x-dev", None),
            ("2.x-dev", "2.x-dev", "20.x-dev", None),
            ("1.0.0", "1.0.0", "1.0.x-dev", None),
            ("v2.x-dev", "v2.x-dev", "3.x-dev", Some("3.x-dev")),
            ("V2.x-dev", "V2.x-dev", "3.x-dev", Some("3.x-dev")),
            ("2.x.x-dev", "2.x.x-dev", "3.0.x-dev", Some("3.0.x-dev")),
            ("2.*-dev", "2.*-dev", "3.0.x-dev", Some("3.0.x-dev")),
            ("2.x-dev", "2.x-dev", "3.X-dev", None),
            ("2.X-dev", "2.X-dev", "3.x-dev", None),
            ("2.X-dev", "2.X-dev", "2.1.X-dev", Some("2.1.x-dev")),
            ("2.x-dev", "2.x-dev", "v3.x-dev", Some("3.x-dev")),
            ("2.x-dev", "2.x-dev", "3.*-dev", Some("3.x-dev")),
            ("2.x-dev", "2.x-dev", "9999999-dev", None),
            ("v2.x-dev", "v2.x-dev", "9999999-dev", Some("9999999-dev")),
            ("2-dev", "2-dev", "2.1.x-dev", Some("2.1.x-dev")),
            ("2.1-dev", "2.1-dev", "2.x-dev", None),
            ("2.1-dev", "2.1-dev", "2.10.x-dev", None),
            ("2.x-dev", "2.x-dev", "2.x.1-dev", Some("2.x.1.x-dev")),
            ("2.x-dev", "2.x-dev", "2.x.3.x-dev", Some("2.x.3.x-dev")),
            ("dev-main", "dev-main", "2.99999990-dev", Some("2.x0.x-dev")),
            ("dev-main", "dev-main", "2.0.9999999-dev", Some("2.0.x-dev")),
            (
                "1.0.0-beta-dev",
                "1.0.0-beta-dev",
                "1.1.x-dev",
                Some("1.1.x-dev"),
            ),
            ("1.0dev", "1.0dev", "1.1.x-dev", None),
            ("1.0.dev", "1.0.dev", "1.1.x-dev", None),
            ("dev-3.x", "dev-3.x", "4.x-dev", Some("4.x-dev")),
            ("2.x-DEV", "2.x-DEV", "3.x-dev", None),
            ("dev-main", "dev-main", "3.x-DEV", Some("9999999-dev")),
        ] {
            let found = alias(version, extra(branch, target));
            assert_eq!(found.as_deref(), expected, "{version} {branch} {target}");
        }
        assert_eq!(alias("dev-main", serde_json::json!({})), None);
        // The default branch, unless it has numbers.
        for (version, expected) in [
            ("dev-main", true),
            ("dev-1.x", true),
            ("dev-v1", true),
            ("V1.0-dev", true),
            ("V2.x-dev", true),
            ("1.x.x-dev", true),
            ("1.*-dev", true),
            ("1.0.0-beta-dev", true),
            ("v2.x-dev", false),
            ("1.x-dev", false),
            ("1.X-dev", false),
            ("v1.X-dev", false),
            ("1.0-dev", false),
            ("v1.0-dev", false),
            ("1.2.3.4-dev", false),
            ("1.0dev", false),
        ] {
            let found = alias(version, serde_json::json!({"default-branch": true}));
            assert_eq!(found.is_some(), expected, "{version}");
            assert!(found.is_none_or(|found| found == "9999999-dev"));
        }
    }

    #[test]
    fn reads_the_version_of_composer() {
        let path = |name: &str| format!("{STORE}{}-{name}", "1".repeat(32));
        let hook = path("composer-vendor-hook.sh");
        let version = |names: &[&str]| {
            let paths: Vec<_> = names.iter().map(|name| path(name)).collect();
            composer_version(&format!("{hook} {}", paths.join(" ")))
        };
        assert_eq!(version(&["composer-2.8.11"]), Some([2, 8, 11]));
        for names in [
            &["php-8.3.1"][..],
            &["composer-2.8.11", "composer-2.8.12"],
            &["composer-1.10.27"],
            &["composer-2.8.11-dev"],
            &["composer-2.8"],
            &["composer-2.08.1"],
        ] {
            assert_eq!(version(names), None, "{names:?}");
        }
        let php = |names: &[&str]| {
            let paths: Vec<_> = names.iter().map(|name| path(name)).collect();
            php_version(&paths.join(" "))
        };
        let composer = "composer-2.8.11";
        assert_eq!(php(&["php-8.3.1", composer]), Some([8, 3]));
        assert_eq!(php(&["php-with-extensions-7.4.33"]), Some([7, 4]));
        assert_eq!(php(&["php-8.3.1", "php-8.4.1"]), None);
        assert_eq!(php(&[composer]), None);
    }
}
