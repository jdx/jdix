//! Fixed-output derivations realized natively through a caller transport.
//! The fixtures are `nix derivation show` output for nixpkgs
//! dd3cfcafd3168dacca0c76edcb40f60247041ade: `hello.src` (fetchurl with a
//! `mirror://` URL) and a `fetchFromGitHub` call (fetchzip). Synthetic tests
//! rewrite their URLs and hashes and serve made-up bytes.
#![cfg(target_os = "linux")]

#[path = "support/secrets.rs"]
mod secrets;

use base64::prelude::*;
use jdix_nix_build::{
    BuildCache, BuildDirs, BuildError, BuildGraph, ClosureOptions, ClosurePlan, Fetcher, Input,
    LocalObject, StoreInputs, StoreOutput,
};
use jdix_nix_eval::verified::{ClosureDerivation, FlakeClosure};
use jdix_store::Client;
use jdix_store::derivation::FixedHash;
use jdix_store::identity::FixedOutput;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Cursor};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

const HELLO: &str = include_str!("fixtures/fixed/hello-src.json");
const GITHUB: &str = include_str!("fixtures/fixed/github-src.json");
const HELLO_DRV: &str = "qslzqxg2ylsz9qpv3r65qzw85v1sz7jr-hello-2.12.3.tar.gz.drv";
const GITHUB_DRV: &str = "868nkd38hmmjqp3a9vc2fllqhmfld6dp-source.drv";
const MIRRORS: &str = "/nix/store/808pz59rm1qby6rnhg8jkgiwqjc1bl7a-mirrors-list";
const HASH: &str = "sha256:0000000000000000000000000000000000000000000000000000";

struct Scratch {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    builds: PathBuf,
}

fn scratch() -> Scratch {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let builds = root.join("builds");
    fs::create_dir(&builds).unwrap();
    Scratch {
        _tmp: tmp,
        root,
        builds,
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Installed and fetched outputs are read-only.
        let mut stack = vec![self.root.clone()];
        while let Some(dir) = stack.pop() {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(entry.path());
                }
            }
        }
    }
}

fn nix32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let mut result = String::from("sha256:");
    for bit in (0..bytes.len() * 8).step_by(5).rev() {
        let byte = bit / 8;
        let pair = u16::from_le_bytes([bytes[byte], bytes.get(byte + 1).copied().unwrap_or(0)]);
        result.push(ALPHABET[((pair >> (bit % 8)) & 31) as usize] as char);
    }
    result
}

fn token(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u64).to_le_bytes());
    out.extend(bytes);
    out.extend(&[0; 8][..(8 - bytes.len() % 8) % 8]);
}

fn nar(tokens: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for t in [b"nix-archive-1".as_slice()].iter().chain(tokens) {
        token(&mut out, t);
    }
    out
}

fn file_nar(contents: &[u8], executable: bool) -> Vec<u8> {
    let mut tokens: Vec<&[u8]> = vec![b"(", b"type", b"regular"];
    if executable {
        tokens.extend([b"executable".as_slice(), b""]);
    }
    tokens.extend([b"contents".as_slice(), contents, b")"]);
    nar(&tokens)
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Pin a fixed-output derivation to `hash`, rewriting its output path the
/// way Nix computes it.
fn pin(doc: &mut Value, drv: &str, hash: FixedHash) -> String {
    let node = &mut doc["derivations"][drv];
    let name = node["name"].as_str().unwrap().to_owned();
    let path = FixedOutput::from_hash(&name, hash).unwrap().path;
    let (sri, method) = (hash.sri(), hash.method());
    node["outputs"]["out"] = json!({ "hash": sri, "method": method });
    node["env"]["out"] = json!(path);
    node["structuredAttrs"]["outputHash"] = json!(sri);
    node["structuredAttrs"]["hash"] = json!(sri);
    path
}

fn hello(urls: &[&str], hash: FixedHash) -> (Value, String) {
    let mut doc: Value = serde_json::from_str(HELLO).unwrap();
    doc["derivations"][HELLO_DRV]["structuredAttrs"]["urls"] = json!(urls);
    let path = pin(&mut doc, HELLO_DRV, hash);
    (doc, path)
}

fn plan(
    doc: &Value,
    root: &str,
    s: &Scratch,
    inputs: &StoreInputs,
) -> Result<BuildGraph, BuildError> {
    BuildGraph::from_json(&serde_json::to_vec(doc).unwrap(), root, &s.builds, inputs)
}

/// A synthetic mirrors list, laid out like a jdix-store file object.
fn mirrors(s: &Scratch, text: &str) -> StoreInputs {
    let dir = s.root.join("objects").join(&MIRRORS[11..]);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("file"), text).unwrap();
    StoreInputs {
        objects: vec![LocalObject {
            store_path: MIRRORS.into(),
            nar_hash: HASH.into(),
            path: dir.join("file"),
            references: Default::default(),
        }],
        bindings: BTreeMap::from([(Input::Source(MIRRORS[11..].into()), MIRRORS.into())]),
        sandbox_paths: Default::default(),
        cores: None,
    }
}

/// A transport that serves fixed responses and records every request.
struct Server {
    responses: BTreeMap<String, Vec<u8>>,
    requests: RefCell<Vec<String>>,
}

impl Server {
    fn new(responses: &[(&str, &[u8])]) -> Self {
        Self {
            responses: responses
                .iter()
                .map(|(url, body)| ((*url).to_owned(), body.to_vec()))
                .collect(),
            requests: RefCell::default(),
        }
    }

    fn get(&self, url: &str) -> io::Result<Cursor<Vec<u8>>> {
        self.requests.borrow_mut().push(url.to_owned());
        match self.responses.get(url) {
            Some(body) => Ok(Cursor::new(body.clone())),
            None => Err(io::ErrorKind::NotFound.into()),
        }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.borrow().clone()
    }
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

#[test]
fn flat_fetchurl_resolves_mirrors_and_tries_each_https_url() {
    let s = scratch();
    let data = b"synthetic tarball\n";
    let (doc, path) = hello(
        &[
            "mirror://demo/hello.tar.gz",
            "https://example.invalid/hello.tar.gz",
        ],
        FixedHash::Flat(sha256(data)),
    );
    let inputs = mirrors(
        &s,
        "declare -a _mirror_demo=(http://plain.invalid/ https://down.invalid/ https://up.invalid/pub/)\n\
         declare -a _mirror_other=(https://other.invalid/)\n",
    );
    let graph = plan(&doc, HELLO_DRV, &s, &inputs).unwrap();
    assert_eq!(graph.order().collect::<Vec<_>>(), [HELLO_DRV]);

    // Without a fetcher nothing is downloaded.
    let error = graph
        .execute_trusted(&mut BuildCache::default())
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Unsupported(s) if s.contains(HELLO_DRV)),
        "{error}"
    );

    let server = Server::new(&[("https://up.invalid/pub/hello.tar.gz", data)]);
    let mut fetcher = Fetcher::new(|url: &str| server.get(url));
    let mut cache = BuildCache::default();
    let output = graph
        .execute_trusted_with_fetcher(&mut cache, &mut fetcher)
        .unwrap()
        .remove("out")
        .unwrap();
    // Plain HTTP is never requested. A failed mirror falls through to the next.
    assert_eq!(
        server.requests(),
        [
            "https://down.invalid/hello.tar.gz",
            "https://up.invalid/pub/hello.tar.gz"
        ]
    );
    let object = &output.object;
    assert_eq!(object.store_path, path);
    assert_eq!(object.path.file_name().unwrap(), &path[11..]);
    assert_eq!(fs::read(&object.path).unwrap(), data);
    assert_eq!(mode(&object.path), 0o444);
    assert_eq!(object.nar_hash, nix32(&sha256(&file_nar(data, false))));
    assert!(object.references.is_empty());
    assert_eq!(output.runtime_closure, std::slice::from_ref(object));

    // A receipt is reused without another request, after a recheck.
    let again = graph
        .execute_trusted_with_fetcher(
            &mut cache,
            &mut Fetcher::new(|_: &str| -> io::Result<&'static [u8]> {
                panic!("downloaded twice")
            }),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(again.object, *object);
    assert_eq!(
        graph
            .execute_trusted(&mut cache)
            .unwrap()
            .remove("out")
            .unwrap()
            .object,
        *object
    );

    // The mirrors list is the only input read, so it must be bound.
    let unbound = StoreInputs {
        bindings: Default::default(),
        ..inputs.clone()
    };
    let error = plan(&doc, HELLO_DRV, &s, &unbound).err().unwrap();
    assert!(
        matches!(&error, BuildError::Invalid(s) if s.contains("mirrors-list")),
        "{error}"
    );
    // A quoted word is not a plain URL list.
    let s2 = scratch();
    let quoted = mirrors(&s2, "declare -a _mirror_demo=('https://x.invalid/ a')\n");
    let error = plan(&doc, HELLO_DRV, &s2, &quoted)
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap_err();
    assert!(matches!(error, BuildError::Invalid(_)), "{error}");
}

#[test]
fn recursive_hashes_cover_single_files_and_unpacked_archives() {
    // fetchurl with executable = true: the NAR of one executable file.
    let s = scratch();
    let data = b"#!/bin/sh\necho hi\n";
    let file_hash = sha256(&file_nar(data, true));
    let (mut doc, path) = hello(&["https://example.invalid/tool"], FixedHash::Nar(file_hash));
    doc["derivations"][HELLO_DRV]["structuredAttrs"]["executable"] = json!(true);
    doc["derivations"][HELLO_DRV]["structuredAttrs"]["outputHashMode"] = json!("recursive");
    let server = Server::new(&[("https://example.invalid/tool", data)]);
    let output = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(output.object.store_path, path);
    assert_eq!(mode(&output.object.path), 0o555);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(&output.object.path).unwrap();
        assert_eq!((meta.mtime(), meta.mtime_nsec()), (1, 0));
    }
    assert_eq!(output.object.nar_hash, nix32(&file_hash));

    // fetchFromGitHub: a tarball whose lone top-level directory is stripped.
    let archive = tarball();
    let tree = jq_tree();
    let tree_hash = sha256(&tree);
    let mut doc: Value = serde_json::from_str(GITHUB).unwrap();
    let path = pin(&mut doc, GITHUB_DRV, FixedHash::Nar(tree_hash));
    assert_eq!(
        path,
        jdix_store::identity::nar("source", tree_hash, &[]).unwrap()
    );
    let url = "https://github.com/jqlang/jq/archive/jq-1.7.1.tar.gz";
    let server = Server::new(&[(url, &archive)]);
    let output = plan(&doc, GITHUB_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(server.requests(), [url]);
    let root = &output.object.path;
    assert_eq!(output.object.store_path, path);
    assert_eq!(output.object.nar_hash, nix32(&tree_hash));
    assert_eq!(fs::read(root.join("README")).unwrap(), b"hi\n");
    assert_eq!(mode(&root.join("README")), 0o444);
    assert_eq!(mode(&root.join("bin/run")), 0o555);
    assert_eq!(
        fs::read_link(root.join("link")).unwrap(),
        Path::new("README")
    );
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::fs::MetadataExt;
        for entry in [
            root.to_path_buf(),
            root.join("README"),
            root.join("bin"),
            root.join("bin/run"),
            root.join("link"),
        ] {
            let meta = fs::symlink_metadata(&entry).unwrap();
            assert_eq!(
                (meta.mtime(), meta.mtime_nsec()),
                (1, 0),
                "expected store epoch mtime for {}",
                entry.display()
            );
        }
    }
}

#[test]
fn unpacked_names_keep_their_raw_bytes() {
    use std::os::unix::ffi::OsStrExt;
    let s = scratch();
    let name: &[u8] = b"caf\xe9";
    let mut builder = tar::Builder::new(Vec::new());
    for (path, kind, body) in [
        (b"top/".to_vec(), tar::EntryType::Directory, &b""[..]),
        (
            [b"top/".as_slice(), name].concat(),
            tar::EntryType::Regular,
            b"x",
        ),
    ] {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_size(body.len() as u64);
        let path = std::ffi::OsStr::from_bytes(&path);
        builder.append_data(&mut header, path, body).unwrap();
    }
    let archive = builder.into_inner().unwrap();
    let tree = nar(&[
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        name,
        b"node",
        b"(",
        b"type",
        b"regular",
        b"contents",
        b"x",
        b")",
        b")",
        b")",
    ]);
    let mut doc: Value = serde_json::from_str(GITHUB).unwrap();
    pin(&mut doc, GITHUB_DRV, FixedHash::Nar(sha256(&tree)));
    let server = Server::new(&[(
        "https://github.com/jqlang/jq/archive/jq-1.7.1.tar.gz",
        &archive,
    )]);
    let output = plan(&doc, GITHUB_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    let file = output.object.path.join(std::ffi::OsStr::from_bytes(name));
    assert_eq!(fs::read(file).unwrap(), b"x");
    assert_eq!(output.object.nar_hash, nix32(&sha256(&tree)));
}

/// The tree in [tarball] and [zipped].
fn jq_tree() -> Vec<u8> {
    nar(&[
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        b"README",
        b"node",
        b"(",
        b"type",
        b"regular",
        b"contents",
        b"hi\n",
        b")",
        b")",
        b"entry",
        b"(",
        b"name",
        b"bin",
        b"node",
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        b"run",
        b"node",
        b"(",
        b"type",
        b"regular",
        b"executable",
        b"",
        b"contents",
        b"#!/bin/sh\n",
        b")",
        b")",
        b")",
        b")",
        b"entry",
        b"(",
        b"name",
        b"link",
        b"node",
        b"(",
        b"type",
        b"symlink",
        b"target",
        b"README",
        b")",
        b")",
        b")",
    ])
}

/// `jq-1.7.1/{README, bin/run, link -> README}` as GitHub would serve it.
fn tarball() -> Vec<u8> {
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::default(),
    ));
    let mut add = |path: &str, kind: tar::EntryType, mode: u32, body: &[u8], link: Option<&str>| {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(kind);
        header.set_mode(mode);
        header.set_size(body.len() as u64);
        if let Some(link) = link {
            header.set_link_name(link).unwrap();
        }
        builder.append_data(&mut header, path, body).unwrap();
    };
    add("jq-1.7.1/", tar::EntryType::Directory, 0o755, b"", None);
    add(
        "jq-1.7.1/README",
        tar::EntryType::Regular,
        0o644,
        b"hi\n",
        None,
    );
    add("jq-1.7.1/bin/", tar::EntryType::Directory, 0o755, b"", None);
    add(
        "jq-1.7.1/bin/run",
        tar::EntryType::Regular,
        0o755,
        b"#!/bin/sh\n",
        None,
    );
    add(
        "jq-1.7.1/link",
        tar::EntryType::Symlink,
        0o777,
        b"",
        Some("README"),
    );
    builder.into_inner().unwrap().finish().unwrap()
}

/// A consumer of the fixed output, so a failure must stop before it.
fn with_consumer(doc: &mut Value, fixed: &str, fixed_path: &str) -> &'static str {
    const CONSUMER: &str = "cccccccccccccccccccccccccccccccc-consumer.drv";
    const OUT: &str = "dddddddddddddddddddddddddddddddd-consumer";
    let system = format!("{}-linux", std::env::consts::ARCH);
    doc["derivations"][CONSUMER] = json!({
        "version": 4,
        "name": "consumer",
        "system": system,
        "builder": "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool/bin/sh",
        "args": ["-c", "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool/bin/cp \"$src\" \"$out\""],
        "env": {
            "builder": "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool/bin/sh",
            "name": "consumer",
            "system": system,
            "outputs": "out",
            "out": format!("/nix/store/{OUT}"),
            "src": fixed_path,
        },
        "inputs": {
            "srcs": [],
            "drvs": {
                fixed: { "outputs": ["out"], "dynamicOutputs": {} },
                "ffffffffffffffffffffffffffffffff-tool.drv": { "outputs": ["out"], "dynamicOutputs": {} }
            }
        },
        "outputs": { "out": { "path": OUT } }
    });
    CONSUMER
}

fn tool(s: &Scratch, shell: &[u8]) -> StoreInputs {
    const TOOL: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool";
    let path = s.root.join("objects").join(&TOOL[11..]);
    fs::create_dir_all(path.join("bin")).unwrap();
    fs::write(path.join("bin/sh"), shell).unwrap();
    fs::set_permissions(path.join("bin/sh"), fs::Permissions::from_mode(0o555)).unwrap();
    std::os::unix::fs::symlink("sh", path.join("bin/cp")).unwrap();
    StoreInputs {
        objects: vec![LocalObject {
            store_path: TOOL.into(),
            nar_hash: HASH.into(),
            path,
            references: Default::default(),
        }],
        bindings: BTreeMap::from([(
            Input::Output {
                drv: "ffffffffffffffffffffffffffffffff-tool.drv".into(),
                output: "out".into(),
            },
            TOOL.into(),
        )]),
        sandbox_paths: Default::default(),
        cores: None,
    }
}

#[test]
fn a_hash_mismatch_fails_closed_before_any_consumer() {
    let s = scratch();
    let (mut doc, path) = hello(
        &["https://example.invalid/hello.tar.gz"],
        FixedHash::Flat(sha256(b"expected")),
    );
    let consumer = with_consumer(&mut doc, HELLO_DRV, &path);
    let graph = plan(&doc, consumer, &s, &tool(&s, b"never run")).unwrap();
    assert_eq!(graph.order().collect::<Vec<_>>(), [HELLO_DRV, consumer]);
    // A failed download makes no further requests after a body is accepted.
    let server = Server::new(&[("https://example.invalid/hello.tar.gz", b"tampered")]);
    let error = graph
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Fixed { drv, reason } if drv == HELLO_DRV && reason.contains("mismatch")),
        "{error}"
    );
    assert_eq!(s.builds.read_dir().unwrap().count(), 0);

    // An unpacked archive with other contents fails the same way.
    let mut doc: Value = serde_json::from_str(GITHUB).unwrap();
    pin(&mut doc, GITHUB_DRV, FixedHash::Nar(sha256(b"other tree")));
    let server = Server::new(&[(
        "https://github.com/jqlang/jq/archive/jq-1.7.1.tar.gz",
        &tarball(),
    )]);
    let error = plan(&doc, GITHUB_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("mismatch")),
        "{error}"
    );
    assert_eq!(s.builds.read_dir().unwrap().count(), 0);

    // When every URL fails, the build fails with the transport error.
    let (doc, _) = hello(
        &["https://example.invalid/a"],
        FixedHash::Flat(sha256(b"x")),
    );
    let server = Server::new(&[]);
    let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap_err();
    assert!(matches!(error, BuildError::Fetch { .. }), "{error}");
    assert_eq!(s.builds.read_dir().unwrap().count(), 0);

    // A URL with credentials is skipped like a plain HTTP mirror, in either
    // position. With nothing else to try, the build fails.
    let secret = "https://user:secret@example.invalid/b";
    let public = "https://example.invalid/b";
    for urls in [[secret, public], [public, secret]] {
        let s = scratch();
        let (doc, _) = hello(&urls, FixedHash::Flat(sha256(b"x")));
        let server = Server::new(&[(public, b"x")]);
        plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
            .unwrap()
            .execute_trusted_with_fetcher(
                &mut BuildCache::default(),
                &mut Fetcher::new(|url: &str| server.get(url)),
            )
            .unwrap()
            .remove("out")
            .unwrap();
        assert_eq!(server.requests(), [public]);
    }
    let (doc, _) = hello(&[secret], FixedHash::Flat(sha256(b"x")));
    let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|_: &str| -> io::Result<&'static [u8]> { panic!("requested") }),
        )
        .unwrap_err();
    // A recipe with no URL the transport may be asked for is unsupported, so
    // a binary cache or a sibling with the same output is used instead.
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains("no HTTPS or mirror:// URL") && m.contains(HELLO_DRV)),
        "{error}"
    );
    assert_eq!(s.builds.read_dir().unwrap().count(), 0);
}

/// The same tree as [tarball], as a ZIP archive.
fn zipped() -> Vec<u8> {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    let mode = |mode| SimpleFileOptions::default().unix_permissions(mode);
    let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
    zip.add_directory("jq-1.7.1/", mode(0o755)).unwrap();
    zip.start_file("jq-1.7.1/README", mode(0o644)).unwrap();
    zip.write_all(b"hi\n").unwrap();
    zip.start_file("jq-1.7.1/bin/run", mode(0o755)).unwrap();
    zip.write_all(b"#!/bin/sh\n").unwrap();
    zip.add_symlink("jq-1.7.1/link", "README", mode(0o777))
        .unwrap();
    zip.finish().unwrap().into_inner()
}

/// A fetchzip whose temporary file is called `name`, served `archive`.
fn fetchzip(
    s: &Scratch,
    name: &str,
    hash: FixedHash,
    archive: &[u8],
) -> Result<StoreOutput, BuildError> {
    let mut doc: Value = serde_json::from_str(GITHUB).unwrap();
    pin(&mut doc, GITHUB_DRV, hash);
    let url = format!("https://github.com/jqlang/jq/archive/{name}");
    let attrs = &mut doc["derivations"][GITHUB_DRV]["structuredAttrs"];
    attrs["urls"] = json!([url]);
    let script = attrs["postFetch"].as_str().unwrap();
    attrs["postFetch"] = json!(script.replace("download.tar.gz", name));
    let server = Server::new(&[(&url, archive)]);
    plan(&doc, GITHUB_DRV, s, &StoreInputs::default())?
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .map(|mut outputs| outputs.remove("out").unwrap())
}

#[test]
fn fetchzip_unpacks_zip_archives() {
    let s = scratch();
    let hash = sha256(&jq_tree());
    let output = fetchzip(&s, "download.zip", FixedHash::Nar(hash), &zipped()).unwrap();
    let root = &output.object.path;
    assert_eq!(output.object.nar_hash, nix32(&hash));
    assert_eq!(fs::read(root.join("README")).unwrap(), b"hi\n");
    assert_eq!(mode(&root.join("README")), 0o444);
    assert_eq!(mode(&root.join("bin/run")), 0o555);
    assert_eq!(
        fs::read_link(root.join("link")).unwrap(),
        Path::new("README")
    );
}

#[test]
fn fetchzip_selects_the_format_by_name() {
    // unpackFile runs `tar` or `unzip` by the file's suffix alone, so the
    // other format fails even though its tree would match the pinned hash.
    let hash = FixedHash::Nar(sha256(&jq_tree()));
    for (name, archive) in [
        ("download.zip", tarball()),
        ("download.tar.gz", zipped()),
        ("download.ZIP", zipped()),
    ] {
        let s = scratch();
        fetchzip(&s, name, hash, &archive).unwrap_err();
        assert_eq!(s.builds.read_dir().unwrap().count(), 0, "{name}");
    }
    // The pinned hash still decides.
    let s = scratch();
    let wrong = FixedHash::Nar(sha256(b"other"));
    let error = fetchzip(&s, "download.zip", wrong, &zipped()).unwrap_err();
    assert!(matches!(error, BuildError::Fixed { .. }), "{error}");
    assert_eq!(s.builds.read_dir().unwrap().count(), 0);
}

#[test]
fn fetchzip_requires_one_top_level_entry() {
    // Two top-level files hash to a valid tree, but fetchzip's script
    // rejects the archive, so the native path does too.
    let s = scratch();
    let mut builder = tar::Builder::new(Vec::new());
    for name in ["a", "b"] {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o644);
        header.set_size(1);
        builder.append_data(&mut header, name, &b"x"[..]).unwrap();
    }
    let archive = builder.into_inner().unwrap();
    let file: &[&[u8]] = &[b"(", b"type", b"regular", b"contents", b"x", b")"];
    let mut tokens: Vec<&[u8]> = vec![b"(", b"type", b"directory"];
    for name in [b"a", b"b"] {
        tokens.extend([b"entry".as_slice(), b"(", b"name", name, b"node"]);
        tokens.extend(file);
        tokens.push(b")");
    }
    tokens.push(b")");
    let mut doc: Value = serde_json::from_str(GITHUB).unwrap();
    pin(&mut doc, GITHUB_DRV, FixedHash::Nar(sha256(&nar(&tokens))));
    let server = Server::new(&[(
        "https://github.com/jqlang/jq/archive/jq-1.7.1.tar.gz",
        &archive,
    )]);
    let error = plan(&doc, GITHUB_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("top-level")),
        "{error}"
    );
    assert_eq!(s.builds.read_dir().unwrap().count(), 0);
}

/// fetchzip's `postFetch` in nixpkgs before December 2022, which ends in `end`.
fn old_fetchzip(name: &str, writable: bool, end: &str) -> String {
    let writable = if writable {
        "chmod -R +w \"$unpackDir\"\n"
    } else {
        ""
    };
    format!(
        r#"unpackDir="$TMPDIR/unpack"
mkdir "$unpackDir"
cd "$unpackDir"

renamed="$TMPDIR/{name}"
mv "$downloadedFile" "$renamed"
unpackFile "$renamed"
{writable}if [ $(ls "$unpackDir" | wc -l) != 1 ]; then
  echo "error: zip file must contain a single file or directory."
  echo "hint: Pass stripRoot=false; to fetchzip to assume flat list of files."
  exit 1
fi
fn=$(cd "$unpackDir" && echo *)
if [ -f "$unpackDir/$fn" ]; then
  mkdir $out
fi
mv "$unpackDir/$fn" "$out"
{end}"#
    )
}

/// The form in nixpkgs from December 2020 to February 2021.
const OLD_FETCHZIP_END: &str = "chmod -R a-w \"$out\"\nchmod u+w \"$out\"\n";

/// Build an unstructured fetchzip with this `postFetch`.
fn run_fetchzip(
    s: &Scratch,
    script: &str,
    hash: FixedHash,
    archive: &[u8],
) -> Result<StoreOutput, BuildError> {
    let url = "https://up.invalid/a";
    let env = [
        ("urls", url),
        ("downloadToTemp", "1"),
        ("outputHashMode", "recursive"),
        ("postFetch", script),
    ];
    let (doc, _) = unstructured(&env, hash);
    let server = Server::new(&[(url, archive)]);
    plan(&doc, HELLO_DRV, s, &StoreInputs::default())?
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .map(|mut outputs| outputs.remove("out").unwrap())
}

/// A plain tar archive of these files, one byte each.
fn tar_of(names: &[&str]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for name in names {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o644);
        header.set_size(1);
        builder.append_data(&mut header, name, &b"x"[..]).unwrap();
    }
    builder.into_inner().unwrap()
}

/// A directory that holds the one file `name`, as [tar_of] writes it.
fn tree_of(name: &str) -> FixedHash {
    let mut tokens: Vec<&[u8]> = vec![b"(", b"type", b"directory", b"entry", b"("];
    tokens.extend([b"name".as_slice(), name.as_bytes(), b"node", b"(", b"type"]);
    tokens.extend([b"regular".as_slice(), b"contents", b"x", b")", b")", b")"]);
    FixedHash::Nar(sha256(&nar(&tokens)))
}

#[test]
fn older_fetchzip_scripts_unpack_their_archives() {
    let comment = "\n
# Remove write permissions for files unpacked with write bits set
# Fixes https://github.com/NixOS/nixpkgs/issues/38649
#
# However, we should (for the moment) retain write permission on the directory
# itself, to avoid tickling https://github.com/NixOS/nix/issues/4295 in
# single-user Nix installations. This is because in sandbox mode we'll try to
# move the path, and if we don't have write permissions on the directory,
# then we can't update the \"..\" entry.
";
    let hash = sha256(&jq_tree());
    for (writable, end) in [
        (false, String::new()),
        (false, "chmod -R a-w \"$out\"\n".into()),
        (false, OLD_FETCHZIP_END.into()),
        (false, format!("{comment}{OLD_FETCHZIP_END}")),
        (false, "\nchmod 755 \"$out\"\n".into()),
        (true, "\nchmod 755 \"$out\"\n".into()),
        (true, "\n\nchmod 755 \"$out\"\n".into()),
    ] {
        for (name, archive) in [("a.tar.gz", tarball()), ("a.zip", zipped())] {
            let script = old_fetchzip(name, writable, &end);
            let s = scratch();
            let output = run_fetchzip(&s, &script, FixedHash::Nar(hash), &archive).unwrap();
            assert_eq!(output.object.nar_hash, nix32(&hash));
            assert_eq!(mode(&output.object.path.join("bin/run")), 0o555);
        }

        // Anything added to a script, or another way to strip the root, is
        // not one of the known texts.
        let script = old_fetchzip("a.tar.gz", writable, &end);
        let root = script.find("if [ $(ls").unwrap();
        let kept = script.find(&end).filter(|_| !end.is_empty());
        let kept = &script[kept.unwrap_or(script.len())..];
        for changed in [
            format!("{script}rm -r $out/bin\n"),
            script.replace(
                "mv \"$unpackDir/$fn\" \"$out\"\n",
                "mv \"$unpackDir/$fn\" \"$out\"\nrm $out/link\n",
            ),
            format!("{}mv \"$unpackDir\" \"$out\"\n{kept}", &script[..root]),
            script.replace("a.tar.gz", "a\"; id; \""),
        ] {
            let s = scratch();
            let error = run_fetchzip(&s, &changed, FixedHash::Nar(hash), &tarball()).unwrap_err();
            assert!(
                matches!(&error, BuildError::Unsupported(m) if m.contains("postFetch is unsupported")),
                "{changed}: {error}"
            );
        }
    }
}

/// The script takes a root called `-n` for an option, which is only known once
/// the archive is there. Then the other URL of the same output is not tried.
#[test]
fn a_refusal_after_a_download_is_final() {
    const SECOND_DRV: &str = "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-hello.drv";
    let script = old_fetchzip("a.tar", false, OLD_FETCHZIP_END);
    let [first, second] = ["https://one.invalid/a", "https://two.invalid/a"].map(|url| {
        let env = [
            ("urls", url),
            ("downloadToTemp", "1"),
            ("outputHashMode", "recursive"),
            ("postFetch", &script),
        ];
        unstructured(&env, tree_of("f")).0["derivations"][HELLO_DRV].clone()
    });
    let doc = json!({ "version": 4, "derivations": { HELLO_DRV: first, SECOND_DRV: second } });
    let server = Server::new(&[
        ("https://one.invalid/a", &tar_of(&["-n/f"])),
        ("https://two.invalid/a", &tar_of(&["root/f"])),
    ]);
    let s = scratch();
    let error = plan(&doc, SECOND_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains("option of echo")),
        "{error}"
    );
    assert_eq!(server.requests(), ["https://one.invalid/a"]);
}

#[test]
fn older_fetchzip_scripts_do_not_see_hidden_entries() {
    let old = old_fetchzip("a.tar", false, OLD_FETCHZIP_END);
    let github: Value = serde_json::from_str(GITHUB).unwrap();
    let current = github["derivations"][GITHUB_DRV]["structuredAttrs"]["postFetch"]
        .as_str()
        .unwrap()
        .replace("download.tar.gz", "a.tar");
    let mixed = tar_of(&[".hidden", "root/f"]);
    // `ls` and `echo *` list only `root`. `ls -A` lists both.
    let s = scratch();
    let output = run_fetchzip(&s, &old, tree_of("f"), &mixed).unwrap();
    assert_eq!(fs::read(output.object.path.join("f")).unwrap(), b"x");
    assert_eq!(fs::read_dir(&output.object.path).unwrap().count(), 1);
    // A lone hidden root is the reverse.
    let hidden = tar_of(&[".root/f"]);
    let s = scratch();
    run_fetchzip(&s, &current, tree_of("f"), &hidden).unwrap();
    for (script, archive) in [
        (&current, &mixed),
        (&old, &hidden),
        (&old, &tar_of(&["a/f", "b/f"])),
    ] {
        let s = scratch();
        let error = run_fetchzip(&s, script, tree_of("f"), archive).unwrap_err();
        assert!(
            matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("exactly one top-level")),
            "{error}"
        );
        assert_eq!(s.builds.read_dir().unwrap().count(), 0);
    }
    // Hidden names below the root stay.
    let s = scratch();
    run_fetchzip(&s, &old, tree_of(".f"), &tar_of(&["root/.f"])).unwrap();
}

#[test]
fn repeated_fields_are_rejected() {
    let s = scratch();
    // A repeated structured attribute in a fixed output.
    let text = HELLO.replacen(
        "\"structuredAttrs\": {",
        "\"structuredAttrs\": {\"urls\": [\"https://elsewhere.invalid/\"],",
        1,
    );
    assert_ne!(text, HELLO);
    let error = BuildGraph::from_json(
        text.as_bytes(),
        HELLO_DRV,
        &s.builds,
        &StoreInputs::default(),
    )
    .err()
    .unwrap();
    assert!(matches!(error, BuildError::Json(_)), "{error}");
    // A repeated builder in an ordinary node.
    let (mut doc, path) = hello(
        &["https://example.invalid/x"],
        FixedHash::Flat(sha256(b"x")),
    );
    let consumer = with_consumer(&mut doc, HELLO_DRV, &path);
    let text = serde_json::to_string(&doc).unwrap();
    let repeated = text.replacen(
        "\"args\":[\"-c\"",
        "\"builder\":\"/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-other/bin/sh\",\"args\":[\"-c\"",
        1,
    );
    assert_ne!(repeated, text);
    let inputs = tool(&s, b"never run");
    assert!(BuildGraph::from_json(text.as_bytes(), consumer, &s.builds, &inputs).is_ok());
    let error = BuildGraph::from_json(repeated.as_bytes(), consumer, &s.builds, &inputs)
        .err()
        .unwrap();
    assert!(matches!(error, BuildError::Json(_)), "{error}");
}

#[test]
fn unsupported_fixed_outputs_name_the_derivation() {
    let s = scratch();
    let never = |_: &str| -> io::Result<&'static [u8]> { panic!("no request expected") };
    let run = |doc: &Value| {
        plan(doc, HELLO_DRV, &s, &StoreInputs::default())?
            .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut Fetcher::new(never))
    };
    let (base, _) = hello(
        &["https://example.invalid/x"],
        FixedHash::Flat(sha256(b"x")),
    );
    let mut cases = Vec::new();
    // A custom postFetch, as fetchpatch uses.
    let mut doc = base.clone();
    doc["derivations"][HELLO_DRV]["structuredAttrs"]["postFetch"] = json!("patch -p1 < $out");
    cases.push(doc);
    // A fetcher with another builder and no urls, as fetchgit uses.
    let mut doc = base.clone();
    let attrs = doc["derivations"][HELLO_DRV]["structuredAttrs"]
        .as_object_mut()
        .unwrap();
    attrs.remove("urls");
    attrs.insert("url".into(), json!("https://example.invalid/repo.git"));
    cases.push(doc);
    // Extra curl options could change the response.
    let mut doc = base.clone();
    doc["derivations"][HELLO_DRV]["structuredAttrs"]["curlOpts"] = json!("-H 'Accept: x'");
    cases.push(doc);
    // A derivation without structured attributes, such as builtin:fetchurl.
    let mut doc = base.clone();
    let node = doc["derivations"][HELLO_DRV].as_object_mut().unwrap();
    node.remove("structuredAttrs");
    node["builder"] = json!("builtin:fetchurl");
    node["args"] = json!([]);
    cases.push(doc);
    for doc in cases {
        let error = run(&doc).unwrap_err();
        assert!(
            matches!(&error, BuildError::Unsupported(s) if s.contains(HELLO_DRV)),
            "{error}"
        );
    }
    assert_eq!(s.builds.read_dir().unwrap().count(), 0);

    // Text and Git hashes are rejected while planning.
    let mut doc = base.clone();
    doc["derivations"][HELLO_DRV]["outputs"]["out"]["method"] = json!("text");
    let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .err()
        .unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(s) if s.contains(HELLO_DRV)),
        "{error}"
    );
    // So is an output path that does not match the hash.
    let mut doc = base;
    doc["derivations"][HELLO_DRV]["env"]["out"] =
        json!("/nix/store/00000000000000000000000000000000-hello-2.12.3.tar.gz");
    assert!(matches!(
        plan(&doc, HELLO_DRV, &s, &StoreInputs::default()),
        Err(BuildError::Invalid(_))
    ));
}

/// `hello.src` as nixpkgs' `fetchurl` wrote it before it used structured
/// attributes: every setting is an environment string.
fn unstructured(env: &[(&str, &str)], hash: FixedHash) -> (Value, String) {
    let (mut doc, path) = hello(&[], hash);
    let node = doc["derivations"][HELLO_DRV].as_object_mut().unwrap();
    node.remove("structuredAttrs");
    let mut vars = json!({
        "builder": node["builder"].clone(),
        "curlOpts": "",
        "curlOptsList": "",
        "downloadToTemp": "",
        "executable": "",
        "name": "hello-2.12.3.tar.gz",
        "out": path,
        "outputHash": "unused",
        "outputHashAlgo": "sha256",
        "outputHashMode": "flat",
        "postFetch": "",
        "showURLs": "",
        "system": "x86_64-linux",
    });
    for (key, value) in env {
        vars[*key] = json!(value);
    }
    node["env"] = vars;
    (doc, path)
}

#[test]
fn unstructured_fetchurl_downloads_its_https_urls() {
    let data = b"unstructured download\n";
    let hash = FixedHash::Flat(sha256(data));
    // mirror:// needs a list this fetcher does not read, so it is skipped.
    let urls = "mirror://demo/a https://down.invalid/a\n  https://up.invalid/a";
    let (doc, path) = unstructured(&[("urls", urls)], hash);
    let s = scratch();
    let server = Server::new(&[("https://up.invalid/a", data)]);
    let output = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(
        server.requests(),
        ["https://down.invalid/a", "https://up.invalid/a"]
    );
    assert_eq!(output.object.store_path, path);
    assert_eq!(fs::read(&output.object.path).unwrap(), data);
    assert_eq!(mode(&output.object.path), 0o444);

    // Other bytes fail closed and leave nothing behind.
    let s = scratch();
    let server = Server::new(&[("https://up.invalid/a", b"tampered")]);
    let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Fixed { drv, reason } if drv == HELLO_DRV && reason.contains("mismatch")),
        "{error}"
    );
    assert_eq!(s.builds.read_dir().unwrap().count(), 0);

    // An executable download keeps its mode under a recursive hash.
    let (doc, path) = unstructured(
        &[
            ("urls", "https://up.invalid/a"),
            ("executable", "1"),
            ("outputHashMode", "recursive"),
        ],
        FixedHash::Nar(sha256(&file_nar(data, true))),
    );
    let s = scratch();
    let server = Server::new(&[("https://up.invalid/a", data)]);
    let output = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(output.object.store_path, path);
    assert_eq!(mode(&output.object.path), 0o555);

    // Anything that could change the response, or a setting this recipe
    // cannot read, is unsupported before any request.
    let never = |_: &str| -> io::Result<&'static [u8]> { panic!("no request expected") };
    for env in [
        vec![("urls", "https://up.invalid/a"), ("curlOptsList", "-H x")],
        vec![("urls", "https://up.invalid/a"), ("curlOpts", "-k")],
        vec![("urls", "https://up.invalid/a"), ("postFetch", "rm $out")],
        vec![("urls", "https://up.invalid/a"), ("showURLs", "1")],
        vec![("urls", "https://up.invalid/a"), ("executable", "true")],
        vec![("urls", "https://up.invalid/a"), ("passAsFile", "urls")],
        vec![("urls", "mirror://demo/a")],
        vec![("url", "https://up.invalid/a")],
    ] {
        let (doc, _) = unstructured(&env, hash);
        let s = scratch();
        let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
            .unwrap()
            .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut Fetcher::new(never))
            .unwrap_err();
        assert!(
            matches!(&error, BuildError::Unsupported(m) if m.contains(HELLO_DRV)),
            "{env:?}: {error}"
        );
    }
    // So is another builder script with the same settings.
    let (mut doc, _) = unstructured(&[("urls", "https://up.invalid/a")], hash);
    let node = &mut doc["derivations"][HELLO_DRV];
    node["args"][2] = json!(STDENV_SETUP);
    node["inputs"]["srcs"] = json!([STDENV_SETUP[11..], &STDENV_WRAPPER[11..]]);
    let s = scratch();
    let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut Fetcher::new(never))
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains("without structured fetchurl")),
        "{error}"
    );
}

#[test]
fn unstructured_fetchurl_2arg_supports_https_mirrors_and_strip_root() {
    let data = b"legacy 2-arg fetchurl\n";
    let hash = FixedHash::Flat(sha256(data));

    // Helper: convert an unstructured hello-src derivation to legacy 2-arg
    // `["-e", "...-builder.sh"]` without `source-stdenv.sh`.
    let make_2arg = |env: &[(&str, &str)], hash: FixedHash, sh: bool| {
        let (mut doc, path) = unstructured(env, hash);
        let node = doc["derivations"][HELLO_DRV].as_object_mut().unwrap();
        let builder_script = node["args"][2].as_str().unwrap().to_owned();
        let builder_src = builder_script
            .strip_prefix("/nix/store/")
            .unwrap()
            .to_owned();
        if sh {
            let bash = node["builder"].as_str().unwrap().to_owned();
            let sh_path = bash.replace("/bin/bash", "/bin/sh");
            node["builder"] = json!(sh_path);
            node["env"]["builder"] = json!(sh_path);
        }
        node["args"] = json!(["-e", builder_script]);
        node["inputs"]["srcs"] = json!([builder_src, &MIRRORS[11..]]);
        (doc, path)
    };

    // 1. Plain HTTPS download with 2-arg /bin/bash and /bin/sh.
    for sh in [false, true] {
        let (doc, path) = make_2arg(&[("urls", "https://up.invalid/a")], hash, sh);
        let s = scratch();
        let server = Server::new(&[("https://up.invalid/a", data)]);
        let output = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
            .unwrap()
            .execute_trusted_with_fetcher(
                &mut BuildCache::default(),
                &mut Fetcher::new(|url: &str| server.get(url)),
            )
            .unwrap()
            .remove("out")
            .unwrap();
        assert_eq!(server.requests(), ["https://up.invalid/a"]);
        assert_eq!(output.object.store_path, path);
        assert_eq!(fs::read(&output.object.path).unwrap(), data);
    }

    // 2. mirror:// expansion via forwarded mirrorsListFile.
    let (doc, path) = make_2arg(
        &[("urls", "mirror://demo/a"), ("mirrorsListFile", MIRRORS)],
        hash,
        false,
    );
    let s = scratch();
    let inputs = mirrors(
        &s,
        "declare -a _mirror_demo=(https://down.invalid/ https://up.invalid/pub/)\n",
    );
    let server = Server::new(&[("https://up.invalid/pub/a", data)]);
    let output = plan(&doc, HELLO_DRV, &s, &inputs)
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(
        server.requests(),
        ["https://down.invalid/a", "https://up.invalid/pub/a"]
    );
    assert_eq!(output.object.store_path, path);
    assert_eq!(fs::read(&output.object.path).unwrap(), data);

    // 3. mirror:// expansion via forwarded legacy mirrorsFile.
    let (doc, path) = make_2arg(
        &[("urls", "mirror://demo/a"), ("mirrorsFile", MIRRORS)],
        hash,
        false,
    );
    let s = scratch();
    let inputs = mirrors(&s, "demo='https://down.invalid/ https://up.invalid/pub/'\n");
    let server = Server::new(&[("https://up.invalid/pub/a", data)]);
    let output = plan(&doc, HELLO_DRV, &s, &inputs)
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(
        server.requests(),
        ["https://down.invalid/a", "https://up.invalid/pub/a"]
    );
    assert_eq!(output.object.store_path, path);
    assert_eq!(fs::read(&output.object.path).unwrap(), data);

    // 4. stripRoot forwarding: "1" unpacks fetchzip, "" rejects fetchzip,
    //    anything else is rejected as non-boolean.
    let mut tar_builder = tar::Builder::new(Vec::new());
    for (entry_path, kind, body) in [
        ("top/", tar::EntryType::Directory, &b""[..]),
        ("top/file", tar::EntryType::Regular, b"hello\n"),
    ] {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_size(body.len() as u64);
        tar_builder
            .append_data(&mut header, entry_path, body)
            .unwrap();
    }
    let archive = tar_builder.into_inner().unwrap();
    let tree = nar(&[
        b"(",
        b"type",
        b"directory",
        b"entry",
        b"(",
        b"name",
        b"file",
        b"node",
        b"(",
        b"type",
        b"regular",
        b"contents",
        b"hello\n",
        b")",
        b")",
        b")",
    ]);
    let tree_hash = FixedHash::Nar(sha256(&tree));
    let github: Value = serde_json::from_str(GITHUB).unwrap();
    let fetchzip_post_fetch = github["derivations"][GITHUB_DRV]["structuredAttrs"]["postFetch"]
        .as_str()
        .unwrap()
        .to_owned();

    let (doc, path) = make_2arg(
        &[
            ("urls", "https://up.invalid/src.tar"),
            ("downloadToTemp", "1"),
            ("outputHashMode", "recursive"),
            ("postFetch", &fetchzip_post_fetch),
            ("stripRoot", "1"),
        ],
        tree_hash,
        false,
    );
    let s = scratch();
    let server = Server::new(&[("https://up.invalid/src.tar", &archive)]);
    let output = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(output.object.store_path, path);
    assert_eq!(
        fs::read(output.object.path.join("file")).unwrap(),
        b"hello\n"
    );

    // fetchFromGitLab passes an archive URL with a query to fetchzip, which
    // names its temporary file after the end of that URL.
    let url = "https://up.invalid/repository/archive.tar.gz?sha=refs%2Ftags%2Fv0.3.2";
    let gitlab_post_fetch =
        fetchzip_post_fetch.replace("download.tar.gz", url.rsplit_once('/').unwrap().1);
    assert_ne!(gitlab_post_fetch, fetchzip_post_fetch);
    let (doc, path) = make_2arg(
        &[
            ("urls", url),
            ("downloadToTemp", "1"),
            ("outputHashMode", "recursive"),
            ("postFetch", &gitlab_post_fetch),
            ("stripRoot", "1"),
        ],
        tree_hash,
        false,
    );
    let s = scratch();
    let server = Server::new(&[(url, &archive)]);
    let output = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(output.object.store_path, path);

    let never = |_: &str| -> io::Result<&'static [u8]> { panic!("no request expected") };
    for (strip_root, expected_msg) in [
        ("", "postFetch is unsupported"),
        ("false", "stripRoot is not a boolean"),
    ] {
        let (doc, _) = make_2arg(
            &[
                ("urls", "https://up.invalid/src.tar"),
                ("downloadToTemp", "1"),
                ("outputHashMode", "recursive"),
                ("postFetch", &fetchzip_post_fetch),
                ("stripRoot", strip_root),
            ],
            tree_hash,
            false,
        );
        let s = scratch();
        let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
            .unwrap()
            .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut Fetcher::new(never))
            .unwrap_err();
        assert!(
            matches!(&error, BuildError::Unsupported(m) if m.contains(expected_msg)),
            "stripRoot={strip_root:?}: {error}"
        );
    }

    // 5. Negative cases: unbacked script, invalid flag, non-shell builder.
    let (mut unbacked, _) = make_2arg(&[("urls", "https://up.invalid/a")], hash, false);
    unbacked["derivations"][HELLO_DRV]["inputs"]["srcs"] = json!([]);

    let (mut bad_flag, _) = make_2arg(&[("urls", "https://up.invalid/a")], hash, false);
    bad_flag["derivations"][HELLO_DRV]["args"][0] = json!("-x");

    let (mut bad_builder, _) = make_2arg(&[("urls", "https://up.invalid/a")], hash, false);
    bad_builder["derivations"][HELLO_DRV]["builder"] =
        json!("/nix/store/00000000000000000000000000000000-python/bin/python");

    for (label, doc) in [
        ("unbacked script", unbacked),
        ("bad flag", bad_flag),
        ("non-shell builder", bad_builder),
    ] {
        let s = scratch();
        let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
            .unwrap()
            .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut Fetcher::new(never))
            .unwrap_err();
        assert!(
            matches!(&error, BuildError::Unsupported(m) if m.contains("without structured fetchurl")),
            "{label}: {error}"
        );
    }
}

const STDENV_WRAPPER: &str = "/nix/store/l622p70vy8k5sh7y5wizi5f2mic6ynpg-source-stdenv.sh";
const STDENV_SETUP: &str = "/nix/store/00000000000000000000000000000000-setup.sh";
const ZIG_SCRIPT: &str = "/nix/store/b1j0yslwwprn0lcgln9ccf4xmbw97g4g-fetch_builder.sh";
const ZIG_MIRRORS: &str = "/nix/store/b57h7007bss6bil4v3nskpv8i0iqrz4s-community-mirrors.txt";
const ZIG_FILE: &str = "zig-x86_64-linux-0.1.0.tar.xz";

/// A Zig download as silversquirl/zig-flake's `fetch.nix` writes it, with
/// a synthetic file name and hash.
fn zig(hash: FixedHash) -> (Value, String) {
    let (mut doc, _) = unstructured(&[], hash);
    let node = doc["derivations"][HELLO_DRV].as_object_mut().unwrap();
    node["name"] = json!(ZIG_FILE);
    node["args"] = json!(["-e", STDENV_WRAPPER, ZIG_SCRIPT]);
    node["inputs"]["srcs"] = json!([&ZIG_SCRIPT[11..], &ZIG_MIRRORS[11..], &STDENV_WRAPPER[11..]]);
    node["env"] = json!({
        "builder": node["builder"].clone(),
        "filename": ZIG_FILE,
        "minisignPublicKey": "RWSGOq2NVecA2UPNdBUZykf1CCb147pkmdtYxgb3Ti+JO/wCYvhbAb/U",
        "mirrorFile": ZIG_MIRRORS,
        "mirrorUrl": "https://ziglang.org/download/community-mirrors.txt",
        "name": ZIG_FILE,
        "outputHashMode": "flat",
        "urlQuery": "?source=https://github.com/silversquirl/zig-flake",
    });
    let path = pin(&mut doc, HELLO_DRV, hash);
    doc["derivations"][HELLO_DRV]
        .as_object_mut()
        .unwrap()
        .remove("structuredAttrs");
    (doc, path)
}

/// A bound line-per-mirror list, laid out like a jdix-store file object.
fn zig_mirrors(s: &Scratch, text: &str) -> StoreInputs {
    let dir = s.root.join("objects").join(&ZIG_MIRRORS[11..]);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("file"), text).unwrap();
    StoreInputs {
        objects: vec![LocalObject {
            store_path: ZIG_MIRRORS.into(),
            nar_hash: HASH.into(),
            path: dir.join("file"),
            references: Default::default(),
        }],
        bindings: BTreeMap::from([(Input::Source(ZIG_MIRRORS[11..].into()), ZIG_MIRRORS.into())]),
        sandbox_paths: Default::default(),
        cores: None,
    }
}

#[test]
fn zig_flake_downloads_try_each_bound_mirror() {
    let data = b"synthetic zig tarball";
    let hash = FixedHash::Flat(sha256(data));
    let (doc, path) = zig(hash);
    let query = "?source=https://github.com/silversquirl/zig-flake";
    let good = format!("https://b.invalid/{ZIG_FILE}{query}");
    // As `while read -r` does, blanks are trimmed and a final line without
    // a newline is never read.
    let list = "https://a.invalid/zig\n\n  https://b.invalid\t\nhttps://c.invalid";
    let s = scratch();
    let inputs = zig_mirrors(&s, list);
    let server = Server::new(&[
        (&good, data),
        (&format!("https://c.invalid/{ZIG_FILE}{query}"), data),
    ]);
    let output = plan(&doc, HELLO_DRV, &s, &inputs)
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(
        server.requests(),
        [
            format!("https://a.invalid/zig/{ZIG_FILE}{query}"),
            good.clone()
        ]
    );
    assert_eq!(output.object.store_path, path);
    assert_eq!(fs::read(&output.object.path).unwrap(), data);

    // A mirror that serves other bytes fails closed, without trying more.
    let s = scratch();
    let inputs = zig_mirrors(&s, "https://b.invalid\nhttps://c.invalid\n");
    let server = Server::new(&[
        (&good, b"tampered"),
        (&format!("https://c.invalid/{ZIG_FILE}{query}"), data),
    ]);
    let error = plan(&doc, HELLO_DRV, &s, &inputs)
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("mismatch")),
        "{error}"
    );
    assert_eq!(server.requests(), [good]);
    assert_eq!(s.builds.read_dir().unwrap().count(), 0);

    // The list must be bound, and a quoted line is not a plain URL.
    let s = scratch();
    assert!(matches!(
        plan(&doc, HELLO_DRV, &s, &StoreInputs::default()),
        Err(BuildError::Invalid(m)) if m.contains("community-mirrors")
    ));
    let error = plan(
        &doc,
        HELLO_DRV,
        &s,
        &zig_mirrors(&s, "'https://b.invalid'\n"),
    )
    .unwrap()
    .execute_trusted_with_fetcher(
        &mut BuildCache::default(),
        &mut Fetcher::new(|url: &str| server.get(url)),
    )
    .unwrap_err();
    assert!(matches!(error, BuildError::Invalid(_)), "{error}");

    // Only the reviewed script, and only a plain flat download, is used.
    let never = |_: &str| -> io::Result<&'static [u8]> { panic!("no request expected") };
    let mut cases = Vec::new();
    let mut doc = zig(hash).0;
    doc["derivations"][HELLO_DRV]["args"][2] =
        json!("/nix/store/00000000000000000000000000000000-fetch_builder.sh");
    doc["derivations"][HELLO_DRV]["inputs"]["srcs"][0] =
        json!("00000000000000000000000000000000-fetch_builder.sh");
    cases.push(doc);
    let mut doc = zig(hash).0;
    doc["derivations"][HELLO_DRV]["env"]["filename"] = json!("other.tar.xz");
    cases.push(doc);
    let mut doc = zig(hash).0;
    doc["derivations"][HELLO_DRV]["env"]["urlQuery"] = json!("?a=b c");
    cases.push(doc);
    cases.push(zig(FixedHash::Nar(sha256(data))).0);
    for doc in cases {
        let s = scratch();
        let error = plan(&doc, HELLO_DRV, &s, &zig_mirrors(&s, "https://b.invalid\n"))
            .unwrap()
            .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut Fetcher::new(never))
            .unwrap_err();
        assert!(
            matches!(&error, BuildError::Unsupported(m) if m.contains(HELLO_DRV)),
            "{error}"
        );
    }
}

#[test]
fn zig_mirrors_supports_2arg_builder() {
    let data = b"synthetic 2-arg zig tarball";
    let hash = FixedHash::Flat(sha256(data));
    let (mut doc, path) = zig(hash);
    let node = doc["derivations"][HELLO_DRV].as_object_mut().unwrap();
    let sh = node["builder"]
        .as_str()
        .unwrap()
        .replace("/bin/bash", "/bin/sh");
    node["builder"] = json!(sh);
    node["env"]["builder"] = json!(sh);
    node["args"] = json!(["-e", ZIG_SCRIPT]);
    node["inputs"]["srcs"] = json!([&ZIG_SCRIPT[11..], &ZIG_MIRRORS[11..]]);

    let query = "?source=https://github.com/silversquirl/zig-flake";
    let good = format!("https://b.invalid/{ZIG_FILE}{query}");
    let s = scratch();
    let inputs = zig_mirrors(&s, "https://b.invalid\n");
    let server = Server::new(&[(&good, data)]);
    let output = plan(&doc, HELLO_DRV, &s, &inputs)
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(server.requests(), [good]);
    assert_eq!(output.object.store_path, path);
    assert_eq!(fs::read(&output.object.path).unwrap(), data);
}

const ZIG2NIX_ZIG_SCRIPT: &str = "/nix/store/09pncg31a52zh34vb6kl13yjpbf5n1f9-fetch_builder.sh";
const ZIG2NIX_ZLS_SCRIPT: &str = "/nix/store/0x5m23rzagc9px28ks917lyzpxilam4y-fetch_builder.sh";
const ZIG2NIX_MIRRORS_DRV: &str = "gggggggggggggggggggggggggggggggg-community-mirrors.txt.drv";
const ZLS_FILE: &str = "zls-x86_64-linux-0.15.0.tar.xz";

/// Revision 0af0f496 of the script, before it read `NIX_CURL_FLAGS`.
const ZIG2NIX_OLD_ZIG_SCRIPT: &str = "/nix/store/2a03kh6gz1fxa1hhnk9ipn0pag6iv94c-fetch_builder.sh";

#[test]
fn older_zig2nix_script_downloads_verify_hashes() {
    let data = b"synthetic older zig2nix tarball";
    let hash = FixedHash::Flat(sha256(data));
    let (mut doc, path) = zig(hash);
    let node = &mut doc["derivations"][HELLO_DRV];
    node["args"][2] = json!(ZIG2NIX_OLD_ZIG_SCRIPT);
    node["inputs"]["srcs"][0] = json!(&ZIG2NIX_OLD_ZIG_SCRIPT[11..]);
    node["env"]["urlQuery"] = json!("?source=zig2nix");
    node["env"].as_object_mut().unwrap().remove("mirrorUrl");

    let first = format!("https://a.invalid/zig/{ZIG_FILE}?source=zig2nix");
    let good = format!("https://b.invalid/{ZIG_FILE}?source=zig2nix");
    let run = |s: &Scratch, server: &Server| {
        let inputs = zig_mirrors(s, "https://a.invalid/zig\nhttps://b.invalid\n");
        plan(&doc, HELLO_DRV, s, &inputs)
            .unwrap()
            .execute_trusted_with_fetcher(
                &mut BuildCache::default(),
                &mut Fetcher::new(|url: &str| server.get(url)),
            )
    };
    let s = scratch();
    let server = Server::new(&[(&good, data)]);
    let output = run(&s, &server).unwrap().remove("out").unwrap();
    assert_eq!(server.requests(), [first.clone(), good.clone()]);
    assert_eq!(output.object.store_path, path);
    assert_eq!(fs::read(&output.object.path).unwrap(), data);

    // Other bytes fail closed.
    let s = scratch();
    let server = Server::new(&[(&good, b"tampered")]);
    let error = run(&s, &server).unwrap_err();
    assert!(
        matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("mismatch")),
        "{error}"
    );
    assert_eq!(server.requests(), [first, good]);
}

#[test]
fn zig2nix_zig_and_zls_downloads_verify_hashes() {
    // Cloudef/zig2nix src/zig/fetch_builder.sh with mirrorFile from an Input::Output.
    let data = b"synthetic zig2nix tarball";
    let hash = FixedHash::Flat(sha256(data));
    let (mut doc, _) = zig(hash);
    let node = doc["derivations"][HELLO_DRV].as_object_mut().unwrap();
    node["args"][2] = json!(ZIG2NIX_ZIG_SCRIPT);
    node["inputs"]["srcs"] = json!([&ZIG2NIX_ZIG_SCRIPT[11..], &STDENV_WRAPPER[11..]]);
    node["inputs"]["drvs"] = json!({
        ZIG2NIX_MIRRORS_DRV: { "outputs": ["out"], "dynamicOutputs": {} }
    });
    node["env"]["urlQuery"] = json!("?source=zig2nix");
    let path = pin(&mut doc, HELLO_DRV, hash);
    doc["derivations"][HELLO_DRV]
        .as_object_mut()
        .unwrap()
        .remove("structuredAttrs");

    let s = scratch();
    let dir = s.root.join("objects").join(&ZIG_MIRRORS[11..]);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("file"),
        "https://a.invalid/zig\nhttps://b.invalid\n",
    )
    .unwrap();
    let inputs = StoreInputs {
        objects: vec![LocalObject {
            store_path: ZIG_MIRRORS.into(),
            nar_hash: HASH.into(),
            path: dir.join("file"),
            references: Default::default(),
        }],
        bindings: BTreeMap::from([(
            Input::Output {
                drv: ZIG2NIX_MIRRORS_DRV.into(),
                output: "out".into(),
            },
            ZIG_MIRRORS.into(),
        )]),
        sandbox_paths: Default::default(),
        cores: None,
    };
    let good = format!("https://b.invalid/{ZIG_FILE}?source=zig2nix");
    let server = Server::new(&[(&good, data)]);
    let output = plan(&doc, HELLO_DRV, &s, &inputs)
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(
        server.requests(),
        [
            format!("https://a.invalid/zig/{ZIG_FILE}?source=zig2nix"),
            good
        ]
    );
    assert_eq!(output.object.store_path, path);
    assert_eq!(fs::read(&output.object.path).unwrap(), data);

    // Cloudef/zig2nix src/zls/fetch_builder.sh downloads directly from builds.zigtools.org.
    let zls_data = b"synthetic zls tarball";
    let zls_hash = FixedHash::Flat(sha256(zls_data));
    let (mut zls_doc, _) = unstructured(&[], zls_hash);
    let node = zls_doc["derivations"][HELLO_DRV].as_object_mut().unwrap();
    node["name"] = json!(ZLS_FILE);
    node["args"] = json!(["-e", STDENV_WRAPPER, ZIG2NIX_ZLS_SCRIPT]);
    node["inputs"]["srcs"] = json!([&ZIG2NIX_ZLS_SCRIPT[11..], &STDENV_WRAPPER[11..]]);
    node["env"] = json!({
        "builder": node["builder"].clone(),
        "filename": ZLS_FILE,
        "minisignPublicKey": "RWR+9B91GBZ0zOjh6Lr17+zKf5BoSuFvrx2xSeDE57uIYvnKBGmMjOex",
        "name": ZLS_FILE,
        "outputHashMode": "flat",
        "urlQuery": "?source=zig2nix",
    });
    let zls_path = pin(&mut zls_doc, HELLO_DRV, zls_hash);
    zls_doc["derivations"][HELLO_DRV]
        .as_object_mut()
        .unwrap()
        .remove("structuredAttrs");

    let zls_url = format!("https://builds.zigtools.org/{ZLS_FILE}?source=zig2nix");
    let s = scratch();
    let server = Server::new(&[(&zls_url, zls_data)]);
    let output = plan(&zls_doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(server.requests(), [zls_url.as_str()]);
    assert_eq!(output.object.store_path, zls_path);
    assert_eq!(fs::read(&output.object.path).unwrap(), zls_data);

    // Tampered ZLS bytes fail closed on hash mismatch.
    let s = scratch();
    let server = Server::new(&[(&zls_url, b"tampered")]);
    let error = plan(&zls_doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("mismatch")),
        "{error}"
    );
}

const PYPI_SCRIPTS: &[&str] = &[
    "/nix/store/6m7bwwm1djc1358ca0s049jcw4ak9g1r-fetch-from-pypi.sh",
    "/nix/store/cpvmgsf60c4x7wy7zqyh590pihg47ndd-fetch-from-pypi.sh",
];
const PYPI_FILE: &str = "pynixutil-0.5.0.tar.gz";
const PYPI_URL: &str =
    "https://files.pythonhosted.org/packages/source/p/pynixutil/pynixutil-0.5.0.tar.gz";

/// A PyPI download as poetry2nix's `fetchFromPypi` writes it,
/// with a synthetic hash.
fn pypi(script: &str, hash: FixedHash) -> (Value, String) {
    let (mut doc, _) = unstructured(&[], hash);
    let node = doc["derivations"][HELLO_DRV].as_object_mut().unwrap();
    node["name"] = json!(PYPI_FILE);
    node["args"] = json!(["-e", script]);
    node["inputs"]["srcs"] = json!([&script[11..]]);
    node["env"] = json!({
        "builder": node["builder"].clone(),
        "curlOpts": "",
        "file": PYPI_FILE,
        "impureEnvVars": "http_proxy https_proxy NIX_SSL_CERT_FILE NIX_CURL_FLAGS",
        "isWheel": "",
        "name": PYPI_FILE,
        "outputHashMode": "flat",
        "pname": "pynixutil",
        "predictedURL": PYPI_URL,
        "preferLocalBuild": "1",
        "version": "0.5.0",
    });
    let path = pin(&mut doc, HELLO_DRV, hash);
    doc["derivations"][HELLO_DRV]
        .as_object_mut()
        .unwrap()
        .remove("structuredAttrs");
    (doc, path)
}

#[test]
fn poetry2nix_pypi_downloads_use_only_the_predicted_url() {
    let data = b"synthetic sdist";
    let hash = FixedHash::Flat(sha256(data));
    let expected_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
    for &script in PYPI_SCRIPTS {
        let (doc, path) = pypi(script, hash);
        let s = scratch();
        let server = Server::new(&[(PYPI_URL, data)]);
        let output = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
            .unwrap()
            .execute_trusted_with_fetcher(
                &mut BuildCache::default(),
                &mut Fetcher::new(|url: &str| server.get(url)),
            )
            .unwrap()
            .remove("out")
            .unwrap();
        assert_eq!(server.requests(), [PYPI_URL], "{script}");
        assert_eq!(output.object.store_path, path, "{script}");
        assert_eq!(fs::read(&output.object.path).unwrap(), data, "{script}");
        let meta = fs::symlink_metadata(&output.object.path).unwrap();
        assert_eq!(meta.modified().unwrap(), expected_mtime, "{script}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(meta.permissions().mode() & 0o777, 0o444, "{script}");
        }

        // Other bytes fail closed. PyPI's JSON API is never asked instead.
        let s = scratch();
        let server = Server::new(&[(PYPI_URL, b"tampered")]);
        let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
            .unwrap()
            .execute_trusted_with_fetcher(
                &mut BuildCache::default(),
                &mut Fetcher::new(|url: &str| server.get(url)),
            )
            .unwrap_err();
        assert!(
            matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("mismatch")),
            "{script}: {error}"
        );
        assert_eq!(server.requests(), [PYPI_URL], "{script}");
        assert_eq!(s.builds.read_dir().unwrap().count(), 0, "{script}");
    }

    // Reject unbound scripts/wrappers, curl options, hooks, patches, non-HTTPS
    // predictedURL, path-traversal metadata, and non-flat outputs before any
    // network request.
    let never = |_: &str| -> io::Result<&'static [u8]> { panic!("no request expected") };
    let edits: [fn(&mut Value); 15] = [
        // Script not bound in inputs.srcs
        |node| {
            node["args"][1] =
                json!("/nix/store/00000000000000000000000000000000-fetch-from-pypi.sh");
        },
        // Non-fetch-from-pypi script
        |node| {
            node["args"][1] = json!("/nix/store/00000000000000000000000000000000-other.sh");
            node["inputs"]["srcs"][0] = json!("00000000000000000000000000000000-other.sh");
        },
        // source-stdenv.sh wrapper not bound in inputs.srcs
        |node| node["args"] = json!(["-e", STDENV_WRAPPER, PYPI_SCRIPTS[0]]),
        |node| {
            node["env"]["BASH_ENV"] = json!("/nix/store/00000000000000000000000000000000-hook.sh")
        },
        |node| node["env"]["curlOpts"] = json!("--insecure"),
        |node| node["env"]["curlOptsList"] = json!("--insecure"),
        |node| {
            node["env"]["patches"] = json!("/nix/store/00000000000000000000000000000000-a.patch")
        },
        |node| node["env"]["postFetch"] = json!("echo tampered >> $out"),
        |node| node["env"]["doCheck"] = json!("1"),
        |node| node["env"]["predictedURL"] = json!(PYPI_URL.replace("https", "http")),
        |node| node["env"]["predictedURL"] = json!(format!("{PYPI_URL} https://a.invalid/x")),
        |node| node["env"]["passAsFile"] = json!("predictedURL"),
        |node| node["env"]["outputHashMode"] = json!("recursive"),
        |node| node["env"]["pname"] = json!("../evil"),
        |node| node["env"]["file"] = json!("dir/evil.whl"),
    ];
    let mut cases: Vec<Value> = edits
        .iter()
        .map(|edit| {
            let mut doc = pypi(PYPI_SCRIPTS[0], hash).0;
            edit(&mut doc["derivations"][HELLO_DRV]);
            doc
        })
        .collect();
    cases.push(pypi(PYPI_SCRIPTS[0], FixedHash::Nar(sha256(data))).0);
    for doc in cases {
        let s = scratch();
        let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
            .and_then(|plan| {
                plan.execute_trusted_with_fetcher(
                    &mut BuildCache::default(),
                    &mut Fetcher::new(never),
                )
            })
            .unwrap_err();
        assert!(
            matches!(&error, BuildError::Unsupported(m) if m.contains(HELLO_DRV)),
            "{error}"
        );
    }
}

#[test]
fn fetch_from_pypi_stdenv_wrapper_and_json_api_fallback() {
    let data = b"synthetic wheel bytes";
    let hash = FixedHash::Flat(sha256(data));
    let expected_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);

    let wheel_file =
        "levenshtein-0.27.3-cp313-cp313-manylinux_2_24_x86_64.manylinux_2_28_x86_64.whl";
    let predicted =
        format!("https://files.pythonhosted.org/packages/wheel/l/levenshtein/{wheel_file}");
    let api_url = "https://pypi.org/pypi/levenshtein/0.27.3/json";
    let actual_url =
        format!("https://files.pythonhosted.org/packages/ab/cd/ef0123456789/{wheel_file}");
    let api_json = serde_json::to_vec(&json!({
        "urls": [
            {
                "filename": "levenshtein-0.27.3.tar.gz",
                "url": "https://files.pythonhosted.org/packages/source/l/levenshtein/levenshtein-0.27.3.tar.gz"
            },
            {
                "filename": wheel_file,
                "url": actual_url
            }
        ]
    }))
    .unwrap();

    let script = "/nix/store/11111111111111111111111111111111-fetch-from-pypi.sh";
    let make_wheel_doc = |predicted_url: &str| {
        let (mut doc, _) = unstructured(&[], hash);
        let node = doc["derivations"][HELLO_DRV].as_object_mut().unwrap();
        node["name"] = json!(wheel_file);
        node["args"] = json!(["-e", STDENV_WRAPPER, script]);
        node["inputs"]["srcs"] = json!([&STDENV_WRAPPER[11..], &script[11..]]);
        node["env"] = json!({
            "builder": node["builder"].clone(),
            "buildInputs": "",
            "cmakeFlags": "",
            "configureFlags": "",
            "curlOpts": "",
            "doCheck": "",
            "doInstallCheck": "",
            "file": wheel_file,
            "impureEnvVars": "http_proxy https_proxy NIX_SSL_CERT_FILE NIX_CURL_FLAGS",
            "isWheel": "1",
            "mesonFlags": "",
            "name": wheel_file,
            "outputHashMode": "flat",
            "patches": "",
            "pname": "levenshtein",
            "predictedURL": predicted_url,
            "preferLocalBuild": "1",
            "strictDeps": "1",
            "version": "0.27.3",
        });
        let path = pin(&mut doc, HELLO_DRV, hash);
        doc["derivations"][HELLO_DRV]
            .as_object_mut()
            .unwrap()
            .remove("structuredAttrs");
        (doc, path)
    };

    // 1. predictedURL misses (404 / NotFound) -> falls back to PyPI JSON API -> fetches wheel.
    let (doc, path) = make_wheel_doc(&predicted);
    let s = scratch();
    let server = Server::new(&[(api_url, api_json.as_slice()), (&actual_url, data)]);
    let output = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(
        server.requests(),
        [predicted.as_str(), api_url, actual_url.as_str()]
    );
    assert_eq!(output.object.store_path, path);
    assert_eq!(fs::read(&output.object.path).unwrap(), data);
    let meta = fs::symlink_metadata(&output.object.path).unwrap();
    assert_eq!(meta.modified().unwrap(), expected_mtime);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(meta.permissions().mode() & 0o777, 0o444);
    }

    // 2. Empty predictedURL goes directly to PyPI JSON API.
    let (doc_empty, path_empty) = make_wheel_doc("");
    let s = scratch();
    let server = Server::new(&[(api_url, api_json.as_slice()), (&actual_url, data)]);
    let output = plan(&doc_empty, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(server.requests(), [api_url, actual_url.as_str()]);
    assert_eq!(output.object.store_path, path_empty);
    assert_eq!(fs::read(&output.object.path).unwrap(), data);

    // 3. Missing file in PyPI JSON fails closed.
    let missing_json = serde_json::to_vec(&json!({
        "urls": [
            {
                "filename": "other-0.27.3.whl",
                "url": actual_url
            }
        ]
    }))
    .unwrap();
    let s = scratch();
    let server = Server::new(&[(api_url, missing_json.as_slice())]);
    let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("not found")),
        "{error}"
    );
    assert_eq!(server.requests(), [predicted.as_str(), api_url]);

    // 4. Non-HTTPS URL in PyPI JSON fails closed without requesting it.
    let http_json = serde_json::to_vec(&json!({
        "urls": [
            {
                "filename": wheel_file,
                "url": actual_url.replace("https://", "http://")
            }
        ]
    }))
    .unwrap();
    let s = scratch();
    let server = Server::new(&[(api_url, http_json.as_slice())]);
    let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("non-HTTPS")),
        "{error}"
    );
    assert_eq!(server.requests(), [predicted.as_str(), api_url]);

    // 5. Hash mismatch on fallback wheel fails closed and leaves no build directory.
    let s = scratch();
    let server = Server::new(&[(api_url, api_json.as_slice()), (&actual_url, b"tampered")]);
    let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("mismatch")),
        "{error}"
    );
    assert_eq!(
        server.requests(),
        [predicted.as_str(), api_url, actual_url.as_str()]
    );
    assert_eq!(s.builds.read_dir().unwrap().count(), 0);
}

/// A binary cache signed with a test key, serving uncompressed NARs.
struct Cache {
    client: Client,
    narinfo: String,
    nar: Vec<u8>,
    requests: RefCell<Vec<String>>,
}

impl Cache {
    fn new(store_path: &str, nar: Vec<u8>) -> Self {
        Self::with_references(store_path, nar, &[])
    }

    fn with_references(store_path: &str, nar: Vec<u8>, references: &[&str]) -> Self {
        use ed25519_dalek::{Signer, SigningKey};
        let signer = SigningKey::from_bytes(&[9; 32]);
        let public = BASE64_STANDARD.encode(signer.verifying_key().as_bytes());
        let hash = nix32(&sha256(&nar));
        let size = nar.len();
        let mut sorted = references.to_vec();
        sorted.sort_unstable();
        let fingerprint = format!("1;{store_path};{hash};{size};{}", sorted.join(","));
        let sig = signer.sign(fingerprint.as_bytes());
        let names: Vec<_> = references.iter().map(|r| &r[11..]).collect();
        let narinfo = format!(
            "StorePath: {store_path}\nURL: nar/{}.nar\nCompression: none\n\
             FileHash: {hash}\nFileSize: {size}\nNarHash: {hash}\nNarSize: {size}\n\
             References: {}\nSig: test-1:{}\n",
            &hash[7..],
            names.join(" "),
            BASE64_STANDARD.encode(sig.to_bytes())
        );
        Self {
            client: Client::new(&format!("test-1:{public}")).unwrap(),
            narinfo,
            nar,
            requests: RefCell::default(),
        }
    }

    fn get(&self, key: &str) -> io::Result<Cursor<Vec<u8>>> {
        self.requests.borrow_mut().push(key.to_owned());
        Ok(Cursor::new(if key.ends_with(".narinfo") {
            self.narinfo.clone().into_bytes()
        } else {
            self.nar.clone()
        }))
    }
}

#[test]
fn the_binary_cache_is_consulted_before_any_download() {
    let data = b"cached tarball\n";
    let (doc, path) = hello(
        &["https://example.invalid/hello.tar.gz"],
        FixedHash::Flat(sha256(data)),
    );
    let upstream = Server::new(&[("https://example.invalid/hello.tar.gz", data)]);
    let cache = Cache::new(&path, file_nar(data, false));

    // A hit installs the signed object and never contacts upstream.
    let s = scratch();
    let output = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| upstream.get(url))
                .with_binary_cache(&cache.client, |key: &str| cache.get(key)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert!(upstream.requests().is_empty());
    assert_eq!(
        cache.requests.borrow()[0],
        format!("{}.narinfo", &path[11..43])
    );
    assert_eq!(output.object.store_path, path);
    assert_eq!(fs::read(&output.object.path).unwrap(), data);
    assert_eq!(
        output.object.nar_hash,
        nix32(&sha256(&file_nar(data, false)))
    );

    // A missing narinfo falls back to the download.
    let s = scratch();
    let output = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| upstream.get(url))
                .with_binary_cache(&cache.client, |_: &str| -> io::Result<&'static [u8]> {
                    Err(io::ErrorKind::NotFound.into())
                }),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(
        upstream.requests(),
        ["https://example.invalid/hello.tar.gz"]
    );
    assert_eq!(fs::read(&output.object.path).unwrap(), data);

    // Any other cache failure stops the build.
    let s = scratch();
    let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| upstream.get(url)).with_binary_cache(
                &cache.client,
                |_: &str| -> io::Result<&'static [u8]> {
                    Err(io::ErrorKind::PermissionDenied.into())
                },
            ),
        )
        .unwrap_err();
    assert!(matches!(error, BuildError::Cache(_)), "{error}");
    assert_eq!(s.builds.read_dir().unwrap().count(), 0);

    // A signed root with references stops before any other narinfo or
    // archive, including a root that lists itself.
    let dependency = "/nix/store/dddddddddddddddddddddddddddddddd-dependency";
    for reference in [dependency, path.as_str()] {
        let s = scratch();
        let referencing = Cache::with_references(&path, file_nar(data, false), &[reference]);
        let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
            .unwrap()
            .execute_trusted_with_fetcher(
                &mut BuildCache::default(),
                &mut Fetcher::new(|url: &str| upstream.get(url))
                    .with_binary_cache(&referencing.client, |key: &str| referencing.get(key)),
            )
            .unwrap_err();
        assert!(
            matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("references")),
            "{reference}: {error}"
        );
        assert_eq!(
            *referencing.requests.borrow(),
            [format!("{}.narinfo", &path[11..43])],
            "{reference}"
        );
        assert_eq!(s.builds.read_dir().unwrap().count(), 0);
    }

    // The installer sees the exact root metadata that was checked: a cache
    // that would answer a second request with a self-reference gets one.
    let s = scratch();
    let clean = Cache::new(&path, file_nar(data, false));
    let changed = Cache::with_references(&path, file_nar(data, false), &[path.as_str()]);
    let narinfos = RefCell::new(0);
    let output = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| upstream.get(url)).with_binary_cache(
                &clean.client,
                |key: &str| {
                    if !key.ends_with(".narinfo") {
                        return clean.get(key);
                    }
                    *narinfos.borrow_mut() += 1;
                    if *narinfos.borrow() == 1 {
                        clean.get(key)
                    } else {
                        changed.get(key)
                    }
                },
            ),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(*narinfos.borrow(), 1);
    assert!(output.object.references.is_empty());
    assert_eq!(fs::read(&output.object.path).unwrap(), data);

    // A validly signed object whose contents do not match the hash fails.
    let s = scratch();
    let wrong = Cache::new(&path, file_nar(b"signed but wrong", false));
    let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| upstream.get(url))
                .with_binary_cache(&wrong.client, |key: &str| wrong.get(key)),
        )
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("mismatch")),
        "{error}"
    );
    assert_eq!(s.builds.read_dir().unwrap().count(), 0);
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn a_build_reads_a_fetched_source_at_its_store_path() {
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let s = scratch();
    let data = b"fetched\n";
    let (mut doc, path) = hello(
        &["https://example.invalid/hello.tar.gz"],
        FixedHash::Flat(sha256(data)),
    );
    let consumer = with_consumer(&mut doc, HELLO_DRV, &path);
    let server = Server::new(&[("https://example.invalid/hello.tar.gz", data)]);
    let output = plan(&doc, consumer, &s, &tool(&s, &shell))
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(fs::read(&output.object.path).unwrap(), data);
    assert!(output.object.references.is_empty());
}

fn curl(url: &str) -> io::Result<Cursor<Vec<u8>>> {
    let output = std::process::Command::new("curl")
        .args([
            "--silent",
            "--show-error",
            "--location",
            "--proto",
            "=https",
        ])
        .args([
            "--proto-redir",
            "=https",
            "--max-redirs",
            "10",
            "--max-time",
            "300",
        ])
        .args(["--write-out", "%{http_code}", "--output", "-", url])
        .output()?;
    let mut body = output.stdout;
    let code = body.split_off(body.len().saturating_sub(3));
    match (output.status.success(), code.as_slice()) {
        (true, b"200") => Ok(Cursor::new(body)),
        (true, b"404") => Err(io::ErrorKind::NotFound.into()),
        _ => Err(io::Error::other(format!(
            "{url}: {}",
            String::from_utf8_lossy(&output.stderr)
        ))),
    }
}

#[test]
#[ignore = "downloads hello's source from GNU mirrors and cache.nixos.org with curl"]
fn realizes_the_pinned_hello_source_natively() {
    const PATH: &str = "/nix/store/wj7phsmi7ncidl8k00p489krqss7n9sd-hello-2.12.3.tar.gz";
    // NarHash of the same path on cache.nixos.org.
    const NAR_HASH: &str = "sha256:0fsxp2bgcinx2wmqw6w5x82j2bmsvl87ls3szxvffn4f5za9ipyi";
    let s = scratch();
    let cache = |key: &str| curl(&format!("https://cache.nixos.org/{key}"));
    // The mirrors list is a signed text object in the cache.
    let installed = Client::default()
        .install(MIRRORS, &s.root.join("objects"), cache)
        .unwrap();
    let inputs = StoreInputs {
        objects: vec![LocalObject {
            store_path: MIRRORS.into(),
            nar_hash: installed[0].object.nar_hash.clone(),
            path: installed[0].path.clone(),
            references: Default::default(),
        }],
        bindings: BTreeMap::from([(Input::Source(MIRRORS[11..].into()), MIRRORS.into())]),
        sandbox_paths: Default::default(),
        cores: None,
    };
    let graph = BuildGraph::from_json(HELLO.as_bytes(), HELLO_DRV, &s.builds, &inputs).unwrap();
    // No binary cache: download from the GNU mirrors and check the hash.
    let requested = RefCell::new(Vec::new());
    let output = graph
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| {
                requested.borrow_mut().push(url.to_owned());
                curl(url)
            }),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    eprintln!("downloaded from {:?}", requested.borrow());
    assert!(requested.borrow()[0].starts_with("https://ftpmirror.gnu.org/"));
    assert_eq!(output.object.store_path, PATH);
    assert_eq!(output.object.nar_hash, NAR_HASH);

    // The same object from cache.nixos.org, without an upstream download.
    let s = scratch();
    let graph = BuildGraph::from_json(HELLO.as_bytes(), HELLO_DRV, &s.builds, &inputs).unwrap();
    let client = Client::default();
    let output = graph
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| -> io::Result<&'static [u8]> {
                panic!("downloaded {url}")
            })
            .with_binary_cache(&client, cache),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(output.object.store_path, PATH);
    assert_eq!(output.object.nar_hash, NAR_HASH);
}

#[test]
fn realizes_inline_shell_fixed_output_without_network() {
    const DRV: &str = "b5fp44kdp69c5dwk2nnh41zp0l77r1cg-cli-128-fixed-empty.drv";
    const OUT: &str = "/nix/store/xfigz788kjqvyyxdnyvycs0bfc6cdjp3-cli-128-fixed-empty";
    const HASH: &str = "sha256-bu6MtKc2APyhK/ltUbl1StrFDn2ZfBHWnbtm3whPSn8=";

    let make_graph = |script: &str| {
        serde_json::to_vec(&json!({
            "version": 4,
            "derivations": {
                DRV: {
                    "version": 4,
                    "name": "cli-128-fixed-empty",
                    "system": "x86_64-linux",
                    "builder": "/bin/sh",
                    "args": ["-c", script],
                    "env": {
                        "builder": "/bin/sh",
                        "name": "cli-128-fixed-empty",
                        "out": OUT,
                        "outputHash": HASH,
                        "outputHashAlgo": "sha256",
                        "outputHashMode": "flat",
                        "system": "x86_64-linux"
                    },
                    "inputs": { "drvs": {}, "srcs": [] },
                    "outputs": {
                        "out": {
                            "hash": HASH,
                            "method": "flat"
                        }
                    }
                }
            }
        }))
        .unwrap()
    };

    let s = scratch();
    let doc = make_graph("echo cli128 > $out");
    let graph = BuildGraph::from_json(&doc, DRV, &s.builds, &StoreInputs::default()).unwrap();
    let output = graph
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| -> io::Result<&'static [u8]> {
                panic!("unexpected upstream fetch {url}")
            }),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(output.object.store_path, OUT);
    assert_eq!(fs::read(&output.object.path).unwrap(), b"cli128\n");
    assert!(output.object.references.is_empty());

    // Mismatched hash fails closed and cleans up the build reservation.
    let s = scratch();
    let bad_doc = make_graph("echo wrong > $out");
    let graph = BuildGraph::from_json(&bad_doc, DRV, &s.builds, &StoreInputs::default()).unwrap();
    let error = graph
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| -> io::Result<&'static [u8]> {
                panic!("unexpected upstream fetch {url}")
            }),
        )
        .err()
        .unwrap();
    assert!(
        matches!(&error, BuildError::Fixed { drv, reason } if drv == DRV && reason.contains("hash mismatch")),
        "{error}"
    );
    assert_eq!(fs::read_dir(&s.builds).unwrap().count(), 0);

    // Arbitrary shell commands remain unsupported.
    let s = scratch();
    let unsupported_doc = make_graph("echo $HOME > $out");
    let graph =
        BuildGraph::from_json(&unsupported_doc, DRV, &s.builds, &StoreInputs::default()).unwrap();
    let error = graph
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| -> io::Result<&'static [u8]> {
                panic!("unexpected upstream fetch {url}")
            }),
        )
        .err()
        .unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains(DRV)),
        "{error}"
    );
}

#[test]
fn realizes_fetchpatch_fixed_outputs() {
    let raw_patch = b"\
From 0000000000000000000000000000000000000000 Mon Sep 17 00:00:00 2001
From: Test <test@example.invalid>
Date: Mon, 1 Jan 2026 00:00:00 +0000
Subject: [PATCH] Synthetic fix

---
 src/z.txt | 2 +-
 src/a.txt | 2 +-
 2 files changed, 2 insertions(+), 2 deletions(-)

diff --git a/src/z.txt b/src/z.txt
index 1111111..2222222 100644
--- a/src/z.txt
+++ b/src/z.txt
@@ -1,2 +1,2 @@ fn zeta()
 keep
-old_z
+new_z
diff --git a/src/a.txt b/src/a.txt
index 3333333..4444444 100644
--- a/src/a.txt
+++ b/src/a.txt
@@ -1 +1 @@ fn alpha()
-old_a
+new_a
";

    let normalized_all = b"\
--- a/src/a.txt
+++ b/src/a.txt
@@ -1 +1 @@
-old_a
+new_a
--- a/src/z.txt
+++ b/src/z.txt
@@ -1,2 +1,2 @@
 keep
-old_z
+new_z
";

    let normalized_only_z = b"\
--- a/src/z.txt
+++ b/src/z.txt
@@ -1,2 +1,2 @@
 keep
-old_z
+new_z
";

    let post_fetch = |includes: &str, suffix: &str| {
        format!(
            "\
tmpfile=\"$TMPDIR/patch\"

if [ ! -s \"$out\" ]; then
  echo \"error: Fetched patch file '$out' is empty!\" 1>&2
  exit 1
fi

set +e
cat < \"$out\" > \"$tmpfile\"
if [ $? -ne 0 ] || [ ! -s \"$tmpfile\" ]; then
    echo 'Failed to decode patch with command \"''cat''\"' >&2
    echo 'Fetched file was (limited to 128 bytes):' >&2
    od -A x -t x1z -v -N 128 \"$out\" >&2
    exit 1
fi
set -e
mv \"$tmpfile\" \"$out\"

lsdiff \\
   \\
  \"$out\" \\
| sort -u | sed -e 's/[*?]/\\\\&/g' \\
| xargs -I{{}} --delimiter='\\n' \\
  filterdiff \\
  --include={{}} \\
  --strip=0 \\
   \\
  --clean \"$out\" > \"$tmpfile\"

if [ ! -s \"$tmpfile\" ]; then
  echo \"error: Normalized patch '$tmpfile' is empty (while the fetched file was not)!\" 1>&2
  echo \"Did you maybe fetch a HTML representation of a patch instead of a raw patch?\" 1>&2
  echo \"Fetched file was:\" 1>&2
  cat \"$out\" 1>&2
  exit 1
fi

filterdiff \\
  -p1 \\
   \\
  {includes} \\
   \\
  \"$tmpfile\" > \"$out\"

if [ ! -s \"$out\" ]; then
  echo \"error: Filtered patch '$out' is empty (while the original patch file was not)!\" 1>&2
  echo \"Check your includes and excludes.\" 1>&2
  echo \"Normalized patch file was:\" 1>&2
  cat \"$tmpfile\" 1>&2
  exit 1
fi
{suffix}"
        )
    };

    let patch = |urls: &[&str], hash| {
        let (mut doc, path) = hello(urls, hash);
        doc["derivations"][HELLO_DRV]["structuredAttrs"]["nativeBuildInputs"] = json!([
            "/nix/store/11111111111111111111111111111111-curl-8.23.0-dev",
            "/nix/store/00000000000000000000000000000000-patchutils-0.3.3",
        ]);
        (doc, path)
    };

    // 1. Plain fetchpatch normalizes and sorts the unified diff.
    let (mut doc, path) = patch(
        &["https://example.invalid/fix.patch"],
        FixedHash::Flat(sha256(normalized_all)),
    );
    doc["derivations"][HELLO_DRV]["structuredAttrs"]["postFetch"] = json!(post_fetch("", ""));
    let s = scratch();
    let server = Server::new(&[("https://example.invalid/fix.patch", raw_patch)]);
    let output = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(output.object.store_path, path);
    assert_eq!(fs::read(&output.object.path).unwrap(), normalized_all);

    // 2. fetchpatch with `includes` filters by -p1 path.
    let (mut doc, path) = patch(
        &["https://example.invalid/fix.patch"],
        FixedHash::Flat(sha256(normalized_only_z)),
    );
    doc["derivations"][HELLO_DRV]["structuredAttrs"]["postFetch"] =
        json!(post_fetch("-i 'src/z.txt'", ""));
    let s = scratch();
    let server = Server::new(&[("https://example.invalid/fix.patch", raw_patch)]);
    let output = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(output.object.store_path, path);
    assert_eq!(fs::read(&output.object.path).unwrap(), normalized_only_z);

    // 3. Mismatched hash fails closed and cleans up the build directory.
    let (mut doc, _) = patch(
        &["https://example.invalid/fix.patch"],
        FixedHash::Flat(sha256(b"wrong")),
    );
    doc["derivations"][HELLO_DRV]["structuredAttrs"]["postFetch"] = json!(post_fetch("", ""));
    let s = scratch();
    let server = Server::new(&[("https://example.invalid/fix.patch", raw_patch)]);
    let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("hash mismatch")),
        "{error}"
    );
    assert_eq!(fs::read_dir(&s.builds).unwrap().count(), 0);

    // 4. Trailing custom postFetch commands remain unsupported.
    let (mut doc, _) = patch(
        &["https://example.invalid/fix.patch"],
        FixedHash::Flat(sha256(normalized_all)),
    );
    doc["derivations"][HELLO_DRV]["structuredAttrs"]["postFetch"] =
        json!(post_fetch("", "sed -i 's/a/b/' \"$out\"\n"));
    let s = scratch();
    let server = Server::new(&[("https://example.invalid/fix.patch", raw_patch)]);
    let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains("postFetch is unsupported")),
        "{error}"
    );

    // 5. Nixpkgs template variant with single-quoted `'cat'` in the decode
    // error message and unquoted plain `-i` include paths.
    let nixpkgs_post_fetch = |includes: &str, suffix: &str| {
        post_fetch(includes, suffix).replace(
            "echo 'Failed to decode patch with command \"''cat''\"' >&2",
            "echo 'Failed to decode patch with command \"'cat'\"' >&2",
        )
    };
    for (includes, expected) in [
        ("", normalized_all.as_slice()),
        ("-i src/z.txt", normalized_only_z.as_slice()),
        ("-i 'src/z.txt'", normalized_only_z.as_slice()),
    ] {
        let (mut doc, path) = patch(
            &["https://example.invalid/fix.patch"],
            FixedHash::Flat(sha256(expected)),
        );
        doc["derivations"][HELLO_DRV]["structuredAttrs"]["postFetch"] =
            json!(nixpkgs_post_fetch(includes, ""));
        let s = scratch();
        let server = Server::new(&[("https://example.invalid/fix.patch", raw_patch)]);
        let output = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
            .unwrap()
            .execute_trusted_with_fetcher(
                &mut BuildCache::default(),
                &mut Fetcher::new(|url: &str| server.get(url)),
            )
            .unwrap()
            .remove("out")
            .unwrap();
        assert_eq!(output.object.store_path, path);
        assert_eq!(fs::read(&output.object.path).unwrap(), expected);
    }

    // Trailing commands on the nixpkgs variant remain rejected.
    let (mut doc, _) = patch(
        &["https://example.invalid/fix.patch"],
        FixedHash::Flat(sha256(normalized_all)),
    );
    doc["derivations"][HELLO_DRV]["structuredAttrs"]["postFetch"] =
        json!(nixpkgs_post_fetch("", "echo pwn >> \"$out\"\n"));
    let s = scratch();
    let server = Server::new(&[("https://example.invalid/fix.patch", raw_patch)]);
    let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains("postFetch is unsupported")),
        "{error}"
    );

    // 6. fetchpatch2 has the same script but another patchutils, which keeps
    // Git headers. Without a known patchutils nothing is downloaded.
    let with_headers = b"\
diff --git a/src/z.txt b/src/z.txt
index 1111111..2222222 100644
--- a/src/z.txt
+++ b/src/z.txt
@@ -1,2 +1,2 @@
 keep
-old_z
+new_z
";
    let run = |tools: Value, env: bool| {
        const URL: &str = "https://example.invalid/fix.patch";
        let hash = sha256(with_headers);
        let script = post_fetch("-i 'src/z.txt'", "");
        let (doc, path) = if env {
            let tools = tools.as_array().unwrap();
            let tools: Vec<_> = tools.iter().map(|tool| tool.as_str().unwrap()).collect();
            unstructured(
                &[
                    ("urls", URL),
                    ("nativeBuildInputs", &tools.join(" ")),
                    ("postFetch", &script),
                ],
                FixedHash::Flat(hash),
            )
        } else {
            let (mut doc, path) = hello(&[URL], FixedHash::Flat(hash));
            let attrs = &mut doc["derivations"][HELLO_DRV]["structuredAttrs"];
            attrs["postFetch"] = json!(script);
            attrs["nativeBuildInputs"] = tools;
            (doc, path)
        };
        let s = scratch();
        let server = Server::new(&[(URL, raw_patch)]);
        let result = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
            .unwrap()
            .execute_trusted_with_fetcher(
                &mut BuildCache::default(),
                &mut Fetcher::new(|url: &str| server.get(url)),
            )
            .map(|mut outputs| {
                let output = outputs.remove("out").unwrap();
                assert_eq!(output.object.store_path, path);
                fs::read(&output.object.path).unwrap()
            });
        (result, server.requests().len())
    };
    let patchutils = |version: &str| {
        json!([
            "/nix/store/11111111111111111111111111111111-curl-8.23.0-dev",
            format!("/nix/store/00000000000000000000000000000000-patchutils-{version}"),
        ])
    };
    for env in [false, true] {
        let (result, requests) = run(patchutils("0.4.2"), env);
        assert_eq!((result.unwrap(), requests), (with_headers.to_vec(), 1));
        for tools in [json!([]), patchutils("0.4.3")] {
            let (result, requests) = run(tools, env);
            assert!(
                matches!(&result, Err(BuildError::Unsupported(m)) if m.contains("postFetch")),
                "{result:?}"
            );
            assert_eq!(requests, 0);
        }
    }
}

/// How the writer of a ZIP archive stores the checksum and sizes of an entry.
#[derive(Clone, Copy)]
enum Sums {
    /// In the local header.
    Local,
    /// In a data descriptor after the content.
    Descriptor,
    /// In a data descriptor that has no signature.
    BareDescriptor,
    /// In the local header, with the sizes in a ZIP64 extra field.
    Zip64,
}

/// A ZIP archive of stored entries with extra fields and entry comments, whose
/// central headers are in the order of the indices `order`. The checksums are
/// made up.
fn stored_zip(entries: &[(&str, &[u8])], sums: Sums, order: &[usize], comment: &[u8]) -> Vec<u8> {
    let (mut out, mut headers) = (Vec::new(), Vec::new());
    for (name, body) in entries {
        let offset = out.len() as u32;
        let len = (body.len() as u32).to_le_bytes();
        let known = [&[5, 6, 7, 8][..], &len, &len].concat();
        let descriptor = matches!(sums, Sums::Descriptor | Sums::BareDescriptor);
        // The version needed, the flags (UTF-8 names), the method and the time.
        let fields = [20, 0, if descriptor { 8 } else { 0 }, 8, 0, 0, 1, 2, 3, 4];
        let name_len = (name.len() as u16).to_le_bytes();
        let mut extra = b"\xfe\xca\0\0".to_vec();
        out.extend(b"PK\x03\x04");
        out.extend(fields);
        match sums {
            Sums::Local => out.extend(&known),
            Sums::Descriptor | Sums::BareDescriptor => out.extend([0; 12]),
            Sums::Zip64 => {
                out.extend(&known[..4]);
                out.extend([0xff; 8]);
                extra.extend([1, 0, 16, 0]);
                for _ in 0..2 {
                    extra.extend((body.len() as u64).to_le_bytes());
                }
            }
        }
        out.extend(name_len);
        out.extend((extra.len() as u16).to_le_bytes());
        out.extend(name.as_bytes());
        out.extend(extra);
        out.extend(*body);
        if matches!(sums, Sums::Descriptor) {
            out.extend(b"PK\x07\x08");
        }
        if descriptor {
            out.extend(&known);
        }
        let mut header = b"PK\x01\x02\x2d\x03".to_vec();
        header.extend(fields);
        header.extend(known);
        header.extend(name_len);
        // No extra field, a comment, and the external attributes.
        header.extend([0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0xa4, 0x81]);
        header.extend(offset.to_le_bytes());
        header.extend(name.as_bytes());
        header.extend(b"!");
        headers.push(header);
    }
    let central: Vec<u8> = order.iter().flat_map(|&i| headers[i].clone()).collect();
    let count = (order.len() as u16).to_le_bytes();
    let start = out.len() as u32;
    let size = central.len() as u32;
    out.extend(central);
    out.extend(b"PK\x05\x06\0\0\0\0");
    out.extend(count);
    out.extend(count);
    out.extend(size.to_le_bytes());
    out.extend(start.to_le_bytes());
    out.extend((comment.len() as u16).to_le_bytes());
    out.extend(comment);
    out
}

const NUPKG_SCRIPT: &str = "mv $downloadedFile file.zip\n/nix/store/11111111111111111111111111111111-zip-3.0/bin/zip -d file.zip \".signature.p7s\"\nmv file.zip $out\n";
const SIGN: (&str, &[u8]) = (".signature.p7s", b"signature");
const ONE: (&str, &[u8]) = ("Demo.nuspec", b"<package/>");
const TWO: (&str, &[u8]) = ("lib/Demo.dll", b"PK\x03\x04 is not a header here");

/// What `fetchNupkg` with this `postFetch` makes of the downloaded `body`.
fn fetch_nupkg(
    body: &[u8],
    script: &str,
    hash: FixedHash,
    temp: bool,
) -> Result<Vec<u8>, BuildError> {
    const URL: &str = "https://nuget.invalid/api/v2/package/Demo/1.0.0";
    let (mut doc, path) = hello(&[URL], hash);
    let attrs = &mut doc["derivations"][HELLO_DRV]["structuredAttrs"];
    attrs["postFetch"] = json!(script);
    attrs["downloadToTemp"] = json!(temp);
    attrs["outputHashMode"] = json!(match hash {
        FixedHash::Flat(_) => "flat",
        _ => "recursive",
    });
    let s = scratch();
    let server = Server::new(&[(URL, body)]);
    let result = plan(&doc, HELLO_DRV, &s, &StoreInputs::default()).and_then(|graph| {
        graph.execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| server.get(url)),
        )
    });
    match result {
        Ok(mut outputs) => {
            let output = outputs.remove("out").unwrap();
            assert_eq!(output.object.store_path, path);
            assert_eq!(mode(&output.object.path), 0o444);
            Ok(fs::read(&output.object.path).unwrap())
        }
        Err(error) => {
            assert_eq!(fs::read_dir(&s.builds).unwrap().count(), 0);
            Err(error)
        }
    }
}

#[test]
fn fetch_nupkg_removes_only_the_signature() {
    let zip = |entries: &[(&str, &[u8])], comment: &[u8]| {
        let order: Vec<_> = (0..entries.len()).collect();
        stored_zip(entries, Sums::Local, &order, comment)
    };
    let unsigned = zip(&[ONE, TWO], b"");
    let hash = FixedHash::Flat(sha256(&unsigned));

    // The position of the signature does not matter.
    for entries in [[ONE, TWO, SIGN], [SIGN, ONE, TWO], [ONE, SIGN, TWO]] {
        let signed = zip(&entries, b"");
        assert_eq!(
            fetch_nupkg(&signed, NUPKG_SCRIPT, hash, true).unwrap(),
            unsigned
        );
    }

    // `zip -d` fails when it has nothing to remove. Archives that it could
    // rewrite in another way, and damaged ones, fail before the hash check.
    let signed = zip(&[ONE, TWO, SIGN], b"");
    let mut wrong_count = signed.clone();
    let at = wrong_count.len() - 14;
    wrong_count[at] = 2;
    wrong_count[at + 2] = 2;
    let mut wrong_offset = signed.clone();
    let at = wrong_offset.len() - 22 - (47 + SIGN.0.len()) + 42;
    wrong_offset[at] ^= 1;
    let mut wrong_name = signed.clone();
    wrong_name[30] ^= 1;
    let mut encrypted = signed.clone();
    encrypted[6] |= 1;
    let start = signed.len() - 22 - 3 * 47 - ONE.0.len() - TWO.0.len() - SIGN.0.len();
    let mut too_long = signed.clone();
    too_long[start + 21] = 1;
    for (body, reason) in [
        (unsigned.clone(), "no signature"),
        (zip(&[SIGN], b""), "unsupported NuGet package"),
        (zip(&[SIGN, ONE, SIGN], b""), "unsupported NuGet package"),
        (zip(&[ONE, SIGN], b"note"), "unsupported NuGet package"),
        (
            signed[..signed.len() - 1].to_vec(),
            "unsupported NuGet package",
        ),
        (
            [b"x", signed.as_slice()].concat(),
            "unsupported NuGet package",
        ),
        (wrong_count, "unsupported NuGet package"),
        (wrong_offset, "unsupported NuGet package"),
        (wrong_name, "unsupported NuGet package"),
        (encrypted, "unsupported NuGet package"),
        (too_long, "unsupported NuGet package"),
        (b"PK".to_vec(), "unsupported NuGet package"),
        (zip(&[ONE, SIGN], b""), "hash mismatch"),
    ] {
        let error = fetch_nupkg(&body, NUPKG_SCRIPT, hash, true).unwrap_err();
        assert!(
            matches!(&error, BuildError::Fixed { reason: found, .. } if found.contains(reason)),
            "{reason}: {error}"
        );
    }

    // Any other script, and nixpkgs' script in another setting, is rejected.
    let recursive = FixedHash::Nar(sha256(&file_nar(&unsigned, false)));
    for (script, hash, temp) in [
        (format!("{NUPKG_SCRIPT}rm $out\n"), hash, true),
        (NUPKG_SCRIPT.replace(".signature.p7s", "lib/*"), hash, true),
        (NUPKG_SCRIPT.replace("/nix/store/", "/tmp/"), hash, true),
        (NUPKG_SCRIPT.into(), hash, false),
        (NUPKG_SCRIPT.into(), recursive, true),
    ] {
        let error = fetch_nupkg(&signed, &script, hash, temp).unwrap_err();
        assert!(
            matches!(&error, BuildError::Unsupported(m) if m.contains("postFetch is unsupported")),
            "{error}"
        );
    }
}

#[test]
fn fetch_nupkg_moves_data_descriptors_to_local_headers() {
    let order = [0, 1, 2];
    let unsigned = stored_zip(&[ONE, TWO], Sums::Local, &[0, 1], b"");
    let hash = FixedHash::Flat(sha256(&unsigned));
    for sums in [Sums::Descriptor, Sums::BareDescriptor] {
        let signed = stored_zip(&[ONE, TWO, SIGN], sums, &order, b"");
        assert_eq!(
            fetch_nupkg(&signed, NUPKG_SCRIPT, hash, true).unwrap(),
            unsigned
        );
    }
}

#[test]
fn fetch_nupkg_writes_entries_in_central_directory_order() {
    let unsigned = stored_zip(&[ONE, TWO], Sums::Local, &[0, 1], b"");
    let hash = FixedHash::Flat(sha256(&unsigned));
    for (entries, order) in [([TWO, ONE, SIGN], [2, 1, 0]), ([TWO, SIGN, ONE], [2, 0, 1])] {
        let signed = stored_zip(&entries, Sums::Local, &order, b"");
        assert_eq!(
            fetch_nupkg(&signed, NUPKG_SCRIPT, hash, true).unwrap(),
            unsigned
        );
    }
}

#[test]
fn fetch_nupkg_rejects_entries_that_share_their_data() {
    // Each one alone is valid, but the output would have the data twice.
    let unsigned = stored_zip(&[ONE, ONE], Sums::Local, &[0, 1], b"");
    let hash = FixedHash::Flat(sha256(&unsigned));
    let signed = stored_zip(&[ONE, SIGN], Sums::Local, &[0, 0, 1], b"");
    let error = fetch_nupkg(&signed, NUPKG_SCRIPT, hash, true).unwrap_err();
    assert!(
        matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("unsupported NuGet package")),
        "{error}"
    );
}

#[test]
fn fetch_nupkg_rejects_unicode_paths_without_the_utf8_flag() {
    // Make the first entry's extra field a Unicode path.
    let with_path = |entries: &[(&str, &[u8])]| {
        let order: Vec<_> = (0..entries.len()).collect();
        let mut archive = stored_zip(entries, Sums::Local, &order, b"");
        let extra = 30 + ONE.0.len();
        archive[extra..extra + 2].copy_from_slice(b"\x75\x70");
        archive
    };
    let unsigned = with_path(&[ONE, TWO]);
    let hash = FixedHash::Flat(sha256(&unsigned));
    let mut signed = with_path(&[ONE, TWO, SIGN]);
    assert_eq!(
        fetch_nupkg(&signed, NUPKG_SCRIPT, hash, true).unwrap(),
        unsigned
    );

    // Without the flag in the central header, `zip` replaces the name.
    let central = signed.len() - 22 - 3 * 47 - ONE.0.len() - TWO.0.len() - SIGN.0.len();
    signed[central + 9] = 0;
    let error = fetch_nupkg(&signed, NUPKG_SCRIPT, hash, true).unwrap_err();
    assert!(
        matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("unsupported NuGet package")),
        "{error}"
    );
}

#[test]
fn fetch_nupkg_rejects_zip64_sizes_in_local_headers() {
    let signed = stored_zip(&[ONE, TWO, SIGN], Sums::Zip64, &[0, 1, 2], b"");
    let hash = FixedHash::Flat(sha256(&signed));
    let error = fetch_nupkg(&signed, NUPKG_SCRIPT, hash, true).unwrap_err();
    assert!(
        matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("unsupported NuGet package")),
        "{error}"
    );
}

#[test]
fn fetch_nupkg_takes_the_utf8_flag_from_the_central_header() {
    let (local, central) = (7, 9);
    let signed = stored_zip(&[ONE, TWO, SIGN], Sums::Local, &[0, 1, 2], b"");
    let unsigned = stored_zip(&[ONE, TWO], Sums::Local, &[0, 1], b"");
    let start = |zip: &[u8]| zip.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    // Only the local header of the first entry has another flag.
    let mut other = signed.clone();
    other[local] = 0;
    assert_eq!(
        fetch_nupkg(
            &other,
            NUPKG_SCRIPT,
            FixedHash::Flat(sha256(&unsigned)),
            true
        )
        .unwrap(),
        unsigned
    );
    // Only its central header has. The local one keeps its other flags.
    let (mut other, mut expected) = (signed, unsigned);
    other[local] |= 0x10;
    let at = start(&other) + central;
    other[at] = 0;
    expected[local] = 0x10;
    let at = start(&expected) + central;
    expected[at] = 0;
    assert_eq!(
        fetch_nupkg(
            &other,
            NUPKG_SCRIPT,
            FixedHash::Flat(sha256(&expected)),
            true
        )
        .unwrap(),
        expected
    );
}

/// `zip -d` copies nothing of the entry that it removes, and accepts these.
#[test]
fn fetch_nupkg_accepts_an_encrypted_or_zip64_signature() {
    let signed = stored_zip(&[ONE, SIGN], Sums::Local, &[0, 1], b"");
    let unsigned = stored_zip(&[ONE], Sums::Local, &[0], b"");
    let header = |magic| signed.windows(4).rposition(|w| w == magic).unwrap();
    let (local, central) = (header(b"PK\x03\x04"), header(b"PK\x01\x02"));
    let mut encrypted = signed.clone();
    encrypted[local + 6] |= 1;
    encrypted[central + 8] |= 1;
    let mut zip64 = signed.clone();
    zip64[local + 18..local + 26].fill(0xff);
    zip64[central + 20..central + 28].fill(0xff);
    for body in [encrypted, zip64] {
        let hash = FixedHash::Flat(sha256(&unsigned));
        assert_eq!(
            fetch_nupkg(&body, NUPKG_SCRIPT, hash, true).unwrap(),
            unsigned
        );
    }
}

/// The `postFetch` that nixpkgs 01e352ac449d's `fetchpatch`, which passes its
/// settings in the environment, gives `includes = [ "src/z.txt" ]`.
const FETCHPATCH_2020: &str = r#"tmpfile="$TMPDIR/@HASH@"
if [ ! -s "$out" ]; then
  echo "error: Fetched patch file '$out' is empty!" 1>&2
  exit 1
fi
"/nix/store/00000000000000000000000000000000-patchutils-0.3.3/bin/lsdiff" "$out" \
  | sort -u | sed -e 's/[*?]/\\&/g' \
  | xargs -I{} \
    "/nix/store/00000000000000000000000000000000-patchutils-0.3.3/bin/filterdiff" \
    --include={} \
    --strip=0 \
     \
    --clean "$out" > "$tmpfile"
if [ ! -s "$tmpfile" ]; then
  echo "error: Normalized patch '$tmpfile' is empty (while the fetched file was not)!" 1>&2
  echo "Did you maybe fetch a HTML representation of a patch instead of a raw patch?" 1>&2
  echo "Fetched file was:" 1>&2
  cat "$out" 1>&2
  exit 1
fi
/nix/store/00000000000000000000000000000000-patchutils-0.3.3/bin/filterdiff \
  -p1 \
   \
  -i 'src/z.txt' \
  "$tmpfile" > "$out"

if [ ! -s "$out" ]; then
  echo "error: Filtered patch '$out$' is empty (while the original patch file was not)!" 1>&2
  echo "Check your includes and excludes." 1>&2
  echo "Normalizd patch file was:" 1>&2
  cat "$tmpfile" 1>&2
  exit 1
fi
"#;

#[test]
fn realizes_older_fetchpatch_in_graphs_and_closures() {
    const URL: &str = "https://up.invalid/fix.patch";
    let raw = b"\
diff --git a/src/z.txt b/src/z.txt
index 1111111..2222222 100644
--- a/src/z.txt
+++ b/src/z.txt
@@ -1,2 +1,2 @@ fn zeta()
 keep
-old_z
+new_z
diff --git a/src/a.txt b/src/a.txt
--- a/src/a.txt
+++ b/src/a.txt
@@ -1 +1 @@
-old_a
+new_a
";
    let expected = b"\
--- a/src/z.txt
+++ b/src/z.txt
@@ -1,2 +1,2 @@
 keep
-old_z
+new_z
";
    let hash = FixedHash::Flat(sha256(expected));
    let declared = nix32(&sha256(expected)).replace("sha256:", "");
    let script = FETCHPATCH_2020.replace("@HASH@", &declared);
    let env = |script: &str| {
        let (mut doc, path) = unstructured(
            &[
                ("urls", URL),
                ("outputHash", &declared),
                ("postFetch", script),
            ],
            hash,
        );
        // Neither `curl` nor patchutils is run, so neither has to be there.
        doc["derivations"][HELLO_DRV]["inputs"]["drvs"] = json!({});
        (doc, path)
    };

    let (doc, path) = env(&script);
    let s = scratch();
    let output = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
        .unwrap()
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| Server::new(&[(URL, raw)]).get(url)),
        )
        .unwrap()
        .remove("out")
        .unwrap();
    assert_eq!(output.object.store_path, path);
    assert_eq!(fs::read(&output.object.path).unwrap(), expected);

    let closure = |doc: &Value, path: &str| {
        let drv = format!("/nix/store/{HELLO_DRV}");
        FlakeClosure {
            attribute: "packages.x86_64-linux.default".into(),
            drv_path: drv.clone(),
            output_name: Some("out".into()),
            sources: doc["derivations"][HELLO_DRV]["inputs"]["srcs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|src| format!("/nix/store/{}", src.as_str().unwrap()))
                .collect(),
            generated_sources: BTreeMap::new(),
            generated_texts: BTreeMap::new(),
            generated_text_references: BTreeMap::new(),
            source_derivations: BTreeMap::new(),
            imported_outputs: BTreeMap::new(),
            derivations: BTreeMap::from([(
                drv,
                ClosureDerivation {
                    outputs: BTreeMap::from([("out".into(), path.to_owned())]),
                    json: doc["derivations"][HELLO_DRV].clone(),
                },
            )]),
        }
    };
    let run = |doc: &Value, path: &str| {
        let s = scratch();
        let (store, prefix) = (s.root.join("store"), s.root.join("p"));
        for dir in [&store, &prefix] {
            fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
        }
        let report = ClosurePlan::new(
            &closure(doc, path),
            None,
            &Client::default(),
            BuildDirs::new(&store, &s.builds),
            ClosureOptions::new(),
            |_| -> io::Result<Cursor<Vec<u8>>> { Err(io::ErrorKind::NotFound.into()) },
        )?
        .execute_trusted(
            &mut BuildCache::default(),
            |url| Server::new(&[(URL, raw)]).get(url),
            &prefix,
            &prefix,
        )?;
        Ok::<_, BuildError>(report.fetched[0].store_path.clone())
    };
    assert_eq!(run(&doc, &path).unwrap(), path);

    // `revert = true` and a caller's own `postFetch` append commands.
    let (doc, path) = env(&format!("{script}sed -i 's/a/b/' \"$out\"\n"));
    let error = run(&doc, &path).unwrap_err();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains("postFetch is unsupported")),
        "{error}"
    );
}

#[test]
fn legacy_sha1_and_md5_substitute_from_cache_but_refuse_local_download() {
    let data = b"payload";
    let sha1 = [
        0x46, 0x20, 0x0b, 0x71, 0x52, 0xb9, 0x7e, 0x2f, 0x4b, 0x50, 0xf1, 0x61, 0x37, 0xb1, 0x79,
        0x31, 0x12, 0x64, 0x01, 0x5a,
    ];
    let md5 = [
        0x32, 0x1c, 0x3c, 0xf4, 0x86, 0xed, 0x50, 0x91, 0x64, 0xed, 0xec, 0x1e, 0x19, 0x81, 0xfe,
        0xc8,
    ];
    for hash in [
        FixedHash::FlatSha1(sha1),
        FixedHash::NarSha1(sha1),
        FixedHash::FlatMd5(md5),
        FixedHash::NarMd5(md5),
    ] {
        let (doc, path) = hello(&["https://example.invalid/payload"], hash);
        let upstream = Server::new(&[("https://example.invalid/payload", data)]);
        let cache = Cache::new(&path, file_nar(data, false));

        // Signed binary cache hit succeeds via signed SHA-256 narinfo.
        let s = scratch();
        let output = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
            .unwrap()
            .execute_trusted_with_fetcher(
                &mut BuildCache::default(),
                &mut Fetcher::new(|url: &str| upstream.get(url))
                    .with_binary_cache(&cache.client, |key: &str| cache.get(key)),
            )
            .unwrap()
            .remove("out")
            .unwrap();
        assert!(upstream.requests().is_empty());
        assert_eq!(output.object.store_path, path);
        assert_eq!(fs::read(&output.object.path).unwrap(), data);

        // Cache miss refuses uncached local download (fail-closed Unsupported).
        let s = scratch();
        let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
            .unwrap()
            .execute_trusted_with_fetcher(
                &mut BuildCache::default(),
                &mut Fetcher::new(|url: &str| upstream.get(url))
                    .with_binary_cache(&cache.client, |_: &str| -> io::Result<&'static [u8]> {
                        Err(io::ErrorKind::NotFound.into())
                    }),
            )
            .unwrap_err();
        assert!(matches!(error, BuildError::Unsupported(_)), "{error}");
        assert!(upstream.requests().is_empty());
    }
}

#[test]
fn no_error_shows_the_secret_in_a_url_of_fetchurl() {
    let mut urls = secrets::urls("files.example.invalid/a");
    urls.extend([
        "mirror://user:SECRET@x".into(),
        "mirror://x?token=SECRET".into(),
    ]);
    for url in urls {
        let s = scratch();
        let (doc, _) = hello(&[&url], FixedHash::Flat(sha256(b"x")));
        let error = plan(&doc, HELLO_DRV, &s, &StoreInputs::default())
            .and_then(|graph| {
                graph.execute_trusted_with_fetcher(
                    &mut BuildCache::default(),
                    &mut Fetcher::new(secrets::refuse),
                )
            })
            .err()
            .unwrap();
        secrets::check(&error, &url);
        if let BuildError::Fetch { url, source } = &error {
            assert!(url.starts_with("https://files.example.invalid/a?"), "{url}");
            assert!(
                source.to_string().ends_with(": HTTP status 403"),
                "{source}"
            );
        }
    }
}
