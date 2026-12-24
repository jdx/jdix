//! nixpkgs' `fetchNpmDeps` realized natively from synthetic lockfiles.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "support/secrets.rs"]
mod secrets;
#[path = "support/temp.rs"]
mod temp;

use base64::prelude::*;
use flate2::{Compression, write::GzEncoder};
use jdix_nix_build::{
    BuildCache, BuildDirs, BuildError, BuildGraph, ClosureOptions, ClosurePlan, Fetcher, Input,
    LocalObject, StoreInputs, StoreOutput,
};
use jdix_nix_eval::verified::{ClosureDerivation, FlakeClosure};
use jdix_store::Client;
use jdix_store::derivation::FixedHash;
use jdix_store::identity::FixedOutput;
use jdix_store::source::nar_from_files;
use serde_json::{Value, json};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Cursor};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use temp::TempDir;

const STORE: &str = "/nix/store/";
const BASH: &str = "/nix/store/11111111111111111111111111111111-bash-5.2/bin/bash";
const DEFAULT_BUILDER: &str = "22222222222222222222222222222222-default-builder.sh";
const SOURCE_STDENV: &str = "77777777777777777777777777777777-source-stdenv.sh";
const TOOL: &str = "/nix/store/33333333333333333333333333333333-prefetch-npm-deps-0.1.0";
const SRC: &str = "44444444444444444444444444444444-source";
const DEPS_DRV: &str = "55555555555555555555555555555555-app-npm-deps.drv";
const SRC_DRV: &str = "66666666666666666666666666666666-source.drv";
const NAME: &str = "app-npm-deps";

const BUILD_PHASE: &str = r#"runHook preBuild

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

runHook postBuild
"#;

/// An older one, which only tests that the lockfile exists.
const EXISTS_BUILD_PHASE: &str = r#"runHook preBuild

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

runHook postBuild
"#;

const FETCHZIP_POST_FETCH: &str = "unpackDir=\"$TMPDIR/unpack\"\nmkdir \"$unpackDir\"\ncd \"$unpackDir\"\n\nrenamed=\"$TMPDIR/source.tar.gz\"\nmv \"$downloadedFile\" \"$renamed\"\nunpackFile \"$renamed\"\nchmod -R +w \"$unpackDir\"\nif [ $(ls -A \"$unpackDir\" | wc -l) != 1 ]; then\n  echo \"error: zip file must contain a single file or directory.\"\n  echo \"hint: Pass stripRoot=false; to fetchzip to assume flat list of files.\"\n  exit 1\nfi\nfn=$(cd \"$unpackDir\" && ls -A)\nif [ -f \"$unpackDir/$fn\" ]; then\n  mkdir $out\nfi\nmv \"$unpackDir/$fn\" \"$out\"\n\n\nchmod 755 \"$out\"\n";

const LEFT_URL: &str = "https://registry.npmjs.org/left/-/left-1.0.0.tgz";
const LEFT: &[u8] = b"left tarball";
const RIGHT_URL: &str = "https://registry.npmjs.org/@scope/right/-/right-2.0.0.tgz";
const RIGHT: &[u8] = b"right tarball";

type Files = Vec<(String, Vec<u8>)>;

fn sri(files: &Files) -> (FixedHash, String) {
    let nar = nar_from_files(files.iter().map(|(p, b)| (p.as_str(), b.as_slice(), false))).unwrap();
    let hash = FixedHash::Nar(Sha256::digest(&nar).into());
    (hash, hash.sri())
}

fn sha512(bytes: &[u8]) -> String {
    format!("sha512-{}", BASE64_STANDARD.encode(Sha512::digest(bytes)))
}

fn sha1(bytes: &[u8]) -> String {
    format!("sha1-{}", BASE64_STANDARD.encode(Sha1::digest(bytes)))
}

fn lock() -> Vec<u8> {
    serde_json::to_vec_pretty(&json!({
        "name": "app",
        "lockfileVersion": 3,
        "packages": {
            "": { "name": "app", "dependencies": { "left": "^1.0.0" } },
            "node_modules/left": { "resolved": LEFT_URL, "integrity": sha512(LEFT) },
            // The same tarball under another name, stored once.
            "node_modules/alias": {
                "name": "left",
                "resolved": "https://mirror.example.invalid/left.tgz",
                "integrity": sha512(LEFT),
            },
            "node_modules/@scope/right": { "resolved": RIGHT_URL, "integrity": sha1(RIGHT) },
        },
    }))
    .unwrap()
}

/// The npm cache for `tarballs`, written out by hand from the cacache format.
fn cache(lock: &[u8], tarballs: &[(&str, &[u8], &str)]) -> Files {
    let shard = |hex: String| format!("{}/{}/{}", &hex[..2], &hex[2..4], &hex[4..]);
    let mut files = BTreeMap::from([("package-lock.json".to_owned(), lock.to_vec())]);
    for (url, bytes, algo) in tarballs {
        let (digest, integrity) = match *algo {
            "sha1" => (hex::encode(Sha1::digest(bytes)), sha1(bytes)),
            _ => (hex::encode(Sha512::digest(bytes)), sha512(bytes)),
        };
        files.insert(
            format!("_cacache/content-v2/{algo}/{}", shard(digest)),
            bytes.to_vec(),
        );
        let key = format!("make-fetch-happen:request-cache:{url}");
        let entry = format!(
            r#"{{"key":"{key}","integrity":"{integrity}","time":0,"size":{},"metadata":{{"url":"{url}","options":{{"compress":true}}}}}}"#,
            bytes.len()
        );
        files.insert(
            format!(
                "_cacache/index-v5/{}",
                shard(hex::encode(Sha256::digest(&key)))
            ),
            format!("{}\t{entry}", hex::encode(Sha1::digest(&entry))).into_bytes(),
        );
    }
    files.into_iter().collect()
}

fn expected() -> Files {
    cache(
        &lock(),
        &[
            (LEFT_URL, LEFT, "sha512"),
            ("https://mirror.example.invalid/left.tgz", LEFT, "sha512"),
            (RIGHT_URL, RIGHT, "sha1"),
        ],
    )
}

fn get(url: &str) -> io::Result<Cursor<Vec<u8>>> {
    match url {
        LEFT_URL | "https://mirror.example.invalid/left.tgz" => Ok(Cursor::new(LEFT.to_vec())),
        RIGHT_URL => Ok(Cursor::new(RIGHT.to_vec())),
        other => Err(io::Error::new(io::ErrorKind::NotFound, other.to_owned())),
    }
}

fn output(files: &Files) -> String {
    FixedOutput::from_hash(NAME, sri(files).0).unwrap().path
}

/// `fetchNpmDeps` as nixpkgs generated it without structured attributes.
fn deps(files: &Files, src: &str, drvs: Value) -> Value {
    let hash = sri(files).1;
    let mut srcs = vec![DEFAULT_BUILDER, SOURCE_STDENV];
    if drvs == json!({}) {
        srcs.push(&src[STORE.len()..]);
    }
    json!({
        "version": 4,
        "name": NAME,
        "system": "x86_64-linux",
        "builder": BASH,
        "args": ["-e", format!("{STORE}{SOURCE_STDENV}"), format!("{STORE}{DEFAULT_BUILDER}")],
        "env": {
            "NIX_NPM_REGISTRY_OVERRIDES": "{}",
            "NPM_FETCHER_VERSION": "1",
            "SSL_CERT_FILE": "/no-cert-file.crt",
            "buildPhase": BUILD_PHASE.replace("@hash@", &hash),
            "builder": BASH,
            "dontInstall": "1",
            "doCheck": "",
            "fetcherVersion": "1",
            "forceEmptyCache": "",
            "forceGitDeps": "",
            "hash": hash,
            "name": NAME,
            "nativeBuildInputs": TOOL,
            "out": output(files),
            "outputHash": hash,
            "outputHashMode": "recursive",
            "patches": "",
            "postPatch": "",
            "src": src,
            "strictDeps": "",
        },
        "inputs": { "srcs": srcs, "drvs": drvs },
        "outputs": { "out": { "method": "nar", "hash": hash } },
    })
}

/// The same derivation with structured attributes, as nixpkgs generates now.
fn structured(mut drv: Value) -> Value {
    let env = drv["env"].as_object().unwrap().clone();
    let mut attrs = serde_json::Map::new();
    let mut exported = serde_json::Map::new();
    for (key, value) in env {
        match key.as_str() {
            "out" => {}
            "NIX_NPM_REGISTRY_OVERRIDES"
            | "NPM_CACHE_VERSION"
            | "NPM_FETCHER_VERSION"
            | "SSL_CERT_FILE" => {
                exported.insert(key, value);
            }
            "dontInstall" | "doCheck" | "forceEmptyCache" | "forceGitDeps" | "strictDeps" => {
                attrs.insert(key, json!(value == "1"));
            }
            "nativeBuildInputs" | "patches" => {
                let items = value.as_str().unwrap().split_whitespace();
                attrs.insert(key, items.collect());
            }
            _ => {
                attrs.insert(key, value);
            }
        }
    }
    attrs.insert("env".into(), Value::Object(exported));
    drv["env"] = json!({ "out": drv["env"]["out"] });
    drv["structuredAttrs"] = Value::Object(attrs);
    drv
}

struct Dirs {
    _tmp: TempDir,
    builds: PathBuf,
    store: PathBuf,
    prefix: PathBuf,
}

impl Dirs {
    fn new() -> Self {
        // macOS's per-user temporary directory is longer than the store paths
        // here, which the relocation prefix must not be.
        let parent = match cfg!(target_os = "macos") {
            true => PathBuf::from("/tmp"),
            false => std::env::temp_dir(),
        };
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)
            .unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let dir = |name: &str| {
            let dir = root.join(name);
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            dir
        };
        Self {
            builds: dir("builds"),
            store: dir("store"),
            prefix: dir("pkgs"),
            _tmp: tmp.into(),
        }
    }

    fn source(&self, files: &[(&str, &[u8])]) -> StoreInputs {
        let path = self.store.join(SRC);
        fs::create_dir(&path).unwrap();
        for (name, bytes) in files {
            fs::create_dir_all(path.join(name).parent().unwrap()).unwrap();
            fs::write(path.join(name), bytes).unwrap();
        }
        let nar = nar_from_files(files.iter().map(|(p, b)| (*p, *b, false))).unwrap();
        StoreInputs {
            objects: vec![LocalObject {
                store_path: format!("{STORE}{SRC}"),
                nar_hash: format!("sha256:{}", nix32(&Sha256::digest(&nar))),
                path,
                references: BTreeSet::new(),
            }],
            bindings: BTreeMap::from([(Input::Source(SRC.into()), format!("{STORE}{SRC}"))]),
            sandbox_paths: BTreeMap::new(),
            cores: Some(1),
        }
    }

    fn realize(
        &self,
        drv: &Value,
        inputs: &StoreInputs,
        get: impl FnMut(&str) -> io::Result<Cursor<Vec<u8>>>,
    ) -> Result<StoreOutput, BuildError> {
        let doc = json!({ "version": 4, "derivations": { DEPS_DRV: drv } });
        let doc = serde_json::to_vec(&doc).unwrap();
        let graph = BuildGraph::from_json(&doc, DEPS_DRV, &self.builds, inputs)?;
        let result = graph
            .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut Fetcher::new(get))
            .map(|mut outputs| outputs.remove("out").unwrap());
        if result.is_err() {
            assert_eq!(fs::read_dir(&self.builds).unwrap().count(), 0);
        }
        result
    }
}

fn nix32(digest: &[u8]) -> String {
    const CHARS: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";
    (0..52)
        .rev()
        .map(|n| {
            let (byte, bit) = (n * 5 / 8, n * 5 % 8);
            let low = u16::from(digest[byte]) >> bit;
            let high = digest
                .get(byte + 1)
                .map_or(0, |b| u16::from(*b) << (8 - bit));
            CHARS[usize::from((low | high) & 31)] as char
        })
        .collect()
}

fn no_download(url: &str) -> io::Result<Cursor<Vec<u8>>> {
    panic!("unexpected download of {url}")
}

#[test]
fn realizes_an_npm_cache_from_a_source_lockfile() {
    let files = expected();
    let src = format!("{STORE}{SRC}");
    let drv = deps(&files, &src, json!({}));
    for drv in [drv.clone(), structured(drv)] {
        let dirs = Dirs::new();
        let inputs = dirs.source(&[("package-lock.json", &lock()), ("index.js", b"")]);
        let mut requested = Vec::new();
        let out = dirs
            .realize(&drv, &inputs, |url| {
                requested.push(url.to_owned());
                get(url)
            })
            .unwrap()
            .object;
        assert_eq!(out.store_path, output(&files));
        for (name, bytes) in &files {
            let path = out.path.join(name);
            assert_eq!(&fs::read(&path).unwrap(), bytes, "{name}");
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o444, "{name}");
        }
        // Both URLs of the same tarball have an entry, but one was downloaded.
        assert_eq!(requested.len(), 2, "{requested:?}");
    }
}

/// `src = "${self}/"`, as `snowfall-lib`'s `get-file "/"` writes it with two
/// slashes. `unpackPhase` copies the directory all the same.
#[test]
fn accepts_slashes_after_the_src_directory() {
    let files = expected();
    let src = format!("{STORE}{SRC}");
    for slashes in ["/", "//"] {
        let mut drv = deps(&files, &src, json!({}));
        drv["env"]["src"] = json!(format!("{src}{slashes}"));
        for drv in [drv.clone(), structured(drv)] {
            let dirs = Dirs::new();
            let inputs = dirs.source(&[("package-lock.json", &lock())]);
            let out = dirs.realize(&drv, &inputs, get).unwrap().object;
            assert_eq!(out.store_path, output(&files));
        }
    }
    // Nothing below the directory, beside it or above it.
    for path in ["/.", "/..", "/../", "/web", "/web/", "//web", "x/"] {
        let mut drv = deps(&files, &src, json!({}));
        drv["env"]["src"] = json!(format!("{src}{path}"));
        let dirs = Dirs::new();
        let inputs = dirs.source(&[("package-lock.json", &lock()), ("web/x", b"")]);
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        assert!(
            matches!(error, BuildError::Unsupported(_)),
            "{path}: {error}"
        );
    }
}

/// A file with a slash after its name does not exist, and a link could lead
/// out of the store object.
#[test]
fn a_src_with_a_slash_must_be_a_directory() {
    let files = expected();
    let mut drv = deps(&files, &format!("{STORE}{SRC}"), json!({}));
    drv["env"]["src"] = json!(format!("{STORE}{SRC}/"));
    let dirs = Dirs::new();
    let mut inputs = dirs.source(&[]);
    let object = &mut inputs.objects[0];
    fs::remove_dir(&object.path).unwrap();
    let elsewhere = dirs.store.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    fs::write(elsewhere.join("package-lock.json"), lock()).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &object.path).unwrap();
    let target = elsewhere.to_str().unwrap();
    object.nar_hash = nar_hash(&["(", "type", "symlink", "target", target, ")"]);
    dirs.realize(&drv, &inputs, no_download).unwrap_err();

    let object = &mut inputs.objects[0];
    fs::remove_file(&object.path).unwrap();
    fs::write(&object.path, "{}").unwrap();
    object.nar_hash = nar_hash(&["(", "type", "regular", "contents", "{}", ")"]);
    let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
    assert!(
        error.to_string().contains("requires a directory src"),
        "{error}"
    );
}

/// The NAR hash of a single node given as its strings.
fn nar_hash(parts: &[&str]) -> String {
    let mut nar = Vec::new();
    for part in ["nix-archive-1"].iter().chain(parts) {
        nar.extend((part.len() as u64).to_le_bytes());
        nar.extend(part.as_bytes());
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
    format!("sha256:{}", nix32(&Sha256::digest(&nar)))
}

#[test]
fn prefers_a_shrinkwrap_where_the_build_phase_does() {
    let shrinkwrap = lock();
    let files = expected();
    let src = format!("{STORE}{SRC}");
    let dirs = Dirs::new();
    let inputs = dirs.source(&[
        ("npm-shrinkwrap.json", &shrinkwrap),
        ("package-lock.json", b"not the lockfile"),
    ]);
    // The lockfile is always stored as package-lock.json.
    let out = dirs
        .realize(&deps(&files, &src, json!({})), &inputs, get)
        .unwrap();
    assert_eq!(
        fs::read(out.object.path.join("package-lock.json")).unwrap(),
        shrinkwrap
    );
}

#[test]
fn skips_directories_named_like_a_lockfile() {
    let files = expected();
    let drv = deps(&files, &format!("{STORE}{SRC}"), json!({}));
    let shrinkwrap: (&str, &[u8]) = ("npm-shrinkwrap.json/file", b"");
    let dirs = Dirs::new();
    let inputs = dirs.source(&[shrinkwrap, ("package-lock.json", &lock())]);
    dirs.realize(&drv, &inputs, get).unwrap();

    // A build phase that tests with `-e` hands the directory to its tool,
    // which fails. So does having no lockfile left.
    let mut exists = drv.clone();
    exists["env"]["buildPhase"] = json!(EXISTS_BUILD_PHASE);
    for drv in [drv, exists] {
        let dirs = Dirs::new();
        let inputs = dirs.source(&[shrinkwrap, ("package-lock.json/file", b"")]);
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        assert!(error.to_string().contains("src has no "), "{error}");
    }
}

#[test]
fn rejects_wrong_tarballs_and_outputs() {
    let files = expected();
    let src = format!("{STORE}{SRC}");
    let dirs = Dirs::new();
    let inputs = dirs.source(&[("package-lock.json", &lock())]);
    let drv = deps(&files, &src, json!({}));
    let error = dirs
        .realize(&drv, &inputs, |_| Ok(Cursor::new(b"tampered".to_vec())))
        .unwrap_err();
    assert!(matches!(error, BuildError::Fixed { .. }));
    assert!(error.to_string().contains("integrity mismatch"), "{error}");

    // Every tarball matches the lockfile, but the output is pinned to another
    // cache.
    let other = cache(&lock(), &[(LEFT_URL, LEFT, "sha512")]);
    let error = dirs
        .realize(&deps(&other, &src, json!({})), &inputs, get)
        .unwrap_err();
    assert!(matches!(error, BuildError::Fixed { .. }));
    assert!(error.to_string().contains("hash mismatch"), "{error}");
}

#[test]
fn fails_closed_on_unsupported_derivations() {
    let files = expected();
    let src = format!("{STORE}{SRC}");
    let dirs = Dirs::new();
    let inputs = dirs.source(&[("package-lock.json", &lock())]);
    let drv = deps(&files, &src, json!({}));
    let phase = drv["env"]["buildPhase"].as_str().unwrap().to_owned();
    for (key, value, reason) in [
        (
            "postPatch",
            "cp ${./lock} package-lock.json",
            "postPatch is unsupported",
        ),
        ("sourceRoot", "source/web", "sourceRoot is unsupported"),
        ("patches", "/nix/store/x.patch", "patches is unsupported"),
        (
            "postBuild",
            "rm $out/package-lock.json",
            "postBuild is unsupported",
        ),
        ("dontUnpack", "1", "dontUnpack is unsupported"),
        ("dontInstall", "", "requires dontInstall"),
        ("NPM_FETCHER_VERSION", "2", "fetcherVersion 2"),
        ("NPM_CACHE_VERSION", "2", "fetcherVersion 2"),
        (
            "NIX_NPM_REGISTRY_OVERRIDES",
            "{\"example.invalid\":\"https://other.invalid\"}",
            "npmRegistryOverrides is unsupported",
        ),
        (
            "buildPhase",
            &format!("{phase}touch $out/extra\n"),
            "unsupported fetchNpmDeps buildPhase",
        ),
        (
            "src",
            "/nix/store/99999999999999999999999999999999-other",
            "requires src",
        ),
    ] {
        let mut drv = drv.clone();
        drv["env"][key] = json!(value);
        for drv in [drv.clone(), structured(drv)] {
            let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
            assert!(
                matches!(&error, BuildError::Unsupported(text) if text.contains(reason)),
                "{key}: {error}"
            );
        }
    }
}

#[test]
fn nested_env_replaces_a_structured_attribute() {
    let files = expected();
    let dirs = Dirs::new();
    let inputs = dirs.source(&[("package-lock.json", &lock())]);
    let drv = structured(deps(&files, &format!("{STORE}{SRC}"), json!({})));
    for (key, value) in [("postPatch", "rm package-lock.json"), ("dontUnpack", "1")] {
        let mut drv = drv.clone();
        // nixpkgs' setup script exports the nested one last.
        drv["structuredAttrs"][key] = json!("");
        drv["structuredAttrs"]["env"][key] = json!(value);
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        let reason = format!("{key} is unsupported");
        assert!(error.to_string().contains(&reason), "{error}");
    }
}

/// In Bash, assigning a string to an array replaces only its first element.
#[test]
fn nested_env_leaves_the_rest_of_a_list() {
    let files = expected();
    let dirs = Dirs::new();
    let inputs = dirs.source(&[("package-lock.json", &lock())]);
    let drv = structured(deps(&files, &format!("{STORE}{SRC}"), json!({})));
    let with = |key: &str, list: Value| {
        let mut drv = drv.clone();
        drv["structuredAttrs"][key] = list;
        drv["structuredAttrs"]["env"][key] = json!("");
        drv
    };
    for key in ["patches", "srcs"] {
        let drv = with(key, json!(["first", "second"]));
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        let reason = format!("{key} is unsupported");
        assert!(error.to_string().contains(&reason), "{error}");
    }
    // Bash does not export the array either.
    let drv = with("FORCE_EMPTY_CACHE", json!(["1"]));
    let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
    let reason = "FORCE_EMPTY_CACHE is both a list and in env";
    assert!(error.to_string().contains(reason), "{error}");
    // Nothing is left of a list with one element.
    let drv = with("patches", json!(["first"]));
    dirs.realize(&drv, &inputs, get).unwrap();
}

#[test]
fn fails_closed_on_unsupported_lockfiles() {
    let files = expected();
    let src = format!("{STORE}{SRC}");
    let drv = deps(&files, &src, json!({}));
    let one = |package: Value| {
        serde_json::to_vec(&json!({
            "lockfileVersion": 3,
            "packages": { "node_modules/x": package },
        }))
        .unwrap()
    };
    for (lock, reason) in [
        (
            one(json!({ "resolved": "git+ssh://git@github.com/x/y.git#0123" })),
            "Git dependency node_modules/x",
        ),
        (
            one(
                json!({ "resolved": "http://registry.npmjs.org/x.tgz", "integrity": sha512(LEFT) }),
            ),
            "without an HTTPS URL",
        ),
        (one(json!({ "resolved": LEFT_URL })), "no integrity"),
        (
            one(json!({ "version": "1.0.0" })),
            "no dependency with a resolved URL",
        ),
        (b"{".to_vec(), "invalid npm lockfile"),
    ] {
        let dirs = Dirs::new();
        let inputs = dirs.source(&[("package-lock.json", &lock)]);
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        assert!(error.to_string().contains(reason), "{reason}: {error}");
    }

    let dirs = Dirs::new();
    let inputs = dirs.source(&[("index.js", b"")]);
    let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("src has no npm-shrinkwrap.json or package-lock.json"),
        "{error}"
    );

    // A symbolic link could lead out of the source.
    let dirs = Dirs::new();
    let mut inputs = dirs.source(&[]);
    let outside = dirs.store.join("outside.json");
    fs::write(&outside, lock()).unwrap();
    let object = &mut inputs.objects[0];
    symlink(&outside, object.path.join("package-lock.json")).unwrap();
    let mut nar = Vec::new();
    for text in [
        "nix-archive-1",
        "(",
        "type",
        "directory",
        "entry",
        "(",
        "name",
        "package-lock.json",
        "node",
        "(",
        "type",
        "symlink",
        "target",
        outside.to_str().unwrap(),
        ")",
        ")",
        ")",
    ] {
        nar.extend_from_slice(&(text.len() as u64).to_le_bytes());
        nar.extend_from_slice(text.as_bytes());
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
    object.nar_hash = format!("sha256:{}", nix32(&Sha256::digest(&nar)));
    let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
    assert!(
        error.to_string().contains("is not a regular file"),
        "{error}"
    );
}

#[test]
fn plans_and_realizes_a_lockfile_from_a_fetched_source() {
    realize_with_source(FETCHZIP_POST_FETCH);
    // fetchzip as it was in nixpkgs from December 2020 to February 2021.
    let old = FETCHZIP_POST_FETCH
        .replace("chmod -R +w \"$unpackDir\"\n", "")
        .replace("ls -A \"$unpackDir\"", "ls \"$unpackDir\"")
        .replace("&& ls -A)", "&& echo *)")
        .replace(
            "\n\nchmod 755 \"$out\"\n",
            "chmod -R a-w \"$out\"\nchmod u+w \"$out\"\n",
        );
    realize_with_source(&old);
}

fn realize_with_source(fetchzip: &str) {
    let source: Files = vec![("package-lock.json".into(), lock())];
    let (source_hash, source_sri) = sri(&source);
    let source_out = FixedOutput::from_hash("source", source_hash).unwrap().path;
    let archive_url = "https://example.invalid/app.tar.gz";
    let archive = {
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut tar = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(lock().len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, "app-1.0.0/package-lock.json", &lock()[..])
            .unwrap();
        tar.into_inner().unwrap().finish().unwrap()
    };
    let source_drv = json!({
        "version": 4,
        "name": "source",
        "system": "x86_64-linux",
        "builder": BASH,
        "args": ["-e", format!("{STORE}{DEFAULT_BUILDER}")],
        "env": { "out": source_out },
        "inputs": { "srcs": [DEFAULT_BUILDER], "drvs": {} },
        "outputs": { "out": { "method": "nar", "hash": source_sri } },
        "structuredAttrs": {
            "urls": [archive_url],
            "downloadToTemp": true,
            "postFetch": fetchzip,
            "outputHashMode": "recursive",
        },
    });
    let files = expected();
    let deps_drv = deps(
        &files,
        &source_out,
        json!({ SRC_DRV: { "outputs": ["out"], "dynamicOutputs": {} } }),
    );
    let full = |drv: &str| format!("{STORE}{drv}");
    let entry = |output: String, json: Value| ClosureDerivation {
        outputs: BTreeMap::from([("out".into(), output)]),
        json,
    };
    let closure = FlakeClosure {
        attribute: "packages.x86_64-linux.default".into(),
        drv_path: full(DEPS_DRV),
        output_name: Some("out".into()),
        sources: BTreeSet::from([full(DEFAULT_BUILDER), full(SOURCE_STDENV)]),
        generated_sources: BTreeMap::new(),
        generated_texts: BTreeMap::new(),
        generated_text_references: BTreeMap::new(),
        source_derivations: BTreeMap::new(),
        imported_outputs: BTreeMap::new(),
        derivations: BTreeMap::from([
            (full(SRC_DRV), entry(source_out, source_drv)),
            (full(DEPS_DRV), entry(output(&files), deps_drv)),
        ]),
    };
    let dirs = Dirs::new();
    let plan = ClosurePlan::new(
        &closure,
        None,
        &Client::default(),
        BuildDirs::new(&dirs.store, &dirs.builds),
        ClosureOptions::new(),
        |_| -> io::Result<Cursor<Vec<u8>>> { Err(io::ErrorKind::NotFound.into()) },
    )
    .unwrap();
    // The source is fetched first, although its path sorts last.
    assert_eq!(plan.fetches(), [full(SRC_DRV), full(DEPS_DRV)]);
    assert!(plan.builds().is_empty());
    let report = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url| match url {
                url if url == archive_url => Ok(Cursor::new(archive.clone())),
                url => get(url),
            },
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    let fetched: Vec<_> = report.fetched.iter().map(|f| f.drv.as_str()).collect();
    assert_eq!(fetched, [full(SRC_DRV), full(DEPS_DRV)]);
    assert_eq!(report.fetched[1].store_path, output(&files));
}

#[test]
fn graph_skips_a_sibling_whose_src_is_missing() {
    let files = expected();
    let src = format!("{STORE}{SRC}");
    let missing = "/nix/store/99999999999999999999999999999999-missing";
    let first = "00000000000000000000000000000000-app-npm-deps.drv";
    let doc = serde_json::to_vec(&json!({
        "version": 4,
        "derivations": {
            first: deps(&files, missing, json!({
                "99999999999999999999999999999999-missing.drv":
                    { "outputs": ["out"], "dynamicOutputs": {} },
            })),
            DEPS_DRV: deps(&files, &src, json!({})),
        },
    }))
    .unwrap();
    let dirs = Dirs::new();
    let inputs = dirs.source(&[("package-lock.json", &lock())]);
    let graph = BuildGraph::from_json(&doc, first, &dirs.builds, &inputs).unwrap();
    assert_eq!(graph.order().collect::<Vec<_>>(), [DEPS_DRV]);
    let outputs = graph
        .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut Fetcher::new(get))
        .unwrap();
    assert_eq!(outputs["out"].object.store_path, output(&files));
}

#[test]
fn graph_prefers_a_direct_fetcher_to_a_lockfile_reader() {
    let files = expected();
    let npm = "00000000000000000000000000000000-app-npm-deps.drv";
    let mut archive = deps(&files, &format!("{STORE}{SRC}"), json!({}));
    archive["env"] = json!({ "out": output(&files) });
    archive["structuredAttrs"] = json!({
        "urls": ["https://example.invalid/cache.tar.gz"],
        "downloadToTemp": true,
        "postFetch": FETCHZIP_POST_FETCH,
        "outputHashMode": "recursive",
    });
    let doc = serde_json::to_vec(&json!({
        "version": 4,
        "derivations": {
            npm: deps(&files, &format!("{STORE}{SRC}"), json!({})),
            DEPS_DRV: archive,
        },
    }))
    .unwrap();
    let dirs = Dirs::new();
    let inputs = dirs.source(&[("package-lock.json", &lock())]);
    let graph = BuildGraph::from_json(&doc, npm, &dirs.builds, &inputs).unwrap();
    assert_eq!(graph.order().collect::<Vec<_>>(), [DEPS_DRV]);
}

#[test]
fn the_binary_cache_does_not_need_the_src() {
    use ed25519_dalek::{Signer, SigningKey};
    let files = expected();
    let out = output(&files);
    let nar = nar_from_files(files.iter().map(|(p, b)| (p.as_str(), b.as_slice(), false))).unwrap();
    let hash = format!("sha256:{}", nix32(&Sha256::digest(&nar)));
    let size = nar.len();
    let signer = SigningKey::from_bytes(&[9; 32]);
    let public = BASE64_STANDARD.encode(signer.verifying_key().as_bytes());
    let sig = signer.sign(format!("1;{out};{hash};{size};").as_bytes());
    let narinfo = format!(
        "StorePath: {out}\nURL: nar/{}.nar\nCompression: none\nFileHash: {hash}\n\
         FileSize: {size}\nNarHash: {hash}\nNarSize: {size}\nReferences: \nSig: test-1:{}\n",
        &hash[7..],
        BASE64_STANDARD.encode(sig.to_bytes())
    );
    let client = Client::new(&format!("test-1:{public}")).unwrap();

    // Neither the source, nor a derivation that would make it, is staged.
    let missing = "99999999999999999999999999999999-missing.drv";
    let edge = json!({ missing: { "outputs": ["out"], "dynamicOutputs": {} } });
    let source = format!("{STORE}{SRC}");
    let output = "/nix/store/99999999999999999999999999999999-missing";
    for (src, drvs, reason) in [
        (
            &*source,
            json!({}),
            format!("missing npm-deps src {source}"),
        ),
        (output, edge, "requires src among the inputs".to_owned()),
    ] {
        let drv = deps(&files, src, drvs);
        let doc = json!({ "version": 4, "derivations": { DEPS_DRV: drv } });
        let dirs = Dirs::new();
        let graph = BuildGraph::from_json(
            &serde_json::to_vec(&doc).unwrap(),
            DEPS_DRV,
            &dirs.builds,
            &StoreInputs::default(),
        )
        .unwrap();
        let error = graph
            .execute_trusted_with_fetcher(
                &mut BuildCache::default(),
                &mut Fetcher::new(no_download)
                    .with_binary_cache(&client, |_: &str| -> io::Result<&'static [u8]> {
                        Err(io::ErrorKind::NotFound.into())
                    }),
            )
            .unwrap_err();
        assert!(error.to_string().contains(&reason), "{error}");
        let outputs = graph
            .execute_trusted_with_fetcher(
                &mut BuildCache::default(),
                &mut Fetcher::new(no_download).with_binary_cache(&client, |key: &str| {
                    Ok(Cursor::new(match key.ends_with(".narinfo") {
                        true => narinfo.clone().into_bytes(),
                        false => nar.clone(),
                    }))
                }),
            )
            .unwrap();
        assert_eq!(outputs["out"].object.store_path, out);
    }
}

/// The source is staged as another derivation's input, but not as the
/// fetcher's own `src`, so its lockfile must not name any download.
#[test]
fn does_not_read_a_src_staged_for_another_derivation() {
    let files = expected();
    let source = format!("{STORE}{SRC}");
    let producer = "99999999999999999999999999999999-app.drv";
    let user = "11111111111111111111111111111111-user.drv";
    let out = format!("{STORE}11111111111111111111111111111111-user");
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        os => os,
    };
    let system = format!("{}-{os}", std::env::consts::ARCH);
    let doc = serde_json::to_vec(&json!({
        "version": 4,
        "derivations": {
            user: {
                "version": 4,
                "name": "user",
                "system": system,
                "builder": format!("{source}/builder"),
                "args": ["-c", ":"],
                "env": { "out": out, "src": source, "deps": output(&files) },
                "inputs": {
                    "srcs": [],
                    "drvs": { DEPS_DRV: { "outputs": ["out"], "dynamicOutputs": {} }, producer: { "outputs": ["out"], "dynamicOutputs": {} } },
                },
                "outputs": { "out": { "path": &out[STORE.len()..] } },
            },
            DEPS_DRV: deps(&files, &source, json!({})),
        },
    }))
    .unwrap();
    let dirs = Dirs::new();
    let mut inputs = dirs.source(&[("package-lock.json", &lock())]);
    let output = Input::Output {
        drv: producer.into(),
        output: "out".into(),
    };
    inputs.bindings = BTreeMap::from([(output, source.clone())]);
    let graph = BuildGraph::from_json(&doc, user, &dirs.builds, &inputs).unwrap();
    let error = graph
        .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut Fetcher::new(no_download))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains(&format!("missing npm-deps src {source}")),
        "{error}"
    );
}

#[test]
fn no_error_shows_the_secret_in_the_url_of_a_package() {
    let files = expected();
    let drv = deps(&files, &format!("{STORE}{SRC}"), json!({}));
    let lock = String::from_utf8(lock()).unwrap();
    for url in secrets::urls("npm.example.invalid/left.tgz") {
        let resolved = lock.replace(LEFT_URL, &url);
        let git = lock.replace(LEFT_URL, &url.replace("https", "git+https"));
        // The name of a package that npm installs from a URL.
        let name = lock.replace("node_modules/left", &format!("node_modules/{url}"));
        let name = name.replace(&sha512(LEFT), "sha512-?");
        for lock in [resolved, git, name] {
            let dirs = Dirs::new();
            let inputs = dirs.source(&[("package-lock.json", lock.as_bytes())]);
            let error = dirs.realize(&drv, &inputs, secrets::refuse).unwrap_err();
            secrets::check(&error, &url);
        }
    }
}
