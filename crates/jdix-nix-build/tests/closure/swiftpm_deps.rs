//! ClosurePlan's choice among `fetchSwiftPMDeps` siblings with the same output,
//! and what it realizes from a cached project with two Git dependencies.
use super::fetchgit::{BUILD_SCRIPT, GRAMMAR, Oid, REPO_URL, SyntheticGit};
use super::*;

const PROJECT: &str = "/nix/store/55555555555555555555555555555555-source";
const UNCACHED: &str = "/nix/store/99999999999999999999999999999999-source";
const SWIFT_BUILDER: &str = "/nix/store/22222222222222222222222222222222-default-builder.sh";
const NAME: &str = "swiftpm-deps-vendor-staging";
/// This one has a submodule, the repository at `REPO_URL`.
const KIT_URL: &str = "https://git.example.invalid/kit/Swift-Kit";
const MODULES: &[u8] =
    b"[submodule \"json\"]\n\tpath = json\n\turl = ../../tree-sitter/tree-sitter-json.git\n";
const SCRIPT: &str = "runHook preBuild\n\nmkdir -p \"$out\"\nprefetch-swiftpm-deps Package.resolved \"$out\"\n\nrunHook postBuild\n";

struct Repositories {
    json: (SyntheticGit, Oid),
    kit: (SyntheticGit, Oid),
}

impl Repositories {
    fn new(manifest: &[u8]) -> Self {
        let mut json = SyntheticGit::new();
        let entries = [
            ("100644", "grammar.js", json.blob(GRAMMAR)),
            ("100755", "check", json.blob(BUILD_SCRIPT)),
        ];
        let root = json.tree(&entries);
        let json_commit = json.commit(root);
        let mut kit = SyntheticGit::new();
        let entries = [
            ("100644", ".gitmodules", kit.blob(MODULES)),
            ("100644", "Package.swift", kit.blob(manifest)),
            ("160000", "json", json_commit),
        ];
        let root = kit.tree(&entries);
        let kit_commit = kit.commit(root);
        Self {
            json: (json, json_commit),
            kit: (kit, kit_commit),
        }
    }

    fn respond(&self, request: &jdix_nix_build::Request<'_>) -> io::Result<Cursor<Vec<u8>>> {
        for (url, git) in [(REPO_URL, &self.json.0), (KIT_URL, &self.kit.0)] {
            if request.url.starts_with(url) {
                return git.respond_at(url, request);
            }
        }
        panic!("unexpected request of {}", request.url)
    }

    fn lock(&self) -> Vec<u8> {
        let pin = |url: &str, commit: Oid| {
            json!({
                "identity": "x",
                "kind": "remoteSourceControl",
                "location": url,
                "state": { "revision": hex::encode(commit), "version": "1.0.0" },
            })
        };
        let pins = [pin(REPO_URL, self.json.1), pin(KIT_URL, self.kit.1)];
        serde_json::to_vec(&json!({ "pins": pins, "version": 3 })).unwrap()
    }

    /// The project, whose lockfile is executable.
    fn project(&self) -> Node {
        let demo = Node::Dir(vec![("Package.resolved", Node::File(self.lock(), true))]);
        Node::Dir(vec![("Demo", demo)])
    }

    fn expected(&self, manifest: &[u8]) -> Node {
        let file = |bytes: &[u8]| Node::File(bytes.into(), false);
        let json = || {
            Node::Dir(vec![
                ("check", Node::File(BUILD_SCRIPT.into(), true)),
                ("grammar.js", file(GRAMMAR)),
            ])
        };
        let kit = Node::Dir(vec![
            (".gitmodules", file(MODULES)),
            ("Package.swift", file(manifest)),
            ("json", json()),
        ]);
        let packages = Node::Dir(vec![("Swift-Kit", kit), ("tree-sitter-json", json())]);
        Node::Dir(vec![
            ("Package.resolved", Node::File(self.lock(), true)),
            ("Packages", packages),
        ])
    }
}

fn output_of(tree: &Node) -> (String, String) {
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, tree);
    let hash = FixedHash::Nar(Sha256::digest(&nar).into());
    let path = FixedOutput::from_hash(NAME, hash).unwrap().path;
    (path, hash.sri())
}

pub(super) fn swiftpm_deps(src: &str, (out, sri): (String, String)) -> Value {
    let mut drv = derivation(
        NAME,
        None,
        json!({
            "buildPhase": SCRIPT,
            "dontConfigure": "1",
            "dontFixup": "1",
            "dontInstall": "1",
            "out": out,
            "outputHash": sri,
            "outputHashMode": "recursive",
            "sourceRoot": "source/Demo",
            "src": src,
        }),
        &[],
        &[SWIFT_BUILDER, src],
    );
    drv["builder"] = json!(format!("{BUSYBOX}/bin/bash"));
    drv["args"] = json!(["-e", SWIFT_BUILDER]);
    drv["outputs"]["out"] = json!({ "hash": sri, "method": "nar" });
    drv
}

/// The package with two sources of the same output path, in `.drv` order.
fn siblings(out: &str, first: Value, second: Value) -> FlakeClosure {
    let mut closure = with_second_source();
    for (drv, json) in [(SRC_DRV, first), (SRC2_DRV, second)] {
        let entry = closure.derivations.get_mut(drv).unwrap();
        entry.outputs.insert("out".into(), out.to_owned());
        entry.json = json;
    }
    closure.derivations.get_mut(ROOT_DRV).unwrap().json["env"]["src"] = json!(out);
    let sources = [SWIFT_BUILDER, PROJECT, UNCACHED].map(Into::into);
    closure.sources.extend(sources);
    closure
}

fn cache(repositories: &Repositories) -> FakeCache {
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    cache.add(PROJECT, repositories.project(), &[]);
    cache
}

#[test]
fn plans_the_first_sibling_that_is_supported_and_available() {
    let manifest = b"// swift-tools-version:5.9\n";
    let repositories = Repositories::new(manifest);
    let output = output_of(&repositories.expected(manifest));
    let good = swiftpm_deps(PROJECT, output.clone());
    let mut patched = good.clone();
    patched["env"]["postPatch"] = json!("rm Package.resolved");
    let uncached = swiftpm_deps(UNCACHED, output.clone());
    for (first, second, chosen) in [
        (good.clone(), good.clone(), SRC_DRV),
        (patched, good.clone(), SRC2_DRV),
        (uncached, good, SRC2_DRV),
    ] {
        let closure = siblings(&output.0, first, second);
        let cache = cache(&repositories);
        let dirs = Dirs::new();
        let plan = dirs.plan_closure(&closure, &cache).unwrap();
        assert_eq!(plan.fetches(), [chosen]);
        assert_eq!(plan.builds(), [ROOT_DRV]);
        assert!(cache.requested(PROJECT));
    }
}

#[test]
fn realizes_checkouts_with_submodules_of_a_cached_project() {
    // Swift would have to tell whether the second one has a binary target.
    for (manifest, artifacts) in [
        (b"// swift-tools-version:5.9\n".as_slice(), false),
        (b"// no binaryTarget\n", false),
        (b".binaryTarget(name: \"x\", url: url)\n", true),
        (b"// swift-tools-version:5.9\n", true),
    ] {
        let repositories = Repositories::new(manifest);
        let mut expected = repositories.expected(manifest);
        if let (true, Node::Dir(entries)) = (artifacts, &mut expected) {
            entries.push(("artifacts", Node::Dir(vec![])));
        }
        let output = output_of(&expected);
        let deps = swiftpm_deps(PROJECT, output.clone());
        let mut closure = siblings(&output.0, deps.clone(), deps);
        closure.drv_path = SRC_DRV.into();
        let cache = cache(&repositories);
        let dirs = Dirs::new();
        let plan = dirs.plan_closure(&closure, &cache).unwrap();
        let result = plan.execute_trusted_with_requests(
            &mut BuildCache::default(),
            |request| repositories.respond(request),
            &dirs.prefix,
            &dirs.prefix,
        );
        if artifacts {
            let error = result.err().unwrap().to_string();
            assert!(error.contains("hash mismatch"), "{error}");
            let hint = "may have fetched binary targets of Swift-Kit";
            let binary = manifest.starts_with(b".binaryTarget");
            assert_eq!(error.contains(hint), binary, "{error}");
        } else {
            let fetched = &result.unwrap().fetched[0];
            assert_eq!(fetched.store_path, output.0);
            assert_eq!(fetched.nar_hash, node_nar_hash(&expected));
        }
    }
}
