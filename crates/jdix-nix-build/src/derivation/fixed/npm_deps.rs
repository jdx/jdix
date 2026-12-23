//! Native realization of nixpkgs' `fetchNpmDeps` fixed-output derivation
//! (`*-npm-deps.drv`), without running a builder or giving any sandbox network
//! access.
//!
//! `prefetch-npm-deps $srcLockfile $out` copies the lockfile to
//! `$out/package-lock.json` and stores every registry tarball it names in an npm
//! cache under `$out/_cacache`: the tarball itself in `content-v2`, addressed by
//! its lockfile integrity, and one `index-v5` entry for its URL. Nothing else
//! decides the output of fetcher version 1, so each tarball is checked against
//! its integrity here and the caller checks the NAR hash of the whole directory
//! against the derivation's pinned `outputHash`.

use super::{
    Json, Kind, Method, Recipe, STDENV_HOOKS, STORE, SourceInput, check_name, decode, downloadable,
    file_digest, set_mode, source_directory, source_input, stdenv_script,
};
use crate::derivation::store::Pool;
use crate::{BuildError, Input};
use BuildError::{Invalid, Unsupported};
use jdix_core::redact;
use serde::Serialize;
use serde_json::{Map, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

const PACKAGE_LOCK: &str = "package-lock.json";
const SHRINKWRAP: &str = "npm-shrinkwrap.json";

/// The `buildPhase`s nixpkgs' `fetchNpmDeps` has generated for fetcher version
/// 1, without surrounding blank space, with the lockfiles each one looks for.
/// The last one also passes the pinned hash to the tool, in place of `@hash@`,
/// which only prints it.
const BUILD_PHASES: [(&str, &[&str]); 4] = [
    (
        r#"runHook preBuild

if [[ ! -f package-lock.json ]]; then
  echo
  echo "ERROR: The package-lock.json file does not exist!"
  echo
  echo "package-lock.json is required to make sure that npmDepsHash doesn't change"
  echo "when packages are updated on npm."
  echo
  echo "Hint: You can use the patches attribute to add a package-lock.json manually to the build."
  echo

  exit 1
fi

prefetch-npm-deps package-lock.json $out

runHook postBuild"#,
        &[PACKAGE_LOCK],
    ),
    (
        r#"runHook preBuild

if [[ ! -e package-lock.json ]]; then
  echo
  echo "ERROR: The package-lock.json file does not exist!"
  echo
  echo "package-lock.json is required to make sure that npmDepsHash doesn't change"
  echo "when packages are updated on npm."
  echo
  echo "Hint: You can copy a vendored package-lock.json file via postPatch."
  echo

  exit 1
fi

prefetch-npm-deps package-lock.json $out

runHook postBuild"#,
        &[PACKAGE_LOCK],
    ),
    (
        r#"runHook preBuild

if [[ -f npm-shrinkwrap.json ]]; then
  local -r srcLockfile="npm-shrinkwrap.json"
elif [[ -f package-lock.json ]]; then
  local -r srcLockfile="package-lock.json"
else
  echo
  echo "ERROR: No lock file!"
  echo
  echo "package-lock.json or npm-shrinkwrap.json is required to make sure"
  echo "that npmDepsHash doesn't change when packages are updated on npm."
  echo
  echo "Hint: You can copy a vendored package-lock.json file via postPatch."
  echo

  exit 1
fi

prefetch-npm-deps $srcLockfile $out

runHook postBuild"#,
        &[SHRINKWRAP, PACKAGE_LOCK],
    ),
    (
        r#"runHook preBuild

if [[ -f npm-shrinkwrap.json ]]; then
  local -r srcLockfile="npm-shrinkwrap.json"
elif [[ -f package-lock.json ]]; then
  local -r srcLockfile="package-lock.json"
else
  echo
  echo "ERROR: No lock file!"
  echo
  echo "package-lock.json or npm-shrinkwrap.json is required to make sure"
  echo "that npmDepsHash doesn't change when packages are updated on npm."
  echo
  echo "Hint: You can copy a vendored package-lock.json file via postPatch."
  echo

  exit 1
fi

outputHash="@hash@" prefetch-npm-deps $srcLockfile $out

runHook postBuild"#,
        &[SHRINKWRAP, PACKAGE_LOCK],
    ),
];

/// Maximum lockfile size read from `src`.
const MAX_LOCK: u64 = 16 << 20;
/// Maximum number of opening brackets and braces in a lockfile, since an object or
/// array takes much more memory than its text. The densest lockfile of a large
/// project would have half of this in 16 MiB.
pub(super) const MAX_COLLECTIONS: usize = 1 << 18;
/// Maximum size of one package tarball.
pub(super) const MAX_TARBALL: u64 = 256 << 20;
/// Maximum aggregate size of all tarballs in one output.
pub(super) const MAX_TOTAL: u64 = 1 << 30;
/// Maximum number of distinct tarball URLs in one lockfile.
pub(super) const MAX_PACKAGES: usize = 10_000;

/// A bound `src` input and how `fetchNpmDeps` reads its lockfile.
#[derive(Clone, Debug)]
pub(super) struct NpmDeps {
    /// Declared input providing `src`.
    pub(super) src: SourceInput,
    /// Lockfile names to try in the root of `src`, in order.
    lockfiles: &'static [&'static str],
    /// `forceEmptyCache`: a lockfile without any tarball is not an error.
    allow_empty: bool,
}

/// A derivation's attributes as its builder sees them: environment variables,
/// or structured attributes with a nested `env` of exported variables.
pub(super) struct Attributes<'a> {
    pub(super) env: &'a BTreeMap<String, String>,
    pub(super) structured: Option<&'a Map<String, Value>>,
}

impl Attributes<'_> {
    fn text(key: &str, value: Option<&Value>) -> Result<String, String> {
        Ok(match value {
            None | Some(Value::Null | Value::Bool(false)) => String::new(),
            Some(Value::Bool(true)) => "1".into(),
            Some(Value::String(text)) => text.clone(),
            Some(Value::Number(number)) => number.to_string(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| item.as_str().ok_or(()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|()| format!("{key} is not a list of strings"))?
                .join(" "),
            Some(Value::Object(fields)) if fields.is_empty() => String::new(),
            Some(Value::Object(_)) => return Err(format!("{key} is not a string")),
        })
    }

    /// The nested `env` of structured attributes, or nothing without one.
    fn nested(&self) -> Result<Option<&Map<String, Value>>, String> {
        match self.structured.and_then(|attrs| attrs.get("env")) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Object(env)) => Ok(Some(env)),
            Some(_) => Err("env is not an object".into()),
        }
    }

    /// The names of the variables a derivation exports.
    pub(super) fn exported_keys(&self) -> impl Iterator<Item = &str> {
        let nested = self.structured.map(|attrs| attrs.get("env"));
        let nested = nested.flatten().and_then(Value::as_object);
        let plain = self.structured.is_none().then_some(self.env);
        let plain = plain.into_iter().flat_map(BTreeMap::keys);
        plain
            .chain(nested.into_iter().flat_map(Map::keys))
            .map(String::as_str)
    }

    /// An exported variable, or nothing if it is unset.
    pub(super) fn exported(&self, key: &str) -> Result<String, String> {
        let Some(attrs) = self.structured else {
            return Ok(self.env.get(key).cloned().unwrap_or_default());
        };
        let value = self.nested()?.and_then(|env| env.get(key));
        // Bash does not export an array, whatever is assigned to it.
        if value.is_some() && matches!(attrs.get(key), Some(Value::Array(_) | Value::Object(_))) {
            return Err(format!("{key} is both a list and in env"));
        }
        Self::text(key, value)
    }

    /// A shell variable of the builder, exported or not. nixpkgs' setup script
    /// exports the nested `env` over structured attributes of the same name. For
    /// a list, which is a Bash array, that replaces only the first element.
    pub(super) fn get(&self, key: &str) -> Result<String, String> {
        let attribute = self.structured.and_then(|attrs| attrs.get(key));
        let Some(value) = self.nested()?.and_then(|env| env.get(key)) else {
            return match attribute {
                Some(value) => Self::text(key, Some(value)),
                None => self.exported(key),
            };
        };
        let first = Self::text(key, Some(value))?;
        match attribute {
            Some(Value::Array(items)) if items.len() > 1 => {
                let mut items = items.clone();
                items[0] = Value::String(first);
                Self::text(key, Some(&Value::Array(items)))
            }
            Some(Value::Object(fields)) if !fields.is_empty() => {
                Err(format!("{key} is both a set and in env"))
            }
            _ => Ok(first),
        }
    }

    pub(super) fn flag(&self, key: &str) -> Result<bool, String> {
        match self.get(key)?.as_str() {
            "" => Ok(false),
            "1" => Ok(true),
            _ => Err(format!("{key} is not a boolean")),
        }
    }
}

/// Recognize nixpkgs' `fetchNpmDeps`, with or without structured attributes: a
/// stdenv derivation with `prefetch-npm-deps` among its `nativeBuildInputs` and
/// in its `buildPhase`. Anything that could alter the lockfile or `$out` then
/// fails closed.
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
    let has_tool = attrs
        .get("nativeBuildInputs")
        .ok()?
        .split_ascii_whitespace()
        .filter_map(|path| path.strip_prefix(STORE))
        .any(|name| {
            check_name(name).is_ok()
                && (name.ends_with("-prefetch-npm-deps") || name.contains("-prefetch-npm-deps-"))
        });
    let phase = attrs.get("buildPhase").ok()?;
    (has_tool && phase.contains("prefetch-npm-deps"))
        .then(|| parse(&attrs, &phase, method, inputs, input_outputs))
}

fn parse(
    attrs: &Attributes<'_>,
    phase: &str,
    method: Method,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Result<Recipe, String> {
    if method != Method::Nar {
        return Err("fetchNpmDeps requires a recursive output".into());
    }
    let hash = attrs.get("outputHash")?;
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"+/=:-".contains(&b);
    let lockfiles = BUILD_PHASES
        .iter()
        .find(|(known, _)| {
            phase.trim() == known.replace("@hash@", &hash)
                && (hash.bytes().all(plain) || !known.contains("@hash@"))
        })
        .map(|(_, lockfiles)| *lockfiles)
        .ok_or("unsupported fetchNpmDeps buildPhase")?;
    if !attrs.flag("dontInstall")? {
        return Err("fetchNpmDeps requires dontInstall".into());
    }
    for key in ["dontUnpack", "dontBuild", "doCheck", "doInstallCheck"] {
        if attrs.flag(key)? {
            return Err(format!("fetchNpmDeps {key} is unsupported"));
        }
    }
    for key in STDENV_HOOKS {
        if !attrs.get(key)?.is_empty() {
            return Err(format!("fetchNpmDeps {key} is unsupported"));
        }
    }
    // Version 2 also stores registry metadata, which changes with every release
    // of a package and which the lockfile has no hash for.
    for key in ["NPM_FETCHER_VERSION", "NPM_CACHE_VERSION"] {
        match attrs.exported(key)?.as_str() {
            "" | "1" => {}
            version => return Err(format!("fetchNpmDeps fetcherVersion {version}")),
        }
    }
    if !matches!(
        attrs.exported("NIX_NPM_REGISTRY_OVERRIDES")?.as_str(),
        "" | "{}"
    ) {
        return Err("fetchNpmDeps npmRegistryOverrides is unsupported".into());
    }
    let src = source_input(source_directory(&attrs.get("src")?), inputs, input_outputs)
        .ok_or("fetchNpmDeps requires src among the inputs")?;
    Ok(Recipe {
        urls: Vec::new(),
        mirrors: None,
        kind: Kind::NpmDeps(NpmDeps {
            src,
            lockfiles,
            allow_empty: !attrs.exported("FORCE_EMPTY_CACHE")?.is_empty(),
        }),
        fallback: false,
    })
}

/// The hash a lockfile pins a tarball with.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Integrity {
    Sha1([u8; 20]),
    Sha512([u8; 64]),
}

impl Integrity {
    /// The strongest hash of a lockfile's `integrity`, a list separated by blank
    /// space. As in `prefetch-npm-deps`, only SHA-1 and SHA-512 are known.
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let mut best: Option<Self> = None;
        for word in text.split_ascii_whitespace() {
            let hash = match word.split_once('-') {
                Some(("sha1", digest)) => decode(digest).map(Self::Sha1),
                Some(("sha512", digest)) => decode(digest).map(Self::Sha512),
                _ => None,
            }
            .ok_or_else(|| format!("unsupported integrity {word:?}"))?;
            best = Some(match best {
                None => hash,
                Some(best) => best.stronger(hash)?,
            });
        }
        best.ok_or_else(|| "empty integrity".into())
    }

    fn algo(&self) -> &'static str {
        match self {
            Self::Sha1(_) => "sha1",
            Self::Sha512(_) => "sha512",
        }
    }

    pub(super) fn digest(&self) -> &[u8] {
        match self {
            Self::Sha1(digest) => digest,
            Self::Sha512(digest) => digest,
        }
    }

    /// The preferred one of two hashes of the same tarball. Two different ones
    /// from the same algorithm cannot both be right.
    pub(super) fn stronger(self, other: Self) -> Result<Self, String> {
        if self.algo() == other.algo() && self != other {
            return Err(format!("conflicting {} integrity values", self.algo()));
        }
        Ok(self.max(other))
    }

    pub(super) fn sri(&self) -> String {
        use base64::prelude::*;
        format!("{}-{}", self.algo(), BASE64_STANDARD.encode(self.digest()))
    }

    pub(super) fn matches(&self, file: &mut fs::File) -> io::Result<bool> {
        Ok(match self {
            Self::Sha1(digest) => file_digest::<Sha1>(file)?[..] == digest[..],
            Self::Sha512(digest) => file_digest::<Sha512>(file)?[..] == digest[..],
        })
    }
}

/// Realize a `fetchNpmDeps` directory at `out_path`.
pub(super) fn realize(
    drv: &str,
    deps: &NpmDeps,
    pool: &Pool,
    out_path: &Path,
    upstream: &mut super::Upstream<'_>,
) -> Result<(), BuildError> {
    let failed = |reason: String| BuildError::Fixed {
        drv: drv.to_owned(),
        reason,
    };
    let object = pool
        .get(&deps.src.name)
        .ok_or_else(|| Invalid(format!("missing npm-deps src {STORE}{}", deps.src.name)))?;
    if !fs::symlink_metadata(&object.path)?.is_dir() {
        return Err(Unsupported(format!(
            "fixed-output derivation {drv}: fetchNpmDeps requires a directory src"
        )));
    }
    let lock = read_lock(&object.path, deps.lockfiles, drv)?;
    let tarballs = tarballs(&lock).map_err(|error| match error {
        LockError::Unsupported(reason) => Unsupported(format!(
            "fixed-output derivation {drv}: fetchNpmDeps lockfile {reason}"
        )),
        LockError::Invalid(reason) => failed(format!("invalid npm lockfile: {reason}")),
    })?;
    if tarballs.is_empty() && !deps.allow_empty {
        return Err(failed(
            "the npm lockfile has no dependency with a resolved URL".into(),
        ));
    }
    if tarballs.len() > MAX_PACKAGES {
        return Err(failed(format!(
            "the npm lockfile exceeds {MAX_PACKAGES} packages"
        )));
    }

    fs::create_dir(out_path)?;
    write_file(&out_path.join(PACKAGE_LOCK), &lock)?;
    let cache = out_path.join("_cacache");
    let (content, index) = (cache.join("content-v2"), cache.join("index-v5"));
    fs::create_dir_all(&content)?;
    fs::create_dir_all(&index)?;

    let mut total: u64 = 0;
    // Packages published under several names or URLs share one content file.
    let mut stored: BTreeMap<Integrity, u64> = BTreeMap::new();
    for (url, integrity) in tarballs {
        let size = match stored.get(&integrity) {
            Some(size) => *size,
            None => {
                let mut body = upstream
                    .get(&url)
                    .map_err(|source| BuildError::fetch(&url, source))?;
                let path = shard(
                    &content.join(integrity.algo()),
                    &hex::encode(integrity.digest()),
                )?;
                let mut file = fs::File::create_new(&path)?;
                let limit = MAX_TARBALL.min(MAX_TOTAL - total);
                let size = io::copy(&mut body.by_ref().take(limit + 1), &mut file)?;
                file.sync_all()?;
                drop(file);
                if size > limit {
                    return Err(failed(format!(
                        "{} exceeds the download size limit",
                        redact::url(&url)
                    )));
                }
                if !integrity.matches(&mut fs::File::open(&path)?)? {
                    return Err(failed(format!(
                        "{} integrity mismatch, expected {}",
                        redact::url(&url),
                        integrity.sri()
                    )));
                }
                set_mode(&path, 0o444)?;
                total += size;
                stored.insert(integrity.clone(), size);
                size
            }
        };
        let key = format!("make-fetch-happen:request-cache:{url}");
        let path = shard(&index, &hex::encode(Sha256::digest(&key)))?;
        write_file(&path, index_entry(&key, &url, &integrity, size)?.as_bytes())?;
    }
    Ok(())
}

/// The first of `names` in the root of `src`, without following symlinks.
pub(super) fn read_lock(src: &Path, names: &[&str], drv: &str) -> Result<Vec<u8>, BuildError> {
    for name in names {
        if let Some(lock) = read_file(&src.join(name), name, drv)? {
            return Ok(lock);
        }
    }
    Err(BuildError::Fixed {
        drv: drv.to_owned(),
        reason: format!("src has no {}", names.join(" or ")),
    })
}

/// The regular file at `path`, or nothing if there is none or, like for the build
/// phases' `-f` test, a directory. Errors call it `name`.
pub(super) fn read_file(path: &Path, name: &str, drv: &str) -> Result<Option<Vec<u8>>, BuildError> {
    let failed = |reason: String| BuildError::Fixed {
        drv: drv.to_owned(),
        reason,
    };
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if meta.is_dir() {
        return Ok(None);
    }
    if !meta.is_file() {
        return Err(failed(format!("{name} is not a regular file")));
    }
    let mut text = Vec::new();
    fs::File::open(path)?
        .take(MAX_LOCK + 1)
        .read_to_end(&mut text)?;
    if text.len() as u64 > MAX_LOCK {
        return Err(failed(format!("{name} exceeds 16 MiB")));
    }
    Ok(Some(text))
}

/// Create the directories of cacache's `<2 digits>/<2 digits>/<rest>` layout.
fn shard(root: &Path, digest: &str) -> io::Result<std::path::PathBuf> {
    let dir = root.join(&digest[..2]).join(&digest[2..4]);
    fs::create_dir_all(&dir)?;
    Ok(dir.join(&digest[4..]))
}

pub(super) fn write_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::File::create_new(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    set_mode(path, 0o444)
}

/// A cacache index line: the SHA-1 of the entry, a tab and the entry.
fn index_entry(
    key: &str,
    url: &str,
    integrity: &Integrity,
    size: u64,
) -> Result<String, BuildError> {
    #[derive(Serialize)]
    struct Entry<'a> {
        key: &'a str,
        integrity: String,
        time: u8,
        size: u64,
        metadata: Metadata<'a>,
    }
    #[derive(Serialize)]
    struct Metadata<'a> {
        url: &'a str,
        options: Options,
    }
    #[derive(Serialize)]
    struct Options {
        compress: bool,
    }
    let entry = serde_json::to_string(&Entry {
        key,
        integrity: integrity.sri(),
        time: 0,
        size,
        metadata: Metadata {
            url,
            options: Options { compress: true },
        },
    })?;
    Ok(format!("{}\t{entry}", hex::encode(Sha1::digest(&entry))))
}

#[derive(Debug, PartialEq, Eq)]
enum LockError {
    /// Something `prefetch-npm-deps` handles in a way not reproduced here.
    Unsupported(String),
    Invalid(String),
}
use LockError::{Invalid as BadLock, Unsupported as UnsupportedLock};

/// Every tarball URL an npm lockfile pins, with its strongest integrity.
fn tarballs(lock: &[u8]) -> Result<BTreeMap<String, Integrity>, LockError> {
    let collections = lock.iter().filter(|byte| matches!(byte, b'{' | b'['));
    if collections.count() > MAX_COLLECTIONS {
        return Err(UnsupportedLock(format!(
            "has more than {MAX_COLLECTIONS} objects and arrays"
        )));
    }
    let lock: Value = serde_json::from_slice(lock).map_err(|err| BadLock(err.to_string()))?;
    let mut found = BTreeMap::new();
    match lock.get("lockfileVersion").and_then(Value::as_u64) {
        Some(1) => old_dependencies(object(&lock, "dependencies")?, &mut found)?,
        Some(2 | 3) => {
            for (path, package) in object(&lock, "packages")?.into_iter().flatten() {
                // The empty path is the project itself. A package without a URL
                // is a workspace, link or bundled dependency, or was resolved
                // without recording one. None of them is cached.
                if !path.is_empty()
                    && let Some(resolved) = string(path, package, "resolved")?
                    && scheme(resolved).is_some()
                {
                    add(path, resolved, package, &mut found)?;
                }
            }
        }
        _ => return Err(UnsupportedLock("has an unknown lockfileVersion".into())),
    }
    Ok(found)
}

/// Collect the nested `dependencies` of a version 1 lockfile.
fn old_dependencies(
    dependencies: Option<&Map<String, Value>>,
    found: &mut BTreeMap<String, Integrity>,
) -> Result<(), LockError> {
    for (name, package) in dependencies.into_iter().flatten() {
        // A bundled dependency comes inside its parent's tarball.
        match package.get("bundled") {
            None | Some(Value::Bool(false)) => {}
            Some(Value::Bool(true)) => continue,
            Some(_) => {
                return Err(BadLock(format!(
                    "{}: bundled is not a boolean",
                    redact::named(name)
                )));
            }
        }
        let version = string(name, package, "version")?
            .ok_or_else(|| BadLock(format!("{}: no version", redact::named(name))))?;
        // The version of a dependency from outside a registry is its URL. An
        // alias has `npm:<name>@<version>`, and its URL in `resolved`.
        let url = match scheme(version) {
            Some(scheme) if scheme != "npm" => version,
            _ => string(name, package, "resolved")?
                .filter(|resolved| scheme(resolved).is_some())
                .ok_or_else(|| BadLock(format!("{}: no resolved URL", redact::named(name))))?,
        };
        add(name, url, package, found)?;
        old_dependencies(object(package, "dependencies")?, found)?;
    }
    Ok(())
}

fn add(
    name: &str,
    url: &str,
    package: &Value,
    found: &mut BTreeMap<String, Integrity>,
) -> Result<(), LockError> {
    match scheme(url) {
        Some("file") => return Ok(()),
        Some("https") => {}
        // These are repacked with GNU tar and gzip, after reading the lockfile
        // inside, and have no integrity.
        Some(
            "git" | "git+ssh" | "git+https" | "git+http" | "ssh" | "github" | "gitlab"
            | "bitbucket",
        ) => {
            return Err(UnsupportedLock(format!(
                "has a Git dependency {}",
                redact::named(name)
            )));
        }
        _ => {
            return Err(UnsupportedLock(format!(
                "has a dependency {} without an HTTPS URL",
                redact::named(name)
            )));
        }
    }
    if !normal_url(url) {
        return Err(UnsupportedLock(format!(
            "has an unsupported URL for {}: {:?}",
            redact::named(name),
            redact::url(url)
        )));
    }
    let mut integrity = string(name, package, "integrity")?
        .ok_or_else(|| BadLock(format!("{}: no integrity", redact::named(name))))
        .and_then(|text| {
            Integrity::parse(text)
                .map_err(|reason| BadLock(format!("{}: {reason}", redact::named(name))))
        })?;
    if let Some(known) = found.remove(url) {
        integrity = known.stronger(integrity).map_err(|reason| {
            BadLock(format!(
                "{}: {reason} for {}",
                redact::named(name),
                redact::url(url)
            ))
        })?;
    }
    found.insert(url.to_owned(), integrity);
    Ok(())
}

fn object<'v>(value: &'v Value, key: &str) -> Result<Option<&'v Map<String, Value>>, LockError> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(fields)) => Ok(Some(fields)),
        Some(_) => Err(BadLock(format!("{key} is not an object"))),
    }
}

fn string<'v>(name: &str, package: &'v Value, key: &str) -> Result<Option<&'v str>, LockError> {
    match package.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(BadLock(format!("{name}: {key} is not a string"))),
    }
}

/// The scheme of an absolute URL. A version number or relative path has none.
fn scheme(text: &str) -> Option<&str> {
    let (scheme, _) = text.split_once(':')?;
    // Blank space and control characters around a URL are dropped by a URL
    // parser, so leave them for the checks after this one to refuse.
    scheme
        .trim_start_matches(|c: char| c.is_ascii_control() || c == ' ')
        .starts_with(|c: char| c.is_ascii_alphabetic())
        .then_some(scheme)
}

/// Whether an HTTPS URL that may be downloaded is written exactly as a URL parser
/// would print it. The cache is keyed by that form.
pub(super) fn normal_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let Some((authority, path)) = rest.split_once('/') else {
        return false;
    };
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    // A last label that starts with a digit may be an IPv4 address, which has
    // several spellings.
    let host_ok = host
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-._".contains(&b))
        && !host.contains("xn--")
        && host
            .trim_end_matches('.')
            .rsplit('.')
            .next()
            .is_some_and(|label| label.starts_with(|c: char| c.is_ascii_lowercase()));
    let port_ok =
        port.is_none_or(|port| port != "443" && !port.starts_with('0') && !port.is_empty());
    let path_ok = path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@%/".contains(&b))
        && !path.split('/').any(|part| {
            matches!(
                part.to_ascii_lowercase().replace("%2e", ".").as_str(),
                "." | ".."
            )
        });
    downloadable(url) && host_ok && port_ok && path_ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::prelude::*;

    fn sha512(byte: u8) -> String {
        format!("sha512-{}", BASE64_STANDARD.encode([byte; 64]))
    }

    fn sha1(byte: u8) -> String {
        format!("sha1-{}", BASE64_STANDARD.encode([byte; 20]))
    }

    fn parse(lock: &Value) -> Result<Vec<(String, String)>, LockError> {
        Ok(tarballs(&serde_json::to_vec(lock).unwrap())?
            .into_iter()
            .map(|(url, integrity)| (url, integrity.sri()))
            .collect())
    }

    #[test]
    fn bounds_the_collections_of_a_lockfile() {
        let parse = |others: usize| {
            let others = vec![Value::Array(Vec::new()); others];
            parse(&serde_json::json!({ "lockfileVersion": 3, "packages": {}, "": others }))
        };
        assert_eq!(parse(MAX_COLLECTIONS - 3), Ok(Vec::new()));
        assert!(matches!(
            parse(MAX_COLLECTIONS - 2),
            Err(UnsupportedLock(reason)) if reason.contains("objects and arrays")
        ));
    }

    #[test]
    fn reads_packages_of_v2_and_v3_lockfiles() {
        for version in [2, 3] {
            let lock = serde_json::json!({
                "lockfileVersion": version,
                "packages": {
                    "": { "name": "app", "resolved": "https://registry.npmjs.org/no/-/no-1.tgz" },
                    "node_modules/a": {
                        "resolved": "https://registry.npmjs.org/a/-/a-1.0.0.tgz",
                        "integrity": format!("{} {}", sha1(1), sha512(1)),
                    },
                    "node_modules/b/node_modules/a": {
                        "resolved": "https://registry.npmjs.org/a/-/a-1.0.0.tgz",
                        "integrity": sha1(1),
                    },
                    "node_modules/local": { "resolved": "file:../local" },
                    "node_modules/link": { "resolved": "packages/link", "link": true },
                    "node_modules/bundled": { "version": "1.0.0", "inBundle": true },
                },
                // Version 2 repeats the packages for version 1 readers.
                "dependencies": { "x": { "version": "git+ssh://git@example.invalid/x.git#1" } },
            });
            assert_eq!(
                parse(&lock).unwrap(),
                [(
                    "https://registry.npmjs.org/a/-/a-1.0.0.tgz".to_owned(),
                    sha512(1)
                )]
            );
        }
    }

    #[test]
    fn reads_nested_dependencies_of_v1_lockfiles() {
        let lock = serde_json::json!({
            "lockfileVersion": 1,
            "dependencies": {
                "a": {
                    "version": "1.0.0",
                    "resolved": "https://registry.npmjs.org/a/-/a-1.0.0.tgz",
                    "integrity": sha512(1),
                    "dependencies": {
                        "b": {
                            "version": "npm:c@2.0.0",
                            "resolved": "https://registry.npmjs.org/c/-/c-2.0.0.tgz",
                            "integrity": sha1(2),
                        },
                        "bundled": {
                            "version": "1.0.0",
                            "bundled": true,
                            "dependencies": { "d": { "version": "1.0.0" } },
                        },
                    },
                },
                "local": { "version": "file:../local" },
                "url": {
                    "version": "https://example.invalid/url.tgz",
                    "integrity": sha512(3),
                },
            },
        });
        assert_eq!(
            parse(&lock).unwrap(),
            [
                ("https://example.invalid/url.tgz".to_owned(), sha512(3)),
                (
                    "https://registry.npmjs.org/a/-/a-1.0.0.tgz".to_owned(),
                    sha512(1)
                ),
                (
                    "https://registry.npmjs.org/c/-/c-2.0.0.tgz".to_owned(),
                    sha1(2)
                ),
            ]
        );
    }

    #[test]
    fn refuses_what_it_cannot_reproduce() {
        let url = "https://registry.npmjs.org/a/-/a-1.0.0.tgz";
        let good = sha512(1);
        for (resolved, integrity, supported, expected) in [
            (
                "git+ssh://git@github.com/x/y.git#abc",
                &good,
                false,
                "Git dependency",
            ),
            ("github:x/y#abc", &good, false, "Git dependency"),
            (
                "http://registry.npmjs.org/a.tgz",
                &good,
                false,
                "without an HTTPS URL",
            ),
            (
                " https://registry.npmjs.org/a.tgz",
                &good,
                false,
                "without an HTTPS URL",
            ),
            (
                "HTTPS://registry.npmjs.org/a.tgz",
                &good,
                false,
                "without an HTTPS URL",
            ),
            (
                "https://user:pass@example.invalid/a.tgz",
                &good,
                false,
                "unsupported URL",
            ),
            (
                "https://Example.invalid/a.tgz",
                &good,
                false,
                "unsupported URL",
            ),
            (url, &"md5-AAAA".to_owned(), true, "unsupported integrity"),
            (
                url,
                &"sha512-AAAA".to_owned(),
                true,
                "unsupported integrity",
            ),
            (url, &String::new(), true, "empty integrity"),
            (
                url,
                &format!("{} {}", sha512(1), sha512(2)),
                true,
                "conflicting",
            ),
        ] {
            let lock = serde_json::json!({
                "lockfileVersion": 3,
                "packages": { "node_modules/a": { "resolved": resolved, "integrity": integrity } },
            });
            let reason = match parse(&lock).unwrap_err() {
                UnsupportedLock(reason) if !supported => reason,
                BadLock(reason) if supported => reason,
                error => panic!("{resolved} {integrity}: {error:?}"),
            };
            assert!(reason.contains(expected), "{resolved}: {reason}");
        }
        for lock in [
            serde_json::json!({ "lockfileVersion": 4 }),
            serde_json::json!({}),
        ] {
            assert!(matches!(parse(&lock), Err(UnsupportedLock(_))));
        }
        // No integrity, and two different ones for the same URL.
        for packages in [
            serde_json::json!({ "a": { "resolved": url } }),
            serde_json::json!({
                "a": { "resolved": url, "integrity": sha512(1) },
                "b": { "resolved": url, "integrity": sha512(2) },
            }),
        ] {
            let lock = serde_json::json!({ "lockfileVersion": 3, "packages": packages });
            assert!(matches!(parse(&lock), Err(BadLock(_))));
        }
    }

    #[test]
    fn accepts_only_urls_in_their_printed_form() {
        for url in [
            "https://registry.npmjs.org/@scope/name/-/name-1.0.0-rc.1+x.tgz",
            "https://registry.npmjs.org/@scope%2fname/-/name-1.0.0.tgz",
            "https://npm.example.invalid:8443/a..b/...tgz",
        ] {
            assert!(normal_url(url), "{url}");
        }
        for url in [
            "https://registry.npmjs.org",
            "https://registry.npmjs.org:443/a.tgz",
            "https://registry.npmjs.org:/a.tgz",
            "https://registry.npmjs.org:08443/a.tgz",
            "https://127.1/a.tgz",
            "https://example.0x7f/a.tgz",
            "https://[::1]/a.tgz",
            "https://registry.npmjs.org/a/../b.tgz",
            "https://registry.npmjs.org/a/%2E%2e/b.tgz",
            "https://registry.npmjs.org/a b.tgz",
            "https://registry.npmjs.org/a\\b.tgz",
            "https://registry.npmjs.org/a.tgz?x=1",
            "https://registry.npmjs.org/a.tgz#x",
            "https://registry.npmjs.org/\u{e9}.tgz",
            "https://registry.npmjs.org/a\t.tgz",
        ] {
            assert!(!normal_url(url), "{url}");
        }
    }

    #[test]
    fn writes_cacache_index_entries() {
        let url = "https://example.invalid/a.tgz";
        let key = format!("make-fetch-happen:request-cache:{url}");
        let entry = index_entry(&key, url, &Integrity::Sha1([0; 20]), 7).unwrap();
        let (digest, json) = entry.split_once('\t').unwrap();
        assert_eq!(
            json,
            r#"{"key":"make-fetch-happen:request-cache:https://example.invalid/a.tgz","integrity":"sha1-AAAAAAAAAAAAAAAAAAAAAAAAAAA=","time":0,"size":7,"metadata":{"url":"https://example.invalid/a.tgz","options":{"compress":true}}}"#
        );
        assert_eq!(digest, hex::encode(Sha1::digest(json)));
    }
}
