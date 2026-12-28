//! One question about every Go module before the public Go proxy hears of any.
use super::go_modules::{APP_MOD, GO_SRC, LIB, LIST, MOD_URL, ZIP_URL, cache, modules};
use super::go_modules::{get, patched, siblings, source, without_lib};
use super::go_proxy::{FETCH, WRAPPER};
use super::*;
use jdix_nix_build::{BuildGraph, Fetcher, GoProxyRequest, PublicGoProxy, StoreInputs};
use std::cell::RefCell;
use std::io::Write;
use zip::{ZipWriter, write::SimpleFileOptions};

const VENDOR_URL: &str = "https://example.invalid/vendor.zip";
const TREE_URL: &str = "https://proxy.golang.org/git.corp.example/team/app/@v/v0.1.0.zip";
const FILE: &str = "/nix/store/7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c-source";
const TREE: &str = "git.corp.example/team/app";

/// A module with the files of `GO_SRC`, as gomod2nix fetches it.
fn tree() -> (String, Value) {
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, &source(LIB));
    let hash = FixedHash::Nar(Sha256::digest(&nar).into());
    let name = "app_v0.1.0";
    let path = FixedOutput::from_hash(name, hash).unwrap().path;
    let mut drv = fetchurl();
    drv.as_object_mut().unwrap().remove("structuredAttrs");
    drv["name"] = json!(name);
    drv["builder"] = json!(format!("{BUSYBOX}/bin/bash"));
    drv["args"] = json!([
        "-e",
        format!("/nix/store/{WRAPPER}"),
        format!("/nix/store/{FETCH}")
    ]);
    drv["inputs"]["srcs"] = json!([FETCH, WRAPPER]);
    drv["env"] = json!({"out": path, "goPackagePath": TREE, "version": "v0.1.0"});
    drv["outputs"]["out"] = json!({"hash": hash.sri(), "method": hash.method()});
    (path, drv)
}

fn download(url: &str) -> io::Result<Cursor<Vec<u8>>> {
    if url == VENDOR_URL {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, text) in [("example.org/lib/lib.go", LIB), ("modules.txt", LIST)] {
            zip.start_file(format!("vendor/{name}"), SimpleFileOptions::default())?;
            zip.write_all(text.as_bytes())?;
        }
        return Ok(Cursor::new(zip.finish()?.into_inner()));
    }
    if url != TREE_URL {
        return get(url, LIB);
    }
    let Node::Dir(files) = source(LIB) else {
        unreachable!()
    };
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, node) in files {
        let Node::File(text, _) = node else {
            unreachable!()
        };
        zip.start_file(
            format!("{TREE}@v0.1.0/{name}"),
            SimpleFileOptions::default(),
        )?;
        zip.write_all(&text)?;
    }
    Ok(Cursor::new(zip.finish()?.into_inner()))
}

/// The package with a `buildGoModule` dependency on `src` and a gomod2nix one.
fn both(src: &str) -> FlakeClosure {
    let (path, drv) = tree();
    let mut closure = siblings(modules(src), drv);
    let second = closure.derivations.get_mut(SRC2_DRV).unwrap();
    second.outputs.insert("out".into(), path.clone());
    closure.derivations.get_mut(ROOT_DRV).unwrap().json["env"]["other"] = json!(path);
    closure
}

type Asked = Vec<Vec<(String, bool, Vec<String>)>>;

/// Realize the development shell of `closure`, giving `answers` in turn, and
/// return the result, the questions and what was downloaded.
fn run(
    closure: &FlakeClosure,
    policy: &PublicGoProxy,
    answers: &[bool],
) -> (Result<usize, String>, Asked, Vec<String>) {
    run_with(cache(LIB), closure, policy, answers)
}

fn run_with(
    mut cache: FakeCache,
    closure: &FlakeClosure,
    policy: &PublicGoProxy,
    answers: &[bool],
) -> (Result<usize, String>, Asked, Vec<String>) {
    let (root, _) = super::replay::package("root\n");
    populate(&mut cache, b"not executed", &[TOOL]);
    cache.add(FILE, Node::File(Vec::new(), false), &[]);
    let dirs = Dirs::new();
    let recorded = root
        .plan_dev_shell_recorded(
            closure,
            &cache.client(),
            dirs.build_dirs(),
            PlanOptions::new().with_public_go_proxy(policy),
            |key| cache.fetch(key),
        )
        .unwrap();
    let urls = RefCell::new(Vec::new());
    let mut asked = Vec::new();
    let result = recorded.realize_dev_shell_trusted_asking(
        closure,
        |request| {
            urls.borrow_mut().push(request.url.to_owned());
            let hosts = (request.url != VENDOR_URL).then_some(PublicGoProxy::HOSTS);
            assert_eq!(request.hosts, hosts);
            download(request.url)
        },
        |requests: &[GoProxyRequest]| {
            let list = requests.iter().map(|request| {
                let modules = request.modules().map(|(path, v)| format!("{path}@{v}"));
                (
                    request.drv().to_owned(),
                    request.go_sum().is_some(),
                    modules.collect(),
                )
            });
            asked.push(list.collect());
            Ok(answers[asked.len() - 1])
        },
    );
    let result = result
        .map(|(_, receipt)| receipt.fetched().len())
        .map_err(|error| error.to_string());
    (result, asked, urls.into_inner())
}

fn lib_request() -> (String, bool, Vec<String>) {
    (SRC_DRV.into(), true, vec!["example.org/lib@v1.2.3".into()])
}

fn tree_request() -> (String, bool, Vec<String>) {
    (SRC2_DRV.into(), false, vec![format!("{TREE}@v0.1.0")])
}

#[test]
fn asks_once_about_all_modules_before_any_is_requested() {
    let closure = both(GO_SRC);
    let undecided = PublicGoProxy::undecided();
    let (result, mut asked, urls) = run(&closure, &undecided, &[false]);
    let error = result.unwrap_err();
    assert!(
        error.contains("public Go proxy fetch requires host approval"),
        "{error}"
    );
    assert_eq!(urls, [""; 0]);
    asked[0].sort();
    assert_eq!(asked, [[lib_request(), tree_request()]]);

    let (result, asked, mut urls) = run(&closure, &undecided, &[true]);
    assert_eq!(result.unwrap(), 2);
    assert_eq!(asked.len(), 1);
    urls.sort();
    urls.dedup();
    assert!(urls.iter().any(|url| url == ZIP_URL));
    assert!(urls.iter().any(|url| url == TREE_URL));
    assert!(
        urls.iter()
            .all(|url| [ZIP_URL, MOD_URL, TREE_URL].contains(&url.as_str())),
        "{urls:?}"
    );
}

/// The host can leave out modules. Without one that is needed nothing is sent,
/// and a name that nobody asked about is not allowed.
#[test]
fn a_host_chooses_the_modules() {
    let closure = both(GO_SRC);
    let undecided = PublicGoProxy::undecided();
    let (lib, tree) = (("example.org/lib", "v1.2.3"), (TREE, "v0.1.0"));
    let other = ("example.org/other", "v1.0.0");
    for (chosen, runs) in [
        (Some(vec![lib, tree, other]), true),
        (Some(vec![lib]), false),
        (Some(vec![tree, other]), false),
        (Some(vec![]), false),
        (None, false),
    ] {
        let (root, _) = super::replay::package("root\n");
        let mut cache = cache(LIB);
        populate(&mut cache, b"not executed", &[TOOL]);
        cache.add(FILE, Node::File(Vec::new(), false), &[]);
        let dirs = Dirs::new();
        let options = PlanOptions::new().with_public_go_proxy(&undecided);
        let client = cache.client();
        let recorded =
            root.plan_dev_shell_recorded(&closure, &client, dirs.build_dirs(), options, |key| {
                cache.fetch(key)
            });
        let sent = RefCell::new(0);
        let result = recorded.unwrap().realize_dev_shell_trusted_choosing(
            &closure,
            |request| {
                *sent.borrow_mut() += 1;
                download(request.url)
            },
            |_| Ok(chosen.clone().map(|list| PublicGoProxy::new(list).unwrap())),
        );
        assert_eq!(result.is_ok(), runs, "{chosen:?}");
        assert_eq!(sent.into_inner() > 0, runs, "{chosen:?}");
    }
}

/// The host's own list needs no question, and does not grow by one.
#[test]
fn asks_only_about_modules_that_the_caller_did_not_approve() {
    let closure = both(GO_SRC);
    let all = [("example.org/lib", "v1.2.3"), (TREE, "v0.1.0")];
    let (result, asked, _) = run(&closure, &PublicGoProxy::new(all).unwrap(), &[]);
    assert_eq!((result.unwrap(), asked.len()), (2, 0));

    // Such a policy plans no module that it does not name, so only
    // `buildGoModule`, whose modules are known later, can need a question.
    let tree_only = PublicGoProxy::new([all[1]]).unwrap();
    let (result, asked, urls) = run(&closure, &tree_only, &[false]);
    assert!(result.unwrap_err().contains("requires host approval"));
    assert_eq!(asked, [[lib_request()]]);
    assert_eq!(urls, [""; 0]);
}

/// Its `go.sum` is known only once the source is there, which here is itself a
/// Go module. The first yes says nothing about the second list.
#[test]
fn a_source_that_is_a_go_module_is_asked_about_first() {
    let (path, _) = tree();
    let mut closure = both(&path);
    let go = &mut closure.derivations.get_mut(SRC_DRV).unwrap().json;
    go["inputs"]["srcs"].as_array_mut().unwrap().truncate(1);
    go["inputs"]["drvs"] = json!({ base(SRC2_DRV): { "outputs": ["out"], "dynamicOutputs": {} } });
    let undecided = PublicGoProxy::undecided();

    let (result, asked, urls) = run(&closure, &undecided, &[false]);
    assert!(result.is_err());
    assert_eq!(asked, [[tree_request()]]);
    assert_eq!(urls, [""; 0]);

    let (result, asked, urls) = run(&closure, &undecided, &[true, false]);
    assert!(result.is_err());
    assert_eq!(asked, [[tree_request()], [lib_request()]]);
    assert_eq!(urls, [TREE_URL]);

    let (result, asked, urls) = run(&closure, &undecided, &[true, true]);
    assert_eq!((result.unwrap(), asked.len()), (2, 2));
    // The source is fetched once.
    assert_eq!(urls.iter().filter(|url| *url == TREE_URL).count(), 1);
}

/// Every other way to run such a plan still refuses it.
#[test]
fn an_undecided_policy_approves_nothing() {
    let undecided = PublicGoProxy::undecided();
    assert_eq!(undecided.modules().count(), 0);
    let mut closure = both(GO_SRC);
    for drv in [SRC_DRV, SRC2_DRV] {
        closure.drv_path = drv.into();
        let dirs = Dirs::new();
        let cache = cache(LIB);
        let plan = ClosurePlan::new(
            &closure,
            Some("out"),
            &cache.client(),
            dirs.build_dirs(),
            ClosureOptions::new().with_public_go_proxy(&undecided),
            |key| cache.fetch(key),
        )
        .unwrap();
        let refused = plan.execute_trusted(
            &mut BuildCache::default(),
            |url| -> io::Result<Cursor<Vec<u8>>> { panic!("unexpected download of {url}") },
            &dirs.prefix,
            &dirs.prefix,
        );
        let error = refused.map(|_| ()).unwrap_err().to_string();
        assert!(error.contains("requires host approval"), "{error}");
    }
    // Nor does a graph without a question.
    let doc = json!({ "derivations": { base(SRC_DRV): modules(GO_SRC) }, "version": 4 });
    let doc = serde_json::to_vec(&doc).unwrap();
    let dirs = Dirs::new();
    let graph = BuildGraph::from_json(&doc, base(SRC_DRV), &dirs.builds, &StoreInputs::default());
    let refused = graph.unwrap().execute_trusted_with_fetcher(
        &mut BuildCache::default(),
        &mut Fetcher::new(|url: &str| -> io::Result<Cursor<Vec<u8>>> { panic!("{url}") }),
    );
    assert!(refused.is_err());
}

/// A Swift dependency with the output of [tree]. It refuses its source, which
/// is no directory.
fn swift_twin() -> Value {
    let (path, go) = tree();
    let hash = go["outputs"]["out"]["hash"].as_str().unwrap().to_owned();
    let mut swift = swiftpm_deps::swiftpm_deps(FILE, (path, hash));
    swift["env"]["name"] = go["name"].clone();
    swift["name"] = go["name"].clone();
    swift["outputs"] = go["outputs"].clone();
    swift
}

/// The package with two sources of the output of [tree].
fn twins(first: Value, second: Value) -> FlakeClosure {
    let (path, _) = tree();
    let mut closure = siblings(first, second);
    for name in [SRC_DRV, SRC2_DRV] {
        let entry = closure.derivations.get_mut(name).unwrap();
        entry.outputs.insert("out".into(), path.clone());
    }
    closure.derivations.get_mut(ROOT_DRV).unwrap().json["env"]["src"] = json!(path);
    closure.sources.insert(FILE.into());
    closure
}

/// A sibling that needs no proxy is chosen, so there is nothing to ask.
#[test]
fn another_way_to_the_same_output_is_chosen_before_asking() {
    let (go, swift) = (tree().1, swift_twin());
    for (first, second, chosen) in [(go.clone(), swift.clone(), SRC2_DRV), (swift, go, SRC_DRV)] {
        let closure = twins(first, second);
        let dirs = Dirs::new();
        let mut cache = cache(LIB);
        cache.add(FILE, Node::File(Vec::new(), false), &[]);
        let plan = ClosurePlan::new(
            &closure,
            Some("out"),
            &cache.client(),
            dirs.build_dirs(),
            ClosureOptions::new().with_public_go_proxy(&PublicGoProxy::undecided()),
            |key| cache.fetch(key),
        );
        assert_eq!(plan.unwrap().fetches(), [chosen]);
    }
}

/// A `fetchzip` of the vendor directory that `buildGoModule` makes.
fn vendor_zip() -> Value {
    let doc = include_str!("../fixtures/fixed/github-src.json");
    let mut doc: Value = serde_json::from_str(doc).unwrap();
    let mut zip = doc["derivations"]["868nkd38hmmjqp3a9vc2fllqhmfld6dp-source.drv"].take();
    let go = modules(GO_SRC);
    let attrs = &mut zip["structuredAttrs"];
    let script = attrs["postFetch"].as_str().unwrap();
    attrs["postFetch"] = json!(script.replace("download.tar.gz", "vendor.zip"));
    attrs["urls"] = json!([VENDOR_URL]);
    attrs["name"] = go["name"].clone();
    attrs["outputHash"] = go["env"]["outputHash"].clone();
    attrs["hash"] = go["env"]["outputHash"].clone();
    zip["env"]["out"] = go["env"]["out"].clone();
    zip["name"] = go["name"].clone();
    zip["outputs"] = go["outputs"].clone();
    zip["inputs"] = fetchurl()["inputs"].clone();
    zip
}

/// `buildGoModule` counts as a fallback too, before anybody decided. So nobody
/// is asked, and the proxy gets nothing, if a sibling can do without it.
#[test]
fn vendoring_is_not_asked_about_if_a_sibling_needs_no_proxy() {
    let undecided = PublicGoProxy::undecided();
    let (go, zip) = (modules(GO_SRC), vendor_zip());
    for (first, second) in [(go.clone(), zip.clone()), (zip, go.clone())] {
        let (result, asked, urls) = run(&siblings(first, second), &undecided, &[]);
        assert_eq!((result.unwrap(), asked.len()), (1, 0));
        assert_eq!(urls, [VENDOR_URL]);
    }
    // Without one, the question is asked.
    let (result, asked, urls) = run(&siblings(go.clone(), go), &undecided, &[false]);
    assert!(result.unwrap_err().contains("requires host approval"));
    assert_eq!((asked, urls.len()), (vec![vec![lib_request()]], 0));
}

/// The chosen one refuses its source, so the Go module takes over, which is
/// known only then.
#[test]
fn a_go_module_that_takes_over_is_asked_about() {
    let closure = twins(swift_twin(), tree().1);
    let undecided = PublicGoProxy::undecided();
    let (result, asked, urls) = run(&closure, &undecided, &[false]);
    let error = result.unwrap_err();
    assert!(error.contains("requires host approval"), "{error}");
    assert_eq!(asked, [[tree_request()]]);
    assert_eq!(urls, [""; 0]);

    let (result, asked, urls) = run(&closure, &undecided, &[true]);
    assert_eq!((result.unwrap(), asked.len()), (1, 1));
    assert_eq!(urls, [TREE_URL]);
}

#[test]
fn a_go_sum_approves_what_it_lists() {
    let Node::Dir(files) = source(LIB) else {
        unreachable!()
    };
    let Node::File(sums, _) = &files[1].1 else {
        unreachable!()
    };
    let policy = PublicGoProxy::from_go_sum(sums).unwrap();
    assert_eq!(
        policy.modules().collect::<Vec<_>>(),
        [("example.org/lib", "v1.2.3")]
    );
    assert!(PublicGoProxy::from_go_sum(b"\xff").is_err());
    assert!(PublicGoProxy::from_go_sum(APP_MOD.as_bytes()).is_err());
}

/// The source has no go.sum. The question is about the one that a patch adds.
#[test]
fn asks_about_the_modules_of_the_patched_files() {
    let (source, patch) = without_lib(LIB);
    let (mut closure, cache) = patched(modules(GO_SRC), source, &patch);
    closure.drv_path = ROOT_DRV.into();
    let policy = PublicGoProxy::undecided();
    let (result, asked, urls) = run_with(cache, &closure, &policy, &[true]);
    result.unwrap();
    assert_eq!(asked, [[lib_request()]]);
    assert_eq!(urls, [MOD_URL, ZIP_URL]);
}
