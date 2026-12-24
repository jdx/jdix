//! ClosurePlan's use of `fetchYarnDeps`, whose lockfile is below or is an input.
use super::*;

const YARN_SRC: &str = "/nix/store/55555555555555555555555555555555-source";
const YARN_BUILDER: &str = "/nix/store/22222222222222222222222222222222-default-builder.sh";
pub(super) const YARN_TOOL: &str =
    "/nix/store/33333333333333333333333333333333-prefetch-yarn-deps-26.11";
const LOCK: &[u8] = b"# yarn lockfile v1\n\n\n";

pub(super) const BUILD_PHASE: &str = r"runHook preBuild

yarnLock=${yarnLock:=$PWD/yarn.lock}
mkdir -p $out
(cd $out; prefetch-yarn-deps --verbose --builder $yarnLock)

runHook postBuild
";

/// An offline cache without packages.
fn expected() -> Node {
    Node::Dir(vec![("yarn.lock", Node::File(LOCK.to_vec(), false))])
}

fn output() -> (String, String) {
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, &expected());
    let hash = FixedHash::Nar(Sha256::digest(&nar).into());
    let path = FixedOutput::from_hash("offline", hash).unwrap().path;
    (path, hash.sri())
}

/// `fetchYarnDeps` with `yarnLock` in the source `src`, or from `src_drv`.
fn yarn_deps(yarn_lock: &str, src: &str, src_drv: Option<&str>) -> Value {
    let (out, sri) = output();
    let mut drv = derivation(
        "offline",
        None,
        json!({
            "buildPhase": BUILD_PHASE,
            "dontInstall": "1",
            "dontUnpack": "1",
            "nativeBuildInputs": YARN_TOOL,
            "out": out,
            "outputHash": sri,
            "outputHashMode": "recursive",
            "yarnLock": yarn_lock,
        }),
        src_drv.as_slice(),
        &[YARN_BUILDER],
    );
    if src_drv.is_none() {
        drv["inputs"]["srcs"] = json!([base(YARN_BUILDER), base(src)]);
    }
    drv["builder"] = json!(format!("{BUSYBOX}/bin/bash"));
    drv["args"] = json!(["-e", YARN_BUILDER]);
    drv["outputs"]["out"] = json!({ "hash": sri, "method": "nar" });
    drv
}

/// The package with two sources of the same output path, in `.drv` order.
fn siblings(first: Value, second: Value) -> FlakeClosure {
    let mut closure = with_second_source();
    let (out, _) = output();
    for (drv, json) in [(SRC_DRV, first), (SRC2_DRV, second)] {
        let entry = closure.derivations.get_mut(drv).unwrap();
        entry.outputs.insert("out".into(), out.clone());
        entry.json = json;
    }
    let root = &mut closure.derivations.get_mut(ROOT_DRV).unwrap().json;
    root["env"]["src"] = json!(out);
    // The package itself does not need the tool here.
    root["inputs"]["drvs"]
        .as_object_mut()
        .unwrap()
        .remove(base(TOOL_DRV));
    closure
        .sources
        .extend([YARN_BUILDER.into(), YARN_SRC.into()]);
    closure
}

fn cache() -> FakeCache {
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV]);
    let lock = Node::File(LOCK.to_vec(), false);
    let web = Node::Dir(vec![("yarn.lock", lock)]);
    cache.add(YARN_SRC, Node::Dir(vec![("web", web)]), &[]);
    cache
}

#[test]
fn realizes_the_sibling_with_a_supported_recipe() {
    let good = yarn_deps(&format!("{YARN_SRC}/web/yarn.lock"), YARN_SRC, None);
    let mut mirrored = good.clone();
    let phase = BUILD_PHASE.replace("$yarnLock)", "$yarnLock --mirrorUrl https://a.example)");
    mirrored["env"]["buildPhase"] = json!(phase);
    let mut closure = siblings(mirrored, good);
    let cache = cache();
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &cache).unwrap();
    assert_eq!(plan.fetches(), [SRC2_DRV]);
    assert_eq!(plan.builds(), [ROOT_DRV]);
    assert!(cache.requested(YARN_SRC));

    closure.drv_path = SRC2_DRV.into();
    let dirs = Dirs::new();
    let report = dirs
        .plan_closure(&closure, &cache)
        .unwrap()
        .execute_trusted(
            &mut BuildCache::default(),
            |url: &str| -> io::Result<Cursor<Vec<u8>>> { panic!("unexpected download of {url}") },
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    assert_eq!(report.fetched[0].store_path, output().0);
    assert_eq!(report.fetched[0].nar_hash, node_nar_hash(&expected()));
}

#[test]
fn plans_a_fetched_lockfile_before_its_reader() {
    // TOOL_DRV downloads the lockfile itself.
    let from_tool = yarn_deps(src(), src(), Some(TOOL_DRV));
    let mut closure = siblings(from_tool.clone(), from_tool);
    let outputs = BTreeMap::from([("out".to_owned(), src().to_owned())]);
    let json = fetchurl();
    closure
        .derivations
        .insert(TOOL_DRV.into(), ClosureDerivation { outputs, json });
    let plan = Dirs::new().plan_closure(&closure, &cache()).unwrap();
    assert_eq!(plan.fetches(), [TOOL_DRV, SRC_DRV]);
}
