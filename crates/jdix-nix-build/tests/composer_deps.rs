//! nixpkgs' `mkComposerRepository` and `mkComposerVendor` realized natively from
//! synthetic lockfiles.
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
use serde_json::{Value, json};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Cursor, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use temp::TempDir;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

#[path = "composer_deps/vendor.rs"]
mod vendor;

const STORE: &str = "/nix/store/";
const BASH: &str = "/nix/store/11111111111111111111111111111111-bash-5.2/bin/bash";
const DEFAULT_BUILDER: &str = "22222222222222222222222222222222-default-builder.sh";
const SOURCE_STDENV: &str = "77777777777777777777777777777777-source-stdenv.sh";
const TOOLS: &str = "/nix/store/33333333333333333333333333333333-composer-2.8.4 /nix/store/33333333333333333333333333333333-composer-repository-hook.sh";
const SRC: &str = "44444444444444444444444444444444-source";
const LOCK_FILE: &str = "99999999999999999999999999999999-composer.lock";
const DEPS_DRV: &str = "55555555555555555555555555555555-app-composer-repository-1.0.drv";
const NAME: &str = "app-composer-repository-1.0";

const ONE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const ONE_URL: &str =
    "https://codeload.github.com/acme/one-src/legacy.zip/0123456789abcdef0123456789abcdef01234567";
const TWO_URL: &str = "https://example.invalid/two.zip?ref=2";
const DEV_URL: &str = "https://example.invalid/dev.zip";

/// A ZIP archive of entries with a name, Unix mode and contents.
fn zip(entries: &[(&str, u32, &str)]) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    // GitHub's archives have the commit as their comment.
    zip.set_comment(ONE_COMMIT).unwrap();
    for (name, mode, contents) in entries {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(*mode);
        if mode & 0o170_000 == 0o120_000 {
            zip.add_symlink(*name, *contents, options).unwrap();
        } else if name.ends_with('/') {
            zip.add_directory(*name, options).unwrap();
        } else {
            zip.start_file(*name, options).unwrap();
            zip.write_all(contents.as_bytes()).unwrap();
        }
    }
    zip.finish().unwrap().into_inner()
}

fn one_zip() -> Vec<u8> {
    zip(&[
        ("acme-one-src-0123456/", 0o755, ""),
        ("acme-one-src-0123456/bin/", 0o755, ""),
        (
            "acme-one-src-0123456/bin/run",
            0o755,
            "#!/usr/bin/env php\n",
        ),
        ("acme-one-src-0123456/composer.json", 0o644, "{}"),
        ("acme-one-src-0123456/latest", 0o120_777, "bin/run"),
        ("acme-one-src-0123456/submodule/", 0o755, ""),
    ])
}

/// Nothing holds all of its files.
fn two_zip() -> Vec<u8> {
    zip(&[("lib/two.php", 0o644, "<?php"), ("readme", 0o664, "two")])
}

fn dev_zip() -> Vec<u8> {
    zip(&[("dev/dev.php", 0o600, "<?php dev();")])
}

fn lock() -> String {
    let package = |name: &str, version: &str, url: &str, shasum: &str| {
        json!({
            "name": name,
            "version": version,
            "source": { "type": "git", "url": "https://example.invalid/x.git", "reference": "1" },
            "dist": { "type": "zip", "url": url, "reference": "1", "shasum": shasum },
            "type": "library",
        })
    };
    let one = format!("https://api.github.com/repos/acme/one-src/zipball/{ONE_COMMIT}");
    let shasum = hex::encode(Sha1::digest(two_zip()));
    let lock = json!({
        "packages": [
            package("acme/one", "v1.0.0", &one, ""),
            { "name": "acme/meta", "version": "1.0.0", "type": "metapackage" },
            package("acme/two", "dev-feature/x", TWO_URL, &shasum),
        ],
        "packages-dev": [package("tools/dev", "3.0", DEV_URL, "")],
        "plugin-api-version": "2.6.0",
    });
    format!("{lock:#}\n")
}

fn get(url: &str) -> io::Result<Cursor<Vec<u8>>> {
    Ok(Cursor::new(match url {
        ONE_URL => one_zip(),
        TWO_URL => two_zip(),
        DEV_URL => dev_zip(),
        other => return Err(io::Error::new(io::ErrorKind::NotFound, other.to_owned())),
    }))
}

enum Node {
    Dir(Vec<(&'static str, Node)>),
    File(&'static str),
    Executable(&'static str),
    Link(&'static str),
    Text(String),
}

fn tokens(nar: &mut Vec<u8>, tokens: &[&str]) {
    for token in tokens {
        nar.extend((token.len() as u64).to_le_bytes());
        nar.extend(token.as_bytes());
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
}

fn encode(nar: &mut Vec<u8>, node: &Node) {
    match node {
        Node::Dir(entries) => {
            tokens(nar, &["(", "type", "directory"]);
            for (name, node) in entries {
                tokens(nar, &["entry", "(", "name", name, "node"]);
                encode(nar, node);
                tokens(nar, &[")"]);
            }
            tokens(nar, &[")"]);
        }
        Node::File(text) => tokens(nar, &["(", "type", "regular", "contents", text, ")"]),
        Node::Text(text) => tokens(nar, &["(", "type", "regular", "contents", text, ")"]),
        Node::Executable(text) => {
            tokens(nar, &["(", "type", "regular", "executable", ""]);
            tokens(nar, &["contents", text, ")"]);
        }
        Node::Link(target) => tokens(nar, &["(", "type", "symlink", "target", target, ")"]),
    }
}

/// The directory with these files, which are in order.
fn tree(files: &[(&'static str, &str)]) -> Node {
    let mut entries = Vec::new();
    let mut rest = files;
    while let Some((name, text)) = rest.first() {
        let Some((directory, _)) = name.split_once('/') else {
            entries.push((*name, Node::Text((*text).to_owned())));
            rest = &rest[1..];
            continue;
        };
        let inside = |name: &'static str| name.strip_prefix(directory)?.strip_prefix('/');
        let files: Vec<_> = rest
            .iter()
            .map_while(|(name, text)| Some((inside(name)?, *text)))
            .collect();
        entries.push((directory, tree(&files)));
        rest = &rest[files.len()..];
    }
    Node::Dir(entries)
}

fn hash(node: &Node) -> FixedHash {
    let mut nar = Vec::new();
    tokens(&mut nar, &["nix-archive-1"]);
    encode(&mut nar, node);
    FixedHash::Nar(Sha256::digest(&nar).into())
}

/// The hash of the repository of `lock`.
fn repository(dev: bool) -> FixedHash {
    use Node::{Dir, Executable, File, Link, Text};
    let one = Dir(vec![
        (
            "bin",
            Dir(vec![("run", Executable("#!/usr/bin/env php\n"))]),
        ),
        ("composer.json", File("{}")),
        ("latest", Link("bin/run")),
        ("submodule", Dir(vec![])),
    ]);
    let two = Dir(vec![
        ("lib", Dir(vec![("two.php", File("<?php"))])),
        ("readme", File("two")),
    ]);
    let mut root = vec![
        (
            "acme",
            Dir(vec![
                ("meta", Dir(vec![])),
                ("one", Dir(vec![("v1.0.0", one)])),
                ("two", Dir(vec![("dev-feature", Dir(vec![("x", two)]))])),
            ]),
        ),
        ("composer.lock", Text(lock())),
    ];
    if dev {
        let files = Dir(vec![("dev.php", File("<?php dev();"))]);
        root.push(("tools", Dir(vec![("dev", Dir(vec![("3.0", files)]))])));
    }
    hash(&Dir(root))
}

/// `mkComposerRepository` as nixpkgs generated it without structured attributes.
fn deps(hash: FixedHash) -> Value {
    let phase = |name: &str| format!("runHook pre{name}\n\nrunHook post{name}\n");
    json!({
        "version": 4,
        "name": NAME,
        "system": "x86_64-linux",
        "builder": BASH,
        "args": ["-e", format!("{STORE}{SOURCE_STDENV}"), format!("{STORE}{DEFAULT_BUILDER}")],
        "env": {
            "buildPhase": phase("Build"),
            "builder": BASH,
            "checkPhase": phase("Check"),
            "composerNoDev": "1",
            "configurePhase": phase("Configure"),
            "doCheck": "1",
            "doInstallCheck": "",
            "dontPatchShebangs": "1",
            "installCheckPhase": phase("InstallCheck"),
            "installPhase": phase("Install"),
            "name": NAME,
            "nativeBuildInputs": TOOLS,
            "out": FixedOutput::from_hash(NAME, hash).unwrap().path,
            "outputHash": hash.sri(),
            "outputHashMode": "recursive",
            "patches": "",
            "src": format!("{STORE}{SRC}"),
        },
        "inputs": { "srcs": [DEFAULT_BUILDER, SOURCE_STDENV, SRC], "drvs": {} },
        "outputs": { "out": { "method": "nar", "hash": hash.sri() } },
    })
}

/// The same derivation with structured attributes.
fn structured(mut drv: Value) -> Value {
    let mut attrs = drv["env"].as_object().unwrap().clone();
    let out = attrs.remove("out").unwrap();
    for key in ["composerNoDev", "doCheck", "dontPatchShebangs"] {
        attrs[key] = json!(true);
    }
    attrs["doInstallCheck"] = json!(false);
    attrs["nativeBuildInputs"] = json!(TOOLS.split(' ').collect::<Vec<_>>());
    attrs["patches"] = json!([]);
    drv["env"] = json!({ "out": out });
    drv["structuredAttrs"] = Value::Object(attrs);
    drv
}

/// The same derivation with a lockfile in place of the one in the source.
fn with_lock_file(mut drv: Value) -> Value {
    drv["env"]["composerLock"] = json!(format!("{STORE}{LOCK_FILE}"));
    drv["inputs"]["srcs"] = json!([DEFAULT_BUILDER, SOURCE_STDENV, SRC, LOCK_FILE]);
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

    /// The source with a `composer.lock`, and `lock_file` beside it.
    fn inputs(&self, lock: &str, lock_file: Option<&str>) -> StoreInputs {
        self.source(&[("composer.lock", lock)], lock_file)
    }

    /// The source with `files` in the order of their names, and `lock_file`
    /// beside it.
    fn source(&self, files: &[(&'static str, &str)], lock_file: Option<&str>) -> StoreInputs {
        let src = self.store.join(SRC);
        fs::create_dir(&src).unwrap();
        for (name, text) in files {
            let path = src.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let mut nar = Vec::new();
        tokens(&mut nar, &["nix-archive-1"]);
        encode(&mut nar, &tree(files));
        let mut objects = vec![(SRC, src, nar)];
        if let Some(text) = lock_file {
            let path = self.store.join(LOCK_FILE);
            fs::write(&path, text).unwrap();
            let mut nar = Vec::new();
            tokens(&mut nar, &["nix-archive-1"]);
            encode(&mut nar, &Node::Text(text.to_owned()));
            objects.push((LOCK_FILE, path, nar));
        }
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

fn no_download(url: &str) -> io::Result<Cursor<Vec<u8>>> {
    panic!("unexpected download of {url}")
}

#[test]
fn realizes_a_repository() {
    let drv = deps(repository(false));
    let mut dev = deps(repository(true));
    dev["env"]["composerNoDev"] = json!("");
    for (drv, dev, lock_file) in [
        (drv.clone(), false, false),
        (structured(drv.clone()), false, false),
        (with_lock_file(drv), false, true),
        (dev, true, false),
    ] {
        let dirs = Dirs::new();
        let inputs = if lock_file {
            dirs.inputs("{}", Some(&lock()))
        } else {
            dirs.inputs(&lock(), None)
        };
        let mut requested = Vec::new();
        let out = dirs
            .realize(&drv, &inputs, |url| {
                requested.push(url.to_owned());
                get(url)
            })
            .unwrap()
            .object;
        let urls = [ONE_URL, TWO_URL, DEV_URL];
        assert_eq!(requested, urls[..if dev { 3 } else { 2 }]);
        // The output hash covers every path and mode. Nothing else stays.
        assert_eq!(fs::read_dir(out.path.parent().unwrap()).unwrap().count(), 1);
    }
}

#[test]
fn accepts_a_slash_after_a_directory_only() {
    let mut drv = deps(repository(false));
    drv["env"]["src"] = json!(format!("{STORE}{SRC}/"));
    let dirs = Dirs::new();
    dirs.realize(&drv, &dirs.inputs(&lock(), None), get)
        .unwrap();

    // A file, which cannot be opened by such a path.
    let mut drv = with_lock_file(deps(repository(false)));
    drv["env"]["composerLock"] = json!(format!("{STORE}{LOCK_FILE}/"));
    let dirs = Dirs::new();
    let inputs = dirs.inputs("{}", Some(&lock()));
    let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
    assert!(error.to_string().contains("composerLock among"), "{error}");
}

#[test]
fn rejects_wrong_archives_and_outputs() {
    let dirs = Dirs::new();
    let inputs = dirs.inputs(&lock(), None);
    let drv = deps(repository(false));
    for (url, bytes, reason) in [
        (TWO_URL, dev_zip(), "does not match its shasum"),
        (ONE_URL, b"tampered".to_vec(), "unsupported ZIP directory"),
        (ONE_URL, dev_zip(), "hash mismatch"),
    ] {
        let error = dirs
            .realize(&drv, &inputs, |requested| {
                if requested == url {
                    Ok(Cursor::new(bytes.clone()))
                } else {
                    get(requested)
                }
            })
            .unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    }
}

#[test]
fn rejects_archives_that_leave_their_directory() {
    let dirs = Dirs::new();
    let inputs = dirs.inputs(&lock(), None);
    let drv = deps(repository(false));
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().to_str().unwrap();
    for (entries, reason) in [
        (vec![("a/../../up", 0o644, "")], "invalid path"),
        (vec![("/a/b", 0o644, "")], "invalid path"),
        (vec![("a/b\\c", 0o644, "")], "invalid path"),
        (
            vec![("a/link", 0o120_777, target), ("a/link/file", 0o644, "x")],
            "conflicting paths",
        ),
        (
            vec![("a/file", 0o644, ""), ("a/file/b", 0o644, "x")],
            "conflicting paths",
        ),
        (vec![("a/link", 0o120_777, "")], "invalid link"),
    ] {
        let error = dirs
            .realize(&drv, &inputs, |url| match url {
                ONE_URL => Ok(Cursor::new(zip(&entries))),
                _ => get(url),
            })
            .unwrap_err();
        assert!(error.to_string().contains(reason), "{reason}: {error}");
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }
}

/// Directories count like files, also those that only the path of a file names.
#[test]
fn bounds_the_directories_of_archives() {
    let dirs = Dirs::new();
    let inputs = dirs.inputs(&lock(), None);
    let drv = deps(repository(false));
    for (files, depth, reason) in [
        // With the package's three directories and the file, but not `top`.
        (1, 252, "hash mismatch"),
        (1, 253, "more than 256 deep in the output"),
        (10_000, 100, "too many files and directories"),
    ] {
        let names: Vec<_> = (0..files)
            .map(|file| format!("top/{file}/{}file", "d/".repeat(depth - 1)))
            .collect();
        let entries: Vec<_> = names
            .iter()
            .map(|name| (name.as_str(), 0o644, ""))
            .collect();
        let archive = zip(&entries);
        let error = dirs
            .realize(&drv, &inputs, |url| match url {
                ONE_URL => Ok(Cursor::new(archive.clone())),
                _ => get(url),
            })
            .unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    }
}

#[test]
fn fails_closed_on_unsupported_derivations() {
    let dirs = Dirs::new();
    let inputs = dirs.inputs(&lock(), None);
    let drv = deps(repository(false));
    let other = format!("{STORE}88888888888888888888888888888888-other");
    for (key, value, reason) in [
        ("postPatch", "rm composer.lock", "postPatch is unsupported"),
        ("preCheck", "rm composer.lock", "preCheck is unsupported"),
        ("dontPatchShebangs", "", "requires dontPatchShebangs"),
        ("dontBuild", "1", "dontBuild is unsupported"),
        ("buildPhase", "composer install", "buildPhase"),
        ("installPhase", "touch $out", "installPhase"),
        ("checkPhase", "touch x", "checkPhase"),
        ("src", "", "requires src"),
        ("src", &other, "requires src among the inputs"),
        ("composerLock", &other, "requires composerLock among"),
        ("COMPOSER", "other.json", "COMPOSER is unsupported"),
        (
            "COMPOSER_HOME",
            "/build/home",
            "COMPOSER_HOME is unsupported",
        ),
        (
            "COMPOSER_DISABLE_NETWORK",
            "1",
            "COMPOSER_DISABLE_NETWORK is unsupported",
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
    for (from, to, reason) in [
        ("acme/two", "acme/../two", "package name"),
        ("acme/two", "acme/one", "acme/one is there twice"),
        ("dev-feature/x", "../x", "acme/two: version"),
        (r#""type": "zip""#, r#""type": "path""#, "of type \"path\""),
        (r#""dist""#, r#""other""#, "has no dist of acme/one"),
        (TWO_URL, "http://example.invalid/two.zip", "unsupported URL"),
        (TWO_URL, "https://u:p@example.invalid/a", "unsupported URL"),
        (
            TWO_URL,
            "https://example.invalid/%reference%.zip",
            "unsupported URL",
        ),
        (r#""shasum": """#, r#""shasum": "12""#, "shasum \"12\""),
        (r#""packages""#, r#""none""#, "missing field `packages`"),
    ] {
        assert!(lock().contains(from), "{from}");
        let dirs = Dirs::new();
        let inputs = dirs.inputs(&lock().replacen(from, to, 1), None);
        let error = dirs
            .realize(&deps(repository(false)), &inputs, no_download)
            .unwrap_err();
        assert!(error.to_string().contains(reason), "{reason}: {error}");
    }
}

#[test]
fn fills_in_the_package_in_urls() {
    let dirs = Dirs::new();
    let url = "https://example.invalid/%package%/%prettyVersion%.zip";
    let inputs = dirs.inputs(&lock().replace(TWO_URL, url), None);
    let mut requested = Vec::new();
    let result = dirs.realize(&deps(repository(false)), &inputs, |url| {
        requested.push(url.to_owned());
        get(url)
    });
    assert!(matches!(result, Err(BuildError::Fetch { .. })));
    let url = "https://example.invalid/acme/two/dev-feature/x.zip";
    assert_eq!(requested.last().unwrap(), url);
}

#[test]
fn refuses_packages_that_composer_takes_from_their_repositories() {
    let realize = |preferred: Value, get: fn(&str) -> io::Result<Cursor<Vec<u8>>>| {
        let project = json!({ "config": { "preferred-install": preferred } }).to_string();
        let dirs = Dirs::new();
        let inputs = dirs.source(
            &[("composer.json", &project), ("composer.lock", &lock())],
            None,
        );
        dirs.realize(&deps(repository(false)), &inputs, get)
            .map(|_| ())
    };
    // `acme/two` has a development version.
    for (preferred, package) in [
        (json!("source"), "acme/one"),
        (json!("auto"), "acme/two"),
        (json!({}), "acme/two"),
        (json!({ "acme/one": "dist" }), "acme/two"),
        (json!({ "*": "dist", "ACME/t*o": "source" }), "acme/two"),
        // The order of the patterns does not matter here.
        (json!({ "acme/*": "dist", "*/*e": "source" }), "acme/one"),
    ] {
        let error = realize(preferred.clone(), no_download).unwrap_err();
        let reason = format!("has {package}, whose source composer.json prefers");
        assert!(
            matches!(&error, BuildError::Unsupported(text) if text.contains(&reason)),
            "{preferred}: {error}"
        );
    }
    for preferred in [
        json!(null),
        json!("dist"),
        json!({ "*": "dist" }),
        json!({ "acme/two": "dist", "other/*": "source" }),
    ] {
        realize(preferred, get).unwrap();
    }
}

/// What Composer 2.7.9 to 2.11.4 install from the source with `auto`.
#[test]
fn knows_the_versions_that_composer_calls_development_versions() {
    let realize_as = |version: &str, normalized: Value, preferred: &Value| {
        let project = json!({ "config": { "preferred-install": preferred } }).to_string();
        let mut lock: Value = serde_json::from_str(&lock()).unwrap();
        let package = &mut lock["packages"][2];
        assert_eq!(package["name"], "acme/two");
        package["version"] = json!(version);
        package["version_normalized"] = normalized;
        let lock = lock.to_string();
        let dirs = Dirs::new();
        let inputs = dirs.source(
            &[("composer.json", &project), ("composer.lock", &lock)],
            None,
        );
        // The version is in the output, so no output has the expected hash.
        dirs.realize(&deps(repository(false)), &inputs, get)
            .unwrap_err()
            .to_string()
    };
    let realize = |version: &str, preferred: &Value| realize_as(version, Value::Null, preferred);
    let auto = [json!("auto"), json!({ "acme/*": "auto" })];
    for version in [
        "1.0dev",
        "1.0.dev",
        "1.0-dev",
        "1.0.0-DEV",
        "1.0.0-dev+build",
        "1.0.0-RC1dev",
        "1.x-dev",
        "dev-main",
        "dev-main+x",
        "master",
        "trunk",
        "default",
    ] {
        for preferred in &auto {
            let error = realize(version, preferred);
            assert!(
                error.contains("has acme/two, whose source composer.json prefers"),
                "{version}: {error}"
            );
        }
        let error = realize(version, &json!("dist"));
        assert!(error.contains("hash mismatch"), "{version}: {error}");
    }
    for version in ["1.0+dev", "1.0+x-dev", "1.0-beta1", "2.0"] {
        for preferred in &auto {
            let error = realize(version, preferred);
            assert!(error.contains("hash mismatch"), "{version}: {error}");
        }
    }
    // Composer goes by the normalized version of a lockfile that has one.
    let (source, dist) = ("whose source composer.json prefers", "hash mismatch");
    for (version, normalized, reason) in [
        ("2.0", json!("dev-main"), source),
        ("2.0", json!("2.0.0.0-dev"), source),
        ("2.0", json!("2.0.0.0"), dist),
        ("2.0", json!(2), dist),
        ("dev-main", json!("1.0.0.0"), dist),
        ("dev-main", json!(2), source),
        ("dev-main", json!("9999999-dev"), source),
        ("2.0", json!("9999999-dev"), dist),
    ] {
        let error = realize_as(version, normalized.clone(), &auto[0]);
        assert!(error.contains(reason), "{version}, {normalized}: {error}");
    }
}

/// The directories that lead to a package count too.
#[test]
fn bounds_the_directories_of_packages() {
    let packages = |count: usize, depth: usize| {
        let packages: Vec<_> = (0..count)
            .map(|n| {
                json!({
                    "name": format!("acme/p{n}"),
                    "version": format!("dev-{}x", "x/".repeat(depth - 1)),
                    "dist": { "type": "zip", "url": ONE_URL, "reference": "1", "shasum": "" },
                    "type": "library",
                })
            })
            .collect();
        json!({ "packages": packages, "packages-dev": [], "plugin-api-version": "2.6.0" })
            .to_string()
    };
    let archives = |count: usize, url: &str| {
        let packages: Vec<_> = (0..count)
            .map(|n| {
                json!({
                    "name": format!("acme/p{n}"),
                    "version": "1",
                    "dist": { "type": "zip", "url": url },
                })
            })
            .collect();
        json!({ "packages": packages }).to_string()
    };
    let url = "https://example.invalid/";
    // Few bytes in the lockfile, and many with the package filled in.
    let name = format!("acme/{}", "p".repeat(250));
    let long_url = archives(1, &format!("{url}{}", "%package%".repeat(17)));
    let long_url = long_url.replace("acme/p0", &name);
    let long_version = archives(1, &format!("{url}{}", "%prettyVersion%".repeat(17)));
    let long_version = long_version.replace("\"1\"", &format!("\"{}\"", "1".repeat(255)));
    let long_name = packages(1, 1).replace("acme/p0", &format!("acme/{}", "p".repeat(251)));
    for (lock, reason) in [
        (packages(4_000, 100), "too many files and directories"),
        (
            packages(1, 127),
            "a version of acme/p0 with more than 255 bytes",
        ),
        (long_name, "a package name with more than 255 bytes"),
        (long_url, "with more than 4096 bytes"),
        (long_version, "with more than 4096 bytes"),
        (
            archives(1, &format!("{url}{}", "a".repeat(4096))),
            "a URL of acme/p0 with more than 4096 bytes",
        ),
        (archives(10_001, url), "more than 10000 packages"),
    ] {
        let dirs = Dirs::new();
        let inputs = dirs.inputs(&lock, None);
        let error = dirs
            .realize(&deps(repository(false)), &inputs, no_download)
            .unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    }
}

/// A URL of the longest size is requested.
#[test]
fn accepts_long_urls_of_archives() {
    let url = format!("https://example.invalid/{}", "a".repeat(4096 - 24));
    assert_eq!(url.len(), 4096);
    let dirs = Dirs::new();
    let inputs = dirs.inputs(&lock().replace(TWO_URL, &url), None);
    let result = dirs.realize(&deps(repository(false)), &inputs, get);
    assert!(matches!(result, Err(BuildError::Fetch { url: requested, .. }) if requested == url));
}

#[test]
fn no_error_shows_the_secret_in_the_url_of_a_package() {
    let drv = deps(repository(false));
    for url in secrets::urls("php.example.invalid/two.zip") {
        for lock in [
            lock().replace(TWO_URL, &url),
            lock().replace(TWO_URL, &format!("{url}%version%")),
        ] {
            let dirs = Dirs::new();
            let inputs = dirs.inputs(&lock, None);
            let error = dirs
                .realize(&drv, &inputs, |requested| match requested {
                    ONE_URL => get(requested),
                    requested => secrets::refuse(requested),
                })
                .unwrap_err();
            // The host of a malformed URL is not certain.
            let text = error.to_string();
            let hosts = ["example.invalid", "https://user:***/***", "https://***\""];
            assert!(hosts.iter().any(|host| text.contains(host)), "{error}");
            secrets::check(&error, &url);
            // Composer may ask for a URL with a query. Its archive is bad then.
            let error = dirs
                .realize(&drv, &inputs, |requested| match requested {
                    ONE_URL => get(requested),
                    _ => Ok(Cursor::new(b"tampered".to_vec())),
                })
                .unwrap_err();
            secrets::check(&error, &url);
        }
    }
}
