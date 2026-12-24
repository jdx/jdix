//! nixpkgs' `fetchYarnDeps` realized natively from synthetic lockfiles.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "support/secrets.rs"]
mod secrets;
#[path = "support/temp.rs"]
mod temp;

use base64::prelude::*;
use jdix_nix_build::{
    BuildCache, BuildError, BuildGraph, Fetcher, Input, LocalObject, StoreInputs, StoreOutput,
};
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
const TOOL: &str = "/nix/store/33333333333333333333333333333333-prefetch-yarn-deps-26.11";
const SRC: &str = "44444444444444444444444444444444-source";
const DEPS_DRV: &str = "55555555555555555555555555555555-offline.drv";
const NAME: &str = "offline";

const BUILD_PHASE: &str = r"runHook preBuild

yarnLock=${yarnLock:=$PWD/yarn.lock}
mkdir -p $out
(cd $out; prefetch-yarn-deps --verbose --builder $yarnLock)

runHook postBuild
";

const LEFT_URL: &str = "https://registry.yarnpkg.com/left/-/left-1.0.0.tgz";
const LEFT: &[u8] = b"left tarball";
const RIGHT_URL: &str = "https://registry.npmjs.org/@scope/right/-/right-2.0.0.tgz";
const RIGHT: &[u8] = b"right tarball";

type Files = Vec<(String, Vec<u8>)>;

fn sri(files: &Files) -> (FixedHash, String) {
    let nar = nar_from_files(files.iter().map(|(p, b)| (p.as_str(), b.as_slice(), false))).unwrap();
    let hash = FixedHash::Nar(Sha256::digest(&nar).into());
    (hash, hash.sri())
}

/// One tarball pinned by its SHA-1 alone, and one by an `integrity` that
/// replaces a wrong SHA-1.
fn lock() -> String {
    format!(
        "# yarn lockfile v1\n\n\n\"@scope/right@^2.0.0\":\n  version \"2.0.0\"\n  resolved \"{RIGHT_URL}#{}\"\n  integrity sha512-{}\n  dependencies:\n    left \"^1.0.0\"\n\nleft@^1.0.0, left@~1.0.0:\n  version \"1.0.0\"\n  resolved \"{LEFT_URL}#{}\"\n\n\"local@file:local\":\n  version \"0.0.0\"\n",
        "0".repeat(40),
        BASE64_STANDARD.encode(Sha512::digest(RIGHT)),
        hex::encode(Sha1::digest(LEFT)),
    )
}

fn expected(lock: &str) -> Files {
    let file = |name: &str, bytes: &[u8]| (name.to_owned(), bytes.to_vec());
    vec![
        file(
            "https___registry.npmjs.org__scope_right___right_2.0.0.tgz",
            RIGHT,
        ),
        file("left___left_1.0.0.tgz", LEFT),
        file("yarn.lock", lock.as_bytes()),
    ]
}

fn get(url: &str) -> io::Result<Cursor<Vec<u8>>> {
    match url {
        LEFT_URL => Ok(Cursor::new(LEFT.to_vec())),
        RIGHT_URL => Ok(Cursor::new(RIGHT.to_vec())),
        other => Err(io::Error::new(io::ErrorKind::NotFound, other.to_owned())),
    }
}

/// `fetchYarnDeps` with `yarnLock`, as nixpkgs generates it.
fn deps(files: &Files, yarn_lock: &str) -> Value {
    let (hash, sri) = sri(files);
    json!({
        "version": 4,
        "name": NAME,
        "system": "x86_64-linux",
        "builder": BASH,
        "args": ["-e", format!("{STORE}{SOURCE_STDENV}"), format!("{STORE}{DEFAULT_BUILDER}")],
        "env": {
            "GIT_SSL_CAINFO": "/no-cert-file.crt",
            "buildPhase": BUILD_PHASE,
            "builder": BASH,
            "dontInstall": "1",
            "dontUnpack": "1",
            "doCheck": "",
            "name": NAME,
            "nativeBuildInputs": TOOL,
            "out": FixedOutput::from_hash(NAME, hash).unwrap().path,
            "outputHash": sri,
            "outputHashMode": "recursive",
            "patches": "",
            "yarnLock": yarn_lock,
        },
        "inputs": { "srcs": [DEFAULT_BUILDER, SOURCE_STDENV, SRC], "drvs": {} },
        "outputs": { "out": { "method": "nar", "hash": sri } },
    })
}

fn in_src(path: &str) -> String {
    format!("{STORE}{SRC}{path}")
}

struct Dirs {
    _tmp: TempDir,
    builds: PathBuf,
    store: PathBuf,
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

/// The hash of an archive of these tokens.
fn nar_hash(parts: &[&str]) -> String {
    let mut nar = Vec::new();
    for part in ["nix-archive-1"].iter().chain(parts) {
        nar.extend((part.len() as u64).to_le_bytes());
        nar.extend(part.as_bytes());
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
    format!("sha256:{}", nix32(&Sha256::digest(&nar)))
}

fn check(output: StoreOutput, files: &Files) {
    let dir = &output.object.path;
    assert_eq!(fs::read_dir(dir).unwrap().count(), files.len());
    for (name, bytes) in files {
        assert_eq!(&fs::read(dir.join(name)).unwrap(), bytes, "{name}");
    }
}

#[test]
fn realizes_an_offline_cache() {
    let lock = lock();
    let files = expected(&lock);
    let whole = deps(&files, &in_src("/web/yarn.lock"));

    let mut spaced = whole.clone();
    spaced["env"]["buildPhase"] = json!(BUILD_PHASE.replace("$yarnLock)", "$yarnLock )"));

    // nixpkgs before October 2022.
    let mut inline = whole.clone();
    let env = inline["env"].as_object_mut().unwrap();
    env.remove("yarnLock");
    let phase = format!(
        "mkdir -p $out\n(cd $out; prefetch-yarn-deps --verbose --builder {})\n",
        in_src("/web/yarn.lock")
    );
    env.insert("buildPhase".into(), json!(phase));

    let mut structured = whole.clone();
    let mut attrs = whole["env"].clone();
    attrs.as_object_mut().unwrap().remove("out");
    attrs["dontInstall"] = json!(true);
    attrs["dontUnpack"] = json!(true);
    attrs["nativeBuildInputs"] = json!([TOOL]);
    structured["env"] = json!({ "out": whole["env"]["out"] });
    structured["structuredAttrs"] = attrs;

    for drv in [whole, spaced, inline, structured] {
        let dirs = Dirs::new();
        let inputs = dirs.source(&[("web/yarn.lock", lock.as_bytes())]);
        check(dirs.realize(&drv, &inputs, get).unwrap(), &files);
    }
}

#[test]
fn reads_the_lockfile_in_the_root_of_src() {
    let lock = lock();
    let files = expected(&lock);
    let mut drv = deps(&files, "");
    let env = drv["env"].as_object_mut().unwrap();
    env.remove("yarnLock");
    env.insert("dontUnpack".into(), json!(""));
    for slash in ["", "/"] {
        drv["env"]["src"] = json!(in_src(slash));
        let dirs = Dirs::new();
        let inputs = dirs.source(&[("yarn.lock", lock.as_bytes())]);
        check(dirs.realize(&drv, &inputs, get).unwrap(), &files);
    }
}

#[test]
fn reads_a_lockfile_that_is_an_input() {
    let lock = lock();
    let files = expected(&lock);
    let dirs = Dirs::new();
    let mut inputs = dirs.source(&[]);
    let object = &mut inputs.objects[0];
    fs::remove_dir(&object.path).unwrap();
    fs::write(&object.path, &lock).unwrap();
    object.nar_hash = nar_hash(&["(", "type", "regular", "contents", &lock, ")"]);
    let output = dirs.realize(&deps(&files, &in_src("")), &inputs, get);
    check(output.unwrap(), &files);
}

#[test]
fn verifies_each_tarball_and_the_output() {
    let lock = lock();
    let files = expected(&lock);
    let drv = deps(&files, &in_src("/yarn.lock"));
    for bad in [LEFT_URL, RIGHT_URL] {
        let dirs = Dirs::new();
        let inputs = dirs.source(&[("yarn.lock", lock.as_bytes())]);
        let error = dirs
            .realize(&drv, &inputs, |url| match url == bad {
                true => Ok(Cursor::new(b"other".to_vec())),
                false => get(url),
            })
            .unwrap_err();
        assert!(matches!(error, BuildError::Fixed { .. }), "{error}");
        let expected = format!("{bad} integrity mismatch");
        assert!(error.to_string().contains(&expected), "{error}");
    }

    // Each tarball is right, but the output is not the pinned one.
    let mut other = files.clone();
    other[0].1.push(b'x');
    let dirs = Dirs::new();
    let inputs = dirs.source(&[("yarn.lock", lock.as_bytes())]);
    let error = dirs
        .realize(&deps(&other, &in_src("/yarn.lock")), &inputs, get)
        .unwrap_err();
    assert!(matches!(error, BuildError::Fixed { .. }), "{error}");
}

fn refused(drv: &Value, lock: &str) -> String {
    let dirs = Dirs::new();
    let inputs = dirs.source(&[("yarn.lock", lock.as_bytes())]);
    let error = dirs
        .realize(drv, &inputs, |url| panic!("unexpected download of {url}"))
        .unwrap_err();
    assert!(matches!(error, BuildError::Unsupported(_)), "{error}");
    error.to_string()
}

#[test]
fn refuses_other_derivations() {
    let lock = lock();
    let good = deps(&expected(&lock), &in_src("/yarn.lock"));
    let mirror = BUILD_PHASE.replace(
        "$yarnLock)",
        "$yarnLock --mirrorUrl https://mirror.example/)",
    );
    for (key, value, reason) in [
        ("buildPhase", mirror.as_str(), "mirrorUrl is unsupported"),
        (
            "buildPhase",
            "prefetch-yarn-deps",
            "unsupported fetchYarnDeps buildPhase",
        ),
        ("dontInstall", "", "requires dontInstall"),
        ("dontBuild", "1", "dontBuild is unsupported"),
        ("patches", "/nix/store/a.patch", "patches is unsupported"),
        ("postPatch", "true", "postPatch is unsupported"),
        ("preBuild", "true", "preBuild is unsupported"),
        ("postBuild", "true", "postBuild is unsupported"),
        ("yarnLock", "", "requires yarnLock or src"),
        (
            "yarnLock",
            "yarn.lock",
            "unsupported fetchYarnDeps yarnLock",
        ),
        (
            "yarnLock",
            "/nix/store/44444444444444444444444444444444-source/../x",
            "unsupported fetchYarnDeps yarnLock",
        ),
        (
            "yarnLock",
            "/nix/store/99999999999999999999999999999999-other/yarn.lock",
            "requires its lockfile among the inputs",
        ),
    ] {
        let mut drv = good.clone();
        drv["env"][key] = json!(value);
        let error = refused(&drv, &lock);
        assert!(error.contains(reason), "{key}: {error}");
    }
}

#[test]
fn refuses_git_dependencies() {
    let lock = lock().replace(LEFT_URL, "https://codeload.github.com/o/left/tar.gz/v1");
    let drv = deps(&expected(&lock), &in_src("/yarn.lock"));
    let error = refused(&drv, &lock);
    assert!(
        error.contains("has a Git dependency left@^1.0.0"),
        "{error}"
    );
}

#[test]
fn does_not_follow_symlinks() {
    let lock = lock();
    for (path, link) in [("/yarn.lock", "yarn.lock"), ("/web/yarn.lock", "web")] {
        let dirs = Dirs::new();
        let outside = dirs.store.join("outside");
        if link == "web" {
            fs::create_dir(&outside).unwrap();
            fs::write(outside.join("yarn.lock"), &lock).unwrap();
        } else {
            fs::write(&outside, &lock).unwrap();
        }
        let mut inputs = dirs.source(&[]);
        let object = &mut inputs.objects[0];
        symlink(&outside, object.path.join(link)).unwrap();
        let target = outside.to_str().unwrap();
        let mut parts = vec!["(", "type", "directory", "entry", "(", "name", link, "node"];
        parts.extend(["(", "type", "symlink", "target", target, ")", ")", ")"]);
        object.nar_hash = nar_hash(&parts);
        let drv = deps(&expected(&lock), &in_src(path));
        let error = dirs
            .realize(&drv, &inputs, |url| panic!("unexpected download of {url}"))
            .unwrap_err();
        assert!(matches!(error, BuildError::Fixed { .. }), "{error}");
        let error = error.to_string();
        assert!(
            error.contains("is not a regular file") || error.contains("is not in a directory"),
            "{error}"
        );
    }
}

#[test]
fn no_error_shows_the_secret_in_the_url_of_a_package() {
    let lock = lock();
    let drv = deps(&expected(&lock), &in_src("/yarn.lock"));
    for url in secrets::urls("npm.example.invalid/left.tgz") {
        for lock in [
            lock.replace(LEFT_URL, &url),
            lock.replace("left@~1.0.0", &format!("left@{url}")),
            lock.replace("left@~1.0.0", &format!("left@{url}"))
                .replace(LEFT_URL, &url.replace("https", "git+https")),
        ] {
            let dirs = Dirs::new();
            let inputs = dirs.source(&[("yarn.lock", lock.as_bytes())]);
            let error = dirs.realize(&drv, &inputs, secrets::refuse).unwrap_err();
            secrets::check(&error, &url);
        }
    }
}
