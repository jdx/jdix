//! nixpkgs' `fetchSwiftPMDeps` realized natively from synthetic projects.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "support/secrets.rs"]
mod secrets;
#[path = "support/temp.rs"]
mod temp;

use jdix_nix_build::{
    BuildCache, BuildError, BuildGraph, Fetcher, Input, LocalObject, StoreInputs, StoreOutput,
};
use jdix_store::derivation::FixedHash;
use jdix_store::identity::FixedOutput;
use jdix_store::source::nar_from_files;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Cursor};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use temp::TempDir;

const STORE: &str = "/nix/store/";
const BASH: &str = "/nix/store/11111111111111111111111111111111-bash-5.2/bin/bash";
const DEFAULT_BUILDER: &str = "22222222222222222222222222222222-default-builder.sh";
const SOURCE_STDENV: &str = "77777777777777777777777777777777-source-stdenv.sh";
const SRC: &str = "44444444444444444444444444444444-source";
const DEPS_DRV: &str = "55555555555555555555555555555555-swiftpm-deps-vendor-staging.drv";
const NAME: &str = "swiftpm-deps-vendor-staging";
const RESOLVED: &str = "Package.resolved";
const EMPTY: &str = r#"{ "pins" : [ ], "version" : 3 }"#;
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

runHook postBuild
"#;
const SCRIPT: &str = r#"runHook preBuild

mkdir -p "$out"
prefetch-swiftpm-deps Package.resolved "$out"

runHook postBuild
"#;

/// `fetchSwiftPMDeps` as nixpkgs generates it, with `lock` as its whole output.
fn deps(phase: &str, lock: &str) -> Value {
    let nar = nar_from_files([(RESOLVED, lock.as_bytes(), false)]).unwrap();
    let hash = FixedHash::Nar(Sha256::digest(nar).into());
    json!({
        "version": 4,
        "name": NAME,
        "system": "x86_64-linux",
        "builder": BASH,
        "args": ["-e", format!("{STORE}{SOURCE_STDENV}"), format!("{STORE}{DEFAULT_BUILDER}")],
        "env": { "out": FixedOutput::from_hash(NAME, hash).unwrap().path },
        "structuredAttrs": {
            "buildPhase": phase,
            "builder": BASH,
            "doCheck": false,
            "dontConfigure": true,
            "dontFixup": true,
            "dontInstall": true,
            "env": {},
            "name": NAME,
            "outputHash": hash.sri(),
            "outputHashMode": "recursive",
            "patches": [],
            "src": format!("{STORE}{SRC}"),
        },
        "inputs": { "srcs": [DEFAULT_BUILDER, SOURCE_STDENV, SRC], "drvs": {} },
        "outputs": { "out": { "method": "nar", "hash": hash.sri() } },
    })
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

    fn realize(
        &self,
        drv: &Value,
        files: &[(&str, &str)],
        get: impl FnMut(&str) -> io::Result<Cursor<Vec<u8>>>,
    ) -> Result<StoreOutput, BuildError> {
        let path = self.store.join(SRC);
        fs::create_dir(&path).unwrap();
        for (name, text) in files {
            let file = path.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }
        let nar = nar_from_files(
            files
                .iter()
                .map(|(name, text)| (*name, text.as_bytes(), false)),
        );
        let store_path = format!("{STORE}{SRC}");
        let inputs = StoreInputs {
            bindings: BTreeMap::from([(Input::Source(SRC.into()), store_path.clone())]),
            objects: vec![LocalObject {
                store_path,
                nar_hash: format!("sha256:{}", nix32(&Sha256::digest(nar.unwrap()))),
                path,
                references: BTreeSet::new(),
            }],
            sandbox_paths: BTreeMap::new(),
            cores: Some(1),
        };
        let doc = json!({ "version": 4, "derivations": { DEPS_DRV: drv } });
        let doc = serde_json::to_vec(&doc).unwrap();
        let graph = BuildGraph::from_json(&doc, DEPS_DRV, &self.builds, &inputs)?;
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
fn realizes_the_lockfile_of_each_version() {
    let old = r#"{ "object" : { "pins" : [ ] }, "version" : 1 }"#;
    let converted = "{\n  \"pins\": [],\n  \"version\": 2\n}\n";
    for phase in [INLINE, SCRIPT] {
        for (lock, expected) in [(EMPTY, EMPTY), (old, converted)] {
            for dir in ["", "/App"] {
                let mut drv = deps(phase, expected);
                drv["structuredAttrs"]["sourceRoot"] = json!(format!("source{dir}"));
                let path = format!("{dir}/{RESOLVED}");
                let files = [(path.trim_start_matches('/'), lock)];
                Dirs::new().realize(&drv, &files, no_download).unwrap();
            }
        }
    }
    let mut drv = deps(SCRIPT, EMPTY);
    drv["structuredAttrs"]["src"] = json!(format!("{STORE}{SRC}//"));
    drv["structuredAttrs"]["sourceRoot"] = json!("source/App");
    let files = [("App/Package.resolved", EMPTY)];
    Dirs::new().realize(&drv, &files, no_download).unwrap();
    let error = Dirs::new()
        .realize(&deps(SCRIPT, old), &[(RESOLVED, EMPTY)], no_download)
        .err()
        .unwrap();
    assert!(error.to_string().contains("mismatch"), "{error}");
}

#[test]
fn refuses_other_builds_before_any_download() {
    for (key, value, reason) in [
        (
            "postBuild",
            json!("rm -r $out/Packages"),
            "postBuild is unsupported",
        ),
        ("patches", json!(["/x.patch"]), "patches is unsupported"),
        ("dontFixup", json!(false), "requires dontFixup"),
        ("dontUnpack", json!(true), "dontUnpack is unsupported"),
        (
            "buildPhase",
            json!("prefetch-swiftpm-deps x"),
            "unsupported fetchSwiftPMDeps buildPhase",
        ),
        (
            "sourceRoot",
            json!("other"),
            "unsupported fetchSwiftPMDeps sourceRoot",
        ),
        (
            "sourceRoot",
            json!("source/../x"),
            "unsupported fetchSwiftPMDeps sourceRoot",
        ),
        (
            "sourceRoot",
            json!("source/App"),
            "requires a directory \"App\" in src",
        ),
        (
            "env",
            json!({ "GIT_CONFIG_GLOBAL": "/x" }),
            "GIT_CONFIG_GLOBAL is unsupported",
        ),
    ] {
        let mut drv = deps(SCRIPT, EMPTY);
        drv["structuredAttrs"][key] = value;
        let error = Dirs::new()
            .realize(&drv, &[(RESOLVED, EMPTY)], no_download)
            .err()
            .unwrap();
        assert!(
            matches!(&error, BuildError::Unsupported(error) if error.contains(reason)),
            "{key}: {error}"
        );
    }
}

#[test]
fn refuses_other_projects_before_any_download() {
    let pin = |kind: &str| {
        format!(
            r#"{{"pins": [{{"identity": "one", "kind": "{kind}", "location": "https://example.invalid/one",
            "state": {{"revision": "0123456789abcdef0123456789abcdef01234567"}}}}], "version": 2}}"#
        )
    };
    for (lock, reason) in [
        (
            pin("remoteSourceControl"),
            "requires Fetcher::with_requests",
        ),
        (
            pin("localSourceControl"),
            "of the kind \"localSourceControl\"",
        ),
        ("{".into(), "invalid Package.resolved"),
    ] {
        let error = Dirs::new()
            .realize(&deps(SCRIPT, &lock), &[(RESOLVED, &lock)], no_download)
            .err()
            .unwrap();
        assert!(error.to_string().contains(reason), "{error}");
    }
    let error = Dirs::new()
        .realize(&deps(SCRIPT, EMPTY), &[("x", "")], no_download)
        .err()
        .unwrap();
    assert!(error.to_string().contains("no Package.resolved"), "{error}");
}

#[test]
fn names_packages_that_the_file_system_takes_for_one() {
    let pin = |name: &str| {
        json!({
            "identity": "x",
            "kind": "remoteSourceControl",
            "location": format!("https://example.invalid/{name}"),
            "state": { "revision": "0123456789abcdef0123456789abcdef01234567" },
        })
    };
    let lock = json!({ "pins": [pin("One"), pin("one")], "version": 3 }).to_string();
    let dirs = Dirs::new();
    fs::write(dirs.store.join("One"), "").unwrap();
    let ignores_case = dirs.store.join("one").exists();
    fs::remove_file(dirs.store.join("One")).unwrap();
    let error = dirs
        .realize(&deps(SCRIPT, &lock), &[(RESOLVED, &lock)], no_download)
        .err()
        .unwrap()
        .to_string();
    // Where they are two directories, the next step needs a transport for Git.
    let reason = if ignores_case {
        "has two packages named one for this file system"
    } else {
        "requires Fetcher::with_requests"
    };
    assert!(error.contains(reason), "{error}");
}

#[test]
fn no_error_shows_the_secret_in_the_url_of_a_pin() {
    let rev = "0123456789abcdef0123456789abcdef01234567";
    let mut urls = secrets::urls("git.example.invalid/one.git");
    urls.push("user:SECRET@git.example.invalid:one.git".into());
    urls.push("https:/user:SECRET@git.example.invalid/one.git".into());
    // The host of a malformed URL is not certain.
    let hosts = [
        "git.example.invalid",
        "https://user:***/***",
        "\"https://***\"",
        "\"***\"",
    ];
    for url in &urls {
        for (kind, rev) in [
            ("remoteSourceControl", rev),
            ("remoteSourceControl", "main"),
            ("registry", rev),
        ] {
            let pin = json!({ "location": url, "kind": kind, "state": { "revision": rev } });
            let lock = json!({ "pins": [pin], "version": 3 }).to_string();
            let error = Dirs::new()
                .realize(&deps(SCRIPT, &lock), &[(RESOLVED, &lock)], secrets::refuse)
                .err()
                .unwrap();
            secrets::check(&error, url);
            // The reason itself is public too.
            assert!(
                matches!(&error, BuildError::Unsupported(reason)
                    if !reason.contains("SECRET") && hosts.iter().any(|host| reason.contains(host))),
                "{error}"
            );
        }
        let state = json!({ "revision": rev, "branch": 1 });
        let pin = json!({ "package": "one", "repositoryURL": url, "state": state });
        let lock = json!({ "object": { "pins": [pin] }, "version": 1 }).to_string();
        let error = Dirs::new()
            .realize(&deps(SCRIPT, &lock), &[(RESOLVED, &lock)], secrets::refuse)
            .err()
            .unwrap();
        assert!(error.to_string().contains("has the state"), "{error}");
        secrets::check(&error, url);
    }
}
