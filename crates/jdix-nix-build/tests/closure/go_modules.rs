//! ClosurePlan's choice among `buildGoModule` dependencies with the same
//! output, and what it vendors from a cached source.
use super::*;
use jdix_nix_build::{BuildGraph, Fetcher, PublicGoProxy, StoreInputs};
use std::io::Write;
use zip::{ZipWriter, write::SimpleFileOptions};

pub(super) const GO_SRC: &str = "/nix/store/55555555555555555555555555555555-source";
const UNCACHED: &str = "/nix/store/99999999999999999999999999999999-source";
const GO_BUILDER: &str = "/nix/store/22222222222222222222222222222222-default-builder.sh";
const GO: &str = "/nix/store/33333333333333333333333333333333-go-1.25.4";
const NAME: &str = "app-1.0-go-modules";
pub(super) const ZIP_URL: &str = "https://proxy.golang.org/example.org/lib/@v/v1.2.3.zip";
pub(super) const MOD_URL: &str = "https://proxy.golang.org/example.org/lib/@v/v1.2.3.mod";
const LIB_MOD: &str = "module example.org/lib\n\ngo 1.20\n";
pub(super) const LIB: &str = "package lib\n";
pub(super) const APP_MOD: &str =
    "module example.org/app\n\ngo 1.24\n\nrequire example.org/lib v1.2.3\n";
const APP: &str = "package main\n\nimport _ \"example.org/lib\"\n\nfunc main() {}\n";
pub(super) const LIST: &str = "# example.org/lib v1.2.3\n## explicit; go 1.20\nexample.org/lib\n";
const BUILD: &str = r#"runHook preBuild

if [ -d vendor ]; then
  echo "vendor folder exists, please set 'vendorHash = null;' in your expression"
  exit 10
fi

export GIT_SSL_CAINFO=$NIX_SSL_CERT_FILE
if (( "${NIX_DEBUG:-0}" >= 1 )); then
  goModVendorFlags+=(-v)
fi
go mod vendor "${goModVendorFlags[@]}"

mkdir -p vendor

runHook postBuild
"#;
const CONFIGURE: &str = r#"runHook preConfigure
export GOCACHE=$TMPDIR/go-cache
export GOPATH="$TMPDIR/go"
cd "$modRoot"
runHook postConfigure
"#;
const INSTALL: &str = r#"runHook preInstall

cp -r --reflink=auto vendor $out

if ! [ "$(ls -A $out)" ]; then
  echo "vendor folder is empty, please set 'vendorHash = null;' in your expression"
  exit 10
fi

runHook postInstall
"#;

// Those of NixOS 21.05 to 22.05.
const OLD_GO: &str = "/nix/store/33333333333333333333333333333333-go-1.16.13";
const OLD_BUILD: &str = r#"runHook preBuild
  if [ -d vendor ]; then
    echo "vendor folder exists, please set 'vendorSha256 = null;' in your expression"
    exit 10
  fi

go mod vendor


  mkdir -p vendor

  runHook postBuild
"#;
// Those with `proxyVendor`.
const PROXY_BUILD: &str = r#"runHook preBuild

if [ -d vendor ]; then
  echo "vendor folder exists, please set 'vendorHash = null;' in your expression"
  exit 10
fi

export GIT_SSL_CAINFO=$NIX_SSL_CERT_FILE
mkdir -p "$GOPATH/pkg/mod/cache/download"
go mod download

mkdir -p vendor

runHook postBuild
"#;
const PROXY_INSTALL: &str = r#"runHook preInstall

rm -rf "$GOPATH/pkg/mod/cache/download/sumdb"
cp -r --reflink=auto "$GOPATH/pkg/mod/cache/download" $out

if ! [ "$(ls -A $out)" ]; then
  echo "vendor folder is empty, please set 'vendorHash = null;' in your expression"
  exit 10
fi

runHook postInstall
"#;
const OLD_INSTALL: &str = r#"runHook preInstall
cp -r --reflink=auto vendor $out
runHook postInstall
"#;

fn file(text: &str) -> Node {
    Node::File(text.into(), false)
}

fn h1(files: &[(&str, &str)]) -> String {
    let lines = files
        .iter()
        .map(|(name, text)| format!("{}  {name}\n", hex::encode(Sha256::digest(text))));
    let digest = Sha256::digest(lines.collect::<String>());
    format!("h1:{}", BASE64_STANDARD.encode(digest))
}

pub(super) fn source(lib: &str) -> Node {
    let zip = h1(&[
        ("example.org/lib@v1.2.3/go.mod", LIB_MOD),
        ("example.org/lib@v1.2.3/lib.go", lib),
    ]);
    let module = h1(&[("go.mod", LIB_MOD)]);
    let sums = format!("example.org/lib v1.2.3 {zip}\nexample.org/lib v1.2.3/go.mod {module}\n");
    Node::Dir(vec![
        ("go.mod", file(APP_MOD)),
        ("go.sum", file(&sums)),
        ("main.go", file(APP)),
    ])
}

fn expected() -> Node {
    let lib = Node::Dir(vec![("lib.go", file(LIB))]);
    Node::Dir(vec![
        ("example.org", Node::Dir(vec![("lib", lib)])),
        ("modules.txt", file(LIST)),
    ])
}

fn output() -> (String, FixedHash) {
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, &expected());
    let hash = FixedHash::Nar(Sha256::digest(&nar).into());
    (FixedOutput::from_hash(NAME, hash).unwrap().path, hash)
}

/// The `goModules` of `buildGoModule` for `src`.
pub(super) fn modules(src: &str) -> Value {
    let (out, hash) = output();
    let mut drv = derivation(
        NAME,
        None,
        json!({
            "buildPhase": BUILD,
            "configurePhase": CONFIGURE,
            "dontFixup": "1",
            "installPhase": INSTALL,
            "modRoot": "./",
            "name": NAME,
            "nativeBuildInputs": GO,
            "out": out,
            "outputHash": hash.sri(),
            "outputHashMode": "recursive",
            "src": src,
        }),
        &[],
        &[GO_BUILDER],
    );
    drv["inputs"]["srcs"] = json!([base(GO_BUILDER), base(src)]);
    drv["builder"] = json!(format!("{BUSYBOX}/bin/bash"));
    drv["args"] = json!(["-e", GO_BUILDER]);
    drv["outputs"]["out"] = json!({ "hash": hash.sri(), "method": "nar" });
    drv
}

/// The same from a nixpkgs that had Go 1.16.
fn old_modules(src: &str) -> Value {
    let mut drv = modules(src);
    let env = &mut drv["env"];
    env["buildPhase"] = json!(OLD_BUILD);
    env["installPhase"] = json!(OLD_INSTALL);
    env["nativeBuildInputs"] = json!(OLD_GO);
    env["GO111MODULE"] = json!("on");
    drv
}

/// The same with `proxyVendor`, for an output with `hash`.
fn proxy_modules(hash: &FixedHash) -> (String, Value) {
    let out = FixedOutput::from_hash(NAME, *hash).unwrap().path;
    let mut drv = modules(GO_SRC);
    let env = &mut drv["env"];
    env["buildPhase"] = json!(PROXY_BUILD);
    env["installPhase"] = json!(PROXY_INSTALL);
    env["out"] = json!(out);
    env["outputHash"] = json!(hash.sri());
    drv["outputs"]["out"]["hash"] = json!(hash.sri());
    (out, drv)
}

/// The package with two sources of the same output path, in `.drv` order.
pub(super) fn siblings(first: Value, second: Value) -> FlakeClosure {
    let mut closure = with_second_source();
    let (out, _) = output();
    for (drv, json) in [(SRC_DRV, first), (SRC2_DRV, second)] {
        let entry = closure.derivations.get_mut(drv).unwrap();
        entry.outputs.insert("out".into(), out.clone());
        entry.json = json;
    }
    closure.derivations.get_mut(ROOT_DRV).unwrap().json["env"]["src"] = json!(out);
    let sources = [GO_BUILDER, GO_SRC, UNCACHED].map(Into::into);
    closure.sources.extend(sources);
    closure
}

pub(super) fn cache(lib: &str) -> FakeCache {
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV]);
    cache.add(GO_SRC, source(lib), &[]);
    cache
}

fn plan(
    dirs: &Dirs,
    closure: &FlakeClosure,
    cache: &FakeCache,
    proxy: &PublicGoProxy,
) -> Result<ClosurePlan, BuildError> {
    ClosurePlan::new(
        closure,
        Some("out"),
        &cache.client(),
        dirs.build_dirs(),
        ClosureOptions::new().with_public_go_proxy(proxy),
        |key| cache.fetch(key),
    )
}

pub(super) fn get(url: &str, lib: &str) -> std::io::Result<Cursor<Vec<u8>>> {
    if url == MOD_URL {
        return Ok(Cursor::new(LIB_MOD.into()));
    }
    assert_eq!(url, ZIP_URL);
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, text) in [("go.mod", LIB_MOD), ("lib.go", lib)] {
        let name = format!("example.org/lib@v1.2.3/{name}");
        zip.start_file(name, SimpleFileOptions::default())?;
        zip.write_all(text.as_bytes())?;
    }
    Ok(Cursor::new(zip.finish()?.into_inner()))
}

fn approved() -> PublicGoProxy {
    PublicGoProxy::new([("example.org/lib", "v1.2.3")]).unwrap()
}

#[test]
fn plans_the_first_sibling_that_can_be_vendored() {
    let good = modules(GO_SRC);
    let mut proxied = good.clone();
    // Not what nixpkgs has for `proxyVendor`.
    proxied["env"]["buildPhase"] = json!(BUILD.replace("mod vendor", "mod download"));
    for (first, second, chosen) in [
        (good.clone(), good.clone(), SRC_DRV),
        (old_modules(GO_SRC), good.clone(), SRC_DRV),
        (proxied, good.clone(), SRC2_DRV),
        (modules(UNCACHED), good, SRC2_DRV),
    ] {
        let closure = siblings(first, second);
        let dirs = Dirs::new();
        let plan = plan(&dirs, &closure, &cache(LIB), &approved()).unwrap();
        assert_eq!(plan.fetches(), [chosen]);
    }
}

/// Whether each module is approved is only known when it is too late for another
/// choice, so also a sibling that reads a lockfile comes first.
#[test]
fn any_other_sibling_is_chosen_before_vendoring() {
    let mut yarn = modules(GO_SRC);
    let env = yarn["env"].as_object_mut().unwrap();
    for key in ["configurePhase", "dontFixup", "installPhase", "modRoot"] {
        env.remove(key);
    }
    env.insert("buildPhase".into(), json!(yarn_classic::BUILD_PHASE));
    env.insert("dontInstall".into(), json!("1"));
    env.insert("nativeBuildInputs".into(), json!(yarn_classic::YARN_TOOL));
    let go = modules(GO_SRC);
    for (first, second, chosen) in [(go.clone(), yarn.clone(), SRC2_DRV), (yarn, go, SRC_DRV)] {
        let closure = siblings(first, second);
        let dirs = Dirs::new();
        for policy in [PublicGoProxy::default(), PublicGoProxy::undecided()] {
            let plan = plan(&dirs, &closure, &cache(LIB), &policy).unwrap();
            assert_eq!(plan.fetches(), [chosen]);
        }
    }
}

#[test]
fn vendors_only_approved_modules_from_a_cached_source() {
    let mut closure = siblings(modules(GO_SRC), modules(GO_SRC));
    closure.drv_path = SRC_DRV.into();
    let dirs = Dirs::new();
    let cache = cache(LIB);
    // Without any approval there is no plan, in either planner.
    let error = dirs.plan_closure(&closure, &cache).map(|_| ()).unwrap_err();
    assert!(error.to_string().contains("requires host approval"));
    let refuse =
        |url: &str| -> std::io::Result<Cursor<Vec<u8>>> { panic!("unexpected download of {url}") };
    for drv in [modules(GO_SRC), old_modules(GO_SRC)] {
        let doc = json!({ "derivations": { base(SRC_DRV): drv }, "version": 4 });
        let doc = serde_json::to_vec(&doc).unwrap();
        let graph =
            BuildGraph::from_json(&doc, base(SRC_DRV), &dirs.builds, &StoreInputs::default());
        let error = graph
            .unwrap()
            .execute_trusted_with_fetcher(&mut BuildCache::default(), &mut Fetcher::new(refuse));
        let error = error.map(|_| ()).unwrap_err().to_string();
        assert!(error.contains("requires host approval"), "{error}");
    }

    // `go.sum` names the modules, but does not approve them.
    let other = PublicGoProxy::new([("example.org/other", "v1.0.0")]).unwrap();
    let refused = plan(&dirs, &closure, &cache, &other).unwrap();
    let refused = refused.execute_trusted(
        &mut BuildCache::default(),
        refuse,
        &dirs.prefix,
        &dirs.prefix,
    );
    let error = refused.map(|_| ()).unwrap_err().to_string();
    assert!(error.contains("requires host approval to get example.org/lib@v1.2.3"));

    let plan = plan(&dirs, &closure, &cache, &approved()).unwrap();
    let report = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url| get(url, LIB),
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    assert_eq!(report.fetched[0].store_path, output().0);
    assert_eq!(report.fetched[0].nar_hash, node_nar_hash(&expected()));
}

const INFO_URL: &str = "https://proxy.golang.org/example.org/lib/@v/v1.2.3.info";

fn info(day: u32) -> String {
    format!("{{\"Version\":\"v1.2.3\",\"Time\":\"2024-01-0{day}T00:00:00Z\"}}")
}

/// Of what `proxyVendor` has, with the metadata of the first day.
fn downloaded_hash() -> FixedHash {
    let text = |url: &str| -> Vec<u8> { get(url, LIB).unwrap().into_inner() };
    let zip = text(ZIP_URL);
    let hash = h1(&[
        ("example.org/lib@v1.2.3/go.mod", LIB_MOD),
        ("example.org/lib@v1.2.3/lib.go", LIB),
    ]);
    let expected = Node::Dir(vec![(
        "example.org",
        Node::Dir(vec![(
            "lib",
            Node::Dir(vec![(
                "@v",
                Node::Dir(vec![
                    ("list", file("v1.2.3\n")),
                    ("v1.2.3.info", file(&info(1))),
                    ("v1.2.3.lock", file("")),
                    ("v1.2.3.mod", file(LIB_MOD)),
                    ("v1.2.3.zip", Node::File(zip, false)),
                    ("v1.2.3.ziphash", file(&hash)),
                ]),
            )]),
        )]),
    )]);
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, &expected);
    FixedHash::Nar(Sha256::digest(&nar).into())
}

/// The metadata has no hash of its own, so nothing is left of an output with
/// other metadata than that of the pinned one.
#[test]
fn downloads_modules_with_the_metadata_that_is_pinned() {
    let hash = downloaded_hash();
    let (out, drv) = proxy_modules(&hash);
    let run = |day: u32, proxy: &PublicGoProxy| {
        let mut closure = siblings(drv.clone(), drv.clone());
        for name in [SRC_DRV, SRC2_DRV] {
            let entry = closure.derivations.get_mut(name).unwrap();
            entry.outputs.insert("out".into(), out.clone());
        }
        closure.drv_path = SRC_DRV.into();
        let dirs = Dirs::new();
        let mut urls = Vec::new();
        let plan = plan(&dirs, &closure, &cache(LIB), proxy).unwrap();
        let report = plan.execute_trusted(
            &mut BuildCache::default(),
            |url| {
                urls.push(url.to_owned());
                if url == INFO_URL {
                    return Ok(Cursor::new(info(day).into()));
                }
                get(url, LIB)
            },
            &dirs.prefix,
            &dirs.prefix,
        );
        let report = report.map(|report| report.fetched[0].store_path.clone());
        // What was written before the hash was checked is gone.
        let left = std::fs::read_dir(&dirs.builds).unwrap().count();
        (report.map_err(|error| error.to_string()), urls, left)
    };

    let (report, urls, _) = run(1, &approved());
    assert_eq!(report.unwrap(), out);
    assert_eq!(urls, [MOD_URL, ZIP_URL, INFO_URL]);

    let (report, _, left) = run(2, &approved());
    let error = report.unwrap_err();
    assert!(error.contains("may have changed the metadata"), "{error}");
    assert!(
        error.contains("it was fetched for example.org/lib@v1.2.3"),
        "{error}"
    );
    assert_eq!(left, 0);

    let other = PublicGoProxy::new([("example.org/other", "v1.0.0")]).unwrap();
    let (report, urls, _) = run(1, &other);
    let error = report.unwrap_err();
    assert!(error.contains("requires host approval to get example.org/lib@v1.2.3"));
    assert!(urls.is_empty());
}

#[test]
fn vendors_for_an_older_nixpkgs() {
    let app = APP_MOD.replace("go 1.24", "go 1.16");
    let list = "# example.org/lib v1.2.3\n## explicit\nexample.org/lib\n";
    let lib = Node::Dir(vec![("go.mod", file(LIB_MOD)), ("lib.go", file(LIB))]);
    let expected = Node::Dir(vec![
        ("example.org", Node::Dir(vec![("lib", lib)])),
        ("modules.txt", file(list)),
    ]);
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, &expected);
    let hash = FixedHash::Nar(Sha256::digest(&nar).into());
    let out = FixedOutput::from_hash(NAME, hash).unwrap().path;
    let mut drv = old_modules(GO_SRC);
    drv["env"]["out"] = json!(out);
    drv["env"]["outputHash"] = json!(hash.sri());
    drv["outputs"]["out"]["hash"] = json!(hash.sri());
    let mut closure = siblings(drv.clone(), drv);
    for drv in [SRC_DRV, SRC2_DRV] {
        let entry = closure.derivations.get_mut(drv).unwrap();
        entry.outputs.insert("out".into(), out.clone());
    }
    closure.drv_path = SRC_DRV.into();
    let Node::Dir(mut files) = source(LIB) else {
        unreachable!()
    };
    files[0].1 = file(&app);
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV]);
    cache.add(GO_SRC, Node::Dir(files), &[]);
    let dirs = Dirs::new();
    let plan = plan(&dirs, &closure, &cache, &approved()).unwrap();
    let report = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url| get(url, LIB),
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    assert_eq!(report.fetched[0].store_path, out);
    assert_eq!(report.fetched[0].nar_hash, node_nar_hash(&expected));
}

#[test]
fn a_mismatch_names_the_hooks_that_did_not_run() {
    let changed = "package lib // changed\n";
    let mut patched = modules(GO_SRC);
    patched["env"]["postPatch"] = json!("rm lib_test.go");
    for (drv, hint) in [(modules(GO_SRC), false), (patched, true)] {
        let mut closure = siblings(drv.clone(), drv);
        closure.drv_path = SRC_DRV.into();
        let dirs = Dirs::new();
        let plan = plan(&dirs, &closure, &cache(changed), &approved()).unwrap();
        let result = plan.execute_trusted(
            &mut BuildCache::default(),
            |url| get(url, changed),
            &dirs.prefix,
            &dirs.prefix,
        );
        let error = result.map(|_| ()).unwrap_err().to_string();
        assert!(error.contains("mismatch"), "{error}");
        assert_eq!(
            error.contains("postPatch did not run here"),
            hint,
            "{error}"
        );
    }
}

const PATCH: &str = "/nix/store/77777777777777777777777777777777-lib.patch";

/// `drv` with the patch `text` as well, and the cache that has it.
pub(super) fn patched(mut drv: Value, source: Node, text: &str) -> (FlakeClosure, FakeCache) {
    drv["env"]["patches"] = json!(PATCH);
    let sources = drv["inputs"]["srcs"].as_array_mut().unwrap();
    sources.push(json!(base(PATCH)));
    let out = drv["env"]["out"].as_str().unwrap().to_owned();
    let mut closure = siblings(drv.clone(), drv);
    for name in [SRC_DRV, SRC2_DRV] {
        let entry = closure.derivations.get_mut(name).unwrap();
        entry.outputs.insert("out".into(), out.clone());
    }
    closure.drv_path = SRC_DRV.into();
    closure.sources.insert(PATCH.into());
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV]);
    cache.add(GO_SRC, source, &[]);
    cache.add(PATCH, file(text), &[]);
    (closure, cache)
}

/// Without the module in `go.mod` and `go.sum`, and the patch that adds it.
pub(super) fn without_lib(lib: &str) -> (Node, String) {
    let Node::Dir(mut files) = source(lib) else {
        unreachable!()
    };
    let Node::File(sums, _) = &files[1].1 else {
        unreachable!()
    };
    let sums = String::from_utf8(sums.clone()).unwrap();
    let mut lines = sums.lines();
    let patch = format!(
        "--- a/go.mod
+++ b/go.mod
@@ -1,3 +1,5 @@
 module example.org/app
 
 go 1.24
+
+require example.org/lib v1.2.3
--- /dev/null
+++ b/go.sum
@@ -0,0 +1,2 @@
+{}
+{}
",
        lines.next().unwrap(),
        lines.next().unwrap()
    );
    files.remove(1);
    files[0].1 = file("module example.org/app\n\ngo 1.24\n");
    (Node::Dir(files), patch)
}

/// The patched files decide what is downloaded, and it is held to them.
#[test]
fn vendors_what_the_patched_files_list() {
    let (source, patch) = without_lib(LIB);
    let (closure, cache) = patched(modules(GO_SRC), source, &patch);
    let run = |served: &'static str, policy: &PublicGoProxy| {
        let dirs = Dirs::new();
        let mut urls = Vec::new();
        let result = plan(&dirs, &closure, &cache, policy)
            .unwrap()
            .execute_trusted(
                &mut BuildCache::default(),
                |url| {
                    urls.push(url.to_owned());
                    get(url, served)
                },
                &dirs.prefix,
                &dirs.prefix,
            )
            .map_err(|error| error.to_string());
        // Nor is anything left of the patched copy of the source.
        let copies = walk_names(&dirs.builds);
        assert!(!copies.contains("main.go"), "{copies:?}");
        (
            result.map(|report| report.fetched[0].nar_hash.clone()),
            urls,
        )
    };
    let (hash, urls) = run(LIB, &approved());
    assert_eq!(hash.unwrap(), node_nar_hash(&expected()));
    assert_eq!(urls, [MOD_URL, ZIP_URL]);

    let (error, _) = run("package lib // other\n", &approved());
    let error = error.unwrap_err();
    assert!(
        error.contains("does not match its hash in go.sum"),
        "{error}"
    );

    let other = PublicGoProxy::new([("example.org/other", "v1.0.0")]).unwrap();
    let (error, urls) = run(LIB, &other);
    let error = error.unwrap_err();
    assert!(
        error.contains("requires host approval to get example.org/lib@v1.2.3"),
        "{error}"
    );
    assert!(urls.is_empty());
}

fn walk_names(dir: &std::path::Path) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            names.insert(entry.file_name().into_string().unwrap());
            if entry.file_type().unwrap().is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    names
}

/// jdix 1.9 did not read the patches, so its receipts do not say whether the binary
/// cache has them. What it built stays usable without a network.
#[test]
fn receipts_from_before_patches_were_read_still_restore() {
    use jdix_nix_build::{LocalBuildReceipt, LocalFlake, PlanOptions};
    // A patch without a meaning for the modules, as it built nothing else.
    let text =
        "--- a/main.go\n+++ b/main.go\n@@ -4,2 +4,2 @@\n \n-func main() {}\n+func main() { }\n";
    let (closure, cache) = patched(modules(GO_SRC), source(LIB), text);
    let dirs = Dirs::new();
    let flake = dirs.tmp.path().join("flake.nix");
    std::fs::write(flake, "{ outputs = { self }: {}; }").unwrap();
    let is_flake = |path: &std::path::Path| path == std::path::Path::new("flake.nix");
    let root = LocalFlake::snapshot(dirs.tmp.path(), is_flake).unwrap();
    let client = cache.client();
    let policy = approved();
    let options = || PlanOptions::new().with_public_go_proxy(&policy);
    let plan = root.plan_recorded(
        &closure,
        "out",
        &client,
        dirs.build_dirs(),
        options(),
        |key| cache.fetch(key),
    );
    let (_, receipt) = plan
        .unwrap()
        .execute_trusted_with_downloads(|url| get(url, LIB), &dirs.prefix, &dirs.prefix)
        .unwrap();
    let path = dirs.tmp.path().join("receipt.json");
    receipt.publish(&path).unwrap();
    let written: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let key = "77777777777777777777777777777777.narinfo";
    assert!(!written["inputs"]["narinfos"][key].is_null());
    let mut old = written.clone();
    let narinfos = old["inputs"]["narinfos"].as_object_mut().unwrap();
    narinfos.remove(key).unwrap();
    for (name, receipt) in [("new", written), ("old", old)] {
        let bytes = serde_json::to_vec(&receipt).unwrap();
        let path = dirs.tmp.path().join(name);
        std::fs::write(&path, &bytes).unwrap();
        let receipt = LocalBuildReceipt::open(&path, Sha256::digest(&bytes).into()).unwrap();
        let restored = receipt.restore_package(
            &root,
            &closure,
            "out",
            &client,
            dirs.build_dirs(),
            options(),
        );
        if let Err(error) = restored {
            panic!("{name}: {error}");
        }
    }
}

#[test]
fn downloads_what_the_patched_files_list() {
    let (source, patch) = without_lib(LIB);
    let hash = downloaded_hash();
    let (out, drv) = proxy_modules(&hash);
    let (closure, cache) = patched(drv, source, &patch);
    let dirs = Dirs::new();
    let mut urls = Vec::new();
    let report = plan(&dirs, &closure, &cache, &approved())
        .unwrap()
        .execute_trusted(
            &mut BuildCache::default(),
            |url| {
                urls.push(url.to_owned());
                if url == INFO_URL {
                    return Ok(Cursor::new(info(1).into()));
                }
                get(url, LIB)
            },
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    assert_eq!(report.fetched[0].store_path, out);
    assert_eq!(urls, [MOD_URL, ZIP_URL, INFO_URL]);
}
