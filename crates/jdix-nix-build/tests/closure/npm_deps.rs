//! ClosurePlan's choice among `fetchNpmDeps` siblings with the same output.
use super::*;

const NPM_SRC: &str = "/nix/store/55555555555555555555555555555555-source";
const NPM_BUILDER: &str = "/nix/store/22222222222222222222222222222222-default-builder.sh";
const NPM_TOOL: &str = "/nix/store/33333333333333333333333333333333-prefetch-npm-deps-0.1.0";
const LOCK: &[u8] = br#"{"lockfileVersion":3,"packages":{}}"#;

const BUILD_PHASE: &str = r#"runHook preBuild

if [[ ! -e package-lock.json ]]; then
  echo
  echo "ERROR: The package-lock.json file does not exist!"
  echo
  echo "package-lock.json is required to make sure that npmDepsHash doesn't change"
  echo "when packages are updated on npm."
  echo
  echo "Hint: You can copy a vendored package-lock.json file via postPatch."
  echo

  exit 1
fi

prefetch-npm-deps package-lock.json $out

runHook postBuild
"#;

/// An empty npm cache, which `forceEmptyCache` allows.
fn expected() -> Node {
    Node::Dir(vec![
        (
            "_cacache",
            Node::Dir(vec![
                ("content-v2", Node::Dir(Vec::new())),
                ("index-v5", Node::Dir(Vec::new())),
            ]),
        ),
        ("package-lock.json", Node::File(LOCK.to_vec(), false)),
    ])
}

fn output() -> (String, String) {
    output_of("app-npm-deps")
}

fn output_of(name: &str) -> (String, String) {
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, &expected());
    let hash = FixedHash::Nar(Sha256::digest(&nar).into());
    let path = FixedOutput::from_hash(name, hash).unwrap().path;
    (path, hash.sri())
}

/// `fetchNpmDeps` reading its lockfile from a source, or from `src_drv`.
fn npm_deps(src: &str, src_drv: Option<&str>) -> Value {
    named_npm_deps("app-npm-deps", src, src_drv)
}

fn named_npm_deps(name: &str, src: &str, src_drv: Option<&str>) -> Value {
    let (out, sri) = output_of(name);
    let mut drv = derivation(
        name,
        None,
        json!({
            "FORCE_EMPTY_CACHE": "1",
            "buildPhase": BUILD_PHASE,
            "dontInstall": "1",
            "nativeBuildInputs": NPM_TOOL,
            "out": out,
            "outputHash": sri,
            "outputHashMode": "recursive",
            "src": src,
        }),
        src_drv.as_slice(),
        &[NPM_BUILDER],
    );
    if src_drv.is_none() {
        drv["inputs"]["srcs"] = json!([base(NPM_BUILDER), base(src)]);
    }
    drv["builder"] = json!(format!("{BUSYBOX}/bin/bash"));
    drv["args"] = json!(["-e", NPM_BUILDER]);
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
    closure.derivations.get_mut(ROOT_DRV).unwrap().json["env"]["src"] = json!(out);
    closure.sources.extend([NPM_BUILDER.into(), NPM_SRC.into()]);
    closure
}

fn cache() -> FakeCache {
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV]);
    let lock = Node::File(LOCK.to_vec(), false);
    cache.add(NPM_SRC, Node::Dir(vec![("package-lock.json", lock)]), &[]);
    cache
}

#[test]
fn plans_the_first_sibling_that_can_be_fetched() {
    let good = npm_deps(NPM_SRC, None);
    let mut patched = good.clone();
    patched["env"]["postPatch"] = json!("rm package-lock.json");
    // TOOL_DRV stands in for a source that this host cannot build.
    let from_tool = npm_deps(TOOL, Some(TOOL_DRV));
    for (first, second, chosen) in [
        (good.clone(), good.clone(), SRC_DRV),
        (patched, good.clone(), SRC2_DRV),
        (from_tool, good, SRC2_DRV),
    ] {
        let mut closure = siblings(first, second);
        let tool = closure.derivations.get_mut(TOOL_DRV).unwrap();
        tool.json["env"]["requiredSystemFeatures"] = json!("kvm");
        // The package itself does not need the tool here.
        let root = &mut closure.derivations.get_mut(ROOT_DRV).unwrap().json;
        root["inputs"]["drvs"]
            .as_object_mut()
            .unwrap()
            .remove(base(TOOL_DRV));
        let cache = cache();
        let dirs = Dirs::new();
        let plan = dirs.plan_closure(&closure, &cache).unwrap();
        assert_eq!(plan.fetches(), [chosen]);
        assert_eq!(plan.builds(), [ROOT_DRV]);
        assert!(cache.requested(NPM_SRC));
    }
}

#[test]
fn realizes_an_empty_cache_from_a_cached_source() {
    let mut closure = siblings(npm_deps(NPM_SRC, None), npm_deps(NPM_SRC, None));
    closure.drv_path = SRC_DRV.into();
    let cache = cache();
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &cache).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    let report = plan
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

/// `siblings` without the package's own use of the tool, which stands in for
/// a source here.
fn siblings_only(first: Value, second: Value) -> FlakeClosure {
    let mut closure = siblings(first, second);
    let root = &mut closure.derivations.get_mut(ROOT_DRV).unwrap().json;
    root["inputs"]["drvs"]
        .as_object_mut()
        .unwrap()
        .remove(base(TOOL_DRV));
    closure
}

#[test]
fn skips_a_sibling_whose_source_is_unavailable() {
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    let lock = Node::File(LOCK.to_vec(), false);
    encode(&mut nar, &Node::Dir(vec![("package-lock.json", lock)]));
    let local = jdix_store::identity::nar("source", Sha256::digest(&nar).into(), &[]).unwrap();
    let other = "/nix/store/99999999999999999999999999999999-source";
    let good = npm_deps(NPM_SRC, None);
    let missing = npm_deps(&local, None);

    let mut closure = siblings_only(missing.clone(), good);
    closure.sources.insert(local.clone());
    let cache = cache();
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &cache).unwrap();
    assert_eq!(plan.fetches(), [SRC2_DRV]);
    assert_eq!(plan.builds(), [ROOT_DRV]);

    // The same source, supplied by the caller, makes the first one usable.
    let dirs = Dirs::new();
    let sources = BTreeMap::from([(local.clone(), nar.as_slice())]);
    let plan = ClosurePlan::new(
        &closure,
        Some("out"),
        &cache.client(),
        dirs.build_dirs(),
        ClosureOptions::new().with_sources(&sources),
        |key| cache.fetch(key),
    )
    .unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    assert!(plan.objects().any(|object| object.store_path == local));

    let mut closure = siblings_only(missing, npm_deps(other, None));
    closure.sources.extend([local.clone(), other.into()]);
    let error = Dirs::new().plan_closure(&closure, &cache).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m)
            if *m == format!("source {local} of {SRC_DRV} is not in the binary cache")),
        "{error}"
    );
}

#[test]
fn skips_a_sibling_whose_fixed_source_has_an_unsupported_fetcher() {
    // TOOL_DRV is an uncached fixed output.
    let from_tool = npm_deps(src(), Some(TOOL_DRV));
    let with_tool = |second: Value, tool: Value| {
        let mut closure = siblings_only(from_tool.clone(), second);
        closure.derivations.insert(
            TOOL_DRV.into(),
            ClosureDerivation {
                outputs: BTreeMap::from([("out".to_owned(), src().to_owned())]),
                json: tool,
            },
        );
        closure
    };
    let mut unsupported = fetchurl();
    unsupported["structuredAttrs"]["postFetch"] = json!("custom $out");
    let cache = cache();
    let good = npm_deps(NPM_SRC, None);

    let closure = with_tool(good.clone(), unsupported.clone());
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &cache).unwrap();
    assert_eq!(plan.fetches(), [SRC2_DRV]);
    assert_eq!(plan.builds(), [ROOT_DRV]);

    // A source that can be fetched is planned before its reader.
    let closure = with_tool(from_tool.clone(), fetchurl());
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &cache).unwrap();
    assert_eq!(plan.fetches(), [TOOL_DRV, SRC_DRV]);

    let closure = with_tool(from_tool.clone(), unsupported.clone());
    let error = Dirs::new().plan_closure(&closure, &cache).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m)
            if m.starts_with(&format!("{SRC_DRV}: src {TOOL_DRV} is not in the binary cache"))),
        "{error}"
    );

    // The cache can still supply it.
    let mut cached = self::cache();
    cached.add(src(), Node::File(SRC_TEXT.to_vec(), false), &[]);
    let closure = with_tool(good, unsupported);
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &cached).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
}

/// `drv` with this JSON as another derivation of the closure, whose `out` is
/// `out`.
fn insert(closure: &mut FlakeClosure, drv: &str, out: &str, json: Value) {
    let outputs = BTreeMap::from([("out".to_owned(), out.to_owned())]);
    closure
        .derivations
        .insert(drv.into(), ClosureDerivation { outputs, json });
}

#[test]
fn checks_a_fixed_source_as_a_sibling_of_its_own() {
    // TOOL_DRV is a fixed output with a recognized fetcher that cannot run
    // here: one reads an unavailable source, the other's mirrors list is
    // missing.
    let missing = "/nix/store/99999999999999999999999999999999-source";
    let nested_out = output_of("nested-npm-deps").0;
    let nested = named_npm_deps("nested-npm-deps", missing, None);
    let mut mirrored = fetchurl();
    mirrored["structuredAttrs"]["urls"] = json!(["mirror://demo/src.txt"]);
    mirrored["structuredAttrs"]["mirrorsListFile"] = json!(MIRRORS);
    mirrored["inputs"]["srcs"] = json!([base(MIRRORS)]);
    let good = npm_deps(NPM_SRC, None);
    for (tool, out, reason) in [
        (
            nested,
            nested_out.as_str(),
            format!("source {missing} of {TOOL_DRV} is not in the binary cache"),
        ),
        (
            mirrored,
            src(),
            format!("mirrors list {MIRRORS} of {TOOL_DRV} is not in the binary cache"),
        ),
    ] {
        let from_tool = npm_deps(out, Some(TOOL_DRV));
        let with_tool = |second: Value| {
            let mut closure = siblings_only(from_tool.clone(), second);
            closure.sources.extend([missing.into(), MIRRORS.into()]);
            insert(&mut closure, TOOL_DRV, out, tool.clone());
            closure
        };
        let cache = cache();
        let dirs = Dirs::new();
        let plan = dirs.plan_closure(&with_tool(good.clone()), &cache).unwrap();
        assert_eq!(plan.fetches(), [SRC2_DRV]);
        assert_eq!(plan.builds(), [ROOT_DRV]);

        let closure = with_tool(from_tool.clone());
        let error = Dirs::new().plan_closure(&closure, &cache).err().unwrap();
        assert!(
            matches!(&error, BuildError::Unsupported(m)
                if *m == format!("{SRC_DRV}: src {reason}")),
            "{error}"
        );
    }

    // What the nested recipe reads can be cached, at any depth.
    let nested = named_npm_deps("nested-npm-deps", NPM_SRC, None);
    let from_tool = npm_deps(&nested_out, Some(TOOL_DRV));
    let mut closure = siblings_only(from_tool.clone(), from_tool);
    insert(&mut closure, TOOL_DRV, &nested_out, nested);
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &cache()).unwrap();
    assert_eq!(plan.fetches(), [TOOL_DRV, SRC_DRV]);
}

#[test]
fn accepts_a_source_that_a_needed_sibling_can_fetch() {
    const OTHER_DRV: &str = "/nix/store/gggggggggggggggggggggggggggggggg-src.txt.drv";
    let mut unsupported = fetchurl();
    unsupported["structuredAttrs"]["postFetch"] = json!("custom $out");
    let from_tool = npm_deps(src(), Some(TOOL_DRV));
    let mut closure = siblings_only(from_tool.clone(), from_tool);
    insert(&mut closure, TOOL_DRV, src(), unsupported);
    insert(&mut closure, OTHER_DRV, src(), fetchurl());
    let root = &mut closure.derivations.get_mut(ROOT_DRV).unwrap().json;
    root["inputs"]["drvs"][base(OTHER_DRV)] = json!({ "outputs": ["out"], "dynamicOutputs": {} });
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &cache()).unwrap();
    assert_eq!(plan.fetches(), [OTHER_DRV, SRC_DRV]);
}

#[test]
fn rejects_siblings_that_only_supply_each_other() {
    const OTHER_DRV: &str = "/nix/store/gggggggggggggggggggggggggggggggg-nested-npm-deps.drv";
    let nested_out = output_of("nested-npm-deps").0;
    let mut unsupported = npm_deps(NPM_SRC, None);
    unsupported["env"]["postPatch"] = json!("rm package-lock.json");
    let mut unsupported_nested = named_npm_deps("nested-npm-deps", NPM_SRC, None);
    unsupported_nested["env"]["postPatch"] = json!("rm package-lock.json");
    // SRC_DRV needs the nested output, whose only recognized fetcher needs
    // SRC_DRV's own output.
    let mut closure = siblings_only(npm_deps(&nested_out, Some(TOOL_DRV)), unsupported);
    insert(&mut closure, TOOL_DRV, &nested_out, unsupported_nested);
    let other = named_npm_deps("nested-npm-deps", &output().0, Some(SRC2_DRV));
    insert(&mut closure, OTHER_DRV, &nested_out, other);
    let root = &mut closure.derivations.get_mut(ROOT_DRV).unwrap().json;
    root["inputs"]["drvs"][base(OTHER_DRV)] = json!({ "outputs": ["out"], "dynamicOutputs": {} });
    let error = Dirs::new().plan_closure(&closure, &cache()).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains("postPatch")),
        "{error}"
    );
}
