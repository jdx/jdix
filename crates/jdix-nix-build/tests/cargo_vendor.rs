#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "support/secrets.rs"]
mod secrets;
#[path = "support/temp.rs"]
mod temp;

use base64::prelude::*;
use flate2::{Compression, write::GzEncoder};
use jdix_nix_build::{
    BuildCache, BuildDirs, BuildError, BuildGraph, ClosureOptions, ClosurePlan, Fetcher, Input,
    LocalObject, Request, StoreInputs,
};
use jdix_nix_eval::verified::{ClosureDerivation, FlakeClosure};
use jdix_store::Client;
use jdix_store::derivation::FixedHash;
use jdix_store::identity::FixedOutput;
use jdix_store::source::{nar_from_directory, nar_from_files};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Cursor};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use temp::TempDir;

const STORE: &str = "/nix/store/";
const BASH: &str = "/nix/store/11111111111111111111111111111111-bash-5.2/bin/bash";
const DEFAULT_BUILDER: &str = "22222222222222222222222222222222-default-builder.sh";
const SOURCE_STDENV: &str = "77777777777777777777777777777777-source-stdenv.sh";
const VENDOR_UTIL: &str = "33333333333333333333333333333333-fetch-cargo-vendor-util";
const CACERT: &str = "88888888888888888888888888888888-nss-cacert-3.104";
const SRC_NAME: &str = "44444444444444444444444444444444-my-crate-src";
const STAGING_DRV: &str = "55555555555555555555555555555555-cargo-deps-vendor-staging.drv";
const CRATE_DRV: &str = "66666666666666666666666666666666-wasm-bindgen-cli-0.2.100.tar.gz.drv";

const BUILD_PHASE: &str = "\
runHook preBuild

if [ -n \"${cargoRoot-}\" ]; then
  cd \"$cargoRoot\"
fi

fetch-cargo-vendor-util create-vendor-staging ./Cargo.lock \"$out\"

runHook postBuild\n";

const FETCHZIP_POST_FETCH: &str = "unpackDir=\"$TMPDIR/unpack\"\nmkdir \"$unpackDir\"\ncd \"$unpackDir\"\n\nrenamed=\"$TMPDIR/wasm-bindgen-cli-0.2.100.tar.gz\"\nmv \"$downloadedFile\" \"$renamed\"\nunpackFile \"$renamed\"\nchmod -R +w \"$unpackDir\"\nif [ $(ls -A \"$unpackDir\" | wc -l) != 1 ]; then\n  echo \"error: zip file must contain a single file or directory.\"\n  echo \"hint: Pass stripRoot=false; to fetchzip to assume flat list of files.\"\n  exit 1\nfi\nfn=$(cd \"$unpackDir\" && ls -A)\nif [ -f \"$unpackDir/$fn\" ]; then\n  mkdir $out\nfi\nmv \"$unpackDir/$fn\" \"$out\"\n\n\nchmod 755 \"$out\"\n";

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn sri_sha256(digest: &[u8; 32]) -> String {
    format!("sha256-{}", BASE64_STANDARD.encode(digest))
}

fn fixed_nar_out(name: &str, files: &[(&str, &[u8])]) -> (String, String, [u8; 32]) {
    nar_out(
        name,
        &nar_from_files(files.iter().map(|(p, b)| (*p, *b, false))).unwrap(),
    )
}

fn nar_out(name: &str, nar: &[u8]) -> (String, String, [u8; 32]) {
    let digest = sha256_bytes(nar);
    let sri = sri_sha256(&digest);
    let path = FixedOutput::from_hash(name, FixedHash::Nar(digest))
        .unwrap()
        .path;
    (path, sri, digest)
}

fn nix32(digest: &[u8; 32]) -> String {
    const CHARS: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let mut out = String::with_capacity(52);
    for n in (0..52).rev() {
        let b = n * 5;
        let i = b / 8;
        let j = b % 8;
        let mut c = digest[i] >> j;
        if j > 0 && i + 1 < digest.len() {
            c |= digest[i + 1] << (8 - j);
        }
        out.push(CHARS[(c & 0x1f) as usize] as char);
    }
    out
}

fn make_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar_bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_bytes);
        for (path, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, path, *content).unwrap();
        }
        builder.finish().unwrap();
    }
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    io::Write::write_all(&mut encoder, &tar_bytes).unwrap();
    encoder.finish().unwrap()
}

fn staging_drv_json(
    out_path: &str,
    sri: &str,
    src_path: &str,
    input_srcs: Vec<&str>,
    input_drvs: Value,
    extra_attrs: &[(&str, Value)],
) -> Value {
    let mut attrs = serde_json::Map::new();
    attrs.insert("name".into(), json!("cargo-deps-vendor-staging"));
    attrs.insert("buildPhase".into(), json!(BUILD_PHASE));
    attrs.insert("dontConfigure".into(), json!(true));
    attrs.insert("dontInstall".into(), json!(true));
    attrs.insert("dontFixup".into(), json!(true));
    attrs.insert("strictDeps".into(), json!(true));
    attrs.insert("outputHash".into(), json!(sri));
    attrs.insert("outputHashMode".into(), json!("recursive"));
    attrs.insert("src".into(), json!(src_path));
    attrs.insert(
        "nativeBuildInputs".into(),
        json!([format!("{STORE}{VENDOR_UTIL}")]),
    );
    for (k, v) in extra_attrs {
        attrs.insert((*k).into(), v.clone());
    }
    json!({
        "version": 4,
        "name": "cargo-deps-vendor-staging",
        "system": "x86_64-linux",
        "builder": BASH,
        "args": ["-e", format!("{STORE}{DEFAULT_BUILDER}")],
        "env": {
            "out": out_path,
        },
        "inputs": {
            "srcs": input_srcs,
            "drvs": input_drvs,
        },
        "outputs": {
            "out": {
                "method": "nar",
                "hash": sri,
            },
        },
        "structuredAttrs": Value::Object(attrs),
    })
}

fn stage_dir_object(root: &Path, store_name: &str, files: &[(&str, &[u8])]) -> LocalObject {
    let dir = root.join(store_name);
    fs::create_dir_all(&dir).unwrap();
    for (rel, content) in files {
        let full = dir.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&full, content).unwrap();
    }
    let nar = nar_from_files(files.iter().map(|(p, b)| (*p, *b, false))).unwrap();
    let digest = sha256_bytes(&nar);
    LocalObject {
        store_path: format!("{STORE}{store_name}"),
        nar_hash: format!("sha256:{}", nix32(&digest)),
        path: dir,
        references: BTreeSet::new(),
    }
}

fn temp_dir() -> TempDir {
    // macOS's per-user temporary directory is longer than the store paths
    // here, which the relocation prefix must not be.
    let parent = match cfg!(target_os = "macos") {
        true => std::path::PathBuf::from("/tmp"),
        false => std::env::temp_dir(),
    };
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
        .unwrap()
        .into()
}

fn private_dir(tmp: &TempDir, name: &str) -> std::path::PathBuf {
    let root = tmp.path().canonicalize().unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let dir = root.join(name);
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

#[test]
fn realizes_cargo_vendor_staging_from_source_dir() {
    let tmp = temp_dir();
    let builds = private_dir(&tmp, "builds");
    let store = private_dir(&tmp, "store");

    let serde_tarball =
        make_tar_gz(&[("serde-1.0.210/Cargo.toml", b"[package]\nname = \"serde\"\n")]);
    let itoa_tarball = make_tar_gz(&[("itoa-1.0.11/Cargo.toml", b"[package]\nname = \"itoa\"\n")]);
    let serde_sum = hex::encode(sha256_bytes(&serde_tarball));
    let itoa_sum = hex::encode(sha256_bytes(&itoa_tarball));

    let cargo_lock = format!(
        r#"version = 4

[[package]]
name = "my-app"
version = "0.1.0"
dependencies = [
 "serde",
 "itoa",
]

[[package]]
name = "serde"
version = "1.0.210"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "{serde_sum}"

[[package]]
name = "itoa"
version = "1.0.11"
source = "sparse+https://index.crates.io/"
checksum = "{itoa_sum}"
"#
    );

    let (out_path, sri, _) = fixed_nar_out(
        "cargo-deps-vendor-staging",
        &[
            ("Cargo.lock", cargo_lock.as_bytes()),
            ("tarballs/itoa-1.0.11.tar.gz", &itoa_tarball),
            ("tarballs/serde-1.0.210.tar.gz", &serde_tarball),
        ],
    );

    let src_obj = stage_dir_object(&store, SRC_NAME, &[("Cargo.lock", cargo_lock.as_bytes())]);
    let drv = staging_drv_json(
        &out_path,
        &sri,
        &src_obj.store_path,
        vec![DEFAULT_BUILDER, SRC_NAME],
        json!({}),
        &[],
    );
    let doc = serde_json::to_vec(&json!({
        "version": 4,
        "derivations": { STAGING_DRV: drv },
    }))
    .unwrap();

    let inputs = StoreInputs {
        objects: vec![src_obj],
        bindings: BTreeMap::from([(Input::Source(SRC_NAME.into()), format!("{STORE}{SRC_NAME}"))]),
        sandbox_paths: BTreeMap::new(),
        cores: Some(1),
    };

    let graph = BuildGraph::from_json(&doc, STAGING_DRV, &builds, &inputs).unwrap();
    let mut requested = Vec::new();
    let mut fetcher = Fetcher::new(|url| {
        requested.push(url.to_owned());
        match url {
            "https://static.crates.io/crates/serde/1.0.210/download" => {
                Ok(Cursor::new(serde_tarball.clone()))
            }
            "https://static.crates.io/crates/itoa/1.0.11/download" => {
                Ok(Cursor::new(itoa_tarball.clone()))
            }
            other => Err(io::Error::new(io::ErrorKind::NotFound, other.to_owned())),
        }
    });

    let outputs = graph
        .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut fetcher)
        .unwrap();
    drop(fetcher);
    let out = &outputs["out"].object;
    assert_eq!(out.store_path, out_path);
    assert_eq!(
        fs::read(out.path.join("Cargo.lock")).unwrap(),
        cargo_lock.as_bytes()
    );
    assert_eq!(
        fs::read(out.path.join("tarballs/serde-1.0.210.tar.gz")).unwrap(),
        serde_tarball
    );
    assert_eq!(
        fs::read(out.path.join("tarballs/itoa-1.0.11.tar.gz")).unwrap(),
        itoa_tarball
    );
    assert_eq!(
        fs::metadata(out.path.join("Cargo.lock"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o444
    );
    assert_eq!(requested.len(), 2);
}

#[test]
fn realizes_cargo_vendor_staging_with_cargo_root_and_empty_crates() {
    let tmp = temp_dir();
    let builds = private_dir(&tmp, "builds");
    let store = private_dir(&tmp, "store");

    let cargo_lock = "version = 3\n\n[[package]]\nname = \"local-only\"\nversion = \"0.1.0\"\n";
    let (out_path, sri, _) = fixed_nar_out(
        "cargo-deps-vendor-staging",
        &[("Cargo.lock", cargo_lock.as_bytes())],
    );

    let src_obj = stage_dir_object(
        &store,
        SRC_NAME,
        &[("sub/workspace/Cargo.lock", cargo_lock.as_bytes())],
    );
    let drv = staging_drv_json(
        &out_path,
        &sri,
        &src_obj.store_path,
        vec![DEFAULT_BUILDER, SRC_NAME],
        json!({}),
        &[("cargoRoot", json!("sub/workspace"))],
    );
    let doc = serde_json::to_vec(&json!({
        "version": 4,
        "derivations": { STAGING_DRV: drv },
    }))
    .unwrap();

    let inputs = StoreInputs {
        objects: vec![src_obj],
        bindings: BTreeMap::from([(Input::Source(SRC_NAME.into()), format!("{STORE}{SRC_NAME}"))]),
        sandbox_paths: BTreeMap::new(),
        cores: Some(1),
    };

    let graph = BuildGraph::from_json(&doc, STAGING_DRV, &builds, &inputs).unwrap();
    let mut fetcher = Fetcher::new(|url| -> io::Result<Cursor<Vec<u8>>> {
        panic!("unexpected download: {url}");
    });
    let outputs = graph
        .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut fetcher)
        .unwrap();
    drop(fetcher);
    let out = &outputs["out"].object;
    assert_eq!(out.store_path, out_path);
    assert!(!out.path.join("tarballs").exists());
}

#[test]
fn realizes_cargo_vendor_staging_from_uncached_fetchcrate_through_closure_plan() {
    let tmp = temp_dir();
    let builds = private_dir(&tmp, "builds");
    let store = private_dir(&tmp, "store");
    let prefix = private_dir(&tmp, "p");

    let dep_tarball = make_tar_gz(&[("dep-1.2.3/Cargo.toml", b"[package]\nname = \"dep\"\n")]);
    let dep_sum = hex::encode(sha256_bytes(&dep_tarball));
    let cargo_lock = format!(
        r#"version = 3

[[package]]
name = "wasm-bindgen-cli"
version = "0.2.100"

[[package]]
name = "dep"
version = "1.2.3"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "{dep_sum}"
"#
    );

    // Outer fetchCrate (fetchzip) tarball containing wasm-bindgen-cli-0.2.100/Cargo.lock.
    let crate_tarball = make_tar_gz(&[
        ("wasm-bindgen-cli-0.2.100/Cargo.lock", cargo_lock.as_bytes()),
        (
            "wasm-bindgen-cli-0.2.100/Cargo.toml",
            b"[package]\nname = \"wasm-bindgen-cli\"\n",
        ),
    ]);
    let (crate_out_path, crate_sri, _) = fixed_nar_out(
        "wasm-bindgen-cli-0.2.100.tar.gz",
        &[
            ("Cargo.lock", cargo_lock.as_bytes()),
            ("Cargo.toml", b"[package]\nname = \"wasm-bindgen-cli\"\n"),
        ],
    );
    let crate_url = "https://static.crates.io/crates/wasm-bindgen-cli/0.2.100/download";
    let crate_drv = json!({
        "version": 4,
        "name": "wasm-bindgen-cli-0.2.100.tar.gz",
        "system": "x86_64-linux",
        "builder": BASH,
        "args": ["-e", format!("{STORE}{DEFAULT_BUILDER}")],
        "env": { "out": crate_out_path },
        "inputs": { "srcs": [DEFAULT_BUILDER], "drvs": {} },
        "outputs": { "out": { "method": "nar", "hash": crate_sri } },
        "structuredAttrs": {
            "urls": [crate_url],
            "downloadToTemp": true,
            "postFetch": FETCHZIP_POST_FETCH,
            "outputHashMode": "recursive",
        },
    });

    let (staging_out_path, staging_sri, _) = fixed_nar_out(
        "cargo-deps-vendor-staging",
        &[
            ("Cargo.lock", cargo_lock.as_bytes()),
            ("tarballs/dep-1.2.3.tar.gz", &dep_tarball),
        ],
    );
    let staging_drv = staging_drv_json(
        &staging_out_path,
        &staging_sri,
        &crate_out_path,
        vec![DEFAULT_BUILDER],
        json!({ CRATE_DRV: { "outputs": ["out"], "dynamicOutputs": {} } }),
        &[],
    );

    let full_crate_drv = format!("{STORE}{CRATE_DRV}");
    let full_staging_drv = format!("{STORE}{STAGING_DRV}");
    let closure = FlakeClosure {
        attribute: "packages.x86_64-linux.default".into(),
        drv_path: full_staging_drv.clone(),
        output_name: Some("out".into()),
        sources: BTreeSet::from([format!("{STORE}{DEFAULT_BUILDER}")]),
        generated_sources: BTreeMap::new(),
        generated_texts: BTreeMap::new(),
        generated_text_references: BTreeMap::new(),
        source_derivations: BTreeMap::new(),
        imported_outputs: BTreeMap::new(),
        derivations: BTreeMap::from([
            (
                full_crate_drv.clone(),
                ClosureDerivation {
                    outputs: BTreeMap::from([("out".into(), crate_out_path.clone())]),
                    json: crate_drv,
                },
            ),
            (
                full_staging_drv.clone(),
                ClosureDerivation {
                    outputs: BTreeMap::from([("out".into(), staging_out_path.clone())]),
                    json: staging_drv,
                },
            ),
        ]),
    };

    let client = Client::default();
    let plan = ClosurePlan::new(
        &closure,
        None,
        &client,
        BuildDirs::new(&store, &builds),
        ClosureOptions::new(),
        |_key| -> io::Result<Cursor<Vec<u8>>> {
            Err(io::Error::new(io::ErrorKind::NotFound, "cache miss"))
        },
    )
    .unwrap();

    assert_eq!(plan.fetches(), &[full_crate_drv, full_staging_drv]);
    assert!(plan.builds().is_empty());

    let report = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url| match url {
                u if u == crate_url => Ok(Cursor::new(crate_tarball.clone())),
                "https://static.crates.io/crates/dep/1.2.3/download" => {
                    Ok(Cursor::new(dep_tarball.clone()))
                }
                other => Err(io::Error::new(io::ErrorKind::NotFound, other.to_owned())),
            },
            &prefix,
            &prefix,
        )
        .unwrap();
    assert_eq!(report.fetched.len(), 2);
    assert_eq!(report.fetched[1].store_path, staging_out_path);
}

#[test]
fn rejects_tampered_crate_and_wrong_output_hash() {
    let tmp = temp_dir();
    let builds = private_dir(&tmp, "builds");
    let store = private_dir(&tmp, "store");

    let good_tarball = make_tar_gz(&[("dep-1.0.0/Cargo.toml", b"[package]\nname = \"dep\"\n")]);
    let good_sum = hex::encode(sha256_bytes(&good_tarball));
    let cargo_lock = format!(
        "version = 4\n\n[[package]]\nname = \"dep\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{good_sum}\"\n"
    );
    let (out_path, sri, _) = fixed_nar_out(
        "cargo-deps-vendor-staging",
        &[
            ("Cargo.lock", cargo_lock.as_bytes()),
            ("tarballs/dep-1.0.0.tar.gz", &good_tarball),
        ],
    );
    let src_obj = stage_dir_object(&store, SRC_NAME, &[("Cargo.lock", cargo_lock.as_bytes())]);
    let inputs = StoreInputs {
        objects: vec![src_obj.clone()],
        bindings: BTreeMap::from([(Input::Source(SRC_NAME.into()), format!("{STORE}{SRC_NAME}"))]),
        sandbox_paths: BTreeMap::new(),
        cores: Some(1),
    };

    // 1. Tampered crate tarball fails per-crate checksum verification.
    let drv = staging_drv_json(
        &out_path,
        &sri,
        &src_obj.store_path,
        vec![DEFAULT_BUILDER, SRC_NAME],
        json!({}),
        &[],
    );
    let doc = serde_json::to_vec(&json!({
        "version": 4,
        "derivations": { STAGING_DRV: drv },
    }))
    .unwrap();
    let graph = BuildGraph::from_json(&doc, STAGING_DRV, &builds, &inputs).unwrap();
    let mut fetcher = Fetcher::new(|_| Ok(Cursor::new(b"tampered bytes".to_vec())));
    let err = graph
        .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut fetcher)
        .unwrap_err();
    assert!(matches!(err, BuildError::Fixed { .. }));
    assert!(err.to_string().contains("checksum mismatch"), "{err}");
    assert_eq!(fs::read_dir(&builds).unwrap().count(), 0);

    // 2. Valid crate checksums but wrong derivation outputHash fails NAR verification.
    let (wrong_out, wrong_sri, _) = fixed_nar_out(
        "cargo-deps-vendor-staging",
        &[("Cargo.lock", b"different\n")],
    );
    let drv_wrong = staging_drv_json(
        &wrong_out,
        &wrong_sri,
        &src_obj.store_path,
        vec![DEFAULT_BUILDER, SRC_NAME],
        json!({}),
        &[],
    );
    let doc_wrong = serde_json::to_vec(&json!({
        "version": 4,
        "derivations": { STAGING_DRV: drv_wrong },
    }))
    .unwrap();
    let graph_wrong = BuildGraph::from_json(&doc_wrong, STAGING_DRV, &builds, &inputs).unwrap();
    let mut fetcher_good = Fetcher::new(|_| Ok(Cursor::new(good_tarball.clone())));
    let err = graph_wrong
        .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut fetcher_good)
        .unwrap_err();
    assert!(matches!(err, BuildError::Fixed { .. }));
    assert!(err.to_string().contains("hash mismatch"), "{err}");
    assert_eq!(fs::read_dir(&builds).unwrap().count(), 0);
}

#[test]
fn fails_closed_on_unsupported_attributes() {
    let tmp = temp_dir();
    let builds = private_dir(&tmp, "builds");
    let store = private_dir(&tmp, "store");

    let cargo_lock = "version = 4\n";
    let (out_path, sri, _) = fixed_nar_out(
        "cargo-deps-vendor-staging",
        &[("Cargo.lock", cargo_lock.as_bytes())],
    );
    let src_obj = stage_dir_object(&store, SRC_NAME, &[("Cargo.lock", cargo_lock.as_bytes())]);

    let cases: &[(&str, Value, &str)] = &[
        (
            "patches",
            json!(["/nix/store/aaaa-fix.patch"]),
            "patches is unsupported",
        ),
        (
            "postPatch",
            json!("sed -i s/a/b/ Cargo.lock"),
            "postPatch is unsupported",
        ),
        ("preBuild", json!("echo hi"), "preBuild is unsupported"),
        (
            "postBuild",
            json!("touch $out/extra"),
            "postBuild is unsupported",
        ),
        (
            "sourceRoot",
            json!("subdir"),
            "sourceRoot subdir is not in the source",
        ),
        ("dontUnpack", json!(true), "dontUnpack is unsupported"),
        (
            "doCheck",
            json!(true),
            "doCheck/doInstallCheck is unsupported",
        ),
        (
            "doInstallCheck",
            json!(true),
            "doCheck/doInstallCheck is unsupported",
        ),
        (
            "doCheck",
            json!("1"),
            "doCheck/doInstallCheck is unsupported",
        ),
        ("doCheck", json!("no"), "doCheck is not a boolean"),
        (
            "env",
            json!({ "CARGO_HOME": "/tmp" }),
            "custom cargo-vendor-staging env is unsupported",
        ),
        ("cargoRoot", json!("../escape"), "unsupported cargoRoot"),
        (
            "buildPhase",
            json!(
                "fetch-cargo-vendor-util create-vendor-staging ./Cargo.lock \"$out\"\necho extra\n"
            ),
            "unsupported cargo-vendor-staging buildPhase",
        ),
    ];

    for (key, value, expected) in cases {
        let drv = staging_drv_json(
            &out_path,
            &sri,
            &src_obj.store_path,
            vec![DEFAULT_BUILDER, SRC_NAME],
            json!({}),
            &[(*key, value.clone())],
        );
        let doc = serde_json::to_vec(&json!({
            "version": 4,
            "derivations": { STAGING_DRV: drv },
        }))
        .unwrap();
        let inputs = StoreInputs {
            objects: vec![src_obj.clone()],
            bindings: BTreeMap::from([(
                Input::Source(SRC_NAME.into()),
                format!("{STORE}{SRC_NAME}"),
            )]),
            sandbox_paths: BTreeMap::new(),
            cores: Some(1),
        };
        let graph = BuildGraph::from_json(&doc, STAGING_DRV, &builds, &inputs).unwrap();
        let mut fetcher = Fetcher::new(|_| -> io::Result<Cursor<Vec<u8>>> {
            panic!("should not download for unsupported {key}");
        });
        let err = graph
            .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut fetcher)
            .unwrap_err();
        assert!(
            matches!(err, BuildError::Unsupported(_)) && err.to_string().contains(expected),
            "key={key}: got {err:?}, expected {expected:?}"
        );
    }
}

#[test]
fn graph_skips_cargo_vendor_sibling_whose_output_src_is_missing() {
    let tmp = temp_dir();
    let builds = private_dir(&tmp, "builds");

    let cargo_lock = "version = 4\n";
    let (out_path, sri, _) = fixed_nar_out(
        "cargo-deps-vendor-staging",
        &[("Cargo.lock", cargo_lock.as_bytes())],
    );
    let staging_tarball = make_tar_gz(&[("staging/Cargo.lock", cargo_lock.as_bytes())]);
    let fallback_url = "https://example.invalid/cargo-deps-vendor-staging.tar.gz";

    // Sibling A sorts first by .drv name, but its Input::Output `src` producer
    // is absent from the graph and unbound in `inputs`.
    let sibling_a = "00000000000000000000000000000000-cargo-deps-vendor-staging.drv";
    let sibling_b = "11111111111111111111111111111111-cargo-deps-vendor-staging.drv";
    let missing_src_drv = "99999999999999999999999999999999-missing-src.drv";
    let missing_src_out = format!("{STORE}99999999999999999999999999999999-missing-src");

    let drv_a = staging_drv_json(
        &out_path,
        &sri,
        &missing_src_out,
        vec![DEFAULT_BUILDER],
        json!({ missing_src_drv: { "outputs": ["out"], "dynamicOutputs": {} } }),
        &[],
    );
    let drv_b = json!({
        "version": 4,
        "name": "cargo-deps-vendor-staging",
        "system": "x86_64-linux",
        "builder": BASH,
        "args": ["-e", format!("{STORE}{DEFAULT_BUILDER}")],
        "env": { "out": out_path },
        "inputs": { "srcs": [DEFAULT_BUILDER], "drvs": {} },
        "outputs": { "out": { "method": "nar", "hash": sri } },
        "structuredAttrs": {
            "urls": [fallback_url],
            "downloadToTemp": true,
            "postFetch": FETCHZIP_POST_FETCH,
            "outputHashMode": "recursive",
        },
    });

    let doc = serde_json::to_vec(&json!({
        "version": 4,
        "derivations": {
            sibling_a: drv_a,
            sibling_b: drv_b,
        },
    }))
    .unwrap();
    let inputs = StoreInputs {
        objects: Vec::new(),
        bindings: BTreeMap::new(),
        sandbox_paths: BTreeMap::new(),
        cores: Some(1),
    };

    let graph = BuildGraph::from_json(&doc, sibling_a, &builds, &inputs).unwrap();
    assert_eq!(graph.order().collect::<Vec<_>>(), vec![sibling_b]);

    let mut fetcher = Fetcher::new(|url| {
        assert_eq!(url, fallback_url);
        Ok(Cursor::new(staging_tarball.clone()))
    });
    let outputs = graph
        .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut fetcher)
        .unwrap();
    assert_eq!(outputs["out"].object.store_path, out_path);
}

/// The source is staged as another derivation's input, but not as the
/// fetcher's own `src`, so its lockfile must not name any download.
#[test]
fn does_not_read_a_cargo_src_staged_for_another_derivation() {
    let tmp = temp_dir();
    let builds = private_dir(&tmp, "builds");
    let store = private_dir(&tmp, "store");

    let cargo_lock = "version = 4\n";
    let (deps_out, sri, _) = fixed_nar_out(
        "cargo-deps-vendor-staging",
        &[("Cargo.lock", cargo_lock.as_bytes())],
    );
    let src = "22222222222222222222222222222222-source";
    let object = stage_dir_object(&store, src, &[("Cargo.lock", cargo_lock.as_bytes())]);
    let source = object.store_path.clone();
    let producer = "99999999999999999999999999999999-source.drv";
    let deps = "00000000000000000000000000000000-cargo-deps-vendor-staging.drv";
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
                "env": { "out": out, "src": source, "deps": deps_out },
                "inputs": {
                    "srcs": [],
                    "drvs": { deps: { "outputs": ["out"], "dynamicOutputs": {} }, producer: { "outputs": ["out"], "dynamicOutputs": {} } },
                },
                "outputs": { "out": { "path": &out[STORE.len()..] } },
            },
            deps: staging_drv_json(
                &deps_out,
                &sri,
                &source,
                vec![DEFAULT_BUILDER, src],
                json!({}),
                &[],
            ),
        },
    }))
    .unwrap();
    let inputs = StoreInputs {
        bindings: BTreeMap::from([(
            Input::Output {
                drv: producer.into(),
                output: "out".into(),
            },
            source.clone(),
        )]),
        objects: vec![object],
        sandbox_paths: BTreeMap::new(),
        cores: Some(1),
    };
    let graph = BuildGraph::from_json(&doc, user, &builds, &inputs).unwrap();
    let mut fetcher = Fetcher::new(|url: &str| -> io::Result<Cursor<Vec<u8>>> {
        panic!("unexpected download of {url}")
    });
    let error = graph
        .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut fetcher)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains(&format!("missing cargo-vendor src {source}")),
        "{error}"
    );
}

#[test]
fn closure_plan_skips_unused_cargo_vendor_sibling_src() {
    let cargo_lock = "version = 4\n";
    let (out_path, sri, _) = fixed_nar_out(
        "cargo-deps-vendor-staging",
        &[("Cargo.lock", cargo_lock.as_bytes())],
    );
    let fallback_url = "https://example.invalid/cargo-deps-vendor-staging.tar.gz";

    let unbuildable_src_drv = "99999999999999999999999999999999-unbuildable-src.drv";
    let full_unbuildable_src_drv = format!("{STORE}{unbuildable_src_drv}");
    let unbuildable_src_out = format!("{STORE}99999999999999999999999999999999-unbuildable-src");
    // Passes `check_buildable` (input-addressed, no dynamic outputs) but fails
    // `BuildGraph` / `validate_store_build` (`requiredSystemFeatures`).
    let unbuildable_src_json = json!({
        "version": 4,
        "name": "unbuildable-src",
        "system": "x86_64-linux",
        "builder": BASH,
        "args": ["-c", "mkdir $out"],
        "env": {
            "out": unbuildable_src_out,
            "requiredSystemFeatures": "kvm",
        },
        "inputs": { "srcs": [], "drvs": {} },
        "outputs": { "out": { "path": unbuildable_src_out } },
    });

    let root_drv = "88888888888888888888888888888888-root.drv";
    let full_root_drv = format!("{STORE}{root_drv}");
    let root_out = format!("{STORE}88888888888888888888888888888888-root");
    let sh_path = format!("{STORE}77777777777777777777777777777777-busybox/bin/sh");

    // Test both .drv orderings:
    // 1. fetchzip sorts before cargo-vendor-staging
    // 2. cargo-vendor-staging (with unbuildable src) sorts before fetchzip
    for (zip_drv, cargo_drv) in [
        (
            "00000000000000000000000000000000-zip-sibling.drv",
            "11111111111111111111111111111111-cargo-sibling.drv",
        ),
        (
            "11111111111111111111111111111111-zip-sibling.drv",
            "00000000000000000000000000000000-cargo-sibling.drv",
        ),
    ] {
        let tmp = temp_dir();
        let builds = private_dir(&tmp, "builds");
        let store = private_dir(&tmp, "store");

        let full_zip_drv = format!("{STORE}{zip_drv}");
        let full_cargo_drv = format!("{STORE}{cargo_drv}");

        let zip_json = json!({
            "version": 4,
            "name": "cargo-deps-vendor-staging",
            "system": "x86_64-linux",
            "builder": BASH,
            "args": ["-e", format!("{STORE}{DEFAULT_BUILDER}")],
            "env": { "out": out_path },
            "inputs": { "srcs": [DEFAULT_BUILDER], "drvs": {} },
            "outputs": { "out": { "method": "nar", "hash": sri } },
            "structuredAttrs": {
                "urls": [fallback_url],
                "downloadToTemp": true,
                "postFetch": FETCHZIP_POST_FETCH,
                "outputHashMode": "recursive",
            },
        });
        let cargo_json = staging_drv_json(
            &out_path,
            &sri,
            &unbuildable_src_out,
            vec![DEFAULT_BUILDER],
            json!({ unbuildable_src_drv: { "outputs": ["out"], "dynamicOutputs": {} } }),
            &[],
        );
        // Root is a fixed-output derivation? No, use a devShell-style or plain
        // root that references both siblings; here we plan with `without_sandbox`
        // or simply put both siblings in a plain root that needs no sandbox shell?
        // Actually, `root` is a normal derivation with `builder = BASH` (not `/bin/sh`),
        // wait: ClosurePlan needs a cached shell for sandboxed builds; instead,
        // test `ClosurePlan::new_unsandboxed` or make `root` a dev-shell-less
        // normal derivation? Even simpler: use `ClosureOptions::new()` and
        // check `plan.fetches()` with `root` referencing both siblings, or
        // check that `unbuildable_src_drv` is never in `plan.builds()`.
        let root_json = json!({
            "version": 4,
            "name": "root",
            "system": "x86_64-linux",
            "builder": BASH,
            "args": ["-c", "mkdir $out"],
            "env": {
                "out": root_out,
                "shell": sh_path,
                "a": out_path,
            },
            "inputs": {
                "srcs": [],
                "drvs": {
                    zip_drv: { "outputs": ["out"], "dynamicOutputs": {} },
                    cargo_drv: { "outputs": ["out"], "dynamicOutputs": {} },
                },
            },
            "outputs": { "out": { "path": root_out } },
        });

        let closure = FlakeClosure {
            attribute: "packages.x86_64-linux.default".into(),
            drv_path: full_root_drv.clone(),
            output_name: Some("out".into()),
            sources: BTreeSet::from([format!("{STORE}{DEFAULT_BUILDER}")]),
            generated_sources: BTreeMap::new(),
            generated_texts: BTreeMap::new(),
            generated_text_references: BTreeMap::new(),
            source_derivations: BTreeMap::new(),
            imported_outputs: BTreeMap::new(),
            derivations: BTreeMap::from([
                (
                    full_unbuildable_src_drv.clone(),
                    ClosureDerivation {
                        outputs: BTreeMap::from([("out".into(), unbuildable_src_out.clone())]),
                        json: unbuildable_src_json.clone(),
                    },
                ),
                (
                    full_zip_drv.clone(),
                    ClosureDerivation {
                        outputs: BTreeMap::from([("out".into(), out_path.clone())]),
                        json: zip_json,
                    },
                ),
                (
                    full_cargo_drv.clone(),
                    ClosureDerivation {
                        outputs: BTreeMap::from([("out".into(), out_path.clone())]),
                        json: cargo_json,
                    },
                ),
                (
                    full_root_drv.clone(),
                    ClosureDerivation {
                        outputs: BTreeMap::from([("out".into(), root_out.clone())]),
                        json: root_json,
                    },
                ),
            ]),
        };

        let client = Client::default();
        // Planning reaches both siblings and must choose `full_zip_drv` without
        // failing on `full_unbuildable_src_drv` (it only fails later on the
        // missing sandbox shell, proving `unbuildable_src_drv` was never planned).
        let err = match ClosurePlan::new(
            &closure,
            None,
            &client,
            BuildDirs::new(&store, &builds),
            ClosureOptions::new(),
            |_key| -> io::Result<Cursor<Vec<u8>>> {
                Err(io::Error::new(io::ErrorKind::NotFound, "cache miss"))
            },
        ) {
            Ok(_) => panic!("expected missing sandbox shell error, not Ok"),
            Err(err) => err,
        };
        assert!(
            !err.to_string().contains("unbuildable-src")
                && !err.to_string().contains("requiredSystemFeatures"),
            "unused cargo-vendor sibling forced planning of its unbuildable src: {err}"
        );
    }

    // Two cargo-vendor-staging siblings: the first has a `src` derivation that
    // passes `check_buildable` but fails `validate_store_build`
    // (`requiredSystemFeatures`), while the second has a valid fixed `src`.
    let tmp = temp_dir();
    let builds = private_dir(&tmp, "builds");
    let store = private_dir(&tmp, "store");

    let (crate_out_path, crate_sri, _) = fixed_nar_out(
        "wasm-bindgen-cli-0.2.100.tar.gz",
        &[("Cargo.lock", cargo_lock.as_bytes())],
    );
    let crate_drv_json = json!({
        "version": 4,
        "name": "wasm-bindgen-cli-0.2.100.tar.gz",
        "system": "x86_64-linux",
        "builder": BASH,
        "args": ["-e", format!("{STORE}{DEFAULT_BUILDER}")],
        "env": { "out": crate_out_path },
        "inputs": { "srcs": [DEFAULT_BUILDER], "drvs": {} },
        "outputs": { "out": { "method": "nar", "hash": crate_sri } },
        "structuredAttrs": {
            "urls": ["https://static.crates.io/crates/wasm-bindgen-cli/0.2.100/download"],
            "downloadToTemp": true,
            "postFetch": FETCHZIP_POST_FETCH,
            "outputHashMode": "recursive",
        },
    });
    let bad_sibling = "00000000000000000000000000000000-bad-cargo-sibling.drv";
    let good_sibling = "11111111111111111111111111111111-good-cargo-sibling.drv";
    let full_bad = format!("{STORE}{bad_sibling}");
    let full_good = format!("{STORE}{good_sibling}");
    let full_crate = format!("{STORE}{CRATE_DRV}");
    let bad_json = staging_drv_json(
        &out_path,
        &sri,
        &unbuildable_src_out,
        vec![DEFAULT_BUILDER],
        json!({ unbuildable_src_drv: { "outputs": ["out"], "dynamicOutputs": {} } }),
        &[],
    );
    let good_json = staging_drv_json(
        &out_path,
        &sri,
        &crate_out_path,
        vec![DEFAULT_BUILDER],
        json!({ CRATE_DRV: { "outputs": ["out"], "dynamicOutputs": {} } }),
        &[],
    );
    let root_json = json!({
        "version": 4,
        "name": "root",
        "system": "x86_64-linux",
        "builder": BASH,
        "args": ["-c", "mkdir $out"],
        "env": { "out": root_out, "shell": sh_path, "a": out_path },
        "inputs": {
            "srcs": [],
            "drvs": {
                bad_sibling: { "outputs": ["out"], "dynamicOutputs": {} },
                good_sibling: { "outputs": ["out"], "dynamicOutputs": {} },
            },
        },
        "outputs": { "out": { "path": root_out } },
    });
    let closure = FlakeClosure {
        attribute: "packages.x86_64-linux.default".into(),
        drv_path: full_root_drv.clone(),
        output_name: Some("out".into()),
        sources: BTreeSet::from([format!("{STORE}{DEFAULT_BUILDER}")]),
        generated_sources: BTreeMap::new(),
        generated_texts: BTreeMap::new(),
        generated_text_references: BTreeMap::new(),
        source_derivations: BTreeMap::new(),
        imported_outputs: BTreeMap::new(),
        derivations: BTreeMap::from([
            (
                full_unbuildable_src_drv,
                ClosureDerivation {
                    outputs: BTreeMap::from([("out".into(), unbuildable_src_out)]),
                    json: unbuildable_src_json,
                },
            ),
            (
                full_crate,
                ClosureDerivation {
                    outputs: BTreeMap::from([("out".into(), crate_out_path)]),
                    json: crate_drv_json,
                },
            ),
            (
                full_bad,
                ClosureDerivation {
                    outputs: BTreeMap::from([("out".into(), out_path.clone())]),
                    json: bad_json,
                },
            ),
            (
                full_good,
                ClosureDerivation {
                    outputs: BTreeMap::from([("out".into(), out_path)]),
                    json: good_json,
                },
            ),
            (
                full_root_drv,
                ClosureDerivation {
                    outputs: BTreeMap::from([("out".into(), root_out)]),
                    json: root_json,
                },
            ),
        ]),
    };
    let client = Client::default();
    let err = match ClosurePlan::new(
        &closure,
        None,
        &client,
        BuildDirs::new(&store, &builds),
        ClosureOptions::new(),
        |_key| -> io::Result<Cursor<Vec<u8>>> {
            Err(io::Error::new(io::ErrorKind::NotFound, "cache miss"))
        },
    ) {
        Ok(_) => panic!("expected missing sandbox shell error, not Ok"),
        Err(err) => err,
    };
    assert!(
        !err.to_string().contains("unbuildable-src")
            && !err.to_string().contains("requiredSystemFeatures"),
        "cargo-vendor sibling with invalid build src was chosen over valid sibling: {err}"
    );
}

#[test]
fn realizes_cargo_vendor_staging_with_source_stdenv_wrapper() {
    let tmp = temp_dir();
    let builds = private_dir(&tmp, "builds");
    let store = private_dir(&tmp, "store");

    let serde_tarball =
        make_tar_gz(&[("serde-1.0.210/Cargo.toml", b"[package]\nname = \"serde\"\n")]);
    let serde_sum = hex::encode(sha256_bytes(&serde_tarball));
    let cargo_lock = format!(
        r#"version = 4

[[package]]
name = "serde"
version = "1.0.210"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "{serde_sum}"
"#
    );

    let (out_path, sri, _) = fixed_nar_out(
        "cargo-deps-vendor-staging",
        &[
            ("Cargo.lock", cargo_lock.as_bytes()),
            ("tarballs/serde-1.0.210.tar.gz", &serde_tarball),
        ],
    );
    let src_obj = stage_dir_object(
        &store,
        SRC_NAME,
        &[("rust/Cargo.lock", cargo_lock.as_bytes())],
    );

    let mut drv = staging_drv_json(
        &out_path,
        &sri,
        &src_obj.store_path,
        vec![SOURCE_STDENV, DEFAULT_BUILDER, SRC_NAME],
        json!({}),
        &[
            ("cargoRoot", json!("rust")),
            ("doCheck", json!(false)),
            ("doInstallCheck", json!(false)),
            ("buildInputs", json!([])),
            ("patches", json!([])),
            ("env", json!({})),
            (
                "nativeBuildInputs",
                json!([format!("{STORE}{VENDOR_UTIL}"), format!("{STORE}{CACERT}")]),
            ),
        ],
    );
    drv["args"] = json!([
        "-e",
        format!("{STORE}{SOURCE_STDENV}"),
        format!("{STORE}{DEFAULT_BUILDER}"),
    ]);

    let doc = serde_json::to_vec(&json!({
        "version": 4,
        "derivations": { STAGING_DRV: drv },
    }))
    .unwrap();
    let inputs = StoreInputs {
        objects: vec![src_obj],
        bindings: BTreeMap::from([(Input::Source(SRC_NAME.into()), format!("{STORE}{SRC_NAME}"))]),
        sandbox_paths: BTreeMap::new(),
        cores: Some(1),
    };

    let graph = BuildGraph::from_json(&doc, STAGING_DRV, &builds, &inputs).unwrap();
    let mut fetcher = Fetcher::new(|url| {
        assert_eq!(
            url,
            "https://static.crates.io/crates/serde/1.0.210/download"
        );
        Ok(Cursor::new(serde_tarball.clone()))
    });
    let outputs = graph
        .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut fetcher)
        .unwrap();
    let output = &outputs["out"];

    assert_eq!(output.object.store_path, out_path);
    assert_eq!(
        fs::read(output.object.path.join("Cargo.lock")).unwrap(),
        cargo_lock.as_bytes()
    );
    assert_eq!(
        fs::read(output.object.path.join("tarballs/serde-1.0.210.tar.gz")).unwrap(),
        serde_tarball
    );
    let expected_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
    for rel in ["Cargo.lock", "tarballs/serde-1.0.210.tar.gz"] {
        let mtime = fs::symlink_metadata(output.object.path.join(rel))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(mtime, expected_mtime, "{rel} mtime should be store epoch 1");
    }
}

#[test]
fn rejects_cargo_vendor_staging_with_unlisted_or_non_stdenv_wrapper() {
    let tmp = temp_dir();
    let builds = private_dir(&tmp, "builds");
    let store = private_dir(&tmp, "store");

    let cargo_lock = "version = 4\n";
    let (out_path, sri, _) = fixed_nar_out(
        "cargo-deps-vendor-staging",
        &[("Cargo.lock", cargo_lock.as_bytes())],
    );
    let src_obj = stage_dir_object(&store, SRC_NAME, &[("Cargo.lock", cargo_lock.as_bytes())]);

    let custom_wrapper = "99999999999999999999999999999999-custom-wrapper.sh";
    let cases = [
        // source-stdenv.sh in args but missing from inputs.srcs
        (SOURCE_STDENV, vec![DEFAULT_BUILDER, SRC_NAME]),
        // wrapper in inputs.srcs but not *-source-stdenv.sh
        (
            custom_wrapper,
            vec![custom_wrapper, DEFAULT_BUILDER, SRC_NAME],
        ),
    ];

    for (wrapper, input_srcs) in cases {
        let mut drv = staging_drv_json(
            &out_path,
            &sri,
            &src_obj.store_path,
            input_srcs,
            json!({}),
            &[],
        );
        drv["args"] = json!([
            "-e",
            format!("{STORE}{wrapper}"),
            format!("{STORE}{DEFAULT_BUILDER}"),
        ]);
        let doc = serde_json::to_vec(&json!({
            "version": 4,
            "derivations": { STAGING_DRV: drv },
        }))
        .unwrap();
        let inputs = StoreInputs {
            objects: vec![src_obj.clone()],
            bindings: BTreeMap::from([(
                Input::Source(SRC_NAME.into()),
                format!("{STORE}{SRC_NAME}"),
            )]),
            sandbox_paths: BTreeMap::new(),
            cores: Some(1),
        };
        let graph = BuildGraph::from_json(&doc, STAGING_DRV, &builds, &inputs).unwrap();
        let mut fetcher = Fetcher::new(|_| -> io::Result<Cursor<Vec<u8>>> {
            panic!("should not download for invalid wrapper {wrapper}");
        });
        let err = graph
            .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut fetcher)
            .unwrap_err();
        assert!(
            matches!(err, BuildError::Unsupported(_)),
            "wrapper={wrapper}: expected Unsupported, got {err:?}"
        );
    }
}

/// Stage from `src_suffix` below an object holding `files`, where
/// `link` is a symlink to `native`. The object is a plain source, or the
/// bound output of another derivation if `from_output`.
fn stage_below(
    src_suffix: &str,
    files: &[(&str, &[u8])],
    lock: &str,
    extra_attrs: &[(&str, Value)],
    from_output: bool,
) -> Result<Vec<u8>, BuildError> {
    let tmp = temp_dir();
    let builds = private_dir(&tmp, "builds");
    let store = private_dir(&tmp, "store");
    let (out_path, sri, _) = fixed_nar_out(
        "cargo-deps-vendor-staging",
        &[("Cargo.lock", lock.as_bytes())],
    );
    let src_obj = stage_dir_object(&store, SRC_NAME, files);
    std::os::unix::fs::symlink("native", src_obj.path.join("link")).unwrap();
    let linked = src_obj.path.join("linked-lock");
    fs::create_dir(&linked).unwrap();
    std::os::unix::fs::symlink("../Cargo.lock", linked.join("Cargo.lock")).unwrap();

    let src_drv = "99999999999999999999999999999999-my-crate-src.drv";
    let (srcs, drvs, binding) = match from_output {
        false => (
            vec![DEFAULT_BUILDER, SRC_NAME],
            json!({}),
            Input::Source(SRC_NAME.into()),
        ),
        true => (
            vec![DEFAULT_BUILDER],
            json!({ src_drv: { "dynamicOutputs": {}, "outputs": ["out"] } }),
            Input::Output {
                drv: src_drv.into(),
                output: "out".into(),
            },
        ),
    };
    let drv = staging_drv_json(
        &out_path,
        &sri,
        &format!("{STORE}{SRC_NAME}{src_suffix}"),
        srcs,
        drvs,
        extra_attrs,
    );
    // The derivation of an output that is already bound is not listed.
    let doc =
        serde_json::to_vec(&json!({ "version": 4, "derivations": { STAGING_DRV: drv } })).unwrap();
    let inputs = StoreInputs {
        objects: vec![src_obj],
        bindings: BTreeMap::from([(binding, format!("{STORE}{SRC_NAME}"))]),
        sandbox_paths: BTreeMap::new(),
        cores: Some(1),
    };
    let graph = BuildGraph::from_json(&doc, STAGING_DRV, &builds, &inputs)?;
    let mut fetcher = Fetcher::new(|url| -> io::Result<Cursor<Vec<u8>>> {
        panic!("unexpected download: {url}");
    });
    let outputs = graph.execute_trusted_with_fetcher(&mut BuildCache::default(), &mut fetcher)?;
    Ok(fs::read(outputs["out"].object.path.join("Cargo.lock")).unwrap())
}

const LOCAL_LOCK: &str = "version = 3\n\n[[package]]\nname = \"local-only\"\nversion = \"0.1.0\"\n";
const OTHER_LOCK: &str = "version = 3\n\n[[package]]\nname = \"other\"\nversion = \"0.1.0\"\n";

#[test]
fn realizes_cargo_vendor_staging_from_a_directory_inside_src() {
    // Only the Cargo.lock of the directory that `src` names may be read.
    let files: &[(&str, &[u8])] = &[
        ("Cargo.lock", OTHER_LOCK.as_bytes()),
        ("native/Cargo.lock", OTHER_LOCK.as_bytes()),
        ("native/nif/Cargo.lock", LOCAL_LOCK.as_bytes()),
    ];
    for from_output in [false, true] {
        for (suffix, attrs) in [
            ("/native/nif", vec![]),
            ("/native", vec![("cargoRoot", json!("nif"))]),
        ] {
            let lock = stage_below(suffix, files, LOCAL_LOCK, &attrs, from_output)
                .unwrap_or_else(|err| panic!("{suffix} {from_output}: {err}"));
            assert_eq!(lock, LOCAL_LOCK.as_bytes(), "{suffix} {from_output}");
        }
    }
}

#[test]
fn refuses_unclear_directories_inside_src() {
    let files: &[(&str, &[u8])] = &[
        ("Cargo.lock", LOCAL_LOCK.as_bytes()),
        ("native/Cargo.lock", LOCAL_LOCK.as_bytes()),
    ];
    for (suffix, expected) in [
        ("/", "unsupported cargo-vendor-staging src"),
        ("/native/", "unsupported cargo-vendor-staging src"),
        ("//native", "unsupported cargo-vendor-staging src"),
        ("/./native", "unsupported cargo-vendor-staging src"),
        ("/native/..", "unsupported cargo-vendor-staging src"),
        ("/../native", "unsupported cargo-vendor-staging src"),
        ("/native\\x", "unsupported cargo-vendor-staging src"),
        ("-other/native", "requires src among the inputs"),
        ("/link", "src directory link is not a directory"),
        ("/Cargo.lock", "src directory Cargo.lock is not a directory"),
        ("/linked-lock", "Cargo.lock is not a regular file"),
        ("/missing", "missing src directory missing"),
    ] {
        let err = stage_below(suffix, files, LOCAL_LOCK, &[], false)
            .expect_err(suffix)
            .to_string();
        assert!(err.contains(expected), "{suffix}: {err}");
    }
}

const VENDOR_UTIL_V2: &str = "33333333333333333333333333333333-fetch-cargo-vendor-util-v2";
const PREFETCH_GIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-nix-prefetch-git-26.05";
const ROOT_PHASE: &str = "runHook preBuild\n\nfetch-cargo-vendor-util create-vendor-staging ./Cargo.lock \"$out\"\n\nrunHook postBuild\n";

/// A staging derivation as nixpkgs generates it without structured attributes.
/// `changes` replaces variables, or removes those without a value.
fn plain_drv(
    out_path: &str,
    sri: &str,
    util: &str,
    phase: &str,
    changes: &[(&str, Option<&str>)],
) -> Value {
    let tools = [util, CACERT, PREFETCH_GIT].map(|name| format!("{STORE}{name}"));
    let mut env = BTreeMap::from([
        ("__structuredAttrs", String::new()),
        ("buildInputs", String::new()),
        ("buildPhase", phase.to_owned()),
        ("builder", BASH.to_owned()),
        ("cmakeFlags", String::new()),
        ("doCheck", String::new()),
        ("doInstallCheck", String::new()),
        ("dontConfigure", "1".into()),
        ("dontFixup", "1".into()),
        ("dontInstall", "1".into()),
        ("impureEnvVars", "http_proxy https_proxy".into()),
        ("name", "cargo-deps-vendor-staging".into()),
        ("nativeBuildInputs", tools.join(" ")),
        ("out", out_path.to_owned()),
        ("outputHash", sri.to_owned()),
        ("outputHashMode", "recursive".into()),
        ("outputs", "out".into()),
        ("patches", String::new()),
        ("src", format!("{STORE}{SRC_NAME}")),
        ("stdenv", format!("{STORE}{SOURCE_STDENV}")),
        ("strictDeps", "1".into()),
        ("system", "x86_64-linux".into()),
    ]);
    for (key, value) in changes {
        match value {
            Some(value) => env.insert(key, (*value).to_owned()),
            None => env.remove(key),
        };
    }
    json!({
        "version": 4,
        "name": "cargo-deps-vendor-staging",
        "system": "x86_64-linux",
        "builder": BASH,
        "args": ["-e", format!("{STORE}{SOURCE_STDENV}"), format!("{STORE}{DEFAULT_BUILDER}")],
        "env": env,
        "inputs": { "srcs": [SOURCE_STDENV, DEFAULT_BUILDER], "drvs": {} },
        "outputs": { "out": { "method": "nar", "hash": sri } },
    })
}

/// Realize `drv` with the object `src` through `send`, and check the output path.
fn realize_with(
    mut drv: Value,
    src: LocalObject,
    builds: &Path,
    send: impl FnMut(&Request<'_>) -> io::Result<Cursor<Vec<u8>>>,
) -> Result<LocalObject, BuildError> {
    let name = src.store_path[STORE.len()..].to_owned();
    drv["inputs"]["srcs"]
        .as_array_mut()
        .unwrap()
        .push(json!(name));
    let doc =
        serde_json::to_vec(&json!({ "version": 4, "derivations": { STAGING_DRV: drv } })).unwrap();
    let inputs = StoreInputs {
        bindings: BTreeMap::from([(Input::Source(name), src.store_path.clone())]),
        objects: vec![src],
        sandbox_paths: BTreeMap::new(),
        cores: Some(1),
    };
    let graph = BuildGraph::from_json(&doc, STAGING_DRV, builds, &inputs)?;
    let mut fetcher = Fetcher::with_requests(send);
    let outputs = graph.execute_trusted_with_fetcher(&mut BuildCache::default(), &mut fetcher)?;
    Ok(outputs["out"].object.clone())
}

fn no_request(request: &Request<'_>) -> io::Result<Cursor<Vec<u8>>> {
    panic!("unexpected request: {}", request.url)
}

/// Stage `LOCAL_LOCK`, which needs no download, from the directory `files`.
fn stage_plain(
    util: &str,
    phase: &str,
    files: &[(&str, &[u8])],
    changes: &[(&str, Option<&str>)],
) -> Result<LocalObject, BuildError> {
    let tmp = temp_dir();
    let builds = private_dir(&tmp, "builds");
    let store = private_dir(&tmp, "store");
    let (out, sri, _) = fixed_nar_out(
        "cargo-deps-vendor-staging",
        &[("Cargo.lock", LOCAL_LOCK.as_bytes())],
    );
    let src = stage_dir_object(&store, SRC_NAME, files);
    realize_with(
        plain_drv(&out, &sri, util, phase, changes),
        src,
        &builds,
        no_request,
    )
}

#[test]
fn realizes_every_form_without_structured_attributes() {
    let lock: &[(&str, &[u8])] = &[("Cargo.lock", LOCAL_LOCK.as_bytes())];
    let below: &[(&str, &[u8])] = &[
        ("Cargo.lock", OTHER_LOCK.as_bytes()),
        ("app/Cargo.lock", OTHER_LOCK.as_bytes()),
        ("app/rust/Cargo.lock", LOCAL_LOCK.as_bytes()),
    ];
    let v2 = BUILD_PHASE.replace("vendor-util", "vendor-util-v2");
    let unconfigured = ("dontConfigure", None);
    let old_tools = format!("{STORE}{VENDOR_UTIL} {STORE}{PREFETCH_GIT} {STORE}{CACERT}");
    for (util, phase, files, changes) in [
        (VENDOR_UTIL, BUILD_PHASE, lock, vec![]),
        (VENDOR_UTIL_V2, &v2, lock, vec![]),
        // Before February 2025, with the default configurePhase.
        (VENDOR_UTIL, BUILD_PHASE, lock, vec![unconfigured]),
        // The first version ignores cargoRoot.
        (
            VENDOR_UTIL,
            ROOT_PHASE,
            lock,
            vec![
                unconfigured,
                ("cargoRoot", Some("rust")),
                ("nativeBuildInputs", Some(&old_tools)),
            ],
        ),
        (
            VENDOR_UTIL,
            BUILD_PHASE,
            below,
            vec![("cargoRoot", Some("app/rust"))],
        ),
        (
            VENDOR_UTIL_V2,
            &v2,
            below,
            vec![("sourceRoot", Some("my-crate-src/app/rust"))],
        ),
        (
            VENDOR_UTIL_V2,
            &v2,
            below,
            vec![
                ("sourceRoot", Some("my-crate-src/app/")),
                ("cargoRoot", Some("rust")),
            ],
        ),
    ] {
        stage_plain(util, phase, files, &changes)
            .unwrap_or_else(|err| panic!("{util} {changes:?}: {err}"));
    }
}

#[test]
fn refuses_other_forms_without_structured_attributes() {
    let v2 = BUILD_PHASE.replace("vendor-util", "vendor-util-v2");
    let v3 = BUILD_PHASE.replace("vendor-util", "vendor-util-v3");
    let extra = format!("{BUILD_PHASE}touch $out/more\n");
    let hooked = format!("{STORE}{VENDOR_UTIL} {STORE}{CACERT} {STORE}{SOURCE_STDENV}");
    let outside = format!("{STORE}{VENDOR_UTIL} /usr/bin");
    let files: &[(&str, &[u8])] = &[("Cargo.lock", LOCAL_LOCK.as_bytes())];
    for (util, phase, change, expected) in [
        // The tool that the phase runs is not the one among the inputs.
        (VENDOR_UTIL, v2.as_str(), None, "unsupported fetcher"),
        (VENDOR_UTIL_V2, BUILD_PHASE, None, "unsupported fetcher"),
        (VENDOR_UTIL_V2, &v3, None, "unsupported fetcher"),
        (VENDOR_UTIL, &extra, None, "buildPhase"),
        (
            VENDOR_UTIL,
            BUILD_PHASE,
            Some(("postPatch", Some("true"))),
            "postPatch",
        ),
        (
            VENDOR_UTIL,
            BUILD_PHASE,
            Some(("patches", Some("/nix/x"))),
            "patches",
        ),
        (
            VENDOR_UTIL,
            BUILD_PHASE,
            Some(("BASH_ENV", Some("x"))),
            "BASH_ENV",
        ),
        (
            VENDOR_UTIL,
            BUILD_PHASE,
            Some(("setSourceRoot", Some("x"))),
            "setSourceRoot",
        ),
        (
            VENDOR_UTIL,
            BUILD_PHASE,
            Some(("buildInputs", Some("/nix/x"))),
            "buildInputs",
        ),
        (
            VENDOR_UTIL,
            BUILD_PHASE,
            Some(("dontInstall", None)),
            "dontInstall",
        ),
        (
            VENDOR_UTIL,
            BUILD_PHASE,
            Some(("dontFixup", None)),
            "dontFixup",
        ),
        (
            VENDOR_UTIL,
            BUILD_PHASE,
            Some(("dontUnpack", Some("1"))),
            "dontUnpack",
        ),
        (
            VENDOR_UTIL,
            BUILD_PHASE,
            Some(("doCheck", Some("1"))),
            "doCheck",
        ),
        (
            VENDOR_UTIL,
            BUILD_PHASE,
            Some(("nativeBuildInputs", Some(&hooked))),
            "nativeBuildInputs",
        ),
        (
            VENDOR_UTIL,
            BUILD_PHASE,
            Some(("nativeBuildInputs", Some(&outside))),
            "nativeBuildInputs",
        ),
        (
            VENDOR_UTIL,
            BUILD_PHASE,
            Some(("sourceRoot", Some("source"))),
            "sourceRoot source",
        ),
        (
            VENDOR_UTIL,
            BUILD_PHASE,
            Some(("sourceRoot", Some("my-crate-src/../x"))),
            "sourceRoot",
        ),
        (
            VENDOR_UTIL,
            BUILD_PHASE,
            Some(("sourceRoot", Some("."))),
            "sourceRoot",
        ),
        (
            VENDOR_UTIL,
            BUILD_PHASE,
            Some(("sourceRoot", Some("my-crate-src/no"))),
            "missing sourceRoot",
        ),
    ] {
        let changes: Vec<_> = change.into_iter().collect();
        let err = stage_plain(util, phase, files, &changes)
            .expect_err(expected)
            .to_string();
        assert!(err.contains(expected), "{expected}: {err}");
    }

    // The default configurePhase starts this script.
    let files: &[(&str, &[u8])] = &[
        ("Cargo.lock", LOCAL_LOCK.as_bytes()),
        ("configure", b"#!/bin/sh\n"),
    ];
    stage_plain(VENDOR_UTIL, BUILD_PHASE, files, &[]).unwrap();
    let err = stage_plain(VENDOR_UTIL, BUILD_PHASE, files, &[("dontConfigure", None)])
        .unwrap_err()
        .to_string();
    assert!(err.contains("configure script"), "{err}");
}

/// A tar archive of files, directories (a name ending in a slash) and, for
/// contents that start with `->`, symlinks.
fn tar_of(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (path, content) in entries {
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o644);
        header.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
        let mut body = "";
        if let Some(target) = content.strip_prefix("->") {
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_link_name(target).unwrap();
        } else if path.ends_with('/') {
            header.set_entry_type(tar::EntryType::Directory);
        } else {
            body = content;
        }
        header.set_size(body.len() as u64);
        header.set_cksum();
        builder.append(&header, body.as_bytes()).unwrap();
    }
    builder.into_inner().unwrap()
}

fn stage_archive(
    name: &str,
    archive: &[u8],
    changes: &[(&str, Option<&str>)],
) -> Result<LocalObject, BuildError> {
    let tmp = temp_dir();
    let builds = private_dir(&tmp, "builds");
    let store = private_dir(&tmp, "store");
    let (out, sri, _) = fixed_nar_out(
        "cargo-deps-vendor-staging",
        &[("Cargo.lock", LOCAL_LOCK.as_bytes())],
    );
    let path = store.join(name);
    fs::write(&path, archive).unwrap();
    let store_path = format!("{STORE}{name}");
    let src = LocalObject {
        nar_hash: format!("sha256:{}", nix32(&file_nar_digest(archive))),
        store_path: store_path.clone(),
        path,
        references: BTreeSet::new(),
    };
    let mut changes = changes.to_vec();
    changes.push(("src", Some(&store_path)));
    realize_with(
        plain_drv(&out, &sri, VENDOR_UTIL, BUILD_PHASE, &changes),
        src,
        &builds,
        no_request,
    )
}

/// The digest of the NAR of one regular file.
fn file_nar_digest(contents: &[u8]) -> [u8; 32] {
    let mut nar = Vec::new();
    for text in [
        &b"nix-archive-1"[..],
        b"(",
        b"type",
        b"regular",
        b"contents",
        contents,
        b")",
    ] {
        nar.extend_from_slice(&(text.len() as u64).to_le_bytes());
        nar.extend_from_slice(text);
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
    sha256_bytes(&nar)
}

#[test]
fn reads_the_lockfile_of_an_archived_source() {
    const NAME: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-app-1.0.tar.gz";
    let gz = |tar: &[u8]| {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        io::Write::write_all(&mut encoder, tar).unwrap();
        encoder.finish().unwrap()
    };
    let ok = [
        ("app-1.0/", ""),
        ("app-1.0/Cargo.lock", LOCAL_LOCK),
        ("app-1.0/link", "->Cargo.lock"),
        ("app-1.0/sub/Cargo.lock", OTHER_LOCK),
    ];
    stage_archive(NAME, &gz(&tar_of(&ok)), &[]).unwrap();
    // Uncompressed, with a leading dot, and with what stdenv does not look at.
    let dotted = [
        ("./", ""),
        ("./.hidden/x", ""),
        ("./README", "text"),
        ("./app-1.0/Cargo.lock", LOCAL_LOCK),
    ];
    let plain = NAME.trim_end_matches(".gz");
    stage_archive(plain, &tar_of(&dotted), &[]).unwrap();
    let sub = [
        ("app-1.0/Cargo.lock", OTHER_LOCK),
        ("app-1.0/a/b/Cargo.lock", LOCAL_LOCK),
    ];
    for changes in [
        vec![("sourceRoot", Some("app-1.0/a/b"))],
        vec![("cargoRoot", Some("a/b"))],
        vec![("sourceRoot", Some("app-1.0/a")), ("cargoRoot", Some("b"))],
    ] {
        stage_archive(NAME, &gz(&tar_of(&sub)), &changes).unwrap();
    }

    let lock = ("app-1.0/Cargo.lock", LOCAL_LOCK);
    let root = |root| vec![("sourceRoot", Some(root))];
    for (entries, changes, expected) in [
        (vec![lock, ("other/x", "")], vec![], "several directories"),
        (vec![lock, lock], vec![], "more than one Cargo.lock"),
        (
            vec![lock, ("app-1.0/../x", "")],
            vec![],
            "leaves the archive",
        ),
        (
            vec![("/app-1.0/Cargo.lock", LOCAL_LOCK)],
            vec![],
            "leaves the archive",
        ),
        (
            vec![lock, ("alias", "->app-1.0")],
            vec![],
            "symlink at the top",
        ),
        (
            vec![("app-1.0/Cargo.lock", "->x")],
            vec![],
            "link or file on the way",
        ),
        (
            vec![("app-1.0/a", "->b")],
            root("app-1.0/a"),
            "link or file on the way",
        ),
        (vec![("app-1.0/x", "")], vec![], "missing Cargo.lock"),
        (vec![lock], root("app-2.0"), "several directories"),
        (
            vec![lock, ("app-1.0/configure", "")],
            vec![("dontConfigure", None)],
            "configure script",
        ),
    ] {
        let err = stage_archive(NAME, &gz(&tar_of(&entries)), &changes)
            .expect_err(expected)
            .to_string();
        assert!(err.contains(expected), "{expected}: {err}");
    }
    for name in ["app-1.0.tar.xz", "app-1.0.zip", "app"] {
        let name = format!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-{name}");
        let err = stage_archive(&name, &tar_of(&ok), &[]).unwrap_err();
        assert!(matches!(err, BuildError::Unsupported(_)), "{name}: {err}");
    }
}

/// A Git server for one repository with one commit of one file.
struct OneCommit {
    url: &'static str,
    rev: String,
    pack: Vec<u8>,
}

impl OneCommit {
    fn new(url: &'static str, name: &str, contents: &[u8]) -> Self {
        Self::with_submodule(url, name, contents, None)
    }

    /// Also with a submodule at the path and commit of `submodule`. `name` must
    /// sort before that path.
    fn with_submodule(
        url: &'static str,
        name: &str,
        contents: &[u8],
        submodule: Option<(&str, &str)>,
    ) -> Self {
        use sha1::Sha1;
        let id = |kind: &str, data: &[u8]| -> [u8; 20] {
            let mut hasher = Sha1::new();
            hasher.update(format!("{kind} {}\0", data.len()).as_bytes());
            hasher.update(data);
            hasher.finalize().into()
        };
        let mut tree = format!("100644 {name}\0").into_bytes();
        tree.extend_from_slice(&id("blob", contents));
        if let Some((path, rev)) = submodule {
            tree.extend_from_slice(format!("160000 {path}\0").as_bytes());
            tree.extend_from_slice(&hex::decode(rev).unwrap());
        }
        let who = "A <a@example.invalid> 1700000000 +0000";
        let commit = format!(
            "tree {}\nauthor {who}\ncommitter {who}\n\nx\n",
            hex::encode(id("tree", &tree))
        );
        let mut pack = b"PACK\0\0\0\x02\0\0\0\x03".to_vec();
        for (code, data) in [(1u8, commit.as_bytes()), (2, &tree), (3, contents)] {
            let mut size = data.len();
            let mut byte = (code << 4) | (size & 15) as u8;
            size >>= 4;
            while size > 0 {
                pack.push(byte | 0x80);
                byte = (size & 0x7f) as u8;
                size >>= 7;
            }
            pack.push(byte);
            let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), Compression::default());
            io::Write::write_all(&mut zlib, data).unwrap();
            pack.extend_from_slice(&zlib.finish().unwrap());
        }
        let sum = Sha1::digest(&pack);
        pack.extend_from_slice(&sum);
        Self {
            url,
            rev: hex::encode(id("commit", commit.as_bytes())),
            pack,
        }
    }

    fn respond(&self, request: &Request<'_>) -> Option<Cursor<Vec<u8>>> {
        let line = |out: &mut Vec<u8>, bytes: &[u8]| {
            out.extend_from_slice(format!("{:04x}", bytes.len() + 4).as_bytes());
            out.extend_from_slice(bytes);
        };
        let mut out = Vec::new();
        if request.url == format!("{}/info/refs?service=git-upload-pack", self.url) {
            for text in ["version 2\n", "fetch=shallow\n", "object-format=sha1\n"] {
                line(&mut out, text.as_bytes());
            }
        } else if request.url == format!("{}/git-upload-pack", self.url) {
            let body = String::from_utf8(request.body.unwrap().to_vec()).unwrap();
            assert!(body.contains(&format!("want {}", self.rev)), "{body}");
            line(&mut out, b"packfile\n");
            let mut data = vec![1];
            data.extend_from_slice(&self.pack);
            line(&mut out, &data);
        } else {
            return None;
        }
        out.extend_from_slice(b"0000");
        Some(Cursor::new(out))
    }
}

/// The first version of the tool left out submodules. Its `buildPhase` does not
/// tell it from the next one, so there the output hash selects.
#[test]
fn checks_out_submodules_of_git_dependencies() {
    let inner = OneCommit::new("https://git.example.invalid/inner", "lib.rs", b"inner\n");
    let gitmodules = format!("[submodule \"sub\"]\n\tpath = sub\n\turl = {}\n", inner.url);
    let outer = OneCommit::with_submodule(
        "https://git.example.invalid/outer",
        ".gitmodules",
        gitmodules.as_bytes(),
        Some(("sub", &inner.rev)),
    );
    let plain = OneCommit::new("https://git.example.invalid/plain", "Cargo.toml", b"plain");
    let lock: String = [("a", &outer), ("b", &plain)]
        .map(|(name, repo)| {
            format!(
                "[[package]]\nname = \"{name}\"\nversion = \"1.0.0\"\nsource = \"git+{}#{}\"\n",
                repo.url, repo.rev
            )
        })
        .concat();
    // `sub` is the content of the submodule's file, or `None` for an empty directory.
    let run = |phase: &str, sub: Option<&str>| {
        let tmp = temp_dir();
        let builds = private_dir(&tmp, "builds");
        let store = private_dir(&tmp, "store");
        let expected = tmp.path().join("expected");
        let git = expected.join("git");
        let sub_dir = git.join(&outer.rev).join("sub");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::create_dir(git.join(&plain.rev)).unwrap();
        fs::write(expected.join("Cargo.lock"), &lock).unwrap();
        fs::write(git.join(&outer.rev).join(".gitmodules"), &gitmodules).unwrap();
        fs::write(git.join(&plain.rev).join("Cargo.toml"), "plain").unwrap();
        if let Some(text) = sub {
            fs::write(sub_dir.join("lib.rs"), text).unwrap();
        }
        let nar = nar_from_directory(&expected, |_| true).unwrap();
        let (out, sri, _) = nar_out("cargo-deps-vendor-staging", &nar);
        let src = stage_dir_object(&store, SRC_NAME, &[("Cargo.lock", lock.as_bytes())]);
        let mut fetched = Vec::new();
        let drv = plain_drv(&out, &sri, VENDOR_UTIL, phase, &[]);
        let result = realize_with(drv, src, &builds, |request| {
            let repos = [("outer", &outer), ("inner", &inner), ("plain", &plain)];
            let (name, response) = repos
                .into_iter()
                .find_map(|(name, repo)| Some((name, repo.respond(request)?)))
                .unwrap();
            if request.body.is_some() {
                fetched.push(name);
            }
            Ok(response)
        });
        fetched.sort_unstable();
        (result.map(drop).map_err(|err| err.to_string()), fetched)
    };

    let once = ["inner", "outer", "plain"];
    let again = ["inner", "outer", "outer", "plain"];
    for phase in [ROOT_PHASE, BUILD_PHASE] {
        let (result, fetched) = run(phase, Some("inner\n"));
        result.unwrap();
        assert_eq!(fetched, once);
    }
    // Only a repository with submodules is fetched again.
    let (result, fetched) = run(ROOT_PHASE, None);
    result.unwrap();
    assert_eq!(fetched, again);

    // Later versions always have them, and no other tree is accepted.
    for (phase, sub, expected) in [
        (BUILD_PHASE, None, &once[..]),
        (BUILD_PHASE, Some("changed"), &once[..]),
        (ROOT_PHASE, Some("changed"), &again[..]),
    ] {
        let (result, fetched) = run(phase, sub);
        let err = result.unwrap_err();
        assert!(err.contains("hash mismatch"), "{err}");
        assert_eq!(fetched, expected);
    }
}

#[test]
fn checks_out_git_dependencies() {
    let one = OneCommit::new("https://git.example.invalid/one", "Cargo.toml", b"one");
    let two = OneCommit::new("https://git.example.invalid/two.git", "lib.rs", b"two\n");
    let crate_tarball = make_tar_gz(&[("dep-1.0.0/Cargo.toml", b"x")]);
    let sum = hex::encode(sha256_bytes(&crate_tarball));
    let source = |name: &str, source: &str| {
        format!("[[package]]\nname = \"{name}\"\nversion = \"1.0.0\"\nsource = \"{source}\"\n")
    };
    let git = |repo: &OneCommit, query: &str| format!("git+{}{query}#{}", repo.url, repo.rev);
    // Two packages of one repository are one checkout.
    let lock = [
        "version = 4\n".to_owned(),
        source("a", &git(&one, "?branch=feature%2Fx")),
        source("b", &git(&one, "?branch=feature%2Fx")),
        source("c", &git(&two, "")),
        source(
            "dep",
            "registry+https://github.com/rust-lang/crates.io-index",
        ),
        format!("checksum = \"{sum}\"\n"),
    ]
    .concat();
    let run = |files: &[(&str, &[u8])], lock: &str| {
        let tmp = temp_dir();
        let builds = private_dir(&tmp, "builds");
        let store = private_dir(&tmp, "store");
        let (out, sri, _) = fixed_nar_out("cargo-deps-vendor-staging", files);
        let src = stage_dir_object(&store, SRC_NAME, &[("Cargo.lock", lock.as_bytes())]);
        let mut urls = Vec::new();
        let drv = plain_drv(&out, &sri, VENDOR_UTIL, BUILD_PHASE, &[]);
        let result = realize_with(drv, src, &builds, |request| {
            urls.push(request.url.to_owned());
            if request.url.starts_with("https://static.crates.io/") {
                return Ok(Cursor::new(crate_tarball.clone()));
            }
            let mut repos = [&one, &two].into_iter();
            Ok(repos.find_map(|repo| repo.respond(request)).unwrap())
        });
        (result, urls)
    };

    let one_path = format!("git/{}/Cargo.toml", one.rev);
    let two_path = format!("git/{}/lib.rs", two.rev);
    let mut files: Vec<(&str, &[u8])> = vec![
        ("Cargo.lock", lock.as_bytes()),
        (&one_path, b"one"),
        (&two_path, b"two\n"),
        ("tarballs/dep-1.0.0.tar.gz", &crate_tarball),
    ];
    let (result, urls) = run(&files, &lock);
    result.unwrap();
    assert_eq!(urls.len(), 5, "{urls:?}");

    // The output hash still decides.
    files[1].1 = b"changed";
    let err = run(&files, &lock).0.unwrap_err().to_string();
    assert!(err.contains("hash mismatch"), "{err}");

    for bad in [
        "git+http://git.example.invalid/one#0123456789abcdef0123456789abcdef01234567",
        "git+ssh://git@example.invalid/one#0123456789abcdef0123456789abcdef01234567",
        "git+https://git.example.invalid/one#0123456",
        "git+https://git.example.invalid/one?x=y#0123456789abcdef0123456789abcdef01234567",
        "git+https://git.example.invalid/one",
    ] {
        let lock = source("a", bad);
        let (result, urls) = run(&files, &lock);
        let err = result.unwrap_err();
        assert!(matches!(err, BuildError::Unsupported(_)), "{bad}: {err}");
        assert!(urls.is_empty(), "{urls:?}");
    }
}

#[test]
fn no_error_shows_the_secret_in_the_source_of_a_crate() {
    for url in secrets::urls("git.example.invalid/dep") {
        for source in [
            format!("git+{url}#0123456789abcdef0123456789abcdef01234567"),
            format!("git+{url}#main"),
            format!("registry+{url}"),
            url.clone(),
        ] {
            let tmp = temp_dir();
            let builds = private_dir(&tmp, "builds");
            let store = private_dir(&tmp, "store");
            let lock = format!(
                "version = 4\n\n[[package]]\nname = \"dep\"\nversion = \"1.0.0\"\nsource = \"{source}\"\nchecksum = \"{}\"\n",
                "0".repeat(64)
            );
            let files: [(&str, &[u8]); 1] = [("Cargo.lock", lock.as_bytes())];
            let (out_path, sri, _) = fixed_nar_out("cargo-deps-vendor-staging", &files);
            let src = stage_dir_object(&store, SRC_NAME, &files);
            let inputs = StoreInputs {
                objects: vec![src.clone()],
                bindings: BTreeMap::from([(
                    Input::Source(SRC_NAME.into()),
                    format!("{STORE}{SRC_NAME}"),
                )]),
                sandbox_paths: BTreeMap::new(),
                cores: Some(1),
            };
            let srcs = vec![DEFAULT_BUILDER, SRC_NAME];
            let drv = staging_drv_json(&out_path, &sri, &src.store_path, srcs, json!({}), &[]);
            let doc = json!({ "version": 4, "derivations": { STAGING_DRV: drv } });
            let doc = serde_json::to_vec(&doc).unwrap();
            let mut fetcher = Fetcher::with_requests(|request| secrets::refuse(request.url));
            let error = BuildGraph::from_json(&doc, STAGING_DRV, &builds, &inputs)
                .and_then(|graph| {
                    graph.execute_trusted_with_fetcher(&mut BuildCache::default(), &mut fetcher)
                })
                .err()
                .unwrap();
            secrets::check(&error, &source);
        }
    }
}
