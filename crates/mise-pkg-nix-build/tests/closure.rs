//! Substitute or build a synthetic flake closure against a fake, signed
//! binary cache.
#![cfg(target_os = "linux")]

#[path = "closure/develop.rs"]
mod develop;
#[path = "closure/directory.rs"]
mod directory;
#[path = "closure/fixed_nars.rs"]
mod fixed_nars;
#[path = "closure/go_proxy.rs"]
mod go_proxy;
#[path = "closure/go_vendor.rs"]
mod go_vendor;
#[path = "closure/multi.rs"]
mod multi;
#[path = "closure/program.rs"]
mod program;
#[path = "closure/replay.rs"]
mod replay;
#[path = "closure/shallow.rs"]
mod shallow;

use base64::prelude::*;
use ed25519_dalek::{Signer, SigningKey};
use mise_pkg_nix_build::{
    BuildCache, BuildError, BuildGraph, ClosurePlan, Fetcher, Origin, StoreInputs,
};
use mise_pkg_nix_eval::verified::{ClosureDerivation, FlakeClosure};
use mise_pkg_store::Client;
use mise_pkg_store::derivation::FixedHash;
use mise_pkg_store::identity::FixedOutput;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{self, Cursor};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const BUSYBOX: &str = "/nix/store/11111111111111111111111111111111-busybox";
const BUILDER: &str = "/nix/store/22222222222222222222222222222222-builder.sh";
const BOOT: &str = "/nix/store/33333333333333333333333333333333-boot.sh";
const STDENV: &str = "/nix/store/44444444444444444444444444444444-stdenv";
const TOOL: &str = "/nix/store/66666666666666666666666666666666-tool";
const OUT: &str = "/nix/store/77777777777777777777777777777777-hello";
const BUSYBOX_DRV: &str = "/nix/store/88888888888888888888888888888888-busybox.drv";
const STDENV_DRV: &str = "/nix/store/99999999999999999999999999999999-stdenv.drv";
const SRC_DRV: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-src.txt.drv";
const TOOL_DRV: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool.drv";
const ROOT_DRV: &str = "/nix/store/cccccccccccccccccccccccccccccccc-hello.drv";
const SRC_TEXT: &[u8] = b"fetched source\n";
const SRC_URL: &str = "https://example.invalid/src.txt";
/// Another `fetchurl` of the same name and hash from a different URL, so the
/// same output path.
const SRC2_DRV: &str = "/nix/store/ffffffffffffffffffffffffffffffff-src.txt.drv";
const SRC2_URL: &str = "https://other.invalid/src.txt";
const MIRRORS: &str = "/nix/store/dddddddddddddddddddddddddddddddd-mirrors-list";

/// The fixed output's path follows from its pinned hash, as in Nix.
static SRC: LazyLock<String> = LazyLock::new(|| {
    FixedOutput::from_hash("src.txt", FixedHash::Flat(Sha256::digest(SRC_TEXT).into()))
        .unwrap()
        .path
});

fn src() -> &'static str {
    &SRC
}

/// One builder for the tool and the package, run by the cached BusyBox.
const SCRIPT: &str = r#"set -eu
bin=/nix/store/11111111111111111111111111111111-busybox/bin
$bin/mkdir -p "$out/bin"
case "$role" in
tool)
  printf '#!%s/sh\necho "tool says $1"\n' "$bin" > "$out/bin/tool"
  $bin/chmod +x "$out/bin/tool"
  ;;
package)
  $bin/mkdir -p "$out/share"
  IFS= read -r line < "$stdenv/setup"
  printf '%s\n' "$line" > "$out/share/setup"
  IFS= read -r line < "$src"
  printf '%s\n' "$line" > "$out/share/src"
  if [ -n "${keep_src:-}" ]; then printf '%s\n' "$src" > "$out/share/src-path"; fi
  /bin/sh -c 'echo sandbox-sh' > "$out/share/sh"
  printf '#!%s/sh\nexec %s/bin/tool "$@"\n' "$bin" "$tool" > "$out/bin/hello"
  $bin/chmod +x "$out/bin/hello"
  ;;
esac
"#;

fn base(path: &str) -> &str {
    &path["/nix/store/".len()..]
}

enum Node {
    File(Vec<u8>, bool),
    Dir(Vec<(&'static str, Node)>),
    Link(&'static str),
}

fn token(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
    out.resize(out.len().next_multiple_of(8), 0);
}

fn encode(out: &mut Vec<u8>, node: &Node) {
    token(out, b"(");
    token(out, b"type");
    match node {
        Node::File(contents, executable) => {
            token(out, b"regular");
            if *executable {
                token(out, b"executable");
                token(out, b"");
            }
            token(out, b"contents");
            token(out, contents);
        }
        Node::Dir(entries) => {
            token(out, b"directory");
            let mut entries: Vec<_> = entries.iter().collect();
            entries.sort_by_key(|(name, _)| *name);
            for (name, child) in entries {
                token(out, b"entry");
                token(out, b"(");
                token(out, b"name");
                token(out, name.as_bytes());
                token(out, b"node");
                encode(out, child);
                token(out, b")");
            }
        }
        Node::Link(target) => {
            token(out, b"symlink");
            token(out, b"target");
            token(out, target.as_bytes());
        }
    }
    token(out, b")");
}

fn nix32(digest: &[u8]) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let len = (digest.len() * 8).div_ceil(5);
    (0..len)
        .rev()
        .map(|n| {
            let (byte, bit) = (n * 5 / 8, n * 5 % 8);
            let low = u16::from(digest[byte]) >> bit;
            let high = digest
                .get(byte + 1)
                .map_or(0, |b| u16::from(*b) << (8 - bit));
            ALPHABET[usize::from((low | high) & 31)] as char
        })
        .collect()
}

/// A signed cache in memory that records every request. Absent keys are
/// definite misses.
struct FakeCache {
    key: SigningKey,
    files: HashMap<String, Vec<u8>>,
    requests: RefCell<Vec<String>>,
}

impl FakeCache {
    fn new() -> Self {
        Self {
            key: SigningKey::from_bytes(&[7; 32]),
            files: HashMap::new(),
            requests: RefCell::default(),
        }
    }

    fn client(&self) -> Client {
        let public = BASE64_STANDARD.encode(self.key.verifying_key().as_bytes());
        Client::new(&format!("test:{public}")).unwrap()
    }

    fn add(&mut self, store_path: &str, node: Node, references: &[&str]) {
        let mut nar = Vec::new();
        token(&mut nar, b"nix-archive-1");
        encode(&mut nar, &node);
        self.add_nar(store_path, nar, references);
    }

    fn add_nar(&mut self, store_path: &str, nar: Vec<u8>, references: &[&str]) {
        let nar_hash = format!("sha256:{}", nix32(&Sha256::digest(&nar)));
        let mut references: Vec<_> = references.to_vec();
        references.sort_unstable();
        let fingerprint = format!(
            "1;{store_path};{nar_hash};{};{}",
            nar.len(),
            references.join(",")
        );
        let url = format!("nar/{}.nar", &nar_hash[7..]);
        let names: Vec<_> = references.iter().map(|r| base(r)).collect();
        let narinfo = format!(
            "StorePath: {store_path}\nURL: {url}\nCompression: none\nFileHash: {nar_hash}\n\
             FileSize: {size}\nNarHash: {nar_hash}\nNarSize: {size}\nReferences: {refs}\n\
             Sig: test:{sig}\n",
            size = nar.len(),
            refs = names.join(" "),
            sig = BASE64_STANDARD.encode(self.key.sign(fingerprint.as_bytes()).to_bytes()),
        );
        self.files
            .insert(narinfo_key(store_path), narinfo.into_bytes());
        self.files.insert(url, nar);
    }

    fn fetch(&self, key: &str) -> io::Result<Cursor<Vec<u8>>> {
        self.requests.borrow_mut().push(key.to_owned());
        self.files
            .get(key)
            .map(|bytes| Cursor::new(bytes.clone()))
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    fn requested(&self, store_path: &str) -> bool {
        self.requests.borrow().contains(&narinfo_key(store_path))
    }
}

fn narinfo_key(store_path: &str) -> String {
    format!("{}.narinfo", &base(store_path)[..32])
}

/// The objects every case may have in its cache.
fn populate(cache: &mut FakeCache, shell: &[u8], wanted: &[&str]) {
    let has = |path: &str| wanted.contains(&path);
    if has(BUSYBOX) {
        let mut bin = vec![("sh", Node::File(shell.to_vec(), true))];
        for applet in ["mkdir", "chmod"] {
            bin.push((applet, Node::Link("sh")));
        }
        cache.add(BUSYBOX, Node::Dir(vec![("bin", Node::Dir(bin))]), &[]);
    }
    if has(BUILDER) {
        // Sources keep no references here, so the miss cases can reach
        // the sandbox shell check without BusyBox in the cache.
        cache.add(BUILDER, Node::File(SCRIPT.into(), false), &[]);
    }
    if has(BOOT) {
        cache.add(BOOT, Node::File(b"exit 1\n".to_vec(), false), &[]);
    }
    if has(STDENV) {
        let setup = Node::File(b"stdenv setup\n".to_vec(), false);
        cache.add(STDENV, Node::Dir(vec![("setup", setup)]), &[BUSYBOX]);
    }
    if has(src()) {
        cache.add(src(), Node::File(SRC_TEXT.to_vec(), false), &[]);
    }
    if has(TOOL) {
        let tool = Node::File(format!("#!{BUSYBOX}/bin/sh\necho cached\n").into(), true);
        let bin = Node::Dir(vec![("tool", tool)]);
        cache.add(TOOL, Node::Dir(vec![("bin", bin)]), &[BUSYBOX]);
    }
    if has(OUT) {
        let hello = Node::File(format!("#!{BUSYBOX}/bin/sh\necho cached\n").into(), true);
        let bin = Node::Dir(vec![("hello", hello)]);
        cache.add(OUT, Node::Dir(vec![("bin", bin)]), &[BUSYBOX]);
    }
}

fn derivation(name: &str, output: Option<&str>, env: Value, drvs: &[&str], srcs: &[&str]) -> Value {
    let system = format!("{}-linux", std::env::consts::ARCH);
    let builder = format!("{BUSYBOX}/bin/sh");
    let mut full_env = json!({ "builder": builder, "name": name, "system": system });
    full_env
        .as_object_mut()
        .unwrap()
        .extend(env.as_object().unwrap().clone());
    let outputs = match output {
        Some(path) => {
            full_env["out"] = json!(path);
            json!({ "out": { "path": base(path) } })
        }
        None => {
            let sri = format!(
                "sha256-{}",
                BASE64_STANDARD.encode(Sha256::digest(SRC_TEXT))
            );
            json!({ "out": { "hash": sri, "method": "flat" } })
        }
    };
    let drvs: serde_json::Map<_, _> = drvs
        .iter()
        .map(|drv| {
            (
                base(drv).to_owned(),
                json!({ "outputs": ["out"], "dynamicOutputs": {} }),
            )
        })
        .collect();
    json!({
        "version": 4,
        "name": name,
        "system": system,
        "builder": builder,
        "args": [BUILDER],
        "env": full_env,
        "inputs": { "srcs": srcs.iter().map(|s| base(s)).collect::<Vec<_>>(), "drvs": drvs },
        "outputs": outputs,
    })
}

/// The source: nixpkgs' `fetchurl` of [SRC_URL], pinned to [SRC_TEXT]. Its
/// builder would need BusyBox, but it is never run.
fn fetchurl() -> Value {
    let mut drv = derivation(
        "src.txt",
        None,
        json!({ "out": src() }),
        &[BUSYBOX_DRV],
        &[],
    );
    drv["structuredAttrs"] = json!({ "urls": [SRC_URL], "outputHashMode": "flat" });
    drv
}

/// hello <- tool, stdenv, src (fixed output), busybox; stdenv and tool
/// <- busybox; busybox <- a bootstrap source.
fn closure() -> FlakeClosure {
    let entry = |output: &str, json: Value| ClosureDerivation {
        outputs: BTreeMap::from([("out".to_owned(), output.to_owned())]),
        json,
    };
    let mut busybox = derivation("busybox", Some(BUSYBOX), json!({}), &[], &[BOOT]);
    busybox["builder"] = json!(BOOT);
    busybox["env"]["builder"] = busybox["builder"].clone();
    let derivations = BTreeMap::from([
        (BUSYBOX_DRV.to_owned(), entry(BUSYBOX, busybox)),
        (
            STDENV_DRV.to_owned(),
            entry(
                STDENV,
                derivation(
                    "stdenv",
                    Some(STDENV),
                    json!({ "shell": format!("{BUSYBOX}/bin/sh") }),
                    &[BUSYBOX_DRV],
                    &[BUILDER],
                ),
            ),
        ),
        (SRC_DRV.to_owned(), entry(src(), fetchurl())),
        (
            TOOL_DRV.to_owned(),
            entry(
                TOOL,
                derivation(
                    "tool",
                    Some(TOOL),
                    json!({ "role": "tool" }),
                    &[BUSYBOX_DRV],
                    &[BUILDER],
                ),
            ),
        ),
        (
            ROOT_DRV.to_owned(),
            entry(
                OUT,
                derivation(
                    "hello",
                    Some(OUT),
                    json!({ "role": "package", "stdenv": STDENV, "tool": TOOL, "src": src() }),
                    &[BUSYBOX_DRV, STDENV_DRV, SRC_DRV, TOOL_DRV],
                    &[BUILDER],
                ),
            ),
        ),
    ]);
    FlakeClosure {
        attribute: "packages.x86_64-linux.default".into(),
        drv_path: ROOT_DRV.into(),
        output_name: Some("out".into()),
        derivations,
        sources: [BUILDER, BOOT].map(String::from).into(),
        generated_sources: BTreeMap::new(),
        imported_outputs: BTreeSet::new(),
    }
}

struct Dirs {
    _tmp: tempfile::TempDir,
    store: PathBuf,
    builds: PathBuf,
    prefix: PathBuf,
}

impl Dirs {
    fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let [store, builds, prefix] = ["store", "builds", "p"].map(|name| {
            let path = root.join(name);
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            path
        });
        Self {
            _tmp: tmp,
            store,
            builds,
            prefix,
        }
    }

    fn plan(&self, cache: &FakeCache) -> Result<ClosurePlan, BuildError> {
        self.plan_closure(&closure(), cache)
    }

    fn plan_closure(
        &self,
        closure: &FlakeClosure,
        cache: &FakeCache,
    ) -> Result<ClosurePlan, BuildError> {
        ClosurePlan::new(
            closure,
            Some("out"),
            &cache.client(),
            &self.store,
            &self.builds,
            |key| cache.fetch(key),
        )
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        // Cached objects are sealed read-only.
        let mut stack = vec![self.store.clone(), self.builds.clone()];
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

fn store_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> BTreeSet<&'a str> {
    paths.into_iter().collect()
}

#[test]
fn a_signed_transitive_reference_cannot_replace_an_evaluated_import() {
    let mut selected = closure();
    let imported = "/nix/store/12345678901234567890123456789012-generated";
    selected.imported_outputs.insert(imported.into());
    for root in [TOOL, OUT] {
        let mut cache = FakeCache::new();
        populate(&mut cache, b"", &[BUILDER, BOOT, STDENV, src(), root]);
        // Both cached paths refer to BUSYBOX, which in turn introduces
        // the imported path. Neither reference is a derivation edge.
        cache.add(BUSYBOX, Node::File(b"shell".to_vec(), true), &[imported]);
        cache.add(imported, Node::File(b"different".to_vec(), false), &[]);
        let dirs = Dirs::new();
        assert!(matches!(dirs.plan_closure(&selected, &cache),
            Err(BuildError::Unsupported(reason)) if reason.contains(imported)));
        for path in [root, BUSYBOX, imported] {
            assert!(!dirs.store.join(base(path)).try_exists().unwrap(), "{path}");
        }
    }
}

#[test]
fn cache_hit_installs_the_package_without_looking_at_its_inputs() {
    let mut cache = FakeCache::new();
    let everything = [BUSYBOX, BUILDER, BOOT, STDENV, src(), TOOL, OUT];
    populate(&mut cache, b"#!/not/executed\n", &everything);
    let dirs = Dirs::new();
    let plan = dirs.plan(&cache).unwrap();
    assert!(plan.builds().is_empty());
    assert_eq!(plan.store_path(), OUT);
    assert_eq!(plan.cached().len(), 1);
    assert_eq!(
        (
            plan.cached()[0].drv.as_str(),
            plan.cached()[0].store_path.as_str()
        ),
        (ROOT_DRV, OUT)
    );
    // Only the package and its runtime closure, never its build inputs.
    assert_eq!(
        store_paths(plan.objects().map(|o| o.store_path.as_str())),
        store_paths([OUT, BUSYBOX])
    );
    for input in [TOOL, STDENV, src(), BUILDER] {
        assert!(!cache.requested(input), "{input} was looked up");
    }

    // Nothing to build, so this needs no sandbox.
    let report = plan
        .execute_trusted(
            &mut BuildCache::default(),
            no_upstream,
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    assert!(report.built.is_empty());
    assert!(report.fetched.is_empty());
    assert_eq!(report.relocation.objects[0].source.store_path, OUT);
    assert_eq!(
        report.origins,
        BTreeMap::from([(OUT.into(), Origin::Cache), (BUSYBOX.into(), Origin::Cache)])
    );
    let hello = report.relocation.objects[0].path.join("bin/hello");
    let busybox = &report.relocation.objects[1].path;
    assert_eq!(
        fs::read_to_string(hello).unwrap(),
        format!("#!{}/bin/sh\necho cached\n", busybox.display())
    );
}

/// An upstream for plans that fetch nothing.
fn no_upstream(url: &str) -> io::Result<Cursor<Vec<u8>>> {
    panic!("unexpected download of {url}")
}

/// A fake upstream serving `body` at `url`, recording every request.
struct Upstream {
    url: &'static str,
    body: Vec<u8>,
    requests: RefCell<Vec<String>>,
}

impl Upstream {
    fn new(url: &'static str, body: &[u8]) -> Self {
        Self {
            url,
            body: body.to_vec(),
            requests: RefCell::default(),
        }
    }

    fn get(&self, url: &str) -> io::Result<Cursor<Vec<u8>>> {
        self.requests.borrow_mut().push(url.to_owned());
        if url == self.url {
            Ok(Cursor::new(self.body.clone()))
        } else {
            Err(io::ErrorKind::NotFound.into())
        }
    }

    fn requested(&self) -> Vec<String> {
        self.requests.borrow().clone()
    }
}

#[test]
fn cache_miss_fails_clearly_before_anything_runs() {
    // Nothing cached: the source can be fetched, but local builds still
    // need their own sources.
    let cache = FakeCache::new();
    let dirs = Dirs::new();
    let error = dirs.plan(&cache).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.starts_with("source ") && m.contains("binary cache")),
        "{error}"
    );
    // The fixed output's builder never runs, so its inputs are not needed.
    assert!(cache.requested(src()));
    assert!(!cache.requested(BOOT));

    // Every derivation output missing, BusyBox included, leaves no /bin/sh.
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[src(), BUILDER, BOOT]);
    let error = dirs.plan(&cache).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains("/bin/sh") && m.contains(BUSYBOX)),
        "{error}"
    );
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
}

#[test]
fn mixed_cache_builds_only_what_it_cannot_substitute() {
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, src()]);
    let dirs = Dirs::new();
    let plan = dirs.plan(&cache).unwrap();
    assert_eq!(plan.builds(), [TOOL_DRV, ROOT_DRV]);
    let cached: BTreeMap<_, _> = plan
        .cached()
        .iter()
        .map(|c| (c.drv.as_str(), c.store_path.as_str()))
        .collect();
    assert_eq!(
        cached,
        BTreeMap::from([
            (BUSYBOX_DRV, BUSYBOX),
            (STDENV_DRV, STDENV),
            (SRC_DRV, src())
        ])
    );
    // A cached output's own build inputs are never needed.
    assert!(!cache.requested(BOOT));
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
}

/// The fixture with the package also using [SRC2_DRV].
fn with_second_source() -> FlakeClosure {
    let mut closure = closure();
    let mut second = fetchurl();
    second["structuredAttrs"]["urls"] = json!([SRC2_URL]);
    closure.derivations.insert(
        SRC2_DRV.into(),
        ClosureDerivation {
            outputs: BTreeMap::from([("out".to_owned(), src().to_owned())]),
            json: second,
        },
    );
    let root = &mut closure.derivations.get_mut(ROOT_DRV).unwrap().json;
    root["inputs"]["drvs"][base(SRC2_DRV)] = json!({ "outputs": ["out"], "dynamicOutputs": {} });
    closure
}

/// The fixture with the source derivation's JSON changed by `edit`.
fn with_source(edit: impl FnOnce(&mut Value)) -> FlakeClosure {
    let mut closure = closure();
    edit(&mut closure.derivations.get_mut(SRC_DRV).unwrap().json);
    closure
}

#[test]
fn uncached_fixed_outputs_are_fetched_instead_of_built() {
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let dirs = Dirs::new();
    let plan = dirs.plan(&cache).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    assert_eq!(plan.builds(), [ROOT_DRV]);
    // The cache is asked first. The fixed output's builder never runs, so
    // BusyBox's own inputs are never looked up for it.
    assert!(cache.requested(src()));
    assert!(!cache.requested(BOOT));
    assert!(!plan.cached().iter().any(|c| c.drv == SRC_DRV));
    assert!(!plan.objects().any(|o| o.store_path == src()));
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);

    // A download that does not match the pinned hash fails closed before
    // the package is built, and the binary cache is not asked again.
    let lookups = cache.requests.borrow().len();
    let upstream = Upstream::new(SRC_URL, b"tampered source\n");
    let error = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url| upstream.get(url),
            &dirs.prefix,
            &dirs.prefix,
        )
        .err()
        .unwrap();
    assert!(
        matches!(&error, BuildError::Fixed { drv, reason } if drv == base(SRC_DRV) && reason.contains("hash mismatch")),
        "{error}"
    );
    assert_eq!(upstream.requested(), [SRC_URL]);
    assert_eq!(cache.requests.borrow().len(), lookups);
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
    assert_eq!(dirs.prefix.read_dir().unwrap().count(), 0);
}

#[test]
fn mirror_urls_need_the_mirrors_list_from_the_cache() {
    let closure = with_source(|drv| {
        drv["inputs"]["srcs"] = json!([base(MIRRORS)]);
        drv["structuredAttrs"]["urls"] = json!(["mirror://demo/src.txt"]);
        drv["structuredAttrs"]["mirrorsListFile"] = json!(MIRRORS);
    });
    let dirs = Dirs::new();
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let error = dirs.plan_closure(&closure, &cache).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains(MIRRORS) && m.contains(SRC_DRV)),
        "{error}"
    );

    // An unreadable list names the derivation that needs it.
    let mut bad = FakeCache::new();
    populate(&mut bad, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    bad.add(MIRRORS, Node::File(b"\xff\n".to_vec(), false), &[]);
    let error = Dirs::new().plan_closure(&closure, &bad).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains(MIRRORS) && m.contains(SRC_DRV)),
        "{error}"
    );

    let list = b"declare -a _mirror_demo=(https://mirror.invalid/pub/)\n";
    cache.add(MIRRORS, Node::File(list.to_vec(), false), &[]);
    let plan = dirs.plan_closure(&closure, &cache).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    assert!(plan.objects().any(|o| o.store_path == MIRRORS));
    // The list resolves the URL. The tampered body still fails the hash.
    let upstream = Upstream::new("https://mirror.invalid/pub/src.txt", b"tampered\n");
    let error = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url| upstream.get(url),
            &dirs.prefix,
            &dirs.prefix,
        )
        .err()
        .unwrap();
    assert!(matches!(&error, BuildError::Fixed { .. }), "{error}");
    assert_eq!(upstream.requested(), ["https://mirror.invalid/pub/src.txt"]);
}

#[test]
fn malformed_fixed_output_inputs_name_the_derivation() {
    let closure = with_source(|drv| drv["inputs"]["srcs"] = json!(["bad"]));
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let error = Dirs::new().plan_closure(&closure, &cache).err().unwrap();
    assert!(
        matches!(&error, BuildError::Invalid(m) if m.contains(base(SRC_DRV)) && m.contains("bad")),
        "{error}"
    );
}

#[test]
fn unparsable_fixed_output_fields_name_the_derivation() {
    let closure = with_source(|drv| drv["outputs"]["out"]["hash"] = json!(1));
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let error = Dirs::new().plan_closure(&closure, &cache).err().unwrap();
    assert!(
        matches!(&error, BuildError::DerivationJson { drv, .. } if drv == base(SRC_DRV)),
        "{error}"
    );
    // The parser's error stays the cause.
    let source = std::error::Error::source(&error).unwrap();
    assert!(source.is::<serde_json::Error>(), "{source}");
}

#[test]
fn fixed_outputs_must_declare_their_pinned_path() {
    let mut closure = with_source(|_| {});
    let declared = "/nix/store/gggggggggggggggggggggggggggggggg-src.txt";
    closure
        .derivations
        .get_mut(SRC_DRV)
        .unwrap()
        .outputs
        .insert("out".into(), declared.into());
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let error = Dirs::new().plan_closure(&closure, &cache).err().unwrap();
    assert!(
        matches!(&error, BuildError::Invalid(m) if m.contains(base(SRC_DRV)) && m.contains(declared)),
        "{error}"
    );
}

#[test]
fn an_empty_url_port_means_the_default() {
    let url = "https://example.invalid:/src.txt";
    let closure = with_source(|drv| drv["structuredAttrs"]["urls"] = json!([url]));
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &cache).unwrap();
    let upstream = Upstream::new(url, b"tampered\n");
    let error = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url| upstream.get(url),
            &dirs.prefix,
            &dirs.prefix,
        )
        .err()
        .unwrap();
    assert!(matches!(&error, BuildError::Fixed { .. }), "{error}");
    assert_eq!(upstream.requested(), [url]);
}

#[test]
fn unsupported_fixed_output_fetchers_name_the_derivation() {
    let unsupported: [fn(&mut Value); 3] = [
        // Not a fetchurl at all.
        |drv| {
            drv.as_object_mut().unwrap().remove("structuredAttrs");
        },
        // A postFetch script could change the output.
        |drv| drv["structuredAttrs"]["postFetch"] = json!("rm -rf $out"),
        // Extra curl options could change the response.
        |drv| drv["structuredAttrs"]["curlOpts"] = json!("-k"),
    ];
    for edit in unsupported {
        let closure = with_source(edit);
        let dirs = Dirs::new();
        let mut cache = FakeCache::new();
        populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
        let error = dirs.plan_closure(&closure, &cache).err().unwrap();
        assert!(
            matches!(&error, BuildError::Unsupported(m) if m.contains("fixed-output") && m.contains(SRC_DRV)),
            "{error}"
        );
        assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);

        // The cache still substitutes it.
        populate(&mut cache, b"", &[src()]);
        let plan = dirs.plan_closure(&closure, &cache).unwrap();
        assert!(plan.fetches().is_empty());
        assert_eq!(plan.builds(), [ROOT_DRV]);
    }
}

#[test]
fn fixed_outputs_report_where_their_bytes_came_from() {
    // The package is the fixed output itself, so nothing needs a sandbox.
    let mut closure = closure();
    closure.drv_path = SRC_DRV.into();
    let empty = FakeCache::new();

    // Downloaded now: fetched, and relocated as such.
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &empty).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    assert!(plan.builds().is_empty());
    let upstream = Upstream::new(SRC_URL, SRC_TEXT);
    let report = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url| upstream.get(url),
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    let fetched: Vec<_> = report.fetched.iter().map(|f| f.drv.as_str()).collect();
    assert_eq!(fetched, [SRC_DRV]);
    assert!(report.cached.is_empty() && report.built.is_empty());
    assert_eq!(
        report.origins,
        BTreeMap::from([(src().to_owned(), Origin::Fetched)])
    );
    assert_eq!(
        fs::read(&report.relocation.objects[0].path).unwrap(),
        SRC_TEXT
    );

    // Realized earlier from a signed binary cache into the same builds
    // directory and BuildCache: the reused receipt keeps its cache origin.
    let dirs = Dirs::new();
    let mut signed = FakeCache::new();
    populate(&mut signed, b"", &[src()]);
    let client = signed.client();
    let document = json!({
        "version": 4,
        "derivations": { base(SRC_DRV): closure.derivations[SRC_DRV].json },
    });
    let graph = BuildGraph::from_json(
        &serde_json::to_vec(&document).unwrap(),
        base(SRC_DRV),
        &dirs.builds,
        &StoreInputs::default(),
    )
    .unwrap();
    let mut builds = BuildCache::default();
    let mut fetcher = Fetcher::new(no_upstream).with_binary_cache(&client, |key| signed.fetch(key));
    graph
        .execute_trusted_with_fetcher(&mut builds, &mut fetcher)
        .unwrap();
    let plan = dirs.plan_closure(&closure, &empty).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    let report = plan
        .execute_trusted(&mut builds, no_upstream, &dirs.prefix, &dirs.prefix)
        .unwrap();
    assert!(report.fetched.is_empty());
    let cached: Vec<_> = report
        .cached
        .iter()
        .map(|c| (c.drv.as_str(), c.store_path.as_str()))
        .collect();
    assert_eq!(cached, [(SRC_DRV, src())]);
    assert_eq!(
        report.origins,
        BTreeMap::from([(src().to_owned(), Origin::Cache)])
    );
}

#[test]
fn fixed_outputs_with_one_path_are_fetched_once() {
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&with_second_source(), &cache).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    assert_eq!(plan.builds(), [ROOT_DRV]);
    // One download serves both derivations, and it is still hash-checked.
    let upstream = Upstream::new(SRC_URL, b"tampered source\n");
    let error = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url| upstream.get(url),
            &dirs.prefix,
            &dirs.prefix,
        )
        .err()
        .unwrap();
    assert!(matches!(&error, BuildError::Fixed { .. }), "{error}");
    assert_eq!(upstream.requested(), [SRC_URL]);

    // Prefer a supported fetcher, even for the root.
    let dirs = Dirs::new();
    let closure = with_second_source();
    let mut unsupported = closure.derivations[SRC_DRV].json.clone();
    unsupported
        .as_object_mut()
        .unwrap()
        .remove("structuredAttrs");
    let document = json!({
        "version": 4,
        "derivations": {
            base(SRC_DRV): unsupported,
            base(SRC2_DRV): closure.derivations[SRC2_DRV].json,
        },
    });
    let graph = BuildGraph::from_json(
        &serde_json::to_vec(&document).unwrap(),
        base(SRC_DRV),
        &dirs.builds,
        &StoreInputs::default(),
    )
    .unwrap();
    assert_eq!(graph.order().collect::<Vec<_>>(), [base(SRC2_DRV)]);
    let upstream = Upstream::new(SRC2_URL, SRC_TEXT);
    let output = graph
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|url: &str| upstream.get(url)),
        )
        .unwrap();
    assert_eq!(output["out"].object.store_path, src());
    assert_eq!(upstream.requested(), [SRC2_URL]);

    // Ordinary builds sharing an output are still ambiguous.
    let tool = &closure.derivations[TOOL_DRV].json;
    let mut twin = tool.clone();
    twin["env"]["role"] = json!("twin");
    let document = json!({
        "version": 4,
        "derivations": { base(TOOL_DRV): tool, "gggggggggggggggggggggggggggggggg-tool.drv": twin },
    });
    let error = BuildGraph::from_json(
        &serde_json::to_vec(&document).unwrap(),
        base(TOOL_DRV),
        &dirs.builds,
        &StoreInputs::default(),
    )
    .err()
    .unwrap();
    assert!(
        matches!(&error, BuildError::Invalid(m) if m.contains("ambiguous")),
        "{error}"
    );
}

#[test]
fn a_usable_sibling_fetches_a_shared_fixed_output() {
    let with_first = |edit: fn(&mut Value)| {
        let mut closure = with_second_source();
        edit(&mut closure.derivations.get_mut(SRC_DRV).unwrap().json);
        closure
    };
    let unsupported: fn(&mut Value) = |drv| {
        drv.as_object_mut().unwrap().remove("structuredAttrs");
    };
    let uncached_mirrors: fn(&mut Value) = |drv| {
        drv["inputs"]["srcs"] = json!([base(MIRRORS)]);
        drv["structuredAttrs"]["urls"] = json!(["mirror://demo/src.txt"]);
        drv["structuredAttrs"]["mirrorsListFile"] = json!(MIRRORS);
    };
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);

    // An unsupported fetcher, or a mirrors list missing from the cache, does
    // not stop a sibling with the same output from fetching it.
    let http_only: fn(&mut Value) = |drv| {
        drv["structuredAttrs"]["urls"] = json!(["http://example.invalid/src.txt"]);
    };
    // A port must be decimal, as a URL parser would reject the request.
    let bad_port: fn(&mut Value) = |drv| {
        drv["structuredAttrs"]["urls"] = json!(["https://example.invalid:abc/src.txt"]);
    };
    // A bracketed host must be an IPv6 address.
    let bad_ip: fn(&mut Value) = |drv| {
        drv["structuredAttrs"]["urls"] = json!(["https://[::::]/src.txt"]);
    };
    for edit in [unsupported, uncached_mirrors, http_only, bad_port, bad_ip] {
        let dirs = Dirs::new();
        let plan = dirs.plan_closure(&with_first(edit), &cache).unwrap();
        assert_eq!(plan.fetches(), [SRC2_DRV]);
        assert!(!plan.objects().any(|o| o.store_path == MIRRORS));
        let upstream = Upstream::new(SRC2_URL, b"tampered source\n");
        let error = plan
            .execute_trusted(
                &mut BuildCache::default(),
                |url| upstream.get(url),
                &dirs.prefix,
                &dirs.prefix,
            )
            .err()
            .unwrap();
        assert!(matches!(&error, BuildError::Fixed { .. }), "{error}");
        assert_eq!(upstream.requested(), [SRC2_URL]);
    }

    // BuildGraph makes the same choice when the first sibling's list is unbound.
    let dirs = Dirs::new();
    let closure = with_first(uncached_mirrors);
    let document = json!({
        "version": 4,
        "derivations": {
            base(SRC_DRV): closure.derivations[SRC_DRV].json,
            base(SRC2_DRV): closure.derivations[SRC2_DRV].json,
        },
    });
    let graph = BuildGraph::from_json(
        &serde_json::to_vec(&document).unwrap(),
        base(SRC_DRV),
        &dirs.builds,
        &StoreInputs::default(),
    )
    .unwrap();
    assert_eq!(graph.order().collect::<Vec<_>>(), [base(SRC2_DRV)]);

    // A cached mirrors list that expands only to plain HTTP leaves the first
    // sibling with nothing to download, so planning and BuildGraph both use
    // the second.
    let mut http_cache = FakeCache::new();
    populate(&mut http_cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let list = b"declare -a _mirror_demo=(http://mirror.invalid/pub/)\n";
    http_cache.add(MIRRORS, Node::File(list.to_vec(), false), &[]);
    let dirs = Dirs::new();
    let plan = dirs
        .plan_closure(&with_first(uncached_mirrors), &http_cache)
        .unwrap();
    assert_eq!(plan.fetches(), [SRC2_DRV]);
    let upstream = Upstream::new(SRC2_URL, b"tampered source\n");
    let error = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url| upstream.get(url),
            &dirs.prefix,
            &dirs.prefix,
        )
        .err()
        .unwrap();
    assert!(matches!(&error, BuildError::Fixed { .. }), "{error}");
    assert_eq!(upstream.requested(), [SRC2_URL]);
    let inputs = StoreInputs {
        objects: plan
            .objects()
            .filter(|o| o.store_path == MIRRORS)
            .cloned()
            .collect(),
        bindings: BTreeMap::from([(
            mise_pkg_nix_build::Input::Source(base(MIRRORS).into()),
            MIRRORS.into(),
        )]),
        sandbox_paths: Default::default(),
    };
    assert_eq!(inputs.objects.len(), 1);
    let graph = BuildGraph::from_json(
        &serde_json::to_vec(&document).unwrap(),
        base(SRC_DRV),
        &dirs.builds,
        &inputs,
    )
    .unwrap();
    assert_eq!(graph.order().collect::<Vec<_>>(), [base(SRC2_DRV)]);

    // So does a cached list that is not UTF-8 text, or is a directory.
    let lists = [
        Node::File(b"declare -a _mirror_demo=(\xff)\n".to_vec(), false),
        Node::Dir(vec![("file", Node::File(list.to_vec(), false))]),
    ];
    for node in lists {
        let mut cache = FakeCache::new();
        populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
        cache.add(MIRRORS, node, &[]);
        let plan = Dirs::new()
            .plan_closure(&with_first(uncached_mirrors), &cache)
            .unwrap();
        assert_eq!(plan.fetches(), [SRC2_DRV]);
    }

    // With none fetchable, BuildGraph picks a sibling whose inputs are bound,
    // here the unsupported one a binary cache can still supply, not one
    // whose mirrors list is missing.
    let mut closure = with_first(uncached_mirrors);
    unsupported(&mut closure.derivations.get_mut(SRC2_DRV).unwrap().json);
    let document = json!({
        "version": 4,
        "derivations": {
            base(SRC_DRV): closure.derivations[SRC_DRV].json,
            base(SRC2_DRV): closure.derivations[SRC2_DRV].json,
        },
    });
    let graph = BuildGraph::from_json(
        &serde_json::to_vec(&document).unwrap(),
        base(SRC_DRV),
        &Dirs::new().builds,
        &StoreInputs::default(),
    )
    .unwrap();
    assert_eq!(graph.order().collect::<Vec<_>>(), [base(SRC2_DRV)]);

    // With no usable sibling, the first reason is reported.
    let mut closure = with_first(unsupported);
    unsupported(&mut closure.derivations.get_mut(SRC2_DRV).unwrap().json);
    let error = Dirs::new().plan_closure(&closure, &cache).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains("fixed-output") && m.contains(SRC_DRV)),
        "{error}"
    );

    // A sibling BuildGraph cannot parse fails planning at once, even though
    // another could fetch the output, rather than when the graph is built.
    let unparsable: fn(&mut Value) = |drv| drv["outputs"]["out"]["method"] = json!("text");
    let dirs = Dirs::new();
    let error = dirs
        .plan_closure(&with_first(unparsable), &cache)
        .err()
        .unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains(SRC_DRV) && m.contains("output method text")),
        "{error}"
    );
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
}

#[test]
fn a_source_for_another_build_does_not_change_the_chosen_sibling() {
    // The package also reads a local source, and the first sibling names that
    // same source as its mirrors list. Planning skipped that sibling, as the
    // list is not in the cache, so the graph must not fetch through it, even
    // though the bound list would make it usable.
    let text = b"declare -a _mirror_demo=(https://mirror.invalid/pub/)\n";
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, &Node::File(text.to_vec(), false));
    let list =
        mise_pkg_store::identity::nar("mirrors-list", Sha256::digest(&nar).into(), &[]).unwrap();
    let mut closure = with_second_source();
    let first = &mut closure.derivations.get_mut(SRC_DRV).unwrap().json;
    first["inputs"]["srcs"] = json!([base(&list)]);
    first["structuredAttrs"]["urls"] = json!(["mirror://demo/src.txt"]);
    first["structuredAttrs"]["mirrorsListFile"] = json!(list);
    let root = &mut closure.derivations.get_mut(ROOT_DRV).unwrap().json;
    root["inputs"]["srcs"] = json!([base(BUILDER), base(&list)]);
    closure.sources.insert(list.clone());

    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let dirs = Dirs::new();
    let plan = ClosurePlan::with_sources(
        &closure,
        Some("out"),
        &cache.client(),
        &dirs.store,
        &dirs.builds,
        &BTreeMap::from([(list.clone(), nar.as_slice())]),
        |key| cache.fetch(key),
    )
    .unwrap();
    assert_eq!(plan.fetches(), [SRC2_DRV]);
    let upstream = Upstream::new(SRC2_URL, b"tampered source\n");
    let error = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url| upstream.get(url),
            &dirs.prefix,
            &dirs.prefix,
        )
        .err()
        .unwrap();
    // The chosen sibling's URL was fetched and hash-checked, not the list.
    assert!(
        matches!(&error, BuildError::Fixed { drv, .. } if drv == base(SRC2_DRV)),
        "{error}"
    );
    assert_eq!(upstream.requested(), [SRC2_URL]);
}

#[test]
fn dynamic_outputs_matter_only_for_local_builds() {
    let with_dynamic = || {
        let mut closure = closure();
        let tool = closure.derivations.get_mut(TOOL_DRV).unwrap();
        tool.json["inputs"]["drvs"][base(BUSYBOX_DRV)]["dynamicOutputs"] =
            json!({ "out": { "outputs": ["bin"], "dynamicOutputs": {} } });
        closure
    };
    let plan = |cache: &FakeCache, dirs: &Dirs| {
        ClosurePlan::new(
            &with_dynamic(),
            None,
            &cache.client(),
            &dirs.store,
            &dirs.builds,
            |key| cache.fetch(key),
        )
    };
    // The tool is cached, so its dynamic input never matters.
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, src(), TOOL]);
    let dirs = Dirs::new();
    assert_eq!(plan(&cache, &dirs).unwrap().builds(), [ROOT_DRV]);
    // Building it locally is unsupported.
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, src()]);
    let dirs = Dirs::new();
    let error = plan(&cache, &dirs).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains("dynamic outputs") && m.contains(TOOL_DRV)),
        "{error}"
    );
}

#[test]
fn cache_failures_fail_closed() {
    let everything = [BUSYBOX, BUILDER, BOOT, STDENV, src(), TOOL, OUT];
    let dirs = Dirs::new();

    // A transport failure is not a miss.
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &everything);
    let error = ClosurePlan::new(
        &closure(),
        None,
        &cache.client(),
        &dirs.store,
        &dirs.builds,
        |key| match key.ends_with(".narinfo") {
            true => Err(io::Error::from(io::ErrorKind::TimedOut)),
            false => cache.fetch(key),
        },
    )
    .err()
    .unwrap();
    assert!(matches!(error, BuildError::Fetch { .. }), "{error}");

    // So is a NotFound while reading a narinfo the transport returned.
    struct Broken;
    impl io::Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::NotFound.into())
        }
    }
    let error = ClosurePlan::new(
        &closure(),
        None,
        &cache.client(),
        &dirs.store,
        &dirs.builds,
        |key| match key.ends_with(".narinfo") {
            true => Ok(Box::new(Broken) as Box<dyn io::Read>),
            false => Ok(Box::new(cache.fetch(key)?)),
        },
    )
    .err()
    .unwrap();
    assert!(matches!(error, BuildError::Fetch { .. }), "{error}");

    // Only a definite miss lets a fixed output be fetched.
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let error = ClosurePlan::new(
        &closure(),
        Some("out"),
        &cache.client(),
        &dirs.store,
        &dirs.builds,
        |key| match key == narinfo_key(src()) {
            true => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            false => cache.fetch(key),
        },
    )
    .err()
    .unwrap();
    assert!(
        matches!(&error, BuildError::Fetch { url, .. } if *url == narinfo_key(src())),
        "{error}"
    );

    // A cached package whose reference is missing cannot be built instead.
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[OUT]);
    let error = dirs.plan(&cache).err().unwrap();
    assert!(matches!(error, BuildError::Cache(_)), "{error}");

    // Nor can one signed by another key.
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &everything);
    let other = FakeCache {
        key: SigningKey::from_bytes(&[8; 32]),
        ..FakeCache::new()
    };
    let error = ClosurePlan::new(
        &closure(),
        None,
        &other.client(),
        &dirs.store,
        &dirs.builds,
        |key| cache.fetch(key),
    )
    .err()
    .unwrap();
    assert!(matches!(error, BuildError::Cache(_)), "{error}");
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn mixed_cache_builds_relocates_and_reports_origins() {
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let mut cache = FakeCache::new();
    populate(&mut cache, &shell, &[BUSYBOX, BUILDER, STDENV, src()]);
    let dirs = Dirs::new();
    let plan = dirs.plan(&cache).unwrap();
    let report = plan
        .execute_trusted(
            &mut BuildCache::default(),
            no_upstream,
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    assert!(report.fetched.is_empty());

    let built: Vec<_> = report
        .built
        .iter()
        .map(|b| (b.drv.as_str(), b.store_path.as_str()))
        .collect();
    assert_eq!(built, [(TOOL_DRV, TOOL), (ROOT_DRV, OUT)]);
    let recipe = |path: &str| {
        let build = report.built.iter().find(|b| b.store_path == path).unwrap();
        assert_eq!(build.recipe_id.len(), 64);
        Origin::Built {
            recipe_id: build.recipe_id.clone(),
        }
    };
    // The package references the tool and BusyBox, not stdenv or the source.
    assert_eq!(
        report.origins,
        BTreeMap::from([
            (OUT.into(), recipe(OUT)),
            (TOOL.into(), recipe(TOOL)),
            (BUSYBOX.into(), Origin::Cache),
        ])
    );
    assert_eq!(report.cached, plan.cached());

    let local = |store_path: &str| -> &Path {
        &report
            .relocation
            .objects
            .iter()
            .find(|o| o.source.store_path == store_path)
            .unwrap()
            .path
    };
    let out = local(OUT);
    assert!(out.starts_with(&dirs.prefix));
    let read = |relative: &str| fs::read_to_string(out.join(relative)).unwrap();
    assert_eq!(read("share/setup"), "stdenv setup\n");
    assert_eq!(read("share/src"), "fetched source\n");
    assert_eq!(read("share/sh"), "sandbox-sh\n");
    // Run the relocated package. It execs the relocated tool through the
    // relocated BusyBox, outside any sandbox.
    let run = std::process::Command::new(out.join("bin/hello"))
        .arg("hi")
        .env_clear()
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    assert_eq!(String::from_utf8(run.stdout).unwrap(), "tool says hi\n");
    assert!(read("bin/hello").contains(local(TOOL).to_str().unwrap()));
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn fetched_source_is_checked_then_built() {
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let mut cache = FakeCache::new();
    populate(&mut cache, &shell, &[BUSYBOX, BUILDER, STDENV]);
    // The package keeps a reference to its source, so the fetched object
    // is part of its runtime closure.
    // It also uses a second fetchurl of the same file, fetched only once.
    let mut closure = with_second_source();
    closure.derivations.get_mut(ROOT_DRV).unwrap().json["env"]["keep_src"] = json!("1");
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &cache).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    assert_eq!(plan.builds(), [TOOL_DRV, ROOT_DRV]);
    let upstream = Upstream::new(SRC_URL, SRC_TEXT);
    let report = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url| upstream.get(url),
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    assert_eq!(upstream.requested(), [SRC_URL]);

    let fetched: Vec<_> = report
        .fetched
        .iter()
        .map(|f| (f.drv.as_str(), f.store_path.as_str()))
        .collect();
    assert_eq!(fetched, [(SRC_DRV, src())]);
    let nar = {
        let mut nar = Vec::new();
        token(&mut nar, b"nix-archive-1");
        encode(&mut nar, &Node::File(SRC_TEXT.to_vec(), false));
        nar
    };
    assert_eq!(
        report.fetched[0].nar_hash,
        format!("sha256:{}", nix32(&Sha256::digest(&nar)))
    );
    let built: Vec<_> = report.built.iter().map(|b| b.drv.as_str()).collect();
    assert_eq!(built, [TOOL_DRV, ROOT_DRV]);
    assert_eq!(report.origins[src()], Origin::Fetched);
    assert_eq!(report.origins[BUSYBOX], Origin::Cache);

    let local = |store_path: &str| -> &Path {
        &report
            .relocation
            .objects
            .iter()
            .find(|o| o.source.store_path == store_path)
            .unwrap()
            .path
    };
    let out = local(OUT);
    let read = |relative: &str| fs::read_to_string(out.join(relative)).unwrap();
    // The build read the fetched bytes at their store path.
    assert_eq!(read("share/src"), "fetched source\n");
    // Its reference now points at the relocated source.
    let source = local(src());
    assert!(source.starts_with(&dirs.prefix));
    assert_eq!(read("share/src-path"), format!("{}\n", source.display()));
    assert_eq!(fs::read(source).unwrap(), SRC_TEXT);
}

// Only the shell and stdenv are in the binary cache. The app needs the
// exact source from which the evaluator computed its derivation.
fn local_app(shell: &[u8]) -> (FlakeClosure, FakeCache, String, Vec<u8>) {
    use mise_pkg_nix_eval::verified::flake_closure;
    use mise_pkg_store::source::{LargeSource, nar_from_files, nar_hash};

    let system = format!("{}-linux", std::env::consts::ARCH);
    let flake = r#"{
      outputs = { self }:
        let
          system = "SYSTEM";
          boot = derivation { name = "boot"; inherit system; builder = "/never"; };
          shell = "${boot}/bin/sh";
          stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
        in {
          devShells.SYSTEM.default = self.packages.SYSTEM.default;
          packages.SYSTEM.default = derivation {
            name = "app";
            inherit system stdenv;
            builder = shell;
            src = self;
            args = [ "-ec" ''
              IFS= read -r line < "$src/message"
              echo "$line $src" > "$out"
            '' ];
          };
        };
    }"#
    .replace("SYSTEM", &system);
    let nar = nar_from_files([
        ("flake.nix", flake.as_bytes(), false),
        ("message", b"from-snapshot\n", false),
    ])
    .unwrap();
    let root = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let path = root.source_path().unwrap();
    let lock = r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{}}}}"#;
    let app = flake_closure(lock, &root, &BTreeMap::new(), &system, "default").unwrap();
    assert_eq!(app.sources, BTreeSet::from([path.clone()]));
    let output = |name: &str| {
        &app.derivations
            .values()
            .find(|drv| drv.json["name"] == name)
            .unwrap()
            .outputs["out"]
    };
    let mut cache = FakeCache::new();
    let bin = Node::Dir(vec![("sh", Node::File(shell.to_vec(), true))]);
    cache.add(output("boot"), Node::Dir(vec![("bin", bin)]), &[]);
    cache.add(output("stdenv"), Node::Dir(vec![]), &[output("boot")]);
    (app, cache, path, nar)
}

#[test]
fn src_self_binds_the_verified_root_without_a_cache_request() {
    let (app, cache, path, nar) = local_app(b"not executed");
    let dirs = Dirs::new();
    let plan = |source: &str, bytes: &[u8]| {
        ClosurePlan::with_sources(
            &app,
            None,
            &cache.client(),
            &dirs.store,
            &dirs.builds,
            &BTreeMap::from([(source.to_owned(), bytes)]),
            |key| cache.fetch(key),
        )
    };
    assert!(matches!(
        plan(&app.outputs()["out"], &nar),
        Err(BuildError::Invalid(_))
    ));
    assert!(cache.requests.borrow().is_empty());
    let planned = plan(&path, &nar).unwrap();
    assert_eq!(planned.builds(), [app.drv_path.as_str()]);
    let source = planned.objects().find(|o| o.store_path == path).unwrap();
    assert_eq!(
        source.nar_hash,
        format!("sha256:{}", nix32(&Sha256::digest(&nar)))
    );
    assert_eq!(source.path, dirs.store.join(base(&path)));
    assert!(source.references.is_empty());
    let message = source.path.join("message");
    assert_eq!(fs::read(&message).unwrap(), b"from-snapshot\n");
    assert_eq!(
        message.metadata().unwrap().permissions().mode() & 0o777,
        0o444
    );
    // A warm store cannot mask a wrong archive, nor vice versa.
    assert!(matches!(
        plan(&path, b"changed"),
        Err(BuildError::Invalid(_))
    ));
    plan(&path, &nar).unwrap();
    fs::set_permissions(&message, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&message, b"fake-snapshot\n").unwrap();
    fs::set_permissions(&message, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(matches!(plan(&path, &nar), Err(BuildError::Invalid(_))));
    assert!(!cache.requested(&path));
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn src_self_build_reads_snapshot_and_reports_its_origin() {
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let (app, mut cache, path, nar) = local_app(&shell);
    for expected in [Origin::LocalSource, Origin::Cache] {
        if expected == Origin::Cache {
            // stdenv also brings the same bytes into the signed cache closure.
            let env = &app.derivations[&app.drv_path].json["env"];
            cache.add_nar(&path, nar.clone(), &[]);
            cache.add(env["stdenv"].as_str().unwrap(), Node::Dir(vec![]), &[&path]);
        }
        let dirs = Dirs::new();
        let plan = ClosurePlan::with_sources(
            &app,
            None,
            &cache.client(),
            &dirs.store,
            &dirs.builds,
            &BTreeMap::from([(path.clone(), nar.as_slice())]),
            |key| cache.fetch(key),
        )
        .unwrap();
        let report = plan
            .execute_trusted(
                &mut BuildCache::default(),
                no_upstream,
                &dirs.prefix,
                &dirs.prefix,
            )
            .unwrap();
        assert_eq!(report.built.len(), 1);
        assert_eq!(report.origins[&path], expected);
        let objects = &report.relocation.objects;
        assert_eq!(objects.len(), 2);
        assert_eq!(objects[1].source.store_path, path);
        assert_eq!(
            fs::read_to_string(&objects[0].path).unwrap(),
            format!("from-snapshot {}\n", objects[1].path.display())
        );
        assert_eq!(cache.requested(&path), expected == Origin::Cache);
    }
}

#[test]
fn local_sources_never_replace_signed_cache_references_or_the_shell() {
    let (mut app, mut cache, path, nar) = local_app(b"not executed");
    let dirs = Dirs::new();
    let sources = BTreeMap::from([(path.clone(), nar.as_slice())]);
    let plan = |app: &FlakeClosure, cache: &FakeCache| {
        ClosurePlan::with_sources(
            app,
            None,
            &cache.client(),
            &dirs.store,
            &dirs.builds,
            &sources,
            |key| cache.fetch(key),
        )
    };

    let stdenv = app
        .derivations
        .values_mut()
        .find(|drv| drv.json["name"] == "stdenv")
        .unwrap();
    stdenv.json["env"]["shell"] = json!(format!("{path}/bin/sh"));
    assert!(matches!(plan(&app, &cache), Err(BuildError::Unsupported(m)) if m.contains("/bin/sh")));
    assert!(cache.requested(&path));

    // A cached package must get its entire reference closure from the cache.
    let out = &app.outputs()["out"];
    cache.add(out, Node::Dir(vec![]), &[&path]);
    assert!(matches!(plan(&app, &cache), Err(BuildError::Cache(_))));
    // Without a runtime reference, a hit must skip all build inputs.
    cache.add(out, Node::Dir(vec![]), &[]);
    cache.requests.borrow_mut().clear();
    let hit = plan(&app, &cache).unwrap();
    assert!(hit.builds().is_empty());
    assert!(!cache.requested(&path));
    assert!(!dirs.store.join(base(&path)).exists());
}

#[path = "closure/generated.rs"]
mod generated;
