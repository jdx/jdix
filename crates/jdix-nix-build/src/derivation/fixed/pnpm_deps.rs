//! Native realization of nixpkgs' `fetchPnpmDeps` fixed-output derivation
//! (`*-pnpm-deps.drv`), without running a builder or giving any sandbox network
//! access.
//!
//! `pnpm install --force --ignore-scripts --frozen-lockfile` fills an empty
//! store with every package `pnpm-lock.yaml` reaches from the selected projects.
//! `fixupPhase` then drops what depends on the machine. What is left is each
//! file of each package, addressed by its SHA-512, and one JSON index for each
//! package, so the lockfile and the tarballs it pins decide every byte. From
//! fetcher version 3 on the store is one reproducible `pnpm-store.tar.zst`.
//!
//! Each tarball is checked against its lockfile integrity here and the caller
//! checks the NAR hash of the output against the derivation's pinned
//! `outputHash`. Only pnpm 9 and 10 are known. pnpm 11 keeps its indexes in an
//! SQLite database.

use super::npm_deps::{Attributes, Integrity, normal_url, read_lock, write_file};
use super::yaml::Yaml;
use super::{
    Json, Kind, Method, Recipe, STDENV_HOOKS, STORE, SourceInput, check_name, source_input,
    stdenv_script,
};
use crate::derivation::store::Pool;
use crate::{BuildError, Input};
use BuildError::{Invalid, Unsupported};
use flate2::bufread::GzDecoder;
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha512};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const PNPM_LOCK: &str = "pnpm-lock.yaml";
const REGISTRY: &str = "https://registry.npmjs.org/";
const WORKSPACE: &str = "pnpm-workspace.yaml";
const NPMRC: &str = ".npmrc";
const MANIFEST: &str = "package.json";
const PNPMFILES: [&str; 2] = [".pnpmfile.cjs", ".pnpmfile.mjs"];
/// Settings that change which packages are in the store, or where the store or
/// the lockfile is, without hyphens and in lowercase.
const REFUSED_SETTINGS: &[&str] = &[
    "configdependencies",
    "filter",
    "filterprod",
    "globalpnpmfile",
    "include",
    "lockfiledir",
    "omit",
    "only",
    "pnpmfile",
    "registries",
    "storedir",
    "workspacedir",
];
/// Settings that do so unless they are false.
const FALSE_SETTINGS: &[&str] = &[
    "dev",
    "enableglobalvirtualstore",
    "gitbranchlockfile",
    "ignoreworkspace",
    "lockfileonly",
    "offline",
    "prod",
    "production",
    "usegitbranchlockfile",
];
/// Settings that do so unless they are true.
const TRUE_SETTINGS: &[&str] = &[
    "lockfile",
    "optional",
    "packagelock",
    "recursiveinstall",
    "sharedworkspacelockfile",
    "uselockfile",
];

/// 1980-01-01, stdenv's date for everything without one of its own.
const SOURCE_DATE_EPOCH: u64 = 315_532_800;

const MAX_PACKAGES: usize = 10_000;
/// Files of one package.
const MAX_FILES: usize = 100_000;
/// Their names, which are held in memory.
const MAX_NAMES: usize = 32 << 20;
/// Files of all packages, as many as a flake's fetched inputs may have.
const MAX_ALL_FILES: usize = 2_000_000;
/// One downloaded tarball.
const MAX_TARBALL: u64 = 256 << 20;
/// One unpacked tarball.
const MAX_TAR: u64 = 4 << 30;
/// All downloaded tarballs, and all unpacked ones with the store's indexes. They
/// are streamed through the disk, so these bound disk use and not memory. Only
/// the store stays there, next to one package's tarball while it is added, and
/// it shrinks as its archive grows. A 2,284-package workspace has a store of
/// 4.4 GB that compresses to 1.5 GB.
const MAX_DOWNLOADS: u64 = 4 << 30;
const MAX_UNPACKED: u64 = 16 << 30;
/// A `package.json`, a tar header's extension and a project's settings file,
/// which are held in memory.
const MAX_TEXT: u64 = 16 << 20;

/// Lines nixpkgs' `fetchPnpmDeps` has generated for its `installPhase`, without
/// indentation, blank lines and comments. `@v@` is the fetcher version and `@m@`
/// the major version of pnpm. The line with the workspace filters is read apart.
const INSTALL_LINES: &[&str] = &[
    r#"runHook preInstall"#,
    r#"lockfileVersion="$(yq -r .lockfileVersion pnpm-lock.yaml)""#,
    r#"if [[ ${lockfileVersion:0:1} -gt @m@ ]]; then"#,
    r#"echo "ERROR: lockfileVersion $lockfileVersion in pnpm-lock.yaml is too new for the provided pnpm version @m@!""#,
    r#"exit 1"#,
    r#"else"#,
    r#"fi"#,
    r#"export HOME=$(mktemp -d)"#,
    r#"if [[ @v@ -ge 3 ]]; then"#,
    r#"mkdir $out"#,
    r#"storePath=$(mktemp -d)"#,
    r#"storePath=$out"#,
    r#"pushd .."#,
    r#"pushd "$HOME""#,
    r#"popd"#,
    r#"pnpm config set manage-package-manager-versions false"#,
    r#"pnpm config set store-dir $out"#,
    r#"pnpm config set store-dir $storePath"#,
    r#"pnpm config set side-effects-cache false"#,
    r#"pnpm config set update-notifier false"#,
    r#"pnpm config set reporter append-only"#,
    r#"versionAtLeast () {"#,
    r#"local cur_version=$1 min_version=$2"#,
    r#"printf "%s\0%s" "$min_version" "$cur_version" | sort -zVC"#,
    r#"}"#,
    r#"pnpmVersion=$(pnpm --version)"#,
    r#"if versionAtLeast "$pnpmVersion" "11"; then"#,
    r#"export pnpm_config_pm_on_fail=ignore"#,
    r#"export pnpm_config_side_effects_cache false"#,
    r#"export pnpm_config_side_effects_cache=false"#,
    r#"export pnpm_config_update_notifier false"#,
    r#"export pnpm_config_update_notifier=false"#,
    r#"export pnpm_config_force_ignores_platform=true"#,
    r#"if [[ @v@ -ge 5 ]]; then"#,
    r#"virtualStorePath=$(mktemp -d)"#,
    r#"export pnpm_config_virtual_store_dir="$virtualStorePath""#,
    r#"export pnpm_config_global_virtual_store_dir="$virtualStorePath""#,
    r#"export npm_config_virtual_store_dir="$virtualStorePath""#,
    r#"export npm_config_global_virtual_store_dir="$virtualStorePath""#,
    r#"echo "Final pnpm config:""#,
    r#"pnpm config list"#,
    r#"echo"#,
    r#"local installFlagsArray=("#,
    r#""--force""#,
    r#""--ignore-scripts""#,
    r#""--frozen-lockfile""#,
    r#")"#,
    r#"if [[ -n "$NIX_NPM_REGISTRY" ]]; then"#,
    r#"installFlagsArray+=("--registry=$NIX_NPM_REGISTRY")"#,
    r#""${installFlagsArray[@]}""#,
    r#"pnpm install \"#,
    r#"\"#,
    r#"--force \"#,
    r#"--ignore-scripts \"#,
    r#"--registry="$NIX_NPM_REGISTRY" \"#,
    r#"--frozen-lockfile"#,
    r#"if [[ @v@ -gt 1 ]]; then"#,
    r#"echo @v@ > $out/.fetcher-version"#,
    r#"runHook postInstall"#,
];

/// The same for its `fixupPhase`.
const FIXUP_LINES: &[&str] = &[
    r#"runHook preFixup"#,
    r#"rm -rf $out/v3/tmp"#,
    r#"rm -rf $out/{v3,v10}/tmp"#,
    r#"rm -rf $storePath/{v3,v10}/tmp"#,
    r#"rm -rf $storePath/{v3,v10,v11}/tmp"#,
    r#"for f in $(find $out -name "*.json"); do"#,
    r#"for f in $(find $storePath -name "*.json"); do"#,
    r#"jq --sort-keys "del(.. | .checkedAt?)" $f | sponge $f"#,
    r#"done"#,
    r#"if [ -f "$storePath/v11/index.db" ]; then"#,
    r#"pnpm-fixup-state-db "$storePath/v11";"#,
    r#"if [[ @v@ -ge 4 ]]; then"#,
    r#"sqlite3 "$storePath/v11/index.db" .dump > "$storePath/v11/index.db.sql""#,
    r#"rm "$storePath/v11/index.db""#,
    r#"sed -i "s/,x'/,X'/g" "$storePath/v11/index.db.sql""#,
    r#"fi"#,
    r#"rm -rf $storePath/{v3,v10}/projects"#,
    r#"rm -rf $storePath/{v3,v10,v11}/projects"#,
    r#"if [[ @v@ -ge 2 ]]; then"#,
    r#"if [[ @v@ -ge 3 ]]; then"#,
    r#"find $out -type f -name "*-exec" -print0 | xargs -0 chmod 555"#,
    r#"find $out -type f -not -name "*-exec" -print0 | xargs -0 chmod 444"#,
    r#"find $out -type d -print0 | xargs -0 chmod 555"#,
    r#"find $storePath -type f -name "*-exec" -print0 | xargs -0 chmod 555"#,
    r#"find $storePath -type f -not -name "*-exec" -print0 | xargs -0 chmod 444"#,
    r#"find $storePath -type d -print0 | xargs -0 chmod 555"#,
    r#"find $storePath -type f -name "*-exec" -print0 | xargs --no-run-if-empty -0 chmod 555"#,
    r#"find $storePath -type f -not -name "*-exec" -print0 | xargs --no-run-if-empty -0 chmod 444"#,
    r#"find $storePath -type d -print0 | xargs --no-run-if-empty -0 chmod 555"#,
    r#"("#,
    r#"cd $storePath"#,
    r#"tar --sort=name \"#,
    r#"--mtime="@$SOURCE_DATE_EPOCH" \"#,
    r#"--owner=0 --group=0 --numeric-owner \"#,
    r#"--pax-option=exthdr.name=%d/PaxHeaders/%f,delete=atime,delete=ctime \"#,
    r#"--zstd -cf $out/pnpm-store.tar.zst ."#,
    r#")"#,
    r#"runHook postFixup"#,
];

/// The one `postPatch` seen that cannot change the store.
const DROP_PACKAGE_MANAGER: &str = "jq 'del(.packageManager)' package.json | sponge package.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pnpm {
    V9,
    V10,
}

/// How a pnpm reads the names in a package's tar archive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TarNames {
    /// Whether it takes backslashes for slashes in a name with `./` or `.\`,
    /// since pnpm 10.28.1.
    backslashes: bool,
    /// Whether a file whose name ends with a slash is a directory, and whether
    /// directories have no contents, since pnpm 10.34.10.
    directories: bool,
}

#[derive(Debug)]
pub(super) struct PnpmDeps {
    pub(super) src: SourceInput,
    fetcher_version: u8,
    pnpm: Pnpm,
    tar_names: TarNames,
    /// The names of the projects to install, or `.` for the root one. All
    /// projects if empty.
    filters: BTreeSet<String>,
    /// Whether this pnpm installs the whole workspace despite the filters.
    whole: bool,
    /// Whether this pnpm reads settings from the workspace file.
    workspace_settings: bool,
}

/// Recognize nixpkgs' `fetchPnpmDeps`, with or without structured attributes: a
/// stdenv derivation with pnpm among its `nativeBuildInputs` that installs into
/// a new store. Anything that could alter the lockfile or the store then fails
/// closed.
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
    let tools = attrs.get("nativeBuildInputs").ok()?;
    let version = tools
        .split_ascii_whitespace()
        .filter_map(|path| path.strip_prefix(STORE))
        .filter(|name| check_name(name).is_ok())
        .filter_map(|name| name.get(33..)?.strip_prefix("pnpm-"))
        .find(|version| version.starts_with(|c: char| c.is_ascii_digit()))?;
    let phase = attrs.get("installPhase").ok()?;
    (phase.contains("pnpm install") && phase.contains("pnpm config set store-dir"))
        .then(|| parse(&attrs, version, &phase, method, inputs, input_outputs))
}

fn parse(
    attrs: &Attributes<'_>,
    version: &str,
    install: &str,
    method: Method,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Result<Recipe, String> {
    if method != Method::Nar {
        return Err("fetchPnpmDeps requires a recursive output".into());
    }
    let pnpm = match version.split('.').next() {
        Some("9") => Pnpm::V9,
        Some("10") => Pnpm::V10,
        _ => return Err(format!("fetchPnpmDeps with pnpm {version}")),
    };
    let fetcher_version = match attrs.get("fetcherVersion")?.as_str() {
        // Before it had versions.
        "" => 1,
        text => text
            .parse()
            .ok()
            .filter(|version| (1..=5).contains(version))
            .ok_or_else(|| format!("fetchPnpmDeps fetcherVersion {text}"))?,
    };
    for key in ["dontConfigure", "dontBuild"] {
        if !attrs.flag(key)? {
            return Err(format!("fetchPnpmDeps requires {key}"));
        }
    }
    for key in [
        "dontUnpack",
        "dontPatch",
        "dontInstall",
        "dontFixup",
        "doCheck",
        "doInstallCheck",
        "doDist",
    ] {
        if attrs.flag(key)? {
            return Err(format!("fetchPnpmDeps {key} is unsupported"));
        }
    }
    for key in STDENV_HOOKS {
        let value = attrs.get(key)?;
        let known = match key {
            "installPhase" | "fixupPhase" => true,
            "postPatch" => value.is_empty() || value.trim() == DROP_PACKAGE_MANAGER,
            _ => value.is_empty(),
        };
        if !known {
            return Err(format!("fetchPnpmDeps {key} is unsupported"));
        }
    }
    let registry = attrs.get("NIX_NPM_REGISTRY")?;
    if !registry.is_empty() && !is_registry(&registry) {
        return Err(format!("fetchPnpmDeps with the registry {registry}"));
    }
    // Any setting of pnpm can also be a variable.
    if let Some(key) = attrs.exported_keys().find(|key| {
        let key = key.to_ascii_lowercase();
        key.starts_with("npm_config_") || key.starts_with("pnpm_config_")
    }) {
        return Err(format!("fetchPnpmDeps {key} is unsupported"));
    }
    // pnpm 9 leaves out the development dependencies then.
    if attrs.exported("NODE_ENV")? == "production" {
        return Err("fetchPnpmDeps with NODE_ENV production".into());
    }
    // The archive has this time in its headers.
    let epoch = attrs.get("SOURCE_DATE_EPOCH")?;
    if fetcher_version > 2 && !epoch.is_empty() && epoch != SOURCE_DATE_EPOCH.to_string() {
        return Err(format!("fetchPnpmDeps with SOURCE_DATE_EPOCH {epoch}"));
    }
    let major = version.split('.').next().unwrap_or_default();
    let render = |line: &&str| {
        line.replace("@v@", &fetcher_version.to_string())
            .replace("@m@", major)
    };
    let mut filters = BTreeSet::new();
    for line in lines(install) {
        if let Some(words) = line.strip_suffix(" \\")
            && let Some(names) = filter_names(words)
        {
            filters.extend(names?);
        } else if !INSTALL_LINES.iter().map(render).any(|known| known == line) {
            return Err(format!("unsupported fetchPnpmDeps installPhase: {line}"));
        }
    }
    let fixup = attrs.get("fixupPhase")?;
    for line in lines(&fixup) {
        if !FIXUP_LINES.iter().map(render).any(|known| known == line) {
            return Err(format!("unsupported fetchPnpmDeps fixupPhase: {line}"));
        }
    }
    // Without these the output has timestamps, or is no archive.
    if !fixup.contains("jq --sort-keys")
        || (fetcher_version > 2 && !fixup.contains("pnpm-store.tar.zst"))
    {
        return Err("unsupported fetchPnpmDeps fixupPhase".into());
    }
    // Since pnpm 10.27 the store links to the projects that use it.
    if pnpm == Pnpm::V10 && !fixup.contains("/projects") && !before(version, [10, 27, 0]) {
        return Err(format!(
            "fetchPnpmDeps with pnpm {version} keeps links to its projects"
        ));
    }
    let src = source_input(&attrs.get("src")?, inputs, input_outputs)
        .ok_or("fetchPnpmDeps requires src among the inputs")?;
    Ok(Recipe {
        urls: Vec::new(),
        mirrors: None,
        kind: Kind::PnpmDeps(PnpmDeps {
            src,
            fetcher_version,
            pnpm,
            tar_names: TarNames {
                backslashes: pnpm == Pnpm::V10 && !before(version, [10, 28, 1]),
                directories: pnpm == Pnpm::V10 && !before(version, [10, 34, 10]),
            },
            filters,
            whole: before(version, [9, 5, 0]),
            workspace_settings: pnpm == Pnpm::V10 && !before(version, [10, 6, 0]),
        }),
        fallback: false,
    })
}

/// Whether `url` is the registry that a lockfile's packages are taken from.
fn is_registry(url: &str) -> bool {
    url.trim_end_matches('/') == REGISTRY.trim_end_matches('/')
}

/// The commands of a script, one for each line.
fn lines(script: &str) -> impl Iterator<Item = &str> {
    script
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
}

/// Whether a version is older than another one with the same major version.
fn before(version: &str, than: [u32; 3]) -> bool {
    let mut parts = version.split('.').map(|part| part.parse::<u32>().ok());
    let mut part = || parts.next().flatten();
    part() == Some(than[0])
        && part().is_some_and(|minor| (minor, part().unwrap_or(0)) < (than[1], than[2]))
}

/// The project names in a line of `--filter=<name>` words, or nothing if it is
/// another line. Patterns, paths and dependency selectors are not supported.
fn filter_names(words: &str) -> Option<Result<Vec<String>, String>> {
    let words: Vec<&str> = words.split_ascii_whitespace().collect();
    if !words
        .iter()
        .all(|word| word.trim_start_matches('\'').starts_with("--filter="))
        || words.is_empty()
    {
        return None;
    }
    Some(
        words
            .into_iter()
            .map(|word| {
                word.strip_prefix('\'')
                    .and_then(|word| word.strip_suffix('\''))
                    .unwrap_or(word)
                    .strip_prefix("--filter=")
                    .filter(|name| *name == "." || is_package_name(name))
                    .map(str::to_owned)
                    .ok_or_else(|| format!("fetchPnpmDeps workspace filter {word}"))
            })
            .collect(),
    )
}

/// Whether `name` is a package name with an optional scope.
fn is_package_name(name: &str) -> bool {
    let part = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
    };
    name.len() <= 214
        && match name.strip_prefix('@') {
            Some(name) => name
                .split_once('/')
                .is_some_and(|(scope, name)| part(scope) && part(name)),
            None => part(name),
        }
}

/// A registry package that a lockfile pins.
#[derive(Debug, PartialEq, Eq)]
struct Package {
    /// `<name>@<version>`.
    id: String,
    url: String,
    integrity: Integrity,
}

#[derive(Debug, PartialEq, Eq)]
enum LockError {
    /// Something pnpm handles in a way not reproduced here.
    Unsupported(String),
    Invalid(String),
}
use LockError::{Invalid as BadLock, Unsupported as UnsupportedLock};

/// The packages reached from the projects that `selected` takes, by the project
/// directories the lockfile names.
fn packages<E: From<LockError>>(
    lock: &Yaml,
    mut selected: impl FnMut(&str) -> Result<bool, E>,
) -> Result<Vec<Package>, E> {
    if lock.get("lockfileVersion").and_then(Yaml::text) != Some("9.0") {
        return Err(UnsupportedLock("has a lockfileVersion other than 9.0".into()).into());
    }
    let importers = section(lock, "importers")?;
    let snapshots = section(lock, "snapshots")?;
    let packages = section(lock, "packages")?;
    // pnpm always takes the root project along, and the projects it links to.
    let mut projects = Vec::new();
    let mut taken = BTreeSet::new();
    for path in importers.into_iter().flat_map(BTreeMap::keys) {
        if selected(path)? || path == "." {
            projects.push(path.as_str());
            taken.insert(path.as_str());
        }
    }
    let mut queue = Vec::new();
    while let Some(path) = projects.pop() {
        let importer = &importers.expect("a project of the lockfile")[path];
        for kind in ["dependencies", "devDependencies", "optionalDependencies"] {
            for (name, dependency) in section(importer, kind)?.into_iter().flatten() {
                let version = dependency
                    .get("version")
                    .and_then(Yaml::text)
                    .ok_or_else(|| BadLock(format!("{path}: {name} has no version")))?;
                // The link is relative to its project, but pnpm looks it up as
                // it is, so links between two nested projects are not followed.
                if let Some(link) = version.strip_prefix("link:")
                    && let Some((linked, _)) = importers.and_then(|i| i.get_key_value(link))
                    && taken.insert(linked)
                {
                    projects.push(linked);
                }
                queue.extend(snapshot_key(name, version));
            }
        }
    }
    let mut seen = BTreeSet::new();
    let mut found = BTreeMap::new();
    while let Some(key) = queue.pop() {
        if seen.contains(&key) {
            continue;
        }
        let snapshot = snapshots
            .and_then(|snapshots| snapshots.get(&key))
            .ok_or_else(|| BadLock(format!("no snapshot {key:?}")))?;
        for kind in ["dependencies", "optionalDependencies"] {
            for (name, version) in section(snapshot, kind)?.into_iter().flatten() {
                let version = version
                    .text()
                    .ok_or_else(|| BadLock(format!("{key}: {name} has no version")))?;
                queue.extend(snapshot_key(name, version));
            }
        }
        // The rest of the key tells the peers and the patch it is linked with.
        let id = key.split('(').next().unwrap_or_default();
        if !found.contains_key(id) {
            let package = packages
                .and_then(|packages| packages.get(id))
                .ok_or_else(|| BadLock(format!("no package {id:?}")))?;
            if !is_directory(id, package) {
                found.insert(id.to_owned(), registry_package(id, package)?);
            }
        }
        seen.insert(key);
    }
    Ok(found.into_values().collect())
}

fn section<'y>(
    value: &'y Yaml,
    key: &str,
) -> Result<Option<&'y BTreeMap<String, Yaml>>, LockError> {
    match value.get(key) {
        None => Ok(None),
        Some(section) => section
            .map()
            .map(Some)
            .ok_or_else(|| BadLock(format!("{key} is not a mapping"))),
    }
}

/// The key in `snapshots` of a dependency `name` with the reference `version`,
/// or nothing if it is a project of the workspace.
fn snapshot_key(name: &str, version: &str) -> Option<String> {
    if version.starts_with("link:") {
        return None;
    }
    // An alias refers to the package's own name.
    let own_name = version.starts_with('@')
        || version
            .split([':', '('])
            .next()
            .is_some_and(|start| start.contains('@'));
    Some(match own_name {
        true => version.to_owned(),
        false => format!("{name}@{version}"),
    })
}

/// Whether `id` is a directory of the source, which pnpm links from there
/// instead of adding it to the store.
fn is_directory(id: &str, package: &Yaml) -> bool {
    let kind = package.get("resolution").and_then(|r| r.get("type"));
    id.contains("@file:") && kind.and_then(Yaml::text) == Some("directory")
}

fn registry_package(id: &str, package: &Yaml) -> Result<Package, LockError> {
    let (name, version) = id
        .rsplit_once('@')
        .filter(|(name, version)| {
            is_package_name(name)
                && version.starts_with(|c: char| c.is_ascii_digit())
                && version
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
        })
        .ok_or_else(|| UnsupportedLock(format!("has a dependency {id} from no registry")))?;
    let resolution =
        section(package, "resolution")?.ok_or_else(|| BadLock(format!("{id}: no resolution")))?;
    if let Some(key) = resolution
        .keys()
        .find(|key| !matches!(key.as_str(), "integrity" | "tarball"))
    {
        return Err(UnsupportedLock(format!(
            "has a resolution of {id} with {key}"
        )));
    }
    let integrity = resolution
        .get("integrity")
        .and_then(Yaml::text)
        .ok_or_else(|| BadLock(format!("{id}: no integrity")))
        .and_then(|text| {
            Integrity::parse(text).map_err(|reason| BadLock(format!("{id}: {reason}")))
        })?;
    let url = match resolution.get("tarball") {
        Some(tarball) => tarball
            .text()
            .ok_or_else(|| BadLock(format!("{id}: tarball is not a string")))?
            .to_owned(),
        None => {
            let file = name.rsplit('/').next().unwrap_or_default();
            let version = version.split('+').next().unwrap_or_default();
            format!("{REGISTRY}{name}/-/{file}-{version}.tgz")
        }
    };
    if !normal_url(&url) {
        return Err(UnsupportedLock(format!(
            "has an unsupported URL for {id}: {url:?}"
        )));
    }
    Ok(Package {
        id: id.to_owned(),
        url,
        integrity,
    })
}

impl From<LockError> for Failure {
    fn from(error: LockError) -> Self {
        Self::Lock(error)
    }
}

/// Why the packages of a lockfile could not be selected.
enum Failure {
    Lock(LockError),
    Build(BuildError),
}

/// Realize a `fetchPnpmDeps` directory at `out_path`. Returns what in `src` pnpm
/// would have run, which is why the store can be another one than is pinned.
pub(super) fn realize(
    drv: &str,
    deps: &PnpmDeps,
    pool: &Pool,
    out_path: &Path,
    upstream: &mut super::Upstream<'_>,
) -> Result<Option<String>, BuildError> {
    let failed = |reason: String| BuildError::Fixed {
        drv: drv.to_owned(),
        reason,
    };
    let unsupported = |reason: String| {
        Unsupported(format!(
            "fixed-output derivation {drv}: fetchPnpmDeps {reason}"
        ))
    };
    let src = pool
        .get(&deps.src.name)
        .ok_or_else(|| Invalid(format!("missing pnpm-deps src {STORE}{}", deps.src.name)))?
        .path
        .clone();
    if !fs::symlink_metadata(&src)?.is_dir() {
        return Err(unsupported("requires a directory src".into()));
    }
    let lock = read_lock(&src, &[PNPM_LOCK], drv)?;
    let bad_lock = |reason: String| failed(format!("invalid {PNPM_LOCK}: {reason}"));
    let lock = String::from_utf8(lock).map_err(|_| bad_lock("not UTF-8".into()))?;
    let lock = Yaml::parse(&lock).map_err(bad_lock)?;
    let whole = deps.whole
        | check_settings(&src, deps.workspace_settings).map_err(|error| match error {
            Failure::Lock(BadLock(reason) | UnsupportedLock(reason)) => unsupported(reason),
            Failure::Build(error) => error,
        })?;

    let mut unmatched = deps.filters.clone();
    let packages = packages(&lock, |importer| {
        if deps.filters.is_empty() {
            return Ok(true);
        }
        let mut selected = whole;
        if importer == "." && deps.filters.contains(".") {
            unmatched.remove(".");
            selected = true;
        }
        if let Some(name) = project_name(&src, importer)?
            && deps.filters.contains(&name)
        {
            unmatched.remove(&name);
            selected = true;
        }
        Ok(selected)
    })
    .map_err(|error| match error {
        Failure::Lock(UnsupportedLock(reason)) => unsupported(format!("lockfile {reason}")),
        Failure::Lock(BadLock(reason)) => bad_lock(reason),
        Failure::Build(error) => error,
    })?;
    // pnpm would look for a scoped name next.
    if let Some(name) = unmatched.first() {
        return Err(unsupported(format!(
            "workspace {name} is not in the lockfile"
        )));
    }
    if packages.len() > MAX_PACKAGES {
        return Err(failed(format!(
            "{PNPM_LOCK} exceeds {MAX_PACKAGES} packages"
        )));
    }

    fs::create_dir(out_path)?;
    // Beside the output, so files can be moved into it. The caller removes both
    // on failure.
    let scratch = out_path.with_file_name(".pnpm-deps");
    fs::create_dir(&scratch)?;
    let root = match deps.fetcher_version {
        1 | 2 => out_path.to_owned(),
        _ => scratch.join("store"),
    };
    let mut store = Store::create(&root, &scratch, deps.pnpm, deps.tar_names)?;
    let mut downloaded = 0;
    let mut unpacked = 0;
    for package in &packages {
        let url = &package.url;
        let mut body = upstream.get(url).map_err(|source| BuildError::Fetch {
            url: url.clone(),
            source,
        })?;
        let path = scratch.join("tarball");
        let mut tarball = fs::File::create(&path)?;
        let limit = MAX_TARBALL.min(MAX_DOWNLOADS - downloaded);
        let size = io::copy(&mut body.by_ref().take(limit + 1), &mut tarball)?;
        drop(tarball);
        if size > limit {
            return Err(failed(format!("{url} exceeds the download size limit")));
        }
        downloaded += size;
        if !package.integrity.matches(&mut fs::File::open(&path)?)? {
            return Err(failed(format!(
                "{url} integrity mismatch, expected {}",
                package.integrity.sri()
            )));
        }
        unpacked += store
            .add(package, &path, MAX_UNPACKED - unpacked)
            .map_err(|err| match err.kind() {
                io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => {
                    failed(format!("{url}: {err}"))
                }
                _ => err.into(),
            })?;
    }
    if deps.fetcher_version > 1 {
        write_file(
            &out_path.join(".fetcher-version"),
            format!("{}\n", deps.fetcher_version).as_bytes(),
        )?;
    }
    if deps.fetcher_version > 2 {
        for name in ["tarball", "tar"] {
            fs::remove_file(scratch.join(name)).or_else(|err| match err.kind() {
                io::ErrorKind::NotFound => Ok(()),
                _ => Err(err),
            })?;
        }
        let archive = fs::File::create_new(out_path.join("pnpm-store.tar.zst"))?;
        // The `zstd` command that tar runs compresses in a worker thread, which
        // splits the input into other blocks than a single thread would.
        let mut encoder = zstd::stream::write::Encoder::new(archive, 3)?;
        encoder.include_checksum(true)?;
        encoder.multithread(1)?;
        let mut archive = Archive::new(encoder);
        archive.directory(&root, "./")?;
        archive.finish()?.finish()?.sync_all()?;
    }
    fs::remove_dir_all(&scratch)?;
    let hooks = PNPMFILES.map(|file| src.join(file).exists().then_some(file));
    let hooks: Vec<_> = hooks.into_iter().flatten().collect();
    Ok((!hooks.is_empty()).then(|| format!("{} in src did not run", hooks.join(" and "))))
}

/// Refuse project settings that change which packages are in the store, or that
/// take them from a registry which the lockfile does not name. Returns whether
/// pnpm installs the whole workspace whatever its filters are.
fn check_settings(src: &Path, workspace_settings: bool) -> Result<bool, Failure> {
    // What each file says about `nodeLinker=hoisted`.
    let mut hoisted = [None; 2];
    let mut check = |file: &str, key: &str, value: &str| {
        // The files spell a setting `node-linker` and `nodeLinker`.
        let name = key.replace('-', "").to_ascii_lowercase();
        // `name[]=value` in .npmrc adds to a list, which none of these may be.
        let (name, list) = match name.strip_suffix("[]") {
            Some(name) => (name, true),
            None => (name.as_str(), false),
        };
        let text = match file {
            NPMRC => value,
            _ => unquoted(value),
        };
        let supported = match name {
            _ if REFUSED_SETTINGS.contains(&name) => false,
            _ if FALSE_SETTINGS.contains(&name) => value == "false",
            _ if TRUE_SETTINGS.contains(&name) => value == "true",
            "nodelinker" => {
                // Other spellings change nothing.
                let (known, linker) = match file {
                    NPMRC => (key == "node-linker", &mut hoisted[1]),
                    _ => (key == "nodeLinker" && workspace_settings, &mut hoisted[0]),
                };
                if known {
                    *linker = Some(text == "hoisted");
                }
                matches!(text, "hoisted" | "isolated")
            }
            _ if name.ends_with("registry") => is_registry(text),
            // The environment decides which setting it is, except for the
            // credentials of a registry.
            _ if name.contains("${") && !name.starts_with("//") => false,
            _ => return Ok(()),
        };
        if supported && !list {
            return Ok(());
        }
        Err(Failure::Lock(UnsupportedLock(format!(
            "{key} in {file} is unsupported"
        ))))
    };
    for (file, settings) in [
        (WORKSPACE, workspace_file as fn(&str) -> Settings<'_>),
        (NPMRC, npmrc_file),
    ] {
        let text = read_text(&src.join(file))?.unwrap_or_default();
        let settings = settings(&text).map_err(|line| {
            Failure::Lock(UnsupportedLock(format!(
                "line {line} in {file} is unsupported"
            )))
        })?;
        for (key, value) in settings {
            check(file, key, &value)?;
        }
    }
    // Of the settings in the project's manifest only this one matters.
    if let Some(text) = read_text(&src.join(MANIFEST))? {
        let manifest =
            manifest(&text).map_err(|err| Failure::Lock(BadLock(format!("{MANIFEST}: {err}"))))?;
        let settings = manifest.get("pnpm");
        if settings.is_some_and(|settings| settings.get("configDependencies").is_some()) {
            return Err(Failure::Lock(UnsupportedLock(format!(
                "configDependencies in {MANIFEST} is unsupported"
            ))));
        }
    }
    for file in PNPMFILES {
        let text = read_text(&src.join(file))?.unwrap_or_default();
        // It can change any setting. This only finds the plain spelling: any
        // other code that does so gives a store with another hash.
        if text.contains("updateConfig") {
            return Err(Failure::Lock(UnsupportedLock(format!(
                "updateConfig in {file} is unsupported"
            ))));
        }
    }
    // The workspace's own setting comes first.
    let [workspace, npmrc] = hoisted;
    Ok(workspace.or(npmrc).unwrap_or(false))
}

/// `text` without one pair of quotes around it.
fn unquoted(text: &str) -> &str {
    ['"', '\'']
        .iter()
        .find_map(|&quote| text.strip_prefix(quote)?.strip_suffix(quote))
        .unwrap_or(text)
}

/// The settings of a file, or the number of a line that could hide one.
type Settings<'a> = Result<Vec<(&'a str, String)>, usize>;

/// The keys of a `pnpm-workspace.yaml` with the text after them on their line.
/// Only a plain block mapping is known, whose keys are not indented.
fn workspace_file(text: &str) -> Settings<'_> {
    let mut settings = Vec::new();
    for (number, line) in (1..).zip(text.split(['\n', '\r'])) {
        let content = line.trim_start_matches(' ');
        // Not a key, or not one of the first level.
        let nested = content.len() < line.len() || content == "-" || content.starts_with("- ");
        if content.is_empty()
            || content.starts_with('#')
            || (settings.is_empty() && line.trim_end_matches(' ') == "---")
            || (nested && !settings.is_empty())
            // The end of a list or a mapping of several lines.
            || (matches!(content.trim_end_matches([' ', ',']), "]" | "}") && !settings.is_empty())
        {
            continue;
        }
        let (key, value) = (!nested)
            .then(|| content.split_once(':'))
            .flatten()
            .ok_or(number)?;
        let key = key.trim_end_matches(' ');
        let name = unquoted(key);
        // Others can be an alias, a tag, a merge or a key with escapes.
        let plain = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
        if !name.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !name.chars().all(plain)
            || !(value.is_empty() || value.starts_with(' '))
        {
            return Err(number);
        }
        // A quoted boolean is text, so the quotes stay.
        let value = value.split(" #").next().unwrap_or_default();
        settings.push((name, value.trim_matches(' ').to_owned()));
    }
    Ok(settings)
}

/// The settings of an `.npmrc`. One without a value is true.
fn npmrc_file(text: &str) -> Settings<'_> {
    let mut settings = Vec::new();
    for (number, line) in (1..).zip(text.split(['\n', '\r'])) {
        let line = line.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        let (key, value) = line.split_once('=').unwrap_or((line, "true"));
        // The parser removes the space around quotes and keeps that in them.
        let key = key.trim();
        let name = unquoted(key);
        // Credentials of a registry begin with two slashes. Others can be a
        // section, or a key with escapes or a comment.
        if !name.starts_with("//")
            && (name.starts_with('[')
                || name.trim() != name
                || !name.is_ascii()
                || name.contains(['"', '\'', '\\', '#', ';']))
        {
            return Err(number);
        }
        settings.push((name, npmrc_value(value.trim())));
    }
    Ok(settings)
}

/// The text of a value in an `.npmrc`. In quotes it is JSON, and otherwise it
/// ends at a comment, whose characters a backslash escapes.
fn npmrc_value(value: &str) -> String {
    // Everything else that is JSON is spelled as it is there.
    let json = |text: String| serde_json::from_str(&text).unwrap_or(text);
    let quoted = |quote| value.starts_with(quote) && value.ends_with(quote);
    let text = if quoted('\'') {
        json(value.get(1..value.len() - 1).unwrap_or_default().into())
    } else if quoted('"') {
        json(value.into())
    } else {
        let mut text = String::new();
        let mut chars = value.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                ';' | '#' => break,
                '\\' => text.push(chars.next_if(|c| "\\;#".contains(*c)).unwrap_or(c)),
                _ => text.push(c),
            }
        }
        text.trim().into()
    };
    // pnpm looks for JSON in double quotes once more.
    json(text)
}

/// The name in the `package.json` of the project at `importer`, a path that the
/// lockfile gives. Links are not followed.
fn project_name(src: &Path, importer: &str) -> Result<Option<String>, Failure> {
    let bad = |reason: &str| Failure::Lock(BadLock(format!("project {importer:?} {reason}")));
    let mut path = src.to_owned();
    if importer != "." {
        for part in importer.split('/') {
            if matches!(part, "" | "." | "..") || part.contains(['\\', '\0', ':']) {
                return Err(bad("is outside src"));
            }
            path.push(part);
            if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) {
                return Err(bad("is not a directory of src"));
            }
        }
    }
    let Some(text) = read_text(&path.join(MANIFEST))? else {
        return Err(bad("has no package.json"));
    };
    Ok(manifest(&text)
        .map_err(|err| bad(&err.to_string()))?
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

fn manifest(text: &str) -> serde_json::Result<Value> {
    serde_json::from_str(text.trim_start_matches('\u{feff}'))
}

/// A regular file's text, or nothing if there is no file.
fn read_text(path: &Path) -> Result<Option<String>, Failure> {
    let read = || -> io::Result<Option<String>> {
        match fs::symlink_metadata(path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
            Ok(meta) if !meta.is_file() || meta.len() > MAX_TEXT => {
                return Err(invalid(format!(
                    "{} is not a regular file of up to 16 MiB",
                    path.display()
                )));
            }
            Ok(_) => {}
        }
        fs::read_to_string(path).map(Some)
    };
    read().map_err(|err| Failure::Build(err.into()))
}

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

/// A pnpm store that holds nothing but packages.
struct Store<'a> {
    pnpm: Pnpm,
    tar_names: TarNames,
    /// The directory of the store's own version.
    root: PathBuf,
    scratch: &'a Path,
    /// How many more files packages may have.
    files_left: usize,
}

/// A package's index. The fields are in the order of `jq --sort-keys`.
#[derive(Serialize)]
struct Index {
    files: BTreeMap<String, IndexFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(rename = "requiresBuild")]
    requires_build: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
}

#[derive(Serialize)]
struct IndexFile {
    integrity: String,
    mode: u32,
    size: u64,
}

impl<'a> Store<'a> {
    fn create(root: &Path, scratch: &'a Path, pnpm: Pnpm, tar_names: TarNames) -> io::Result<Self> {
        let root = root.join(match pnpm {
            Pnpm::V9 => "v3",
            Pnpm::V10 => "v10",
        });
        fs::create_dir_all(&root)?;
        if pnpm == Pnpm::V10 {
            // pnpm 10 creates all of these for a new store.
            for kind in ["files", "index"] {
                for byte in 0..=u8::MAX {
                    fs::create_dir_all(root.join(kind).join(format!("{byte:02x}")))?;
                }
            }
        }
        Ok(Self {
            pnpm,
            tar_names,
            root,
            scratch,
            files_left: MAX_ALL_FILES,
        })
    }

    /// Add the files and the index of a package's verified tarball, and return
    /// how much was written, which is an error above `limit`.
    fn add(&mut self, package: &Package, tarball: &Path, limit: u64) -> io::Result<u64> {
        let path = self.scratch.join("tar");
        let size = decompress(tarball, &path, limit.min(MAX_TAR))?;
        let mut tar = fs::File::open(&path)?;
        let entries = tar_entries(&mut tar, size, self.tar_names)?;
        // With pnpm 9 packages with the same tarball share their index, which
        // depends on nothing else.
        let index_path = self.index_path(package)?;
        let new_index = !index_path.try_exists()?;
        self.files_left = self
            .files_left
            .checked_sub(entries.len() + usize::from(new_index))
            .ok_or_else(|| invalid("exceeds the limit for the files of all packages"))?;
        let mut files = BTreeMap::new();
        let mut manifest = Value::Null;
        for (name, entry) in &entries {
            tar.seek(SeekFrom::Start(entry.offset))?;
            let digest = self.add_file((&mut tar).take(entry.size), entry)?;
            files.insert(
                name.clone(),
                IndexFile {
                    integrity: Integrity::Sha512(digest).sri(),
                    mode: entry.mode,
                    size: entry.size,
                },
            );
            if name == "package.json" {
                if entry.size > MAX_TEXT {
                    return Err(invalid("package.json exceeds 16 MiB"));
                }
                tar.seek(SeekFrom::Start(entry.offset))?;
                let mut text = String::new();
                (&mut tar).take(entry.size).read_to_string(&mut text)?;
                manifest = serde_json::from_str(text.trim_start_matches('\u{feff}'))
                    .map_err(|err| invalid(format!("package.json: {err}")))?;
            }
        }
        let requires_build = requires_build(&manifest, files.keys());
        // fixupPhase deletes this key from every object, not just the timestamps.
        files.remove("checkedAt");
        let text = |key: &str| match manifest.get(key) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(invalid(format!("package.json: {key} is not a string"))),
        };
        let index = Index {
            files,
            name: text("name")?,
            requires_build,
            version: text("version")?,
        };
        // jq escapes this character and serde_json does not. Only strings have it.
        let mut json = serde_json::to_string_pretty(&index)?.replace('\x7f', "\\u007f");
        json.push('\n');
        let written = size + json.len() as u64;
        if written > limit {
            return Err(invalid("exceeds the unpacked size limit"));
        }
        if new_index {
            write_file(&index_path, json.as_bytes())?;
        }
        Ok(written)
    }

    /// Store a file under its SHA-512, once for each kind of mode.
    fn add_file(&self, mut contents: impl Read, entry: &TarEntry) -> io::Result<[u8; 64]> {
        let path = self.scratch.join("file");
        let mut file = BufWriter::new(fs::File::create(&path)?);
        let mut hash = Sha512::new();
        let mut buffer = [0; 1 << 16];
        let mut left = entry.size;
        while left > 0 {
            let read = contents.read(&mut buffer)?;
            if read == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            hash.update(&buffer[..read]);
            file.write_all(&buffer[..read])?;
            left -= read as u64;
        }
        file.into_inner().map_err(io::IntoInnerError::into_error)?;
        let digest: [u8; 64] = hash.finalize().into();
        let executable = entry.mode & 0o111 != 0;
        let mut name = hex::encode(digest);
        if executable {
            name.push_str("-exec");
        }
        let files = self.root.join("files").join(&name[..2]);
        fs::create_dir_all(&files)?;
        let stored = files.join(&name[2..]);
        if !stored.try_exists()? {
            super::set_mode(&path, if executable { 0o555 } else { 0o444 })?;
            fs::rename(&path, &stored)?;
        }
        Ok(digest)
    }

    fn index_path(&self, package: &Package) -> io::Result<PathBuf> {
        let digest = hex::encode(package.integrity.digest());
        Ok(match self.pnpm {
            Pnpm::V9 => {
                let dir = self.root.join("files").join(&digest[..2]);
                fs::create_dir_all(&dir)?;
                dir.join(format!("{}-index.json", &digest[2..]))
            }
            // The first half of a SHA-512, then the package with the characters
            // replaced that some file systems do not allow in a name.
            Pnpm::V10 => self.root.join("index").join(&digest[..2]).join(format!(
                "{}-{}.json",
                &digest[2..digest.len().min(64)],
                package.id.replace('/', "+")
            )),
        })
    }
}

/// Whether pnpm has to run something to install the package.
fn requires_build<'f>(manifest: &Value, mut files: impl Iterator<Item = &'f String>) -> bool {
    let script = |name: &str| {
        let script = manifest
            .get("scripts")
            .and_then(|scripts| scripts.get(name));
        !matches!(script, None | Some(Value::Null | Value::Bool(false)))
            && script.and_then(Value::as_str) != Some("")
            && script.and_then(Value::as_f64) != Some(0.0)
    };
    ["preinstall", "install", "postinstall"]
        .into_iter()
        .any(script)
        || files.any(|name| {
            name == "binding.gyp" || name.starts_with(".hooks/") || name.starts_with(".hooks\\")
        })
}

/// Write the tar archive in `tarball`, which may be compressed, to `path`.
fn decompress(tarball: &Path, path: &Path, limit: u64) -> io::Result<u64> {
    let mut input = BufReader::new(fs::File::open(tarball)?);
    let mut output = fs::File::create(path)?;
    let mut size = 0;
    let mut copy = |input: &mut dyn Read| {
        size += io::copy(&mut input.take(limit - size + 1), &mut output)?;
        if size > limit {
            return Err(invalid("exceeds the unpacked size limit"));
        }
        Ok(())
    };
    let is_gzip = |input: &mut BufReader<fs::File>| {
        input
            .fill_buf()
            .map(|bytes| bytes.starts_with(&[0x1f, 0x8b]))
    };
    if !is_gzip(&mut input)? {
        copy(&mut input)?;
    }
    // There may be several members. Other bytes after one are ignored.
    while is_gzip(&mut input)? {
        copy(&mut GzDecoder::new(&mut input))?;
    }
    Ok(size)
}

/// Where a file's contents are in a tar archive.
#[derive(Debug, PartialEq, Eq)]
struct TarEntry {
    offset: u64,
    size: u64,
    /// The mode field as written, which may include the file type.
    mode: u32,
}

/// The files of an npm package's tar archive of `len` bytes, by the names pnpm
/// gives them. Links and directories are not files, except hard links, which
/// pnpm takes for files. Of files with the same name the last one counts.
fn tar_entries(
    tar: &mut fs::File,
    len: u64,
    names: TarNames,
) -> io::Result<BTreeMap<String, TarEntry>> {
    let mut files = BTreeMap::new();
    let mut names_len = 0;
    let mut long_name: Option<String> = None;
    let mut pax_name: Option<String> = None;
    let mut pax_size = None;
    let mut at = 0;
    let mut count = 0;
    while at < len {
        let mut header = [0u8; 512];
        tar.seek(SeekFrom::Start(at))?;
        // An archive ends with an empty block.
        tar.read_exact(&mut header[..1])?;
        if header[0] == 0 {
            break;
        }
        tar.read_exact(&mut header[1..])?;
        let sum: u64 = header[..148]
            .iter()
            .chain(&header[156..])
            .map(|&byte| u64::from(byte))
            .sum::<u64>()
            + 8 * u64::from(b' ');
        if octal(&header[148..156])? != sum {
            return Err(invalid("invalid tar header checksum"));
        }
        let mut size = match pax_size.take() {
            Some(size) => size,
            None => octal(&header[124..136])?,
        };
        let (name, slash) = match long_name.take().or_else(|| pax_name.take()) {
            Some(name) => (strip_root(&name).to_owned(), name.ends_with('/')),
            None => header_name(&header)?,
        };
        let mut kind = header[156];
        if names.directories {
            if matches!(kind, 0 | b'0') && slash {
                kind = b'5';
            }
            if kind == b'5' {
                size = 0;
            }
        }
        let offset = at + 512;
        if size > len - offset.min(len) {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        at = offset + size.next_multiple_of(512);
        count += 1;
        if count > MAX_FILES {
            return Err(invalid(format!("more than {MAX_FILES} tar entries")));
        }
        let mut extension = || {
            if size > MAX_TEXT {
                return Err(invalid("tar extension exceeds 16 MiB"));
            }
            let mut text = String::new();
            tar.take(size).read_to_string(&mut text)?;
            Ok(text)
        };
        match kind {
            0 | b'0' | b'1' => {
                let mode = u32::try_from(octal(&header[100..108])?)
                    .map_err(|_| invalid("invalid tar mode"))?;
                let name = file_name(name, names)?;
                names_len += name.len();
                if names_len > MAX_NAMES {
                    return Err(invalid("tar entry names exceed 32 MiB"));
                }
                files.insert(name, TarEntry { offset, size, mode });
            }
            b'2' | b'5' => {}
            b'x' => {
                for (key, value) in pax_records(&extension()?)? {
                    match key.as_str() {
                        "path" => pax_name = Some(value),
                        "size" => {
                            let size = value.parse();
                            pax_size = Some(size.map_err(|_| invalid("invalid pax size"))?);
                        }
                        _ => {}
                    }
                }
            }
            b'g' => {
                if pax_records(&extension()?)?
                    .iter()
                    .any(|(key, _)| matches!(key.as_str(), "path" | "size"))
                {
                    return Err(invalid("unexpected global pax record"));
                }
            }
            b'L' => {
                let text = extension()?;
                let text = text.split('\0').next().unwrap_or_default();
                long_name = Some(text.to_owned());
            }
            kind => return Err(invalid(format!("unsupported tar entry type {kind}"))),
        }
        // pnpm ignores an empty name from an extension. Before `directories` it
        // looks at what is left without the first directory.
        let used = |name: &String| {
            let name = name.as_str();
            !(if names.directories {
                name
            } else {
                strip_root(name)
            })
            .is_empty()
        };
        long_name = long_name.filter(used);
        pax_name = pax_name.filter(used);
    }
    Ok(files)
}

/// The path of a tar extension after the first directory, which no pnpm ends at
/// a backslash.
fn strip_root(path: &str) -> &str {
    path.split_once('/').map_or(path, |(_, rest)| rest)
}

/// The name in a tar header without the first directory, which a backslash can
/// also end, and whether its name field ends with a slash.
fn header_name(header: &[u8; 512]) -> io::Result<(String, bool)> {
    let field = |bytes: &[u8]| {
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        std::str::from_utf8(&bytes[..end])
            .map(str::to_owned)
            .map_err(|_| invalid("tar entry name is not UTF-8"))
    };
    let name = field(&header[..100])?;
    let slash = name.ends_with('/');
    let prefix = field(&header[345..500])?;
    let name = match prefix.split_once(['/', '\\']) {
        Some((_, rest)) if !rest.is_empty() => format!("{rest}/{name}"),
        None if prefix.is_empty() => name
            .split_once(['/', '\\'])
            .map_or(name.clone(), |(_, rest)| rest.to_owned()),
        _ => name,
    };
    Ok((name, slash))
}

/// The name pnpm records for a file.
fn file_name(mut name: String, names: TarNames) -> io::Result<String> {
    if names.backslashes && (name.contains("./") || name.contains(".\\")) {
        name = name.replace('\\', "/");
    }
    // The part after a last slash stays empty.
    if name.contains("./") && !name.ends_with('/') {
        let mut parts = Vec::new();
        for part in name.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                part => parts.push(part),
            }
        }
        name = parts.join("/");
    }
    let name = name.replace("//", "/");
    if name.is_empty() || name.ends_with('/') || name.contains(|c: char| c.is_ascii_control()) {
        return Err(invalid(format!("unsupported tar entry name {name:?}")));
    }
    Ok(name)
}

/// An octal number, which spaces or NULs may precede and end.
fn octal(field: &[u8]) -> io::Result<u64> {
    let text = field.trim_ascii();
    let start = text.iter().position(|&b| b != 0).unwrap_or(text.len());
    let text = &text[start..];
    let end = text
        .iter()
        .position(|b| matches!(b, 0 | b' '))
        .unwrap_or(text.len());
    text[..end].iter().try_fold(0u64, |value, &digit| {
        if !(b'0'..=b'7').contains(&digit) || value >> 60 != 0 {
            return Err(invalid("invalid number in a tar header"));
        }
        Ok(value * 8 + u64::from(digit - b'0'))
    })
}

/// The `<length> <key>=<value>` records of a pax header.
fn pax_records(mut text: &str) -> io::Result<Vec<(String, String)>> {
    let mut records = Vec::new();
    while !text.is_empty() {
        let record = text
            .split_once(' ')
            .and_then(|(digits, _)| {
                let len = digits.parse().ok()?;
                let record = text.get(digits.len() + 1..len)?;
                text = text.get(len..)?;
                record.strip_suffix('\n')?.split_once('=')
            })
            .ok_or_else(|| invalid("invalid pax record"))?;
        records.push((record.0.to_owned(), record.1.to_owned()));
    }
    Ok(records)
}

/// A tar archive as `tar --format=posix --sort=name` writes it, with the
/// options of `fixupPhase`.
struct Archive<W> {
    out: W,
    written: u64,
}

impl<W: Write> Archive<W> {
    /// GNU tar writes records of 20 blocks.
    const RECORD: u64 = 20 * 512;

    fn new(out: W) -> Self {
        Self { out, written: 0 }
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.written += bytes.len() as u64;
        self.out.write_all(bytes)
    }

    /// Fill the last block, or the last record, with zeros.
    fn pad(&mut self, unit: u64) -> io::Result<()> {
        let zeros = self.written.next_multiple_of(unit) - self.written;
        self.write(&vec![0; zeros as usize])
    }

    fn finish(mut self) -> io::Result<W> {
        self.write(&[0; 1024])?;
        self.pad(Self::RECORD)?;
        Ok(self.out)
    }

    /// Move the files in the directory at `path` into the archive, where its
    /// `name` ends with a slash. Their space is then free for the archive.
    fn directory(&mut self, path: &Path, name: &str) -> io::Result<()> {
        self.header(name, 0o555, b'5', 0)?;
        let mut entries = fs::read_dir(path)?
            .map(|entry| {
                let entry = entry?;
                let name = entry.file_name().into_string();
                let name = name.map_err(|_| invalid("store name is not UTF-8"))?;
                Ok((name, entry))
            })
            .collect::<io::Result<Vec<_>>>()?;
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (entry_name, entry) in entries {
            let name = format!("{name}{entry_name}");
            if entry.file_type()?.is_dir() {
                self.directory(&entry.path(), &format!("{name}/"))?;
                continue;
            }
            let mut file = fs::File::open(entry.path())?;
            let size = file.metadata()?.len();
            let executable = name.ends_with("-exec");
            self.header(&name, if executable { 0o555 } else { 0o444 }, b'0', size)?;
            let copied = io::copy(&mut (&mut file).take(size), &mut self.out)?;
            if copied != size {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.written += size;
            self.pad(512)?;
            fs::remove_file(entry.path())?;
        }
        Ok(())
    }

    fn header(&mut self, name: &str, mode: u32, kind: u8, size: u64) -> io::Result<()> {
        if name.len() > 100 {
            let (dir, file) = name
                .trim_end_matches('/')
                .rsplit_once('/')
                .ok_or_else(|| invalid("store path is too long"))?;
            // The length of a record counts its own digits.
            let rest = format!(" path={name}\n");
            let mut len = rest.len();
            while len != rest.len() + len.to_string().len() {
                len = rest.len() + len.to_string().len();
            }
            let record = format!("{len}{rest}");
            self.block(
                &format!("{dir}/PaxHeaders/{file}"),
                0o644,
                b'x',
                record.len() as u64,
            )?;
            self.write(record.as_bytes())?;
            self.pad(512)?;
        }
        self.block(name, mode, kind, size)
    }

    fn block(&mut self, name: &str, mode: u32, kind: u8, size: u64) -> io::Result<()> {
        if size >> 33 != 0 {
            return Err(invalid("store file exceeds 8 GiB"));
        }
        let mut header = [0u8; 512];
        let name = &name.as_bytes()[..name.len().min(100)];
        header[..name.len()].copy_from_slice(name);
        let mut field = |at: usize, text: &str| {
            header[at..at + text.len()].copy_from_slice(text.as_bytes());
        };
        field(100, &format!("{mode:07o}"));
        field(108, "0000000");
        field(116, "0000000");
        field(124, &format!("{size:011o}"));
        field(136, &format!("{:011o}", SOURCE_DATE_EPOCH));
        field(148, "        ");
        field(257, "ustar\x0000");
        header[156] = kind;
        let sum: u32 = header.iter().map(|&byte| u32::from(byte)).sum();
        header[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        self.write(&header)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = "44444444444444444444444444444444-source";
    /// What a `fixupPhase` for a store archive needs at least.
    const NEEDED: [&str; 2] = [
        r#"jq --sort-keys "del(.. | .checkedAt?)" $f | sponge $f"#,
        r#"--zstd -cf $out/pnpm-store.tar.zst ."#,
    ];

    fn parse_fixup(version: &str, lines: &[&str]) -> Result<Recipe, String> {
        let attr = |key: &str, value: &str| (key.to_owned(), value.to_owned());
        let env = BTreeMap::from([
            attr("dontBuild", "1"),
            attr("dontConfigure", "1"),
            attr("fetcherVersion", "3"),
            attr("fixupPhase", &lines.join("\n")),
            attr("src", &format!("{STORE}{SRC}")),
        ]);
        let attrs = Attributes {
            env: &env,
            structured: None,
        };
        let inputs = BTreeSet::from([Input::Source(SRC.into())]);
        parse(&attrs, version, "", Method::Nar, &inputs, &BTreeMap::new())
    }

    fn tar(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
        let mut tar = Archive::new(Vec::new());
        for (name, kind, contents) in entries {
            tar.block(name, 0o644, *kind, contents.len() as u64)
                .unwrap();
            tar.write(contents).unwrap();
            tar.pad(512).unwrap();
        }
        tar.finish().unwrap()
    }

    #[test]
    fn bounds_the_names_of_a_package() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tar");
        let long = |byte: u8| [b"package/", vec![byte; 15 << 20].as_slice()].concat();
        let (a, b, c) = (long(b'a'), long(b'b'), long(b'c'));
        let mut entries: Vec<(&str, u8, &[u8])> = Vec::new();
        for name in [&a, &b, &c] {
            entries.push(("././@LongLink", b'L', name));
            entries.push(("package/file", b'0', b""));
        }
        let read = |entries: &[(&str, u8, &[u8])]| {
            fs::write(&path, tar(entries)).unwrap();
            let len = fs::metadata(&path).unwrap().len();
            tar_entries(
                &mut fs::File::open(&path).unwrap(),
                len,
                TarNames::default(),
            )
        };
        assert_eq!(read(&entries[..4]).unwrap().len(), 2);
        let error = read(&entries).unwrap_err();
        assert_eq!(error.to_string(), "tar entry names exceed 32 MiB");
    }

    /// jq 1.7 to 1.8.1 write these characters the same way.
    #[test]
    fn writes_an_index_as_jq_does() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = "{\"name\": \"a\\u007f\\b\\f\\u001f\\/é\\u2028\", \"version\": \"1\x7f\"}";
        let tarball = dir.path().join("tarball");
        fs::write(
            &tarball,
            tar(&[("package/package.json", b'0', manifest.as_bytes())]),
        )
        .unwrap();
        let root = dir.path().join("store");
        let mut store = Store::create(&root, dir.path(), Pnpm::V10, TarNames::default()).unwrap();
        let package = Package {
            id: "a@1".into(),
            url: String::new(),
            integrity: Integrity::Sha512([0; 64]),
        };
        store.add(&package, &tarball, u64::MAX).unwrap();
        let index = fs::read_to_string(store.index_path(&package).unwrap()).unwrap();
        let (_, fields) = index.split_once("\n  },\n").unwrap();
        assert_eq!(
            fields,
            "  \"name\": \"a\\u007f\\b\\f\\u001f/é\u{2028}\",\n  \"requiresBuild\": false,\n  \"version\": \"1\\u007f\"\n}\n"
        );
    }

    /// The expected names are those in the store of each of these pnpm releases
    /// after it added such a tarball.
    #[test]
    fn names_files_as_each_pnpm_does() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tar");
        let [sort, archive] = NEEDED;
        let fixup = [r"rm -rf $storePath/{v3,v10}/projects", sort, archive];
        let names = |version: &str, entries: &[(&str, u8, &[u8])]| {
            let Kind::PnpmDeps(deps) = parse_fixup(version, &fixup).unwrap().kind else {
                panic!("not a pnpm store");
            };
            fs::write(&path, tar(entries)).unwrap();
            let len = fs::metadata(&path).unwrap().len();
            let entries = tar_entries(&mut fs::File::open(&path).unwrap(), len, deps.tar_names);
            entries
                .map(|files| files.into_keys().collect::<Vec<_>>())
                .map_err(|error| error.to_string())
        };
        let ok = |names: &[&str]| Ok(names.iter().map(|&name| name.to_owned()).collect());
        let refused = |name: &str| Err(format!("unsupported tar entry name {name:?}"));

        let header: &[(&str, u8, &[u8])] = &[
            (r"package/dir\.\c", b'0', b"c"),
            (r"package/e\..\f", b'0', b"f"),
            (r"package/g\h", b'0', b"h"),
            (r"package/i\j/./k", b'0', b"k"),
            (r"package\m", b'0', b"m"),
            ("package/hard", b'1', b""),
        ];
        let long: &[(&str, u8, &[u8])] = &[
            ("././@LongLink", b'L', br"package\sub/n"),
            ("package/x", b'0', b"n"),
            ("././@LongLink", b'L', br"package\o"),
            ("package/x", b'0', b"o"),
            ("././@LongLink", b'L', br"package/p\.\q"),
            ("package/x", b'0', b"q"),
            ("package/pax", b'x', b"22 path=package\\sub/r\n"),
            ("package/x", b'0', b"r"),
        ];
        let slash: &[(&str, u8, &[u8])] = &[("package/dir/", b'0', b""), ("package/z", b'0', b"z")];
        let dot: &[(&str, u8, &[u8])] = &[("package/dir/./", b'0', b""), ("package/z", b'0', b"z")];
        for version in ["9.0.6", "9.15.9", "10.0.0", "10.28.0"] {
            assert_eq!(
                names(version, header),
                ok(&[r"dir\.\c", r"e\..\f", r"g\h", "hard", r"i\j/k", "m"])
            );
            assert_eq!(
                names(version, long),
                ok(&["n", r"p\.\q", r"package\o", "r"])
            );
        }
        for version in ["10.28.1", "10.34.9", "10.34.10"] {
            assert_eq!(
                names(version, header),
                ok(&["dir/c", "f", r"g\h", "hard", "i/j/k", "m"])
            );
            assert_eq!(names(version, long), ok(&["n", "p/q", r"package\o", "r"]));
        }
        // Until 10.34.9 the store has files with these names.
        for version in ["9.15.9", "10.34.9"] {
            assert_eq!(names(version, slash), refused("dir/"));
            assert_eq!(names(version, dot), refused("dir/./"));
        }
        assert_eq!(names("10.34.10", slash), ok(&["z"]));
        assert_eq!(names("10.34.10", dot), ok(&["z"]));

        // Only 10.34.10 ignores the size of a directory.
        let mut sized = Archive::new(Vec::new());
        sized.block("package/dir/", 0o755, b'5', 512).unwrap();
        sized.block("package/z", 0o644, b'0', 0).unwrap();
        fs::write(&path, sized.finish().unwrap()).unwrap();
        let len = fs::metadata(&path).unwrap().len();
        for (directories, count) in [(false, 0), (true, 1)] {
            let names = TarNames {
                directories,
                ..TarNames::default()
            };
            let files = tar_entries(&mut fs::File::open(&path).unwrap(), len, names);
            assert_eq!(files.unwrap().len(), count);
        }

        // No name leaves the package.
        let outside: &[(&str, u8, &[u8])] = &[(r"package/..\..\.\a", b'0', b"")];
        assert_eq!(names("10.28.1", outside), ok(&["a"]));
    }

    #[test]
    fn counts_indexes_and_frees_what_is_in_the_archive() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        fs::create_dir(&root).unwrap();
        let mut store = Store::create(&root, dir.path(), Pnpm::V10, TarNames::default()).unwrap();
        let tarball = dir.path().join("tarball");
        let bytes = tar(&[
            ("package/package.json", b'0', b"{}"),
            ("package/a", b'0', b"a"),
        ]);
        fs::write(&tarball, &bytes).unwrap();
        let package = Package {
            id: "a@1.0.0".into(),
            url: String::new(),
            integrity: Integrity::Sha512([1; 64]),
        };
        // Enough for the files, but not for their index.
        let error = store
            .add(&package, &tarball, bytes.len() as u64 + 1)
            .unwrap_err();
        assert_eq!(error.to_string(), "exceeds the unpacked size limit");
        let written = store.add(&package, &tarball, MAX_UNPACKED).unwrap();
        let index = fs::read(store.index_path(&package).unwrap()).unwrap();
        assert_eq!(written, (bytes.len() + index.len()) as u64);

        fn files(dir: &Path) -> usize {
            let entries = fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().path());
            entries
                .map(|path| if path.is_dir() { files(&path) } else { 1 })
                .sum()
        }
        assert_eq!(files(&root), 3);
        let mut archive = Archive::new(Vec::new());
        archive.directory(&root, "./").unwrap();
        assert!(archive.finish().unwrap().len() > bytes.len());
        assert_eq!(files(&root), 0);
    }

    #[test]
    fn bounds_the_files_of_all_packages() {
        let dir = tempfile::tempdir().unwrap();
        let mut store =
            Store::create(dir.path(), dir.path(), Pnpm::V9, TarNames::default()).unwrap();
        assert_eq!(store.files_left, MAX_ALL_FILES);
        // The package has two files and an index.
        store.files_left = 5;
        let tarball = dir.path().join("tarball");
        fs::write(
            &tarball,
            tar(&[
                ("package/package.json", b'0', b"{}"),
                ("package/a", b'0', b"a"),
            ]),
        )
        .unwrap();
        let mut add = |byte| {
            let package = Package {
                id: "a@1.0.0".into(),
                url: String::new(),
                integrity: Integrity::Sha512([byte; 64]),
            };
            store.add(&package, &tarball, MAX_UNPACKED)
        };
        add(1).unwrap();
        // The same tarball again adds no index.
        add(1).unwrap();
        // The limit is not one for each package.
        let error = add(2).unwrap_err();
        assert_eq!(
            error.to_string(),
            "exceeds the limit for the files of all packages"
        );
    }

    #[test]
    fn accepts_a_fixup_phase_that_removes_the_temporary_directories() {
        let removals: Vec<&str> = FIXUP_LINES
            .iter()
            .copied()
            .filter(|line| line.ends_with("/tmp"))
            .collect();
        assert_eq!(removals.len(), 4);
        for removal in removals {
            let [sort, archive] = NEEDED;
            parse_fixup("10.26.1", &[removal, sort, archive]).unwrap();
            // The same command on anything else in the store or outside it.
            for (from, to) in [("/tmp", "/files"), ("/tmp", "/tmp $src"), ("/tmp", "")] {
                let other = removal.replace(from, to);
                let error = parse_fixup("10.26.1", &[&other, sort, archive]).err();
                let expected = format!("unsupported fetchPnpmDeps fixupPhase: {other}");
                assert_eq!(error, Some(expected));
            }
        }
    }

    #[test]
    fn refuses_every_fixup_line_that_is_not_known() {
        let [sort, archive] = NEEDED;
        for known in FIXUP_LINES {
            let known = known.replace("@v@", "3");
            parse_fixup("10.26.1", &[&known, sort, archive]).unwrap();
            for other in [format!("{known} x"), format!("x {known}")] {
                let error = parse_fixup("10.26.1", &[sort, &other, archive]).err();
                let expected = format!("unsupported fetchPnpmDeps fixupPhase: {other}");
                assert_eq!(error, Some(expected));
            }
        }
    }
}
