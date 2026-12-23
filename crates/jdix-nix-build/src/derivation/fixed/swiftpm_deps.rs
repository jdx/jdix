//! Native realization of the `-vendor-staging` output of nixpkgs' `fetchSwiftPMDeps`,
//! without running a builder or giving any sandbox network access.
//!
//! The output is `Package.resolved`, converted to version 2 if it has version 1,
//! and in `Packages` the checkout of each pinned commit with its submodules. A
//! commit ID pins the files of a checkout, before the output's own hash does.
//!
//! Since November 2026 nixpkgs also downloads binary targets. Only Swift can list
//! them, by running the `Package.swift` of the dependency, so they are not
//! supported. The derivation does not tell whether its version of the fetcher
//! does that. The output is therefore made without them, and a wrong hash names
//! the packages that may have some.

use super::composer_deps::Context;
use super::mix_deps::Counted;
use super::npm_deps::{Attributes, MAX_COLLECTIONS, read_lock, write_file};
use super::php::{Object, Value};
use super::{
    Json, Kind, Method, Recipe, RequestTransport, STDENV_HOOKS, STORE, SourceInput, Upstream,
    downloadable, materialize, set_mode, source_directory, source_input, source_root,
    stdenv_script,
};
use crate::derivation::store::Pool;
use crate::{BuildError, Input};
use jdix_core::redact;
use jdix_store::source::{Entry, PinnedArchive, TarballLimits};
use serde_json::Map;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;

const FETCHER: &str = "fetchSwiftPMDeps";
const PACKAGE_RESOLVED: &str = "Package.resolved";
const PACKAGE_SWIFT: &str = "Package.swift";
const REMOTE: &str = "remoteSourceControl";

/// nixpkgs' `buildPhase` until October 2026.
const INLINE: &str = r#"runHook preBuild

resolved=$PWD/Package.resolved
stagingResolved=$out/Package.resolved

mkdir -p "$out"

# Convert version 1 to version 2 because its pins `schema` differs.
# Version 3 has the same pins schema, so it is already compatible.
if [ "$(jq --raw-output '.version' < "$resolved")" = "1" ]; then
  jq '
     {
         pins: [
             .object.pins[] | {
                 identity: .package,
                 kind: "remoteSourceControl",
                 location: .repositoryURL,
                 state: .state
             }
         ],
         version: 2
     }
  ' < "$resolved" > "$stagingResolved"
else
  cp "$resolved" "$stagingResolved"
fi

if [ -n "$(jq --raw-output '.pins[] | select(.kind != "remoteSourceControl")' < "$stagingResolved")" ]; then
  echo "Only Git-based dependencies are supported by fetchSwiftPMDeps"
  exit 1
fi

jq --raw-output0 '.pins[] | select(.kind == "remoteSourceControl")' < "$stagingResolved" | while IFS= read -d "" pin; do
  url=$(jq --raw-output '.location' <<< "$pin")
  name=$(basename "$url" .git)
  rev=$(jq --raw-output '.state.revision' <<< "$pin")
  nix-prefetch-git --builder --quiet --fetch-submodules --url "$url" --rev "$rev" --out "$out/Packages/$name"
done

runHook postBuild"#;
/// The same as a script of its own.
const SCRIPT: &str = r#"runHook preBuild

mkdir -p "$out"
prefetch-swiftpm-deps Package.resolved "$out"

runHook postBuild"#;

const MAX_PACKAGES: usize = 10_000;
/// All that the servers send, also what no checkout needs.
const MAX_DOWNLOADS: u64 = 4 << 30;
/// All checkouts together, as archives. Each is also within the limits of
/// `fetchgit`.
const MAX_UNPACKED: usize = if usize::BITS < 64 {
    usize::MAX
} else {
    (16u64 << 30) as usize
};
const MAX_ENTRIES: usize = 400_000;

/// What `fetchSwiftPMDeps` reads.
#[derive(Debug)]
pub(super) struct SwiftPmDeps {
    src: SourceInput,
    /// The directory of `Package.resolved` in `src`.
    dir: String,
    /// Whether this version may also fetch binary targets.
    script: bool,
}

impl SwiftPmDeps {
    pub(super) fn sources(&self) -> Vec<&SourceInput> {
        vec![&self.src]
    }
}

/// Recognize the fetching half of nixpkgs' `fetchSwiftPMDeps`, a stdenv
/// derivation whose build phase fetches the pins of `Package.resolved`. Anything
/// that could alter that file or `$out` then fails closed.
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
    let phase = attrs.get("buildPhase").ok()?;
    let known = phase.contains("prefetch-swiftpm-deps")
        || phase.contains(PACKAGE_RESOLVED) && phase.contains("nix-prefetch-git");
    known.then(|| {
        Ok(Recipe {
            urls: Vec::new(),
            mirrors: None,
            kind: Kind::SwiftPmDeps(parse(&attrs, &phase, method, inputs, input_outputs)?),
            fallback: false,
        })
    })
}

fn parse(
    attrs: &Attributes<'_>,
    phase: &str,
    method: Method,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Result<SwiftPmDeps, String> {
    if method != Method::Nar {
        return Err(format!("{FETCHER} requires a recursive output"));
    }
    let script = match phase.trim() {
        INLINE => false,
        SCRIPT => true,
        _ => return Err(format!("unsupported {FETCHER} buildPhase")),
    };
    for key in ["dontConfigure", "dontInstall", "dontFixup"] {
        if !attrs.flag(key)? {
            return Err(format!("{FETCHER} requires {key}"));
        }
    }
    for key in [
        "dontUnpack",
        "dontBuild",
        "doCheck",
        "doInstallCheck",
        "doDist",
    ] {
        if attrs.flag(key)? {
            return Err(format!("{FETCHER} {key} is unsupported"));
        }
    }
    for key in STDENV_HOOKS {
        if key != "sourceRoot" && !attrs.get(key)?.trim().is_empty() {
            return Err(format!("{FETCHER} {key} is unsupported"));
        }
    }
    // Git and nix-prefetch-git read these.
    let variable = |key: &&str| key.starts_with("GIT_") || key.starts_with("NIX_PREFETCH_GIT");
    if let Some(key) = attrs.exported_keys().find(variable) {
        return Err(format!("{FETCHER} {key} is unsupported"));
    }
    let src = source_input(source_directory(&attrs.get("src")?), inputs, input_outputs)
        .ok_or_else(|| format!("{FETCHER} requires src among the inputs"))?;
    let bad_root = || format!("unsupported {FETCHER} sourceRoot");
    let root = attrs.get("sourceRoot")?;
    let mut dir = Vec::new();
    for part in source_root(&root, &src).ok_or_else(bad_root)?.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(bad_root()),
            part => dir.push(part),
        }
    }
    Ok(SwiftPmDeps {
        dir: dir.join("/"),
        src,
        script,
    })
}

/// Realize the output at `out_path`. Returns what could explain a wrong hash.
pub(super) fn realize(
    drv: &str,
    deps: &SwiftPmDeps,
    pool: &Pool,
    out_path: &Path,
    upstream: &mut Upstream<'_>,
) -> Result<Option<String>, BuildError> {
    let context = Context { drv, hook: FETCHER };
    let mut src = pool
        .get(&deps.src.name)
        .map(|object| object.path.clone())
        .ok_or_else(|| BuildError::Invalid(format!("missing src {STORE}{}", deps.src.name)))?;
    let is_dir = |path: &Path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
    if !is_dir(&src) {
        return Err(context.unsupported("requires a directory src"));
    }
    for part in deps.dir.split('/').filter(|part| !part.is_empty()) {
        src.push(part);
        if !is_dir(&src) {
            let reason = format!("requires a directory {:?} in src", deps.dir);
            return Err(context.unsupported(&reason));
        }
    }
    let text = read_lock(&src, &[PACKAGE_RESOLVED], drv)?;
    let lock = Lock::parse(&text).map_err(|error| match error {
        LockError::Bad(reason) => context.failed(format!("invalid {PACKAGE_RESOLVED}: {reason}")),
        LockError::Unsupported(reason) => {
            context.unsupported(&format!("{PACKAGE_RESOLVED} {reason}"))
        }
    })?;

    fs::create_dir(out_path)?;
    let resolved = out_path.join(PACKAGE_RESOLVED);
    match &lock.converted {
        Some(text) => write_file(&resolved, text.as_bytes())?,
        None => {
            write_file(&resolved, &text)?;
            if executable(&fs::symlink_metadata(src.join(PACKAGE_RESOLVED))?) {
                set_mode(&resolved, 0o555)?;
            }
        }
    }
    let packages = out_path.join("Packages");
    if !lock.pins.is_empty() {
        fs::create_dir(&packages)?;
    }
    // Not every file system tells names apart that differ only in case.
    for name in lock.pins.keys() {
        fs::create_dir(packages.join(name)).map_err(|err| match err.kind() {
            io::ErrorKind::AlreadyExists => context.unsupported(&format!(
                "{PACKAGE_RESOLVED} has two packages named {name} for this file system, which ignores case"
            )),
            _ => err.into(),
        })?;
    }
    let mut left = TarballLimits {
        nar_bytes: MAX_UNPACKED,
        entries: MAX_ENTRIES,
    };
    let downloads = Cell::new(MAX_DOWNLOADS);
    let mut binaries = Vec::new();
    for (name, pin) in &lock.pins {
        let Upstream::Send(send) = &mut *upstream else {
            return Err(context.unsupported("requires Fetcher::with_requests for Git"));
        };
        let most = TarballLimits::default();
        let limits = TarballLimits {
            nar_bytes: most.nar_bytes.min(left.nar_bytes),
            entries: most.entries.min(left.entries),
        };
        let archive = fetch(send, pin, limits, &downloads, drv)?;
        left.nar_bytes = left.nar_bytes.saturating_sub(archive.nar_size());
        left.entries = left.entries.saturating_sub(archive.entries());
        let tree = archive
            .index()
            .map_err(|err| context.failed(err.to_string()))?;
        // A new directory, so no link of another checkout is on the way.
        let path = packages.join(name);
        fs::remove_dir(&path)?;
        materialize(&tree, &path)?;
        let mut binary = false;
        for (path, entry) in tree.entries() {
            binary |= is_manifest(path)
                && match entry {
                    Entry::Regular { contents, .. } => {
                        let needle = b"binaryTarget";
                        let mut windows = contents.bytes()?.windows(needle.len());
                        windows.any(|text| text == needle)
                    }
                    Entry::Symlink { .. } => true,
                    Entry::Directory => false,
                };
        }
        if deps.script && binary {
            binaries.push(name.as_str());
        }
    }
    Ok((!binaries.is_empty()).then(|| {
        let names = binaries.join(", ");
        format!("{FETCHER} may have fetched binary targets of {names}, which is unsupported")
    }))
}

/// Fetch the checkout of `pin`. Its commit ID pins the files. All responses count
/// towards the `downloads` that are left.
fn fetch(
    send: &mut RequestTransport<'_>,
    Pin { url, rev }: &Pin,
    limits: TarballLimits,
    downloads: &Cell<u64>,
    drv: &str,
) -> Result<PinnedArchive, BuildError> {
    crate::sources::fetch_git_fixed(
        &mut |request| {
            let response = send(request)?;
            Ok(Counted {
                response,
                left: downloads,
            })
        },
        url,
        rev,
        true,
        None,
        limits,
        drv,
    )
}

/// Whether Swift may read the file at `path` as the package's manifest:
/// `Package.swift`, or one for a version of Swift such as `Package@swift-5.9.swift`.
fn is_manifest(path: &[u8]) -> bool {
    path == PACKAGE_SWIFT.as_bytes()
        || path.starts_with(b"Package@swift-") && path.ends_with(b".swift") && !path.contains(&b'/')
}

fn executable(meta: &fs::Metadata) -> bool {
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

#[derive(Debug, PartialEq)]
enum LockError {
    Bad(String),
    Unsupported(String),
}

use LockError::{Bad, Unsupported};

/// A commit of a repository.
#[derive(Debug, PartialEq)]
struct Pin {
    url: String,
    rev: String,
}

struct Lock {
    /// By the name of the checkout.
    pins: BTreeMap<String, Pin>,
    /// A file of version 1 as jq writes it in version 2.
    converted: Option<String>,
}

impl Lock {
    fn parse(text: &[u8]) -> Result<Self, LockError> {
        let bad = |reason: &str| Bad(reason.to_owned());
        let collections = text.iter().filter(|byte| matches!(byte, b'{' | b'['));
        if collections.count() > MAX_COLLECTIONS {
            let reason = format!("has more than {MAX_COLLECTIONS} objects and arrays");
            return Err(Unsupported(reason));
        }
        let lock = match serde_json::from_slice(text) {
            Ok(Value::Object(lock)) => lock,
            Ok(_) => return Err(bad("it is not an object")),
            Err(err) => return Err(Bad(err.to_string())),
        };
        let old = match lock.get("version") {
            Some(Value::Integer(1)) => true,
            Some(Value::Integer(2 | 3)) => false,
            _ => return Err(Unsupported("is not of version 1, 2 or 3".into())),
        };
        let holder = match (old, lock.get("object")) {
            (true, Some(Value::Object(object))) => object,
            (true, _) => return Err(bad("it has no object")),
            (false, _) => &lock,
        };
        let Some(Value::List(list)) = holder.get("pins") else {
            return Err(bad("it has no pins"));
        };
        if list.len() > MAX_PACKAGES {
            let reason = format!("has more than {MAX_PACKAGES} packages");
            return Err(Unsupported(reason));
        }
        let mut pins = BTreeMap::new();
        let mut entries = Vec::new();
        for pin in list {
            let Value::Object(pin) = pin else {
                return Err(bad("a pin is not an object"));
            };
            let string = |object: &Object, key: &str| match object.get(key) {
                Some(Value::String(text)) => Ok(text.clone()),
                _ => Err(Bad(format!("a pin has no {key}"))),
            };
            let url = string(pin, if old { "repositoryURL" } else { "location" })?;
            if !old {
                let kind = string(pin, "kind")?;
                if kind != REMOTE {
                    return Err(Unsupported(format!(
                        "has {:?} of the kind {kind:?}",
                        redact::url(&url)
                    )));
                }
            }
            let Some(Value::Object(state)) = pin.get("state") else {
                return Err(bad("a pin has no state"));
            };
            let rev = string(state, "revision")?;
            if old {
                entries.push(entry(&string(pin, "package")?, &url, state)?);
            }
            let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
            if rev.len() != 40 || !rev.bytes().all(hex) {
                return Err(Unsupported(format!(
                    "has the revision {rev:?} of {:?}",
                    redact::url(&url)
                )));
            }
            // Git gets the URL as it is written, so any spelling of it will do.
            let name = checkout_name(&url)
                .filter(|_| downloadable(&url) && !url.contains(['?', '#']))
                .ok_or_else(|| Unsupported(format!("has the URL {:?}", redact::url(&url))))?
                .to_owned();
            // The second one would be fetched into the directory of the first.
            if pins.contains_key(&name) {
                return Err(Unsupported(format!("has two packages named {name}")));
            }
            pins.insert(name, Pin { url, rev });
        }
        let converted = old.then(|| {
            let pins = match entries.as_slice() {
                [] => "[]".to_owned(),
                entries => format!("[\n{}\n  ]", entries.join(",\n")),
            };
            format!("{{\n  \"pins\": {pins},\n  \"version\": 2\n}}\n")
        });
        Ok(Self { pins, converted })
    }
}

/// `basename "$url" .git`, if it is a plain name.
fn checkout_name(url: &str) -> Option<&str> {
    let name = url.trim_end_matches('/').rsplit('/').next()?;
    let name = match name.strip_suffix(".git") {
        None | Some("") => name,
        Some(name) => name,
    };
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"._+-".contains(&b);
    (!matches!(name, "" | "." | "..") && name.bytes().all(plain)).then_some(name)
}

/// A pin of version 1 as jq writes it in version 2.
fn entry(package: &str, url: &str, state: &Object) -> Result<String, LockError> {
    let mut fields = Vec::new();
    for (key, value) in state.iter() {
        let value = match value {
            Value::Null => "null".to_owned(),
            Value::String(text) => quote(text)?,
            _ => {
                return Err(Unsupported(format!(
                    "has the state {key:?} of {:?}",
                    redact::url(url)
                )));
            }
        };
        fields.push(format!("        {}: {value}", quote(key)?));
    }
    Ok(format!(
        "    {{
      \"identity\": {},
      \"kind\": \"{REMOTE}\",
      \"location\": {},
      \"state\": {{
{}
      }}
    }}",
        quote(package)?,
        quote(url)?,
        fields.join(",\n")
    ))
}

/// A string as every version of jq writes it. They differ on U+007F, and no
/// real file has a control character.
fn quote(text: &str) -> Result<String, LockError> {
    if text.chars().any(|c| c.is_ascii_control()) {
        return Err(Unsupported(format!("has the text {text:?}")));
    }
    Ok(format!(
        "\"{}\"",
        text.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    const REV: &str = "0123456789abcdef0123456789abcdef01234567";

    fn parse(text: &str) -> Result<Lock, LockError> {
        Lock::parse(text.as_bytes())
    }

    #[test]
    fn converts_version_1_like_jq() {
        let text = format!(
            r#"{{"object": {{"pins": [
  {{"package": "Oné\"\\\/", "repositoryURL": "https://example.invalid/a/One.git",
    "state": {{"branch": null, "revision": "{REV}", "version": "1.0.0"}}}},
  {{"package": "two", "repositoryURL": "https://example.invalid/two/",
    "state": {{"version": null, "revision": "{REV}", "branch": "main"}}}}
]}}, "version": 1}}"#
        );
        let lock = parse(&text).unwrap();
        let expected = r#"{
  "pins": [
    {
      "identity": "Oné\"\\/",
      "kind": "remoteSourceControl",
      "location": "https://example.invalid/a/One.git",
      "state": {
        "branch": null,
        "revision": "REV",
        "version": "1.0.0"
      }
    },
    {
      "identity": "two",
      "kind": "remoteSourceControl",
      "location": "https://example.invalid/two/",
      "state": {
        "version": null,
        "revision": "REV",
        "branch": "main"
      }
    }
  ],
  "version": 2
}
"#;
        assert_eq!(lock.converted.unwrap(), expected.replace("REV", REV));
        assert!(lock.pins.keys().eq(["One", "two"]));

        let empty = parse(r#"{"object": {"pins": []}, "version": 1}"#).unwrap();
        assert_eq!(
            empty.converted.unwrap(),
            "{\n  \"pins\": [],\n  \"version\": 2\n}\n"
        );
    }

    #[test]
    fn checkouts_share_the_downloads() {
        let pin = Pin {
            url: "https://example.invalid/a".into(),
            rev: REV.into(),
        };
        let downloads = Cell::new(1000);
        let fetch = |size: u64| {
            let mut send: RequestTransport<'_> =
                Box::new(|_| Ok(Box::new(io::repeat(b'x').take(size))));
            let limits = TarballLimits::default();
            let error = super::fetch(&mut send, &pin, limits, &downloads, "a.drv");
            (error.unwrap_err().to_string(), downloads.get())
        };
        let limit = "exceeds the download size limit";
        // Not a response of Git, but within the limit.
        let (error, left) = fetch(600);
        assert!(!error.contains(limit), "{error}");
        assert_eq!(left, 400);
        let (error, _) = fetch(600);
        assert!(error.contains(limit), "{error}");
    }

    #[test]
    fn refuses_other_lockfiles() {
        let pin = |kind: &str, url: &str, rev: &str| {
            format!(
                r#"{{"identity": "x", "kind": "{kind}", "location": "{url}", "state": {{"revision": "{rev}"}}}}"#
            )
        };
        let lock = |pins: &[String]| format!(r#"{{"pins": [{}], "version": 3}}"#, pins.join(","));
        let one = pin(REMOTE, "https://example.invalid/a/one.git", REV);
        let parsed = parse(&lock(std::slice::from_ref(&one))).unwrap();
        assert!(parsed.converted.is_none());
        assert_eq!(parsed.pins["one"].rev, REV);
        // Git accepts these spellings, so the lockfile may have them.
        for url in [
            "https://Example.INVALID/a/one.git",
            "https://example.invalid:443/a/one.git",
            "https://xn--exmple-cua.invalid/a/one.git",
            "https://192.0.2.1/a/one.git",
        ] {
            assert!(parse(&lock(&[pin(REMOTE, url, REV)])).is_ok(), "{url}");
        }

        let refused = |text: &str| match parse(text) {
            Err(Unsupported(reason)) => reason,
            Err(Bad(reason)) => format!("invalid: {reason}"),
            Ok(_) => panic!("accepted {text}"),
        };
        let same = pin(REMOTE, "https://example.invalid/b/one", REV);
        for (pins, reason) in [
            (vec![one, same], "has two packages named one"),
            (
                vec![pin("registry", "", REV)],
                "has \"\" of the kind \"registry\"",
            ),
            (
                vec![pin(REMOTE, "https://example.invalid/one", "main")],
                "has the revision \"main\"",
            ),
            (vec![pin(REMOTE, "http://example.invalid/one", REV)], "URL"),
            (
                vec![pin(REMOTE, "git@example.invalid:a/one.git", REV)],
                "URL",
            ),
            (
                vec![pin(REMOTE, "https://u:p@example.invalid/one", REV)],
                "URL",
            ),
            (vec![pin(REMOTE, "https://example.invalid/..", REV)], "URL"),
            (
                vec![pin(REMOTE, "https://example.invalid/one?x", REV)],
                "URL",
            ),
            (
                vec![pin(REMOTE, "https://example.invalid/one#x", REV)],
                "URL",
            ),
            (vec!["1".into()], "invalid: a pin is not an object"),
        ] {
            let found = refused(&lock(&pins));
            assert!(found.contains(reason), "{found}");
        }
        for (text, reason) in [
            (r#"{"pins": [], "version": 4}"#, "is not of version"),
            (r#"{"pins": [], "version": "1"}"#, "is not of version"),
            (r#"{"version": 2}"#, "invalid: it has no pins"),
            (r#"{"pins": [], "version": 1}"#, "invalid: it has no object"),
            (r#"{"pins": [], "version": 2} {}"#, "invalid: trailing"),
        ] {
            let found = refused(text);
            assert!(found.contains(reason), "{found}");
        }
        let control = format!(
            r#"{{"object": {{"pins": [{{"package": "a\u007f", "repositoryURL": "https://example.invalid/a",
            "state": {{"revision": "{REV}"}}}}]}}, "version": 1}}"#
        );
        assert!(refused(&control).contains("has the text"));
    }

    #[test]
    fn bounds_the_collections_of_a_lockfile() {
        let lock = |others: usize| {
            let others = vec!["[]"; others].join(",");
            parse(&format!(r#"{{"pins": [], "version": 2, "x": [{others}]}}"#))
        };
        assert!(lock(MAX_COLLECTIONS - 3).is_ok());
        assert!(matches!(
            lock(MAX_COLLECTIONS - 2),
            Err(Unsupported(reason)) if reason.contains("objects and arrays")
        ));
    }

    #[test]
    fn knows_the_manifests_of_swift_versions() {
        for (path, manifest) in [
            ("Package.swift", true),
            ("Package@swift-5.9.swift", true),
            ("Package@swift-6.swift", true),
            ("a/Package.swift", false),
            ("Package@swift-6/a.swift", false),
            ("Package.resolved", false),
        ] {
            assert_eq!(is_manifest(path.as_bytes()), manifest, "{path}");
        }
    }

    #[test]
    fn names_checkouts_like_basename() {
        for (url, name) in [
            ("https://x.invalid/a/One.git", Some("One")),
            ("https://x.invalid/a/one.git/", Some("one")),
            ("https://x.invalid/a/swift.nio", Some("swift.nio")),
            ("https://x.invalid/a/.git", Some(".git")),
            ("https://x.invalid/a/..", None),
            ("https://x.invalid/a/%2e", None),
        ] {
            assert_eq!(checkout_name(url), name, "{url}");
        }
    }
}
