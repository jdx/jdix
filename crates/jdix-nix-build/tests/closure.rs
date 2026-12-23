//! Substitute or build a synthetic flake closure against a fake, signed
//! binary cache. The submodules and most BusyBox cases are Linux only. macOS
//! runs the planning cases, builds `src = self` under Seatbelt, and builds
//! and replays recorded packages and development shell inputs there.
#![cfg(any(target_os = "linux", target_os = "macos"))]
#![cfg_attr(target_os = "macos", allow(dead_code, unused_imports))]

#[cfg(target_os = "linux")]
#[path = "closure/composer_deps.rs"]
mod composer_deps;
#[path = "closure/develop.rs"]
mod develop;
#[cfg(target_os = "linux")]
#[path = "closure/directory.rs"]
mod directory;
#[cfg(target_os = "linux")]
#[path = "closure/fetchgit.rs"]
mod fetchgit;
#[cfg(target_os = "linux")]
#[path = "closure/fixed.rs"]
mod fixed;
#[cfg(target_os = "linux")]
#[path = "closure/fixed_nars.rs"]
mod fixed_nars;
#[cfg(target_os = "linux")]
#[path = "closure/go_asking.rs"]
mod go_asking;
#[cfg(target_os = "linux")]
#[path = "closure/go_modules.rs"]
mod go_modules;

#[path = "closure/go_proxy.rs"]
mod go_proxy;
#[cfg(target_os = "linux")]
#[path = "closure/go_vendor.rs"]
mod go_vendor;
#[cfg(target_os = "linux")]
#[path = "closure/ifd.rs"]
mod ifd;
#[cfg(target_os = "linux")]
#[path = "closure/linked.rs"]
mod linked;
#[cfg(target_os = "linux")]
#[path = "closure/mix_deps.rs"]
mod mix_deps;
#[cfg(target_os = "linux")]
#[path = "closure/multi.rs"]
mod multi;
#[cfg(target_os = "linux")]
#[path = "closure/npm_deps.rs"]
mod npm_deps;
#[cfg(target_os = "linux")]
#[path = "closure/pnpm_deps.rs"]
mod pnpm_deps;
#[cfg(target_os = "linux")]
#[path = "closure/program.rs"]
mod program;
#[path = "closure/replay.rs"]
mod replay;
#[cfg(target_os = "linux")]
#[path = "closure/shallow.rs"]
mod shallow;
#[cfg(target_os = "linux")]
#[path = "closure/swiftpm_deps.rs"]
mod swiftpm_deps;
#[cfg(target_os = "linux")]
#[path = "closure/yarn_classic.rs"]
mod yarn_classic;

use base64::prelude::*;
use ed25519_dalek::{Signer, SigningKey};
use jdix_nix_build::{
    BuildCache, BuildDirs, BuildError, BuildGraph, ClosureOptions, ClosurePlan, Fetcher, Input,
    Origin, PlanOptions, StoreInputs,
};
use jdix_nix_eval::verified::{ClosureDerivation, FlakeClosure};
use jdix_store::Client;
use jdix_store::derivation::FixedHash;
use jdix_store::identity::FixedOutput;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{self, Cursor};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// The host's system suffix: fixture derivations build only on their host.
#[cfg(target_os = "linux")]
const OS: &str = "linux";
#[cfg(target_os = "macos")]
const OS: &str = "darwin";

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

fn node_nar_hash(node: &Node) -> String {
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, node);
    format!("sha256:{}", nix32(&Sha256::digest(&nar)))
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
            bin.push((applet, applet_node(applet)));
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
    let system = format!("{}-{}", std::env::consts::ARCH, OS);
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
        generated_texts: BTreeMap::new(),
        generated_text_references: BTreeMap::new(),
        source_derivations: BTreeMap::new(),
        imported_outputs: BTreeMap::new(),
    }
}

struct Dirs {
    tmp: tempfile::TempDir,
    store: PathBuf,
    builds: PathBuf,
    prefix: PathBuf,
}

impl Dirs {
    fn new() -> Self {
        // macOS's per-user temporary directory is longer than the store
        // paths here, which the relocation prefix must not be.
        let parent = match cfg!(target_os = "macos") {
            true => PathBuf::from("/tmp"),
            false => std::env::temp_dir(),
        };
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)
            .unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let [store, builds, prefix] = ["store", "builds", "p"].map(|name| {
            let path = root.join(name);
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            path
        });
        Self {
            tmp,
            store,
            builds,
            prefix,
        }
    }

    fn build_dirs(&self) -> BuildDirs<'_> {
        BuildDirs::new(&self.store, &self.builds)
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
            self.build_dirs(),
            ClosureOptions::new(),
            |key| cache.fetch(key),
        )
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        // Cached objects and relocated trees are sealed read-only.
        let removed = jdix_relocate::remove_tree(self.tmp.path());
        if !std::thread::panicking() {
            removed.unwrap();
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
    let evaluated = node_nar_hash(&Node::File(b"evaluated".to_vec(), false));
    selected
        .imported_outputs
        .insert(imported.into(), evaluated.clone());
    for root in [TOOL, OUT] {
        let mut cache = FakeCache::new();
        populate(&mut cache, b"", &[BUILDER, BOOT, STDENV, src(), root]);
        // Both cached paths refer to BUSYBOX, which in turn introduces
        // the imported path. Neither reference is a derivation edge.
        cache.add(BUSYBOX, Node::File(b"shell".to_vec(), true), &[imported]);
        cache.add(imported, Node::File(b"different".to_vec(), false), &[]);
        let dirs = Dirs::new();
        assert!(matches!(dirs.plan_closure(&selected, &cache),
            Err(BuildError::Invalid(reason)) if reason.contains(imported)));
        for path in [root, BUSYBOX, imported] {
            assert!(!dirs.store.join(base(path)).try_exists().unwrap(), "{path}");
        }

        // Serving the exact NAR bytes evaluation read is accepted.
        cache.add(imported, Node::File(b"evaluated".to_vec(), false), &[]);
        dirs.plan_closure(&selected, &cache).unwrap();
        assert!(dirs.store.join(base(imported)).try_exists().unwrap());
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

#[test]
fn a_private_store_refuses_to_build_without_a_sandbox() {
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, src()]);
    let dirs = Dirs::new();
    let plan = dirs.plan(&cache).unwrap();
    assert!(plan.is_sandboxed());
    let Err(error) = plan.without_sandbox() else {
        panic!("a private store built without a sandbox");
    };
    let error = error.to_string();
    if cfg!(target_os = "linux") {
        assert!(
            error.contains("needs the system store at /nix/store"),
            "{error}"
        );
        assert!(error.contains("mise-pkg store system setup"), "{error}");
    } else {
        assert!(error.contains("only on Linux"), "{error}");
    }
}

/// Run in a disposable container whose root set up a mise-pkg system store
/// for the test's user, as `mise-pkg store system setup` does. Nothing here
/// needs user namespaces, so it works under Docker's default profiles.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a mise-pkg system store at /nix/store for this user and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox; builds without any sandbox"]
fn mixed_cache_builds_without_a_sandbox_in_the_system_store() {
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let mut cache = FakeCache::new();
    populate(&mut cache, &shell, &[BUSYBOX, BUILDER, STDENV, src()]);
    let dirs = Dirs::new();
    let plan = ClosurePlan::new(
        &closure(),
        Some("out"),
        &cache.client(),
        BuildDirs::new(Path::new("/nix/store"), &dirs.builds),
        ClosureOptions::new(),
        |key| cache.fetch(key),
    )
    .unwrap();
    let Ok(plan) = plan.without_sandbox() else {
        panic!("the system store refused to build without a sandbox");
    };
    assert!(!plan.is_sandboxed());
    let report = plan
        .execute_in_system_store_trusted(&mut BuildCache::default(), no_upstream)
        .unwrap();
    let built: Vec<_> = report
        .built
        .iter()
        .map(|b| (b.drv.as_str(), b.store_path.as_str()))
        .collect();
    assert_eq!(built, [(TOOL_DRV, TOOL), (ROOT_DRV, OUT)]);
    // Every object is at its store path, and the package runs there.
    assert_eq!(report.objects[0].path, Path::new(OUT));
    for object in &report.objects {
        assert_eq!(object.path, Path::new(&object.store_path));
    }
    let run = std::process::Command::new(Path::new(OUT).join("bin/hello"))
        .arg("hi")
        .env_clear()
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    assert_eq!(String::from_utf8(run.stdout).unwrap(), "tool says hi\n");
    // No claim is left behind.
    let claims = Path::new("/nix/.mise-pkg-state-store/claims-v1");
    assert_eq!(fs::read_dir(claims).unwrap().count(), 0);
}

/// The package builds with a stdenv that is a plain file, as numtide/devshell's
/// `naked-stdenv` is: written by [STDENV], with no shell of its own. `edit`
/// changes that file stdenv's environment.
fn with_file_stdenv(edit: impl FnOnce(&mut Value)) -> FlakeClosure {
    const NAKED: &str = "/nix/store/llllllllllllllllllllllllllllllll-naked-stdenv";
    const NAKED_DRV: &str = "/nix/store/mmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmm-naked-stdenv.drv";
    let mut closure = closure();
    let mut naked = derivation(
        "naked-stdenv",
        Some(NAKED),
        json!({ "stdenv": STDENV }),
        &[BUSYBOX_DRV, STDENV_DRV],
        &[BUILDER],
    );
    edit(&mut naked["env"]);
    closure.derivations.insert(
        NAKED_DRV.to_owned(),
        ClosureDerivation {
            outputs: BTreeMap::from([("out".to_owned(), NAKED.to_owned())]),
            json: naked,
        },
    );
    let root = &mut closure.derivations.get_mut(ROOT_DRV).unwrap().json;
    root["env"]["stdenv"] = json!(NAKED);
    root["inputs"]["drvs"][base(NAKED_DRV)] = json!({ "outputs": ["out"], "dynamicOutputs": {} });
    closure
}

#[test]
fn a_file_stdenv_uses_the_shell_of_the_stdenv_that_wrote_it() {
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, src()]);
    let dirs = Dirs::new();
    let plan = dirs
        .plan_closure(&with_file_stdenv(|_| {}), &cache)
        .unwrap();
    assert!(plan.builds().iter().any(|drv| drv == ROOT_DRV));
    assert!(
        plan.builds()
            .iter()
            .any(|drv| drv.ends_with("-naked-stdenv.drv"))
    );

    // Without a stdenv to follow, or with one that leads back to itself,
    // there is still no shell.
    let no_shell = |edit: fn(&mut Value)| {
        let error = dirs
            .plan_closure(&with_file_stdenv(edit), &cache)
            .err()
            .unwrap();
        assert!(
            matches!(&error, BuildError::Unsupported(m) if m.contains("no /bin/sh")),
            "{error}"
        );
    };
    no_shell(|env| {
        env.as_object_mut().unwrap().remove("stdenv");
    });
    no_shell(|env| env["stdenv"] = env["out"].clone());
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
            dirs.build_dirs(),
            ClosureOptions::new(),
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

/// The closure plan and the graph it builds decide alike which system
/// features a local build may require.
#[test]
fn system_features_matter_only_for_local_builds() {
    let requiring = |features: &Value| {
        let mut closure = closure();
        let tool = &mut closure.derivations.get_mut(TOOL_DRV).unwrap().json;
        if features.is_string() {
            tool["env"]["requiredSystemFeatures"] = features.clone();
        } else {
            let mut attrs = tool["env"].clone();
            attrs.as_object_mut().unwrap().remove("out");
            attrs["outputs"] = json!(["out"]);
            attrs["requiredSystemFeatures"] = features.clone();
            tool["structuredAttrs"] = attrs;
            tool["env"] = json!({ "out": TOOL });
        }
        closure
    };
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, src()]);
    let dirs = Dirs::new();
    let inputs = {
        let plan = dirs.plan(&cache).unwrap();
        let output = |drv: &str| Input::Output {
            drv: base(drv).into(),
            output: "out".into(),
        };
        StoreInputs {
            objects: plan.objects().cloned().collect(),
            bindings: BTreeMap::from([
                (Input::Source(base(BUILDER).into()), BUILDER.into()),
                (output(BUSYBOX_DRV), BUSYBOX.into()),
            ]),
            ..Default::default()
        }
    };
    let graph = |closure: &FlakeClosure| {
        let tool = &closure.derivations[TOOL_DRV].json;
        let document = json!({ "version": 4, "derivations": { base(TOOL_DRV): tool } });
        let json = serde_json::to_vec(&document).unwrap();
        BuildGraph::from_json(&json, base(TOOL_DRV), &dirs.builds, &inputs).map(drop)
    };
    for accepted in [
        json!(""),
        json!("big-parallel"),
        json!(" benchmark\tbig-parallel\nnixos-test "),
        json!([]),
        json!(["big-parallel"]),
        json!(["benchmark", "big-parallel", "nixos-test"]),
    ] {
        let closure = requiring(&accepted);
        let plan = dirs.plan_closure(&closure, &cache);
        let plan = plan.unwrap_or_else(|error| panic!("{accepted}: {error}"));
        assert_eq!(plan.builds(), [TOOL_DRV, ROOT_DRV], "{accepted}");
        graph(&closure).unwrap_or_else(|error| panic!("{accepted}: {error}"));
    }
    for (refused, feature) in [
        (json!("kvm"), "kvm"),
        (json!("big-parallel kvm"), "kvm"),
        (json!("uid-range"), "uid-range"),
        (json!("recursive-nix"), "recursive-nix"),
        (json!("benchmark,big-parallel"), "benchmark,big-parallel"),
        (json!("other"), "other"),
        (json!(["kvm"]), "kvm"),
        (json!(["big-parallel", "kvm"]), "kvm"),
        (json!(["uid-range"]), "uid-range"),
        (json!(["recursive-nix"]), "recursive-nix"),
        (json!(["benchmark big-parallel"]), "benchmark big-parallel"),
        (json!(["other"]), "other"),
    ] {
        let closure = requiring(&refused);
        let expected = format!("requiredSystemFeatures {feature:?}");
        for error in [
            dirs.plan_closure(&closure, &cache).map(drop),
            graph(&closure),
        ] {
            assert!(
                matches!(&error, Err(BuildError::Unsupported(m)) if m.contains(&expected)),
                "{refused}: {error:?}"
            );
        }
    }
    // The tool is cached, so what building it requires never matters.
    populate(&mut cache, b"", &[TOOL]);
    let plan = dirs.plan_closure(&requiring(&json!("kvm")), &cache);
    assert_eq!(plan.unwrap().builds(), [ROOT_DRV]);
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
        dirs.build_dirs(),
        ClosureOptions::new(),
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
        dirs.build_dirs(),
        ClosureOptions::new(),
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
        dirs.build_dirs(),
        ClosureOptions::new(),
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
        dirs.build_dirs(),
        ClosureOptions::new(),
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
    use jdix_nix_eval::verified::flake_closure;
    use jdix_store::source::{LargeSource, nar_from_files, nar_hash};

    let system = format!("{}-{}", std::env::consts::ARCH, OS);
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
        let sources = BTreeMap::from([(source.to_owned(), bytes)]);
        ClosurePlan::new(
            &app,
            None,
            &cache.client(),
            dirs.build_dirs(),
            ClosureOptions::new().with_sources(&sources),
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

struct FlakeInputFixture {
    root: jdix_nix_build::LocalFlake,
    inputs: jdix_nix_build::FetchedSources,
    package: FlakeClosure,
    dev_shell: FlakeClosure,
    cache: FakeCache,
    data_path: String,
    data_nar: Vec<u8>,
}

fn flake_with_data_input(shell: &[u8]) -> FlakeInputFixture {
    use jdix_nix_build::{Installable, LocalFlake};
    use jdix_store::source::{nar_from_files, nar_hash};

    let system = format!("{}-{OS}", std::env::consts::ARCH);
    let data_body = b"from-flake-input\n";
    let data_nar = nar_from_files([("greeting.txt", data_body.as_slice(), false)]).unwrap();
    let data_hash = nar_hash(&data_nar);
    let mut tar_bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_bytes);
        let mut header = tar::Header::new_gnu();
        header.set_size(data_body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "root/greeting.txt", &data_body[..])
            .unwrap();
        builder.finish().unwrap();
    }
    let rev = "0123456789abcdef0123456789abcdef01234567";
    let url = format!("https://github.com/example/data/archive/{rev}.tar.gz");
    let lock = json!({
        "version": 7,
        "root": "root",
        "nodes": {
            "root": { "inputs": { "data": "data" } },
            "data": {
                "flake": false,
                "locked": {
                    "type": "github",
                    "owner": "example",
                    "repo": "data",
                    "rev": rev,
                    "narHash": data_hash,
                },
                "original": {
                    "type": "github",
                    "owner": "example",
                    "repo": "data",
                },
            },
        },
    })
    .to_string();
    let flake = r#"{
      inputs.data = { url = "github:example/data"; flake = false; };
      outputs = { self, data }:
        let
          system = "SYSTEM";
          boot = derivation { name = "boot"; inherit system; builder = "/never"; };
          shell = "${boot}/bin/sh";
          stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
        in {
          packages.SYSTEM.default = derivation {
            name = "uses-input-tree"; inherit system stdenv;
            builder = shell;
            hook = "${data}";
            args = [ "-ec" ''
              IFS= read -r line < "$hook/greeting.txt"
              echo "$line $hook" > "$out"
            '' ];
          };
          devShells.SYSTEM.default = derivation {
            name = "dev-with-input"; inherit system stdenv;
            builder = shell;
            NIX_PATH = "data=${data}";
            shellHook = "test -f ${data}/greeting.txt";
          };
        };
    }"#
    .replace("SYSTEM", &system);
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("flake.nix"), flake).unwrap();
    fs::write(dir.path().join("flake.lock"), &lock).unwrap();
    let root = LocalFlake::snapshot(dir.path(), |_| true).unwrap();
    let inputs = root
        .fetch(|requested| {
            assert_eq!(requested, url);
            Ok(Cursor::new(tar_bytes.clone()))
        })
        .unwrap();
    let data_path = inputs.source("data").unwrap().source_path().unwrap();
    let package = root.closure(&inputs, &system, "default").unwrap();
    let dev_shell = root
        .installable_closure(&inputs, &system, Installable::DevShell(None))
        .unwrap();
    assert_eq!(package.sources, BTreeSet::from([data_path.clone()]));
    assert!(package.generated_sources.is_empty());
    assert_eq!(dev_shell.sources, BTreeSet::from([data_path.clone()]));
    assert!(dev_shell.generated_sources.is_empty());

    let output = |name: &str| {
        &package
            .derivations
            .values()
            .find(|drv| drv.json["name"] == name)
            .unwrap()
            .outputs["out"]
    };
    let mut cache = FakeCache::new();
    let bin = Node::Dir(vec![("sh", Node::File(shell.to_vec(), true))]);
    cache.add(output("boot"), Node::Dir(vec![("bin", bin)]), &[]);
    cache.add(output("stdenv"), Node::Dir(vec![]), &[output("boot")]);
    FlakeInputFixture {
        root,
        inputs,
        package,
        dev_shell,
        cache,
        data_path,
        data_nar,
    }
}

#[test]
fn whole_flake_input_tree_binds_without_a_cache_request() {
    let f = flake_with_data_input(b"not executed");
    let client = f.cache.client();
    let dirs = Dirs::new();

    // Without with_inputs, planning looks up the uncached `-source` path and fails.
    assert!(matches!(
        f.root.plan(
            &f.package,
            None,
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| f.cache.fetch(key),
        ),
        Err(BuildError::Unsupported(_))
    ));
    assert!(f.cache.requested(&f.data_path));
    f.cache.requests.borrow_mut().clear();

    assert!(matches!(
        f.root.plan_dev_shell(
            &f.dev_shell,
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| f.cache.fetch(key),
        ),
        Err(BuildError::Unsupported(_))
    ));
    assert!(f.cache.requested(&f.data_path));
    f.cache.requests.borrow_mut().clear();

    // Inputs fetched for a different lock are rejected before any cache request.
    let other_lock = r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{}}}}"#;
    let wrong_inputs = jdix_nix_build::FetchedSources::fetch(
        other_lock,
        Sha256::digest(other_lock).into(),
        |_| -> io::Result<io::Empty> { panic!() },
    )
    .unwrap();
    assert!(matches!(
        f.root.plan(
            &f.package,
            None,
            &client,
            dirs.build_dirs(),
            PlanOptions::new().with_inputs(&wrong_inputs),
            |key| f.cache.fetch(key),
        ),
        Err(BuildError::Invalid(_))
    ));
    assert!(f.cache.requests.borrow().is_empty());

    let planned = f
        .root
        .plan(
            &f.package,
            None,
            &client,
            dirs.build_dirs(),
            PlanOptions::new().with_inputs(&f.inputs),
            |key| f.cache.fetch(key),
        )
        .unwrap();
    assert!(!f.cache.requested(&f.data_path));
    assert_eq!(planned.builds(), [f.package.drv_path.as_str()]);
    let staged = planned
        .objects()
        .find(|o| o.store_path == f.data_path)
        .unwrap();
    assert_eq!(
        staged.nar_hash,
        format!("sha256:{}", nix32(&Sha256::digest(&f.data_nar)))
    );
    assert_eq!(
        fs::read(staged.path.join("greeting.txt")).unwrap(),
        b"from-flake-input\n"
    );

    let shell_dirs = Dirs::new();
    f.cache.requests.borrow_mut().clear();
    let shell_plan = f
        .root
        .plan_dev_shell(
            &f.dev_shell,
            &client,
            shell_dirs.build_dirs(),
            PlanOptions::new().with_inputs(&f.inputs),
            |key| f.cache.fetch(key),
        )
        .unwrap();
    assert!(!f.cache.requested(&f.data_path));
    assert!(shell_plan.builds().is_empty());
    let shell_staged = shell_plan
        .objects()
        .find(|o| o.store_path == f.data_path)
        .unwrap();
    assert_eq!(
        fs::read(shell_staged.path.join("greeting.txt")).unwrap(),
        b"from-flake-input\n"
    );
}

/// A BusyBox applet on Linux. macOS has no multi-call shell, so use a signed
/// copy of the host's tool, which also needs only libSystem.
fn applet_node(name: &str) -> Node {
    if cfg!(target_os = "linux") {
        return Node::Link("sh");
    }
    static TOOLS: LazyLock<BTreeMap<&str, Vec<u8>>> = LazyLock::new(|| {
        ["mkdir", "chmod"]
            .map(|name| (name, signed_copy(&format!("/bin/{name}"))))
            .into()
    });
    Node::File(TOOLS[name].clone(), true)
}

/// A trusted shell for the sandbox: a static BusyBox on Linux, and on macOS
/// a signed copy of the host's `dash`, which needs only libSystem.
fn build_shell() -> Vec<u8> {
    if cfg!(target_os = "linux") {
        return fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    }
    signed_copy("/bin/dash")
}

/// Copy a host program and sign it ad hoc. macOS kills a copied platform
/// binary at exec unless it is signed again.
fn signed_copy(source: &str) -> Vec<u8> {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("tool");
    fs::write(&path, fs::read(source).unwrap()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let signed = std::process::Command::new("/usr/bin/codesign")
        .env_clear()
        .args(["--force", "--sign", "-", "--timestamp=none"])
        .arg(&path)
        .status()
        .unwrap();
    assert!(signed.success());
    fs::read(path).unwrap()
}

#[test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"
)]
fn src_self_build_reads_snapshot_and_reports_its_origin() {
    let shell = build_shell();
    let (app, mut cache, path, nar) = local_app(&shell);
    for expected in [Origin::LocalSource, Origin::Cache] {
        if expected == Origin::Cache {
            // stdenv also brings the same bytes into the signed cache closure.
            let env = &app.derivations[&app.drv_path].json["env"];
            cache.add_nar(&path, nar.clone(), &[]);
            cache.add(env["stdenv"].as_str().unwrap(), Node::Dir(vec![]), &[&path]);
        }
        let dirs = Dirs::new();
        let sources = BTreeMap::from([(path.clone(), nar.as_slice())]);
        let plan = ClosurePlan::new(
            &app,
            None,
            &cache.client(),
            dirs.build_dirs(),
            ClosureOptions::new().with_sources(&sources),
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
        ClosurePlan::new(
            app,
            None,
            &cache.client(),
            dirs.build_dirs(),
            ClosureOptions::new().with_sources(&sources),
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

#[test]
fn discarded_output_dependency_stages_drv_closure_without_cache_entries() {
    use jdix_nix_build::{Installable, LocalFlake, dev_shell_inputs};

    let system = format!("{}-{OS}", std::env::consts::ARCH);
    let flake = r#"{
      outputs = { self }: let
        system = "SYSTEM";
        boot = derivation { name = "boot"; inherit system; builder = "/never-run"; };
        shell = "${boot}/bin/sh";
        stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
        dep = derivation {
          name = "dep";
          inherit system;
          builder = "/never-run";
          src = ./dep-src.txt;
        };
        fixture = derivation {
          name = "build-fail";
          inherit system dep;
          builder = "/never-run";
          src = ./fixture.txt;
        };
      in {
        packages.SYSTEM.default = derivation {
          name = "consumer";
          inherit system stdenv;
          builder = shell;
          fixture = builtins.unsafeDiscardOutputDependency fixture.drvPath;
        };
        devShells.SYSTEM.default = derivation {
          name = "nix-shell";
          inherit system stdenv;
          builder = shell;
          fixture = builtins.unsafeDiscardOutputDependency fixture.drvPath;
        };
      };
    }"#
    .replace("SYSTEM", &system);
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("flake.nix"), flake).unwrap();
    fs::write(tmp.path().join("dep-src.txt"), "dep-data\n").unwrap();
    fs::write(tmp.path().join("fixture.txt"), "fixture-data\n").unwrap();
    let root = LocalFlake::snapshot(tmp.path(), |_| true).unwrap();
    let sources = root
        .fetch::<io::Empty>(|_| panic!("no flake inputs"))
        .unwrap();
    let pkg = root.closure(&sources, &system, "default").unwrap();
    let shell_closure = root
        .resolve_installable(&sources, &system, Installable::DevShell(None))
        .unwrap()
        .closure;

    let env = &pkg.derivations[&pkg.drv_path].json["env"];
    let fixture_drv = env["fixture"].as_str().unwrap().to_owned();
    let dep_drv = pkg.derivations[&fixture_drv].json["inputs"]["drvs"]
        .as_object()
        .unwrap()
        .keys()
        .next()
        .map(|k| format!("/nix/store/{k}"))
        .unwrap();
    assert!(pkg.source_derivations.contains_key(&fixture_drv));
    assert!(pkg.source_derivations.contains_key(&dep_drv));

    let boot_out = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap()
        .to_owned();
    let stdenv_out = env["stdenv"].as_str().unwrap().to_owned();
    let mut cache = FakeCache::new();
    cache.add(
        &boot_out,
        Node::Dir(vec![(
            "bin",
            Node::Dir(vec![("sh", Node::File(b"sh".to_vec(), true))]),
        )]),
        &[],
    );
    cache.add(
        &stdenv_out,
        Node::Dir(vec![("setup", Node::File(b"".to_vec(), false))]),
        &[&boot_out],
    );
    let client = cache.client();

    // Package planning materializes both `fixture.drv` and its `inputDrv`
    // `dep.drv` plus their `inputSrcs`, without probing the cache for `.drv`
    // files or building/probing `fixture` or `dep`'s outputs.
    let dirs = Dirs::new();
    let plan = root
        .plan(
            &pkg,
            None,
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    assert_eq!(plan.builds(), [pkg.drv_path.as_str()]);
    assert!(!cache.requested(&fixture_drv));
    assert!(!cache.requested(&dep_drv));
    assert!(!cache.requested(&pkg.derivations[&fixture_drv].outputs["out"]));
    assert!(!cache.requested(&pkg.derivations[&dep_drv].outputs["out"]));

    let fixture_obj = plan
        .objects()
        .find(|o| o.store_path == fixture_drv)
        .unwrap();
    let dep_obj = plan.objects().find(|o| o.store_path == dep_drv).unwrap();
    assert_eq!(
        fs::read_to_string(&fixture_obj.path).unwrap(),
        pkg.source_derivations[&fixture_drv]
    );
    assert_eq!(
        fs::read_to_string(&dep_obj.path).unwrap(),
        pkg.source_derivations[&dep_drv]
    );
    assert!(fixture_obj.references.contains(&dep_drv));
    assert_eq!(fixture_obj.references.len(), 2);
    assert_eq!(dep_obj.references.len(), 1);

    // Development shells (staged, recorded + replayed, and planned) also stage
    // the full `.drv` + source closure without cache entries for `.drv` files.
    let shell_dirs = Dirs::new();
    let local_sources: BTreeMap<String, &[u8]> = shell_closure
        .generated_sources
        .iter()
        .map(|(k, v)| (k.clone(), v.as_slice()))
        .collect();
    let staged = dev_shell_inputs(
        &shell_closure,
        &client,
        &shell_dirs.store,
        &local_sources,
        |key| cache.fetch(key),
    )
    .unwrap();
    assert!(staged.iter().any(|o| o.store_path == fixture_drv));
    assert!(staged.iter().any(|o| o.store_path == dep_drv));

    let rec_dirs = Dirs::new();
    let (_, receipt) = root
        .dev_shell_recorded(&shell_closure, &client, &rec_dirs.store, |key| {
            cache.fetch(key)
        })
        .unwrap();
    receipt
        .replay(&root, &shell_closure, &client, &rec_dirs.store)
        .unwrap();
    root.plan_dev_shell(
        &shell_closure,
        &client,
        rec_dirs.build_dirs(),
        PlanOptions::new(),
        |key| cache.fetch(key),
    )
    .unwrap();

    // Tampered ATerms or missing `.drv` entries fail closed during planning.
    let mut tampered = pkg.clone();
    tampered
        .source_derivations
        .insert(fixture_drv.clone(), "Derive()".into());
    let bad_dirs = Dirs::new();
    assert!(matches!(
        root.plan(
            &tampered,
            None,
            &client,
            bad_dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        ),
        Err(BuildError::Invalid(msg)) if msg.contains(&fixture_drv)
    ));

    let mut stripped = pkg.clone();
    stripped.source_derivations.remove(&dep_drv);
    assert!(matches!(
        root.plan(
            &stripped,
            None,
            &client,
            bad_dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        ),
        Err(BuildError::Invalid(msg)) if msg.contains(&dep_drv)
    ));
}

#[test]
fn to_file_referencing_discarded_drv_stages_drv_closure() {
    use jdix_nix_build::LocalFlake;

    let system = format!("{}-{OS}", std::env::consts::ARCH);
    let flake = r#"{
      outputs = { self }: let
        system = "SYSTEM";
        boot = derivation { name = "boot"; inherit system; builder = "/never-run"; };
        shell = "${boot}/bin/sh";
        stdenv = derivation { name = "stdenv"; inherit system shell; builder = shell; };
        dep = derivation {
          name = "dep";
          inherit system;
          builder = "/never-run";
          src = ./dep-src.txt;
        };
        fixture = derivation {
          name = "build-fail";
          inherit system dep;
          builder = "/never-run";
          src = ./fixture.txt;
        };
        refFile = builtins.toFile "drv-ref.txt" (builtins.unsafeDiscardOutputDependency fixture.drvPath);
      in {
        packages.SYSTEM.default = derivation {
          name = "consumer";
          inherit system stdenv refFile;
          builder = shell;
        };
      };
    }"#
    .replace("SYSTEM", &system);
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("flake.nix"), flake).unwrap();
    fs::write(tmp.path().join("dep-src.txt"), "dep-data\n").unwrap();
    fs::write(tmp.path().join("fixture.txt"), "fixture-data\n").unwrap();
    let root = LocalFlake::snapshot(tmp.path(), |_| true).unwrap();
    let sources = root
        .fetch::<io::Empty>(|_| panic!("no flake inputs"))
        .unwrap();
    let mut pkg = root.closure(&sources, &system, "default").unwrap();

    let env = &pkg.derivations[&pkg.drv_path].json["env"];
    let ref_file = env["refFile"].as_str().unwrap().to_owned();
    let boot_out = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap()
        .to_owned();
    let stdenv_out = env["stdenv"].as_str().unwrap().to_owned();

    // Verify `jdix-nix-eval` retained both `fixture.drv` and its `inputDrv`
    // `dep.drv` through `builtins.toFile`.
    let fixture_drv = pkg
        .source_derivations
        .keys()
        .find(|path| path.ends_with("-build-fail.drv"))
        .cloned()
        .expect("expected build-fail.drv in source_derivations");
    let dep_drv = pkg.derivations[&fixture_drv].json["inputs"]["drvs"]
        .as_object()
        .unwrap()
        .keys()
        .next()
        .map(|k| format!("/nix/store/{k}"))
        .unwrap();
    assert!(pkg.source_derivations.contains_key(&dep_drv));
    assert!(
        pkg.generated_text_references
            .get(&ref_file)
            .is_some_and(|refs| refs.contains(&fixture_drv)),
        "expected generated_text_references for {ref_file} to contain {fixture_drv}"
    );

    // Also verify `collect_source_derivations` follows `.drv` paths inside a
    // generated source NAR even when the `.drv` is not a direct `inputSrcs` edge.
    let mut ref_nar = Vec::new();
    token(&mut ref_nar, b"nix-archive-1");
    encode(
        &mut ref_nar,
        &Node::File(fixture_drv.as_bytes().to_vec(), false),
    );
    let ref_hash: [u8; 32] = sha2::Sha256::digest(&ref_nar).into();
    let generated_path = jdix_store::identity::nar("drv-ref.txt", ref_hash, &[]).unwrap();
    let generated_name = generated_path
        .strip_prefix("/nix/store/")
        .unwrap()
        .to_owned();
    let old_name = ref_file.strip_prefix("/nix/store/").unwrap().to_owned();
    let mut copied_pkg = pkg.clone();
    copied_pkg.sources.remove(&ref_file);
    copied_pkg.sources.insert(generated_path.clone());
    copied_pkg.generated_texts.remove(&ref_file);
    copied_pkg.generated_text_references.remove(&ref_file);
    let root_drv = copied_pkg.drv_path.clone();
    let srcs = copied_pkg.derivations.get_mut(&root_drv).unwrap().json["inputs"]["srcs"]
        .as_array_mut()
        .unwrap();
    for src in srcs.iter_mut() {
        if src.as_str() == Some(old_name.as_str()) {
            *src = serde_json::json!(generated_name);
        }
    }
    copied_pkg
        .generated_sources
        .insert(generated_path.clone(), ref_nar);

    // A copied/filtered NAR in `generated_sources` (NOT in
    // `generated_text_references`) that merely contains a retained `.drv`
    // path string must NOT stage that recipe or its dependencies.
    let mut copied_cache = FakeCache::new();
    copied_cache.add(
        &boot_out,
        Node::Dir(vec![(
            "bin",
            Node::Dir(vec![("sh", Node::File(b"sh".to_vec(), true))]),
        )]),
        &[],
    );
    copied_cache.add(
        &stdenv_out,
        Node::Dir(vec![("setup", Node::File(b"".to_vec(), false))]),
        &[&boot_out],
    );
    let copied_client = copied_cache.client();
    let copied_dirs = Dirs::new();
    let copied_plan = root
        .plan(
            &copied_pkg,
            None,
            &copied_client,
            copied_dirs.build_dirs(),
            PlanOptions::new(),
            |key| copied_cache.fetch(key),
        )
        .unwrap();
    assert!(!copied_cache.requested(&fixture_drv));
    assert!(!copied_cache.requested(&dep_drv));
    assert!(
        copied_plan
            .objects()
            .all(|o| o.store_path != fixture_drv && o.store_path != dep_drv),
        "reference-free copied file must not stage retained .drv recipes"
    );

    // When `generated_text_references` records the real `.drv` reference,
    // `collect_source_derivations` stages both `fixture.drv` and `dep.drv`.
    pkg = copied_pkg;
    pkg.generated_text_references
        .insert(generated_path, [fixture_drv.clone()].into_iter().collect());

    let mut cache = FakeCache::new();
    cache.add(
        &boot_out,
        Node::Dir(vec![(
            "bin",
            Node::Dir(vec![("sh", Node::File(b"sh".to_vec(), true))]),
        )]),
        &[],
    );
    cache.add(
        &stdenv_out,
        Node::Dir(vec![("setup", Node::File(b"".to_vec(), false))]),
        &[&boot_out],
    );
    let client = cache.client();
    let dirs = Dirs::new();
    let plan = root
        .plan(
            &pkg,
            None,
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();

    assert!(!cache.requested(&fixture_drv));
    assert!(!cache.requested(&dep_drv));
    let fixture_obj = plan
        .objects()
        .find(|o| o.store_path == fixture_drv)
        .expect("expected fixture.drv to be staged");
    let dep_obj = plan
        .objects()
        .find(|o| o.store_path == dep_drv)
        .expect("expected dep.drv to be staged");
    assert_eq!(
        fs::read_to_string(&fixture_obj.path).unwrap(),
        pkg.source_derivations[&fixture_drv]
    );
    assert_eq!(
        fs::read_to_string(&dep_obj.path).unwrap(),
        pkg.source_derivations[&dep_drv]
    );
}

#[test]
fn stages_builtins_to_file_plain_and_chained_with_copied_source_and_drv() {
    use jdix_nix_build::LocalFlake;

    let system = format!("{}-{OS}", std::env::consts::ARCH);
    let flake = r##"{
      outputs = { self }: let
        system = "SYSTEM";
        boot = derivation { name = "boot"; inherit system; builder = "/never-run"; };
        sh = "${boot}/bin/sh";
        stdenv = derivation { name = "stdenv"; inherit system; shell = sh; builder = sh; };
        dep = derivation { name = "dep"; inherit system; builder = "/never-run"; };
        plain = builtins.toFile "builder.sh" "#!/bin/sh\necho hi > $out\n";
        inner = builtins.toFile "packages.tsv" "src=${./data.txt}\n";
        outer = builtins.toFile "manifest.txt" "tsv=${inner}\ndrv=${builtins.unsafeDiscardOutputDependency dep.drvPath}\n";
      in {
        packages.SYSTEM.plain = derivation {
          name = "plain-pkg";
          inherit system stdenv;
          builder = sh;
          args = [ plain ];
        };
        packages.SYSTEM.chained = derivation {
          name = "chained-pkg";
          inherit system stdenv;
          builder = sh;
          args = [ outer ];
        };
        devShells.SYSTEM.default = derivation {
          name = "shell-with-tofile";
          inherit system stdenv;
          builder = sh;
          args = [ outer ];
        };
      };
    }"##
    .replace("SYSTEM", &system);
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("flake.nix"), flake).unwrap();
    fs::write(tmp.path().join("data.txt"), "payload\n").unwrap();
    let root = LocalFlake::snapshot(tmp.path(), |_| true).unwrap();
    let fetched = root
        .fetch::<io::Empty>(|_| panic!("no flake inputs"))
        .unwrap();

    // 1. Plain builtins.toFile (builder.sh pattern)
    let plain_pkg = root.closure(&fetched, &system, "plain").unwrap();
    let plain_text_path = plain_pkg.derivations[&plain_pkg.drv_path].json["args"][0]
        .as_str()
        .unwrap()
        .to_owned();
    let boot_out = plain_pkg.derivations[&plain_pkg.drv_path].json["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap()
        .to_owned();
    let stdenv_out = plain_pkg.derivations[&plain_pkg.drv_path].json["env"]["stdenv"]
        .as_str()
        .unwrap()
        .to_owned();

    let make_cache = || {
        let mut cache = FakeCache::new();
        cache.add(
            &boot_out,
            Node::Dir(vec![(
                "bin",
                Node::Dir(vec![("sh", Node::File(b"sh".to_vec(), true))]),
            )]),
            &[],
        );
        cache.add(
            &stdenv_out,
            Node::Dir(vec![("setup", Node::File(b"".to_vec(), false))]),
            &[&boot_out],
        );
        cache
    };

    let cache = make_cache();
    let client = cache.client();
    let dirs = Dirs::new();
    let plan = root
        .plan(
            &plain_pkg,
            None,
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    assert!(!cache.requested(&plain_text_path));
    let staged = plan
        .objects()
        .find(|o| o.store_path == plain_text_path)
        .expect("plain builtins.toFile must be staged");
    assert_eq!(
        fs::read(&staged.path).unwrap(),
        b"#!/bin/sh\necho hi > $out\n"
    );
    assert!(staged.references.is_empty());

    // 2. Chained builtins.toFile -> builtins.toFile -> copied source + .drv
    let chained_pkg = root.closure(&fetched, &system, "chained").unwrap();
    let outer_path = chained_pkg.derivations[&chained_pkg.drv_path].json["args"][0]
        .as_str()
        .unwrap()
        .to_owned();
    let inner_path = chained_pkg
        .generated_texts
        .keys()
        .find(|p| p.ends_with("-packages.tsv"))
        .unwrap()
        .clone();
    let data_path = chained_pkg
        .generated_sources
        .keys()
        .find(|p| p.ends_with("-data.txt"))
        .unwrap()
        .clone();
    let dep_drv = chained_pkg
        .source_derivations
        .keys()
        .find(|p| p.ends_with("-dep.drv"))
        .unwrap()
        .clone();

    let cache = make_cache();
    let client = cache.client();
    let dirs = Dirs::new();
    let plan = root
        .plan(
            &chained_pkg,
            None,
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    assert!(!cache.requested(&outer_path));
    assert!(!cache.requested(&inner_path));
    assert!(!cache.requested(&data_path));
    assert!(!cache.requested(&dep_drv));

    let outer_obj = plan
        .objects()
        .find(|o| o.store_path == outer_path)
        .expect("outer toFile must be staged");
    let inner_obj = plan
        .objects()
        .find(|o| o.store_path == inner_path)
        .expect("inner toFile must be staged");
    let data_obj = plan
        .objects()
        .find(|o| o.store_path == data_path)
        .expect("copied source referenced by inner toFile must be staged");
    let dep_obj = plan
        .objects()
        .find(|o| o.store_path == dep_drv)
        .expect("drv referenced by outer toFile must be staged");
    assert_eq!(fs::read(&data_obj.path).unwrap(), b"payload\n");
    assert_eq!(
        fs::read(&inner_obj.path).unwrap(),
        chained_pkg.generated_texts[&inner_path].contents
    );
    assert_eq!(
        fs::read(&outer_obj.path).unwrap(),
        chained_pkg.generated_texts[&outer_path].contents
    );
    assert_eq!(
        fs::read_to_string(&dep_obj.path).unwrap(),
        chained_pkg.source_derivations[&dep_drv]
    );
    assert_eq!(inner_obj.references, BTreeSet::from([data_path.clone()]));
    assert_eq!(
        outer_obj.references,
        BTreeSet::from([inner_path.clone(), dep_drv.clone()])
    );

    // 3. dev_shell_inputs also stages generated_texts and their transitive refs
    let shell_closure = root
        .installable_closure(
            &fetched,
            &system,
            jdix_nix_build::Installable::DevShell(None),
        )
        .unwrap();
    let cache = make_cache();
    let client = cache.client();
    let dirs = Dirs::new();
    let shell_sources = BTreeMap::from([(
        data_path.clone(),
        shell_closure.generated_sources[&data_path].as_slice(),
    )]);
    let shell_objs = jdix_nix_build::dev_shell_inputs(
        &shell_closure,
        &client,
        &dirs.store,
        &shell_sources,
        |key| cache.fetch(key),
    )
    .unwrap();
    assert!(shell_objs.iter().any(|o| o.store_path == outer_path));
    assert!(shell_objs.iter().any(|o| o.store_path == inner_path));
    assert!(shell_objs.iter().any(|o| o.store_path == dep_drv));
    assert!(!cache.requested(&outer_path));
    assert!(!cache.requested(&inner_path));

    // 4. Tampered contents fail closed
    let mut tampered = plain_pkg.clone();
    tampered
        .generated_texts
        .get_mut(&plain_text_path)
        .unwrap()
        .contents = b"tampered\n".to_vec();
    let cache = make_cache();
    let client = cache.client();
    let dirs = Dirs::new();
    let err = root
        .plan(
            &tampered,
            None,
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .err()
        .expect("tampered generated_texts contents must fail");
    assert!(matches!(err, BuildError::Invalid(_)), "unexpected: {err}");

    // 5. Cycle among generated_texts fails closed
    let mut cyclic = chained_pkg.clone();
    cyclic
        .generated_texts
        .get_mut(&inner_path)
        .unwrap()
        .references
        .insert(outer_path.clone());
    let cache = make_cache();
    let client = cache.client();
    let dirs = Dirs::new();
    let err = root
        .plan(
            &cyclic,
            None,
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .err()
        .expect("cycle in generated_texts must fail");
    assert!(matches!(err, BuildError::Invalid(_)), "unexpected: {err}");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn sandboxed_build_reads_discarded_drv_source_closure_and_replays_offline() {
    use jdix_nix_build::LocalFlake;

    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let system = format!("{}-linux", std::env::consts::ARCH);
    let flake = r#"{
      outputs = { self }: let
        system = "SYSTEM";
        boot = derivation { name = "boot"; inherit system; builder = "/never-run"; };
        sh = "${boot}/bin/sh";
        stdenv = derivation { name = "stdenv"; inherit system; shell = sh; builder = sh; };
        dep = derivation {
          name = "dep";
          inherit system;
          builder = "/never-run";
          src = ./dep-src.txt;
        };
        fixture = derivation {
          name = "build-fail";
          inherit system dep;
          builder = "/never-run";
          src = ./fixture.txt;
        };
      in {
        packages.SYSTEM.default = derivation {
          name = "consumer";
          inherit system stdenv;
          builder = sh;
          fixture = builtins.unsafeDiscardOutputDependency fixture.drvPath;
          depDrv = builtins.unsafeDiscardStringContext dep.drvPath;
          fixtureSrc = builtins.unsafeDiscardStringContext "${./fixture.txt}";
          depSrc = builtins.unsafeDiscardStringContext "${./dep-src.txt}";
          args = [ "-ec" ''
            test -f "$fixture"
            test -f "$depDrv"
            read -r a < "$fixtureSrc"
            read -r b < "$depSrc"
            printf '%s:%s\n' "$a" "$b" > "$out"
          '' ];
        };
      };
    }"#
    .replace("SYSTEM", &system);
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("flake.nix"), flake).unwrap();
    fs::write(tmp.path().join("dep-src.txt"), "dep-ok\n").unwrap();
    fs::write(tmp.path().join("fixture.txt"), "fixture-ok\n").unwrap();
    let root = LocalFlake::snapshot(tmp.path(), |_| true).unwrap();
    let sources = root
        .fetch::<io::Empty>(|_| panic!("no flake inputs"))
        .unwrap();
    let pkg = root.closure(&sources, &system, "default").unwrap();
    let env = &pkg.derivations[&pkg.drv_path].json["env"];
    let boot_out = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap();
    let mut cache = FakeCache::new();
    cache.add(
        boot_out,
        Node::Dir(vec![(
            "bin",
            Node::Dir(vec![("sh", Node::File(shell, true))]),
        )]),
        &[],
    );
    cache.add(
        env["stdenv"].as_str().unwrap(),
        Node::Dir(vec![("setup", Node::File(b"exit 1".to_vec(), false))]),
        &[boot_out],
    );
    let client = cache.client();
    let dirs = Dirs::new();
    let recorded = root
        .plan_recorded(
            &pkg,
            "out",
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            |key| cache.fetch(key),
        )
        .unwrap();
    let (report, receipt) = recorded
        .execute_trusted(&dirs.prefix, &dirs.prefix)
        .unwrap();
    assert_eq!(
        fs::read_to_string(&report.relocation.objects[0].path).unwrap(),
        "fixture-ok:dep-ok\n"
    );

    let replay_prefix = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let replay_path = replay_prefix.path().canonicalize().unwrap();
    let replayed = receipt
        .replay(
            &root,
            (&pkg, "out"),
            &client,
            dirs.build_dirs(),
            PlanOptions::new(),
            (&replay_path, &replay_path),
        )
        .unwrap();
    assert_eq!(
        fs::read_to_string(&replayed.relocation.objects[0].path).unwrap(),
        "fixture-ok:dep-ok\n"
    );
}

#[cfg(target_os = "linux")]
#[path = "closure/generated.rs"]
mod generated;
#[cfg(target_os = "linux")]
#[path = "closure/yarn_deps.rs"]
mod yarn_deps;
