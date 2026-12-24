//! nixpkgs' `fetchYarnBerryDeps` realized natively from synthetic lockfiles.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "support/secrets.rs"]
mod secrets;
#[path = "support/temp.rs"]
mod temp;

use flate2::{Compression, write::GzEncoder};
use jdix_nix_build::{
    BuildCache, BuildError, BuildGraph, Fetcher, Input, LocalObject, StoreInputs, StoreOutput,
};
use jdix_store::derivation::FixedHash;
use jdix_store::identity::FixedOutput;
use jdix_store::source::nar_from_files;
use serde_json::{Value, json};
use sha2::{Digest, Sha256, Sha512};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Cursor, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use temp::TempDir;

const STORE: &str = "/nix/store/";
const BASH: &str = "/nix/store/11111111111111111111111111111111-bash-5.2/bin/bash";
const DEFAULT_BUILDER: &str = "22222222222222222222222222222222-default-builder.sh";
const SOURCE_STDENV: &str = "77777777777777777777777777777777-source-stdenv.sh";
const FETCHER: &str = "/nix/store/33333333333333333333333333333333-yarn-berry-4-fetcher-1.3.1";
const SRC: &str = "44444444444444444444444444444444-source";
const MISSING: &str = "66666666666666666666666666666666-missing.json";
const LOCK_FILE: &str = "99999999999999999999999999999999-yarn.lock";
const DEPS_DRV: &str = "55555555555555555555555555555555-offline.drv";
const NAME: &str = "offline";

const BUILD_PHASE: &str = "runHook preBuild

yarnLock=${yarnLock:=$PWD/yarn.lock}
yarn-berry-fetcher fetch $yarnLock $missingHashes

runHook postBuild
";

const X_URL: &str = "https://registry.npmjs.org/x/-/x-1.0.0.tgz";
const Y_URL: &str = "https://registry.npmjs.org/@scope/y/-/y-2.0.0-rc.1.tgz";
/// The checksum that Yarn 4.9.2 itself wrote to its `yarn.lock` for a registry
/// package `x` with the tarball of `x_tarball`.
const X_CHECKSUM: &str = "04f3eae90e22563372f9d30aa3a70e3e4af88a444906863d448451abb8fc340003fbd359bbeb371b8d70f8e7f020ce0f48049c2ca9ebcdfaf9c805181cb9392a";

/// A gzipped tar archive of entries with a name, mode, type, link target and
/// contents.
fn tarball(entries: &[(&str, u32, u8, &str, &str)]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (name, mode, kind, link, contents) in entries {
        let mut block = [0; 512];
        let mut put = |at: usize, text: &str| {
            block[at..at + text.len()].copy_from_slice(text.as_bytes());
        };
        put(0, name);
        put(100, &format!("{mode:07o}"));
        put(108, "0000000");
        put(116, "0000000");
        put(124, &format!("{:011o}", contents.len()));
        put(136, "00000000000");
        put(148, "        ");
        put(157, link);
        put(257, "ustar\x0000");
        block[156] = *kind;
        let sum: u32 = block.iter().map(|byte| u32::from(*byte)).sum();
        block[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        tar.extend(block);
        tar.extend(contents.as_bytes());
        tar.resize(tar.len().next_multiple_of(512), 0);
    }
    tar.resize(tar.len() + 1024, 0);
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(&tar).unwrap();
    gzip.finish().unwrap()
}

const X_JSON: &str = r#"{"name":"x","version":"1.0.0"}"#;

fn x_tarball() -> Vec<u8> {
    tarball(&[
        ("package/package.json", 0o644, b'0', "", X_JSON),
        ("package/lib/é.js", 0o644, b'0', "", "one"),
        ("package/dir", 0o755, b'5', "", ""),
        ("package/a.js", 0o644, b'0', "", "second"),
        ("package/link", 0o777, b'2', "a.js", ""),
        ("package/hard", 0o644, b'1', "package/a.js", ""),
        ("package/empty", 0o644, b'0', "", ""),
        // Not in the package.
        ("top", 0o644, b'0', "", "no root"),
        ("package/../up", 0o644, b'0', "", "up"),
        ("./package/dot//two.js", 0o644, b'0', "", "two"),
    ])
}

fn y_tarball() -> Vec<u8> {
    tarball(&[
        ("y/bin/run", 0o755, b'0', "", "#!/bin/sh\n"),
        // nixpkgs' fetcher keeps the entry before it. Yarn itself would not.
        ("y/bin/run", 0o644, b'0', "", "second"),
    ])
}

/// Yarn's archive of files with a name, Unix mode and contents, all stored.
fn zip(entries: &[(&str, u32, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut directory = Vec::new();
    for (name, mode, contents) in entries {
        let start = u32::try_from(out.len()).unwrap();
        let mut crc = flate2::Crc::new();
        crc.update(contents.as_bytes());
        let len = u32::try_from(contents.len()).unwrap().to_le_bytes();
        let mut fields = vec![if name.ends_with('/') { 20 } else { 10 }, 0];
        fields.extend([0, if name.is_ascii() { 0 } else { 8 }]);
        fields.extend([0, 0, 0x40, 0xae, 0xd6, 0x08]);
        fields.extend(crc.sum().to_le_bytes());
        fields.extend([len, len].concat());
        fields.extend([u8::try_from(name.len()).unwrap(), 0, 0, 0]);
        out.extend(
            [
                b"PK\x03\x04",
                &fields[..],
                name.as_bytes(),
                contents.as_bytes(),
            ]
            .concat(),
        );
        directory.extend([b"PK\x01\x02\x3f\x03", &fields[..], &[0; 6]].concat());
        directory.extend((mode << 16).to_le_bytes());
        directory.extend(start.to_le_bytes());
        directory.extend(name.as_bytes());
    }
    let count = u8::try_from(entries.len()).unwrap();
    let start = u32::try_from(out.len()).unwrap();
    out.extend(&directory);
    out.extend([b'P', b'K', 5, 6, 0, 0, 0, 0, count, 0, count, 0]);
    out.extend(u32::try_from(directory.len()).unwrap().to_le_bytes());
    out.extend(start.to_le_bytes());
    out.extend([0; 2]);
    out
}

const DIR: u32 = 0o040_755;
const FILE: u32 = 0o100_644;

fn x_zip() -> Vec<u8> {
    zip(&[
        ("node_modules/", DIR, ""),
        ("node_modules/x/", DIR, ""),
        ("node_modules/x/package.json", FILE, X_JSON),
        ("node_modules/x/lib/", DIR, ""),
        ("node_modules/x/lib/é.js", FILE, "one"),
        ("node_modules/x/dir/", DIR, ""),
        ("node_modules/x/a.js", FILE, "second"),
        ("node_modules/x/link", 0o120_777, "a.js"),
        ("node_modules/x/empty", FILE, ""),
        ("node_modules/x/dot/", DIR, ""),
        ("node_modules/x/dot/two.js", FILE, "two"),
    ])
}

fn y_zip() -> Vec<u8> {
    zip(&[
        ("node_modules/", DIR, ""),
        ("node_modules/@scope/", DIR, ""),
        ("node_modules/@scope/y/", DIR, ""),
        ("node_modules/@scope/y/bin/", DIR, ""),
        ("node_modules/@scope/y/bin/run", 0o100_755, "#!/bin/sh\n"),
    ])
}

/// A project with a package, one that Yarn does not fetch on every platform and
/// so has no checksum, and a patched one.
fn lock() -> String {
    format!(
        r#"# This file is generated by running "yarn install" inside your project.

__metadata:
  version: 8
  cacheKey: 10c0

"@scope/y@npm:^2.0.0-rc":
  version: 2.0.0-rc.1
  resolution: "@scope/y@npm:2.0.0-rc.1"
  conditions: os=linux & cpu=x64
  languageName: node
  linkType: hard

"app@workspace:.":
  version: 0.0.0-use.local
  resolution: "app@workspace:."
  dependencies:
    x: "npm:^1.0.0"
  languageName: unknown
  linkType: soft

"x@npm:1.0.0, x@npm:^1.0.0":
  version: 1.0.0
  resolution: "x@npm:1.0.0"
  dependencies:
    "@scope/y": "npm:^2.0.0-rc"
  checksum: 10c0/{X_CHECKSUM}
  languageName: node
  linkType: hard

"x@patch:x@npm%3A^1.0.0#optional!builtin<compat/x>":
  version: 1.0.0
  resolution: "x@patch:x@npm%3A1.0.0#optional!builtin<compat/x>::version=1.0.0&hash=d11327"
  languageName: node
  linkType: hard
"#
    )
}

fn missing() -> String {
    let digest = hex::encode(Sha512::digest(y_zip()));
    format!("{{\n  \"@scope/y@npm:2.0.0-rc.1\": \"{digest}\"\n}}\n")
}

fn get(url: &str) -> io::Result<Cursor<Vec<u8>>> {
    Ok(Cursor::new(match url {
        X_URL => x_tarball(),
        Y_URL => y_tarball(),
        other => return Err(io::Error::new(io::ErrorKind::NotFound, other.to_owned())),
    }))
}

fn hash(files: &[(&str, &[u8])]) -> FixedHash {
    let nar = nar_from_files(files.iter().map(|(path, bytes)| (*path, *bytes, false))).unwrap();
    FixedHash::Nar(Sha256::digest(&nar).into())
}

/// The hash of the offline cache of `lock` and `missing`.
fn cache() -> FixedHash {
    hash(&[
        (
            "cache/@scope-y-npm-2.0.0-rc.1-7f826dc371-10c0.zip",
            &y_zip(),
        ),
        ("cache/x-npm-1.0.0-56fe61b01b-04f3eae90e.zip", &x_zip()),
        ("missing-hashes.json", missing().as_bytes()),
        ("yarn.lock", lock().as_bytes()),
    ])
}

/// `fetchYarnBerryDeps` as nixpkgs generated it without structured attributes.
fn deps(hash: FixedHash) -> Value {
    json!({
        "version": 4,
        "name": NAME,
        "system": "x86_64-linux",
        "builder": BASH,
        "args": ["-e", format!("{STORE}{SOURCE_STDENV}"), format!("{STORE}{DEFAULT_BUILDER}")],
        "env": {
            "buildPhase": BUILD_PHASE,
            "builder": BASH,
            "dontFixup": "1",
            "dontInstall": "1",
            "dontUnpack": "",
            "missingHashes": format!("{STORE}{MISSING}"),
            "name": NAME,
            "nativeBuildInputs": FETCHER,
            "out": FixedOutput::from_hash(NAME, hash).unwrap().path,
            "outputHash": hash.sri(),
            "outputHashMode": "recursive",
            "src": format!("{STORE}{SRC}"),
        },
        "inputs": { "srcs": [DEFAULT_BUILDER, MISSING, SOURCE_STDENV, SRC], "drvs": {} },
        "outputs": { "out": { "method": "nar", "hash": hash.sri() } },
    })
}

/// The same derivation with structured attributes.
fn structured(mut drv: Value) -> Value {
    let mut attrs = drv["env"].as_object().unwrap().clone();
    let out = attrs.remove("out").unwrap();
    attrs["dontFixup"] = json!(true);
    attrs["dontInstall"] = json!(true);
    attrs["dontUnpack"] = json!(false);
    attrs["nativeBuildInputs"] = json!([FETCHER]);
    drv["env"] = json!({ "out": out });
    drv["structuredAttrs"] = Value::Object(attrs);
    drv
}

/// The same derivation with its lockfile given as a file and no source.
fn from_lock_file(mut drv: Value) -> Value {
    let env = drv["env"].as_object_mut().unwrap();
    env.remove("src");
    env.insert("dontUnpack".into(), json!("1"));
    env.insert("yarnLock".into(), json!(format!("{STORE}{LOCK_FILE}")));
    drv["inputs"]["srcs"] = json!([DEFAULT_BUILDER, MISSING, SOURCE_STDENV, LOCK_FILE]);
    drv
}

struct Dirs {
    _tmp: TempDir,
    builds: PathBuf,
    store: PathBuf,
}

impl Dirs {
    fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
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

    /// The derivation's inputs: `lock` in a source directory or as a file, as
    /// `name` says, and `missing`.
    fn inputs(&self, name: &'static str, lock: &str, missing: &str) -> StoreInputs {
        let path = self.store.join(name);
        let nar = if name == SRC {
            fs::create_dir(&path).unwrap();
            fs::write(path.join("yarn.lock"), lock).unwrap();
            nar_from_files([("yarn.lock", lock.as_bytes(), false)]).unwrap()
        } else {
            fs::write(&path, lock).unwrap();
            file_nar(lock)
        };
        let missing_path = self.store.join(MISSING);
        fs::write(&missing_path, missing).unwrap();
        let objects = [
            (name, path, nar),
            (MISSING, missing_path, file_nar(missing)),
        ];
        let mut inputs = StoreInputs {
            objects: Vec::new(),
            bindings: BTreeMap::new(),
            sandbox_paths: BTreeMap::new(),
            cores: Some(1),
        };
        for (name, path, nar) in objects {
            let store_path = format!("{STORE}{name}");
            let digest = Sha256::digest(nar);
            inputs
                .bindings
                .insert(Input::Source(name.into()), store_path.clone());
            inputs.objects.push(LocalObject {
                store_path,
                nar_hash: format!("sha256:{}", nix32(&digest)),
                path,
                references: BTreeSet::new(),
            });
        }
        inputs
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

/// The NAR of a regular file.
fn file_nar(text: &str) -> Vec<u8> {
    let mut nar = Vec::new();
    for token in [
        "nix-archive-1",
        "(",
        "type",
        "regular",
        "contents",
        text,
        ")",
    ] {
        nar.extend((token.len() as u64).to_le_bytes());
        nar.extend(token.as_bytes());
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
    nar
}

fn no_download(url: &str) -> io::Result<Cursor<Vec<u8>>> {
    panic!("unexpected download of {url}")
}

#[test]
fn realizes_an_offline_cache() {
    assert_eq!(hex::encode(Sha512::digest(x_zip())), X_CHECKSUM);
    let drv = deps(cache());
    for (drv, lock_name) in [
        (drv.clone(), SRC),
        (structured(drv.clone()), SRC),
        (from_lock_file(drv), LOCK_FILE),
    ] {
        let dirs = Dirs::new();
        let inputs = dirs.inputs(lock_name, &lock(), &missing());
        let mut requested = Vec::new();
        let out = dirs
            .realize(&drv, &inputs, |url| {
                requested.push(url.to_owned());
                get(url)
            })
            .unwrap()
            .object;
        assert_eq!(requested, [Y_URL, X_URL]);
        // The output hash covers every path and mode. Nothing else stays.
        assert_eq!(fs::read_dir(out.path.parent().unwrap()).unwrap().count(), 1);
    }
}

#[test]
fn accepts_a_slash_after_a_directory_only() {
    let mut drv = deps(cache());
    drv["env"]["src"] = json!(format!("{STORE}{SRC}/"));
    let dirs = Dirs::new();
    let inputs = dirs.inputs(SRC, &lock(), &missing());
    dirs.realize(&drv, &inputs, get).unwrap();

    // Files, which cannot be opened by such a path.
    for (mut drv, key, name) in [
        (deps(cache()), "missingHashes", MISSING),
        (from_lock_file(deps(cache())), "yarnLock", LOCK_FILE),
    ] {
        drv["env"][key] = json!(format!("{STORE}{name}/"));
        let dirs = Dirs::new();
        let lock_name = if name == LOCK_FILE { LOCK_FILE } else { SRC };
        let inputs = dirs.inputs(lock_name, &lock(), &missing());
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        let reason = format!("requires {key} among the inputs");
        assert!(error.to_string().contains(&reason), "{error}");
    }
}

#[test]
fn rejects_wrong_archives_and_outputs() {
    let dirs = Dirs::new();
    let inputs = dirs.inputs(SRC, &lock(), &missing());
    let drv = deps(cache());
    for (bytes, reason) in [
        (y_tarball(), "does not match its checksum"),
        (b"tampered".to_vec(), "registry.npmjs.org/@scope/y/"),
    ] {
        let error = dirs
            .realize(&drv, &inputs, |url| match url {
                X_URL => Ok(Cursor::new(bytes.clone())),
                Y_URL if bytes == b"tampered" => Ok(Cursor::new(bytes.clone())),
                url => get(url),
            })
            .unwrap_err();
        assert!(matches!(error, BuildError::Fixed { .. }), "{error}");
        assert!(error.to_string().contains(reason), "{error}");
    }
    // Every archive matches its checksum, but the output is pinned to another
    // cache.
    let drv = deps(hash(&[("yarn.lock", lock().as_bytes())]));
    let error = dirs.realize(&drv, &inputs, get).unwrap_err();
    assert!(error.to_string().contains("hash mismatch"), "{error}");
}

#[test]
fn fails_closed_on_unsupported_derivations() {
    let dirs = Dirs::new();
    let inputs = dirs.inputs(SRC, &lock(), &missing());
    let drv = deps(cache());
    for (key, value, reason) in [
        (
            "postPatch",
            "cp ${./lock} yarn.lock".into(),
            "postPatch is unsupported",
        ),
        ("dontUnpack", "1".into(), "dontUnpack without yarnLock"),
        ("dontInstall", String::new(), "requires dontInstall"),
        ("dontBuild", "1".into(), "dontBuild is unsupported"),
        (
            "nativeBuildInputs",
            FETCHER.replace("berry-4", "berry-3"),
            "fetchYarnBerryDeps with Yarn 3",
        ),
        (
            "buildPhase",
            format!("{BUILD_PHASE}touch $out/extra\n"),
            "fetchYarnBerryDeps buildPhase",
        ),
        (
            "missingHashes",
            format!("{STORE}88888888888888888888888888888888-other"),
            "requires missingHashes among the inputs",
        ),
        (
            "src",
            format!("{STORE}88888888888888888888888888888888-other"),
            "requires src among the inputs",
        ),
    ] {
        let mut drv = drv.clone();
        drv["env"][key] = json!(value);
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        assert!(
            matches!(&error, BuildError::Unsupported(text) if text.contains(reason)),
            "{key}: {error}"
        );
    }
}

#[test]
fn fails_closed_on_unsupported_lockfiles() {
    let y = "resolution: \"@scope/y@";
    let checksum = format!("checksum: 10c0/{X_CHECKSUM}");
    for (from, to, reason) in [
        ("cacheKey: 10c0", "cacheKey: 8", "has cacheKey 8"),
        ("  cacheKey: 10c0\n", "", "has no cacheKey"),
        (
            &format!("{y}npm:2.0.0-rc.1"),
            &format!("{y}https://github.com/scope/y.git#commit=1"),
            "from no registry",
        ),
        (
            &format!("{y}npm:2.0.0-rc.1"),
            &format!("{y}npm:2.0.0-rc.1::__archiveUrl=https%3A%2F%2Fexample.invalid"),
            "has a dependency @scope/y@npm:2.0.0-rc.1::",
        ),
        (
            &format!("{y}npm:2.0.0-rc.1"),
            &format!("{y}npm:3.0.0"),
            "@scope/y@npm:3.0.0: no checksum",
        ),
        (
            "resolution: \"x@npm",
            "resolution: \"../x@npm",
            "resolution",
        ),
        (&checksum, "checksum: 10c0/04f3", "checksum \"04f3\""),
        (&checksum, "checksum: 10/04f3", "has a checksum of x"),
        ("__metadata:", "[", "invalid yarn.lock"),
    ] {
        assert!(lock().contains(from), "{from}");
        let dirs = Dirs::new();
        let inputs = dirs.inputs(SRC, &lock().replacen(from, to, 1), &missing());
        let error = dirs
            .realize(&deps(cache()), &inputs, no_download)
            .unwrap_err();
        assert!(error.to_string().contains(reason), "{reason}: {error}");
    }
    let dirs = Dirs::new();
    let inputs = dirs.inputs(SRC, &lock(), "[]");
    let error = dirs
        .realize(&deps(cache()), &inputs, no_download)
        .unwrap_err();
    assert!(
        error.to_string().contains("invalid missing-hashes.json"),
        "{error}"
    );
}

#[test]
fn no_error_shows_the_secret_in_the_url_of_a_package() {
    let drv = deps(cache());
    for url in secrets::urls("npm.example.invalid/x.tgz") {
        for lock in [
            lock().replace(
                "resolution: \"x@npm:1.0.0\"",
                &format!("resolution: \"x@{url}\""),
            ),
            lock().replace(
                "resolution: \"x@npm:1.0.0\"",
                &format!("resolution: \"{url}\""),
            ),
            lock().replace(
                "x@npm:^1.0.0\":\n",
                &format!("x@{url}\":\n  x: 1\n  x: 2\n"),
            ),
        ] {
            let dirs = Dirs::new();
            let inputs = dirs.inputs(SRC, &lock, &missing());
            let error = dirs.realize(&drv, &inputs, secrets::refuse).unwrap_err();
            secrets::check(&error, &url);
        }
    }
}
