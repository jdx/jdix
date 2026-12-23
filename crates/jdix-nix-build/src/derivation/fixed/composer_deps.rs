//! Native realization of the fixed-output derivation with the dependencies of
//! nixpkgs' `php.buildComposerProject` (`*-composer-repository*.drv`), without
//! running a builder or giving any sandbox network access.
//!
//! Composer's plugin `composer-local-repo-plugin` unpacks the `dist` archive of
//! each package in `composer.lock` to `<name>/<version>`, the way Composer
//! installs it. The lockfile itself is beside them.
//!
//! `composer.lock` names a commit for each archive from GitHub but no hash,
//! because GitHub does not promise to keep an archive's bytes. A SHA-1 in the
//! lockfile is checked here, and the caller checks the NAR hash of the output
//! against the derivation's pinned `outputHash`.

use super::npm_deps::{Attributes, Integrity, normal_url, read_file, read_lock, write_file};
use super::tar::invalid;
use super::{
    Json, Kind, Method, Recipe, STDENV_HOOKS, STORE, SourceInput, check_name, source_directory,
    source_input, stdenv_script,
};
use crate::derivation::store::Pool;
use crate::{BuildError, Input};
use BuildError::{Invalid, Unsupported};
use jdix_core::redact;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub(super) const COMPOSER_LOCK: &str = "composer.lock";
pub(super) const COMPOSER_JSON: &str = "composer.json";
/// Variables of Composer that do not change the output, as most others do, such
/// as `COMPOSER`, which names another `composer.json`.
const VARIABLES: &[&str] = &[
    "COMPOSER_ALLOW_SUPERUSER",
    "COMPOSER_CACHE_DIR",
    "COMPOSER_DISABLE_NETWORK",
    "COMPOSER_HTACCESS_PROTECT",
    "COMPOSER_MEMORY_LIMIT",
    "COMPOSER_MIRROR_PATH_REPOS",
    "COMPOSER_PROCESS_TIMEOUT",
    "COMPOSER_ROOT_VERSION",
];
const HOOK: &str = "composerRepositoryHook";

const MAX_PACKAGES: usize = 10_000;
/// One downloaded archive.
const MAX_ARCHIVE: u64 = 256 << 20;
/// All downloaded and all unpacked archives, which are streamed through the disk.
const MAX_DOWNLOADS: u64 = 4 << 30;
const MAX_UNPACKED: u64 = 16 << 30;
/// Their files and directories, as many as one store object may have that is
/// imported. A Drupal project with 152 packages has 32,470.
const MAX_ENTRIES: usize = 400_000;

/// What `composerRepositoryHook` reads.
#[derive(Debug)]
pub(super) struct ComposerDeps {
    /// A directory with a `composer.lock` in its root, unless `lock` replaces it.
    pub(super) src: SourceInput,
    /// `composerLock`.
    pub(super) lock: Option<SourceInput>,
    /// `composerNoDev`: leave out `packages-dev`.
    pub(super) no_dev: bool,
}

impl ComposerDeps {
    pub(super) fn sources(&self) -> Vec<&SourceInput> {
        std::iter::once(&self.src).chain(&self.lock).collect()
    }
}

/// Recognize nixpkgs' `mkComposerRepository`, with or without structured
/// attributes: a stdenv derivation with `composerRepositoryHook` among its
/// `nativeBuildInputs`. Its phases only run hooks. Anything that could alter
/// the lockfile or `$out` then fails closed.
pub(super) fn recipe(
    json: &Json,
    structured: Option<&Map<String, Value>>,
    method: Method,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Option<Result<Recipe, String>> {
    stdenv_script(json, "-default-builder.sh", inputs)?;
    let attrs = Attributes {
        env: &json.env,
        structured,
    };
    has_hook(&attrs, "-composer-repository-hook.sh").then(|| {
        let deps = parse(&attrs, HOOK, method, inputs, input_outputs)?;
        Ok(Recipe {
            urls: Vec::new(),
            mirrors: None,
            kind: Kind::ComposerDeps(deps),
            fallback: false,
        })
    })
}

/// Whether a store path in `nativeBuildInputs` ends in `suffix`.
pub(super) fn has_hook(attrs: &Attributes<'_>, suffix: &str) -> bool {
    attrs.get("nativeBuildInputs").is_ok_and(|tools| {
        tools
            .split_ascii_whitespace()
            .filter_map(|path| path.strip_prefix(STORE))
            .any(|name| name.ends_with(suffix) && check_name(name).is_ok())
    })
}

/// The settings of a derivation whose phases only run the hooks of `hook`.
pub(super) fn parse(
    attrs: &Attributes<'_>,
    hook: &str,
    method: Method,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Result<ComposerDeps, String> {
    if method != Method::Nar {
        return Err(format!("{hook} requires a recursive output"));
    }
    for (key, name) in [
        ("configurePhase", "Configure"),
        ("buildPhase", "Build"),
        ("installPhase", "Install"),
    ] {
        if attrs.get(key)?.trim() != format!("runHook pre{name}\n\nrunHook post{name}") {
            return Err(format!("unsupported {hook} {key}"));
        }
    }
    // nixpkgs leaves the rest of the fixup on, which only changes ELF files and the
    // files of a vendor with a name like `lib` or `share`. The output hash refuses
    // those. `composerNoPlugins` and `composerNoScripts` are not checked, because the
    // hook only uses them to write a lockfile where there is none, and then fails.
    // The shebangs would depend on the PHP among the build inputs.
    if !attrs.flag("dontPatchShebangs")? {
        return Err(format!("{hook} requires dontPatchShebangs"));
    }
    for key in [
        "dontUnpack",
        "dontConfigure",
        "dontBuild",
        "dontInstall",
        "doInstallCheck",
        "doDist",
    ] {
        if attrs.flag(key)? {
            return Err(format!("{hook} {key} is unsupported"));
        }
    }
    if attrs.flag("doCheck")? {
        let phase = attrs.get("checkPhase")?;
        if phase.trim() != "runHook preCheck\n\nrunHook postCheck" {
            return Err(format!("unsupported {hook} checkPhase"));
        }
    }
    let hooks = STDENV_HOOKS
        .iter()
        .filter(|key| !matches!(**key, "configurePhase" | "installPhase"));
    for key in hooks.chain(&["preCheck", "postCheck"]) {
        if !attrs.get(key)?.is_empty() {
            return Err(format!("{hook} {key} is unsupported"));
        }
    }
    let variable = |key: &&str| key.starts_with("COMPOSER") && !VARIABLES.contains(key);
    if let Some(key) = attrs.exported_keys().find(variable) {
        return Err(format!("{hook} {key} is unsupported"));
    }
    let offline = attrs.exported("COMPOSER_DISABLE_NETWORK")?;
    if !matches!(offline.as_str(), "" | "0") {
        return Err(format!("{hook} COMPOSER_DISABLE_NETWORK is unsupported"));
    }
    let input = |key: &str| {
        let path = attrs.get(key)?;
        if path.is_empty() {
            return Ok(None);
        }
        let path = match key {
            "src" => source_directory(&path),
            _ => &path,
        };
        source_input(path, inputs, input_outputs)
            .map(Some)
            .ok_or_else(|| format!("{hook} requires {key} among the inputs"))
    };
    Ok(ComposerDeps {
        src: input("src")?.ok_or_else(|| format!("{hook} requires src"))?,
        lock: input("composerLock")?,
        // The hook tests for an empty value.
        no_dev: !attrs.get("composerNoDev")?.is_empty(),
    })
}

#[derive(Deserialize)]
struct Lock {
    packages: Vec<Entry>,
    #[serde(default, rename = "packages-dev")]
    packages_dev: Option<Vec<Entry>>,
}

#[derive(Deserialize)]
struct Entry {
    name: String,
    version: String,
    #[serde(default)]
    version_normalized: Option<Value>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    source: Option<Value>,
    #[serde(default)]
    dist: Option<Dist>,
}

#[derive(Deserialize)]
struct Dist {
    #[serde(rename = "type")]
    kind: String,
    url: String,
    #[serde(default)]
    shasum: Option<String>,
}

/// Why a lockfile's packages cannot be fetched.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum LockError {
    Unsupported(String),
    Invalid(String),
}
use LockError::{Invalid as BadLock, Unsupported as UnsupportedLock};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Package {
    /// `<vendor>/<name>`.
    pub(super) name: String,
    /// Part of a path, and may contain slashes.
    pub(super) version: String,
    /// Nothing for a metapackage, which has no files.
    pub(super) archive: Option<Archive>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Archive {
    url: String,
    integrity: Option<Integrity>,
}

/// Whether Composer gives a package of this version the stability `dev`: that
/// is a branch, also one with a name that `VersionParser::normalize` knows, or a
/// version whose part before the build metadata ends in `dev`, with or without a
/// separator (`1.0dev`).
fn is_dev(version: &str) -> bool {
    let version = version.to_ascii_lowercase();
    let release = version.split('+').next().unwrap_or_default();
    release.starts_with("dev-")
        || release.ends_with("dev")
        || matches!(version.as_str(), "master" | "trunk" | "default")
}

/// `config.preferred-install` of a `composer.json`: whether to install packages
/// from their archives or from their Git repositories.
fn preferred_install(project: &[u8]) -> Result<Value, serde_json::Error> {
    let project: Value = serde_json::from_slice(project)?;
    let preferred = project.pointer("/config/preferred-install");
    Ok(preferred.cloned().unwrap_or_default())
}

/// How Composer installs a package, from the least to the most likely use of its
/// Git repository.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Preference {
    Dist,
    /// The source of a development version, the dist of any other.
    Auto,
    Source,
}

impl Preference {
    fn new(value: &Value) -> Self {
        match value.as_str() {
            Some("dist") => Self::Dist,
            Some("auto") => Self::Auto,
            _ => Self::Source,
        }
    }
}

/// Most work to compare the packages of a lockfile with the patterns of
/// `config.preferred-install` that have a `*`, in bytes of these patterns.
const MAX_PATTERN_STEPS: usize = 1 << 28;

/// `config.preferred-install`, ready to be compared with many packages.
struct Preferred {
    /// For packages that no pattern matches.
    other: Preference,
    /// Patterns without a `*`, in lower case.
    names: BTreeMap<String, Preference>,
    /// Patterns with a `*`, in lower case.
    globs: Vec<(String, Preference)>,
    /// What it takes to compare one package with `globs`.
    steps: usize,
    /// What is left of [MAX_PATTERN_STEPS].
    left: usize,
}

impl Preferred {
    fn new(preferred: &Value) -> Self {
        let mut new = Self {
            other: Preference::Auto,
            names: BTreeMap::new(),
            globs: Vec::new(),
            steps: 0,
            left: MAX_PATTERN_STEPS,
        };
        match preferred {
            Value::Null => new.other = Preference::Dist,
            Value::Object(patterns) => {
                for (pattern, preference) in patterns {
                    let (pattern, preference) =
                        (pattern.to_lowercase(), Preference::new(preference));
                    if pattern.contains('*') {
                        new.steps += pattern.len();
                        new.globs.push((pattern, preference));
                    } else {
                        let known = new.names.entry(pattern).or_insert(preference);
                        *known = preference.max(*known);
                    }
                }
            }
            preference => new.other = Preference::new(preference),
        }
        new
    }

    /// Whether Composer could install a package from its Git repository. It uses
    /// the first pattern that matches the name. The order is lost here, so all of
    /// them must agree: a mixed answer is refused, and never read as the wrong
    /// one. `dev` tells whether it is a development version.
    fn source(&mut self, name: &str, dev: bool) -> Result<bool, LockError> {
        let left = self.left.checked_sub(self.steps);
        self.left = left.ok_or_else(|| {
            UnsupportedLock(format!(
                "has too many packages for the preferred-install patterns of {COMPOSER_JSON}"
            ))
        })?;
        let name = name.to_lowercase();
        let globs = self.globs.iter();
        let matching = globs
            .filter(|(pattern, _)| matches(pattern, &name))
            .map(|(_, preference)| *preference)
            .chain(self.names.get(&name).copied())
            .max();
        Ok(match matching.unwrap_or(self.other) {
            Preference::Dist => false,
            Preference::Auto => dev,
            Preference::Source => true,
        })
    }
}

/// Whether `name` matches a pattern in which `*` is for any characters, both in
/// lower case.
fn matches(pattern: &str, name: &str) -> bool {
    let Some((first, rest)) = pattern.split_once('*') else {
        return pattern == name;
    };
    let Some(mut name) = name.strip_prefix(first) else {
        return false;
    };
    let mut parts = rest.split('*');
    let last = parts.next_back().unwrap_or_default();
    for part in parts {
        let Some((_, tail)) = name.split_once(part) else {
            return false;
        };
        name = tail;
    }
    name.ends_with(last)
}

/// How long a version may be. A lockfile can repeat the version of a package many
/// times with a few bytes each: `self.version` in links, and `%prettyVersion%` in
/// URLs.
pub(super) const MAX_VERSION: usize = 255;

/// How long a package name may be, since URLs can repeat it with `%package%`.
const MAX_NAME: usize = 255;

/// How long the URL of an archive may be with the package filled in. With the
/// limit on packages this bounds all of them to about 40 MiB. GitHub's have about
/// 120 bytes.
const MAX_URL: usize = 4096;

pub(super) fn packages(
    text: &[u8],
    no_dev: bool,
    preferred: &Value,
) -> Result<Vec<Package>, LockError> {
    let lock: Lock = serde_json::from_slice(text).map_err(|err| BadLock(err.to_string()))?;
    let dev = lock.packages_dev.unwrap_or_default();
    let dev = if no_dev { Vec::new() } else { dev };
    if lock.packages.len() + dev.len() > MAX_PACKAGES {
        return Err(UnsupportedLock(format!(
            "has more than {MAX_PACKAGES} packages"
        )));
    }
    let mut preferred = Preferred::new(preferred);
    let mut seen = BTreeSet::new();
    lock.packages
        .into_iter()
        .chain(dev)
        .map(|entry| {
            let Entry { name, version, .. } = entry;
            let part = |part: &str| {
                part.starts_with(|c: char| c.is_ascii_alphanumeric())
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._+#-".contains(&b))
            };
            if name.split('/').count() != 2 || !name.split('/').all(part) {
                return Err(BadLock(format!("package name {name:?}")));
            }
            if name.len() > MAX_NAME {
                return Err(UnsupportedLock(format!(
                    "has a package name with more than {MAX_NAME} bytes"
                )));
            }
            if version.len() > MAX_VERSION {
                return Err(UnsupportedLock(format!(
                    "has a version of {name} with more than {MAX_VERSION} bytes"
                )));
            }
            if !version.split('/').all(part) {
                return Err(BadLock(format!("{name}: version {version:?}")));
            }
            if !seen.insert(name.clone()) {
                return Err(BadLock(format!("{name} is there twice")));
            }
            let archive = if entry.kind.as_deref() == Some("metapackage") {
                None
            } else {
                let source = entry.source.is_some_and(|source| !source.is_null());
                // Composer takes the stability from the normalized version, if the
                // lockfile has one. It normalizes the version again if that is the
                // `9999999-dev` with which Composer 1 marked a default branch.
                let normalized = entry.version_normalized.as_ref().and_then(Value::as_str);
                let normalized = normalized.filter(|version| *version != "9999999-dev");
                let dev = is_dev(normalized.unwrap_or(&version));
                if source && preferred.source(&name, dev)? {
                    return Err(UnsupportedLock(format!(
                        "has {name}, whose source {COMPOSER_JSON} prefers to its dist"
                    )));
                }
                let dist = entry
                    .dist
                    .ok_or_else(|| UnsupportedLock(format!("has no dist of {name}")))?;
                Some(archive(&name, &version, &dist)?)
            };
            Ok(Package {
                name,
                version,
                archive,
            })
        })
        .collect()
}

fn archive(name: &str, version: &str, dist: &Dist) -> Result<Archive, LockError> {
    if dist.kind != "zip" {
        return Err(UnsupportedLock(format!(
            "has a dist of {name} of type {:?}",
            dist.kind
        )));
    }
    // Gitea's registry of packages has such URLs.
    let url = github_archive(&dist.url)
        .or_else(|| {
            fill_in(
                &dist.url,
                &[("%package%", name), ("%prettyVersion%", version)],
            )
        })
        .ok_or_else(|| {
            UnsupportedLock(format!(
                "has a URL of {name} with more than {MAX_URL} bytes"
            ))
        })?;
    let unknown = ["%version%", "%reference%", "%type%"];
    if unknown.iter().any(|name| url.contains(name))
        || !normal_url(url.split('?').next().unwrap_or_default())
        || !super::downloadable(&url)
    {
        return Err(UnsupportedLock(format!(
            "has an unsupported URL of {name}: {:?}",
            redact::url(&dist.url)
        )));
    }
    let integrity = match dist.shasum.as_deref() {
        None | Some("") => None,
        Some(shasum) => Some(
            hex::decode(shasum)
                .ok()
                .and_then(|digest| digest.try_into().ok())
                .map(Integrity::Sha1)
                .ok_or_else(|| BadLock(format!("{name}: shasum {shasum:?}")))?,
        ),
    };
    Ok(Archive { url, integrity })
}

/// Replace each of `values` in a URL. Nothing if it is then longer than
/// [MAX_URL], which is known before there is any longer text.
fn fill_in(url: &str, values: &[(&str, &str)]) -> Option<String> {
    let mut url = url.to_owned();
    for (key, value) in values {
        let count = url.matches(key).count();
        if url.len() - count * key.len() + count * value.len() > MAX_URL {
            return None;
        }
        url = url.replace(key, value);
    }
    (url.len() <= MAX_URL).then_some(url)
}

/// Where `https://api.github.com/repos/<owner>/<repo>/zipball/<commit>` redirects
/// to. GitHub's API refuses more than 60 requests an hour without credentials.
fn github_archive(url: &str) -> Option<String> {
    let path = url.strip_prefix("https://api.github.com/repos/")?;
    let [owner, repo, "zipball", commit] = path.split('/').collect::<Vec<_>>()[..] else {
        return None;
    };
    (commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| format!("https://codeload.github.com/{owner}/{repo}/legacy.zip/{commit}"))
}

/// The bound inputs of a derivation with Composer's lockfile.
pub(super) struct Bound {
    /// A directory.
    pub(super) src: PathBuf,
    pub(super) lock: Vec<u8>,
    pub(super) packages: Vec<Package>,
}

/// Errors that name a derivation and the hook that nixpkgs runs there.
pub(super) struct Context<'a> {
    pub(super) drv: &'a str,
    pub(super) hook: &'static str,
}

impl Context<'_> {
    pub(super) fn failed(&self, reason: String) -> BuildError {
        BuildError::Fixed {
            drv: self.drv.to_owned(),
            reason,
        }
    }

    pub(super) fn unsupported(&self, reason: &str) -> BuildError {
        let Self { drv, hook } = self;
        Unsupported(format!("fixed-output derivation {drv}: {hook} {reason}"))
    }

    pub(super) fn lock_error(&self, error: LockError) -> BuildError {
        match error {
            UnsupportedLock(reason) => self.unsupported(&format!("lockfile {reason}")),
            BadLock(reason) => self.failed(format!("invalid {COMPOSER_LOCK}: {reason}")),
        }
    }
}

pub(super) fn bind(
    context: &Context<'_>,
    deps: &ComposerDeps,
    pool: &Pool,
) -> Result<Bound, BuildError> {
    let drv = context.drv;
    let bound = |input: &SourceInput| {
        pool.get(&input.name)
            .map(|object| object.path.clone())
            .ok_or_else(|| Invalid(format!("missing Composer input {STORE}{}", input.name)))
    };
    let src = bound(&deps.src)?;
    if !fs::symlink_metadata(&src)?.is_dir() {
        return Err(context.unsupported("requires a directory src"));
    }
    let lock = match &deps.lock {
        Some(lock) => read_file(&bound(lock)?, &lock.name, drv)?
            .ok_or_else(|| context.failed(format!("{} does not exist", lock.name)))?,
        None => read_lock(&src, &[COMPOSER_LOCK], drv)?,
    };
    let preferred = read_file(&src.join(COMPOSER_JSON), COMPOSER_JSON, drv)?
        .map_or(Ok(Value::Null), |project| preferred_install(&project))
        .map_err(|err| context.failed(format!("invalid {COMPOSER_JSON}: {err}")))?;
    let packages =
        packages(&lock, deps.no_dev, &preferred).map_err(|error| context.lock_error(error))?;
    Ok(Bound {
        src,
        lock,
        packages,
    })
}

/// Realize the repository at `out_path`.
pub(super) fn realize(
    drv: &str,
    deps: &ComposerDeps,
    pool: &Pool,
    out_path: &Path,
    upstream: &mut super::Upstream<'_>,
) -> Result<(), BuildError> {
    let context = Context { drv, hook: HOOK };
    let bound = bind(&context, deps, pool)?;
    let dirs = bound.packages.iter().map(|package| match package.archive {
        Some(_) => format!("{}/{}", package.name, package.version),
        None => package.name.clone(),
    });
    let mut archives = Archives::new(&context, out_path, dirs)?;
    fs::create_dir(out_path)?;
    write_file(&out_path.join(COMPOSER_LOCK), &bound.lock)?;
    for package in &bound.packages {
        let path = out_path.join(&package.name);
        match &package.archive {
            None => fs::create_dir_all(&path)?,
            Some(archive) => {
                let path = path.join(&package.version);
                archives.install(&context, archive, &path, upstream)?;
            }
        }
    }
    archives.finish(&context)
}

/// Downloads and unpacks archives within the limits for a derivation.
pub(super) struct Archives {
    /// Beside the output. The caller removes both on failure.
    scratch: PathBuf,
    downloads: u64,
    unpacker: Unpacker,
}

impl Archives {
    /// For the output at `out_path`, where the caller is about to create `dirs`.
    pub(super) fn new(
        context: &Context<'_>,
        out_path: &Path,
        dirs: impl IntoIterator<Item = String>,
    ) -> Result<Self, BuildError> {
        let mut unpacker = Unpacker::new(out_path, MAX_UNPACKED, MAX_ENTRIES);
        unpacker
            .reserve(dirs)
            .map_err(|err| context.failed(err.to_string()))?;
        Ok(Self {
            scratch: out_path.with_file_name(".composer-deps"),
            downloads: MAX_DOWNLOADS,
            unpacker,
        })
    }

    /// Unpack `archive` as the new directory `path`, without its links.
    pub(super) fn install(
        &mut self,
        context: &Context<'_>,
        archive: &Archive,
        path: &Path,
        upstream: &mut super::Upstream<'_>,
    ) -> Result<(), BuildError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        self.download(archive, path, upstream)
            .map_err(|err| match err {
                BuildError::Io(err) if malformed(&err) => {
                    context.failed(format!("{}: {err}", redact::url(&archive.url)))
                }
                err => err,
            })
    }

    /// Create the links of all archives.
    pub(super) fn finish(self, context: &Context<'_>) -> Result<(), BuildError> {
        self.unpacker.finish().map_err(|err| {
            if malformed(&err) {
                context.failed(err.to_string())
            } else {
                err.into()
            }
        })
    }

    fn download(
        &mut self,
        archive: &Archive,
        path: &Path,
        upstream: &mut super::Upstream<'_>,
    ) -> Result<(), BuildError> {
        let url = &archive.url;
        let mut body = upstream
            .get(url)
            .map_err(|source| BuildError::fetch(url, source))?;
        let mut file = fs::File::create(&self.scratch)?;
        let limit = MAX_ARCHIVE.min(self.downloads);
        let size = io::copy(&mut body.by_ref().take(limit + 1), &mut file)?;
        drop(file);
        if size > limit {
            return Err(invalid("exceeds the download size limit").into());
        }
        self.downloads -= size;
        if let Some(integrity) = &archive.integrity
            && !integrity.matches(&mut fs::File::open(&self.scratch)?)?
        {
            return Err(invalid("does not match its shasum").into());
        }
        self.unpacker.unpack(&self.scratch, path)?;
        fs::remove_file(&self.scratch)?;
        Ok(())
    }
}

/// Whether the contents of an archive are at fault.
fn malformed(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::unzip::Unpacker;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
struct Unpacker;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl Unpacker {
    fn new(_: &Path, _: u64, _: usize) -> Self {
        Self
    }
    fn unpack(&mut self, _: &Path, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn reserve(&mut self, _: impl IntoIterator<Item = String>) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn finish(self) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_the_patterns_that_each_package_is_compared_with() {
        let patterns = |value: Value| Preferred::new(&value);
        let mut globs = patterns(serde_json::json!({ "a/*": "dist", "*/b": "source", "a/c": 1 }));
        globs.left = 2 * "a/**/b".len();
        assert!(matches!(globs.source("a/a", false), Ok(false)));
        assert!(matches!(globs.source("A/b", false), Ok(true)));
        assert!(matches!(
            globs.source("a/a", false),
            Err(UnsupportedLock(reason)) if reason.contains("preferred-install")
        ));
        // Other patterns are looked up by name.
        let mut names =
            patterns(serde_json::json!({ "a/b": "auto", "A/B": "dist", "a/c": "source" }));
        names.left = 0;
        for (name, dev, source) in [
            ("a/b", true, true),
            ("a/b", false, false),
            ("a/c", false, true),
        ] {
            assert!(
                matches!(names.source(name, dev), Ok(found) if found == source),
                "{name}"
            );
        }
    }
}
