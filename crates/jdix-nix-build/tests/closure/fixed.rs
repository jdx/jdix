//! Fixed-output substitution, fetch selection and shared output identities.
use super::child::{child, is_child, settings};
use super::*;
use jdix_nix_build::LocalFlake;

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

/// Add a fixed output to `closure`, of which `cache` has other contents, and return its path.
fn wrong_pin(closure: &mut FlakeClosure, cache: &mut FakeCache) -> String {
    const DRV: &str = "/nix/store/gggggggggggggggggggggggggggggggg-pinned.drv";
    let node = |text: &[u8]| Node::File(text.to_vec(), false);
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, &node(b"right\n"));
    let digest: [u8; 32] = Sha256::digest(&nar).into();
    let output = FixedOutput::from_hash("pinned", FixedHash::Nar(digest)).unwrap();
    let mut json = fetchurl();
    json["name"] = json!("pinned");
    json["outputs"]["out"] = json!({
        "hash": format!("sha256-{}", BASE64_STANDARD.encode(digest)),
        "method": "nar",
    });
    let outputs = BTreeMap::from([("out".to_owned(), output.path.clone())]);
    let pinned = ClosureDerivation { outputs, json };
    closure.derivations.insert(DRV.to_owned(), pinned);
    cache.add(&output.path, node(b"wrong\n"), &[]);
    output.path
}

/// A cached mirrors list that needs a wrong output counts as missing, like a package.
#[test]
fn a_mirrors_list_that_needs_a_wrong_output_is_not_used() {
    let list = b"declare -a _mirror_demo=(https://mirror.invalid/pub/)\n";
    for sibling in [true, false] {
        let mut closure = match sibling {
            true => with_second_source(),
            false => closure(),
        };
        let drv = &mut closure.derivations.get_mut(SRC_DRV).unwrap().json;
        drv["inputs"]["srcs"] = json!([base(MIRRORS)]);
        drv["structuredAttrs"]["urls"] = json!(["mirror://demo/src.txt"]);
        drv["structuredAttrs"]["mirrorsListFile"] = json!(MIRRORS);
        let mut cache = FakeCache::new();
        populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
        let wrong = wrong_pin(&mut closure, &mut cache);
        cache.add(MIRRORS, Node::File(list.to_vec(), false), &[&wrong]);
        let plan = Dirs::new().plan_closure(&closure, &cache);
        if sibling {
            let plan = plan.unwrap();
            assert_eq!(plan.fetches(), [SRC2_DRV]);
            assert!(plan.refused_from_cache().contains_key(MIRRORS));
            assert!(!plan.objects().any(|o| o.store_path == MIRRORS));
            continue;
        }
        let error = plan.err().unwrap();
        let missing = format!("mirrors list {MIRRORS} of {SRC_DRV} is not in the binary cache");
        let why = format!("not using {MIRRORS} from the binary cache: ");
        assert!(
            matches!(&error, BuildError::Unsupported(m) if m.contains(&missing)
                && m.contains(&why) && m.contains("but its metadata has sha256-")),
            "{error}"
        );
    }
}

/// Without a shell for the sandbox, the error says why the cached one isn't used.
#[test]
fn a_shell_that_needs_a_wrong_output_is_named_with_the_reason() {
    let mut closure = closure();
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUILDER, BOOT, STDENV, TOOL, src()]);
    let wrong = wrong_pin(&mut closure, &mut cache);
    cache.add(BUSYBOX, Node::Dir(vec![]), &[&wrong]);
    let error = Dirs::new().plan_closure(&closure, &cache).err().unwrap();
    let missing = format!("sandbox /bin/sh: {BUSYBOX}/bin/sh is not in the binary cache");
    let why = format!("not using {BUSYBOX} from the binary cache: ");
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains(&missing)
            && m.contains(&why) && m.contains("but its metadata has sha256-")),
        "{error}"
    );
}

const MIRRORS_DRV: &str = "/nix/store/gggggggggggggggggggggggggggggggg-mirrors-list.drv";

#[test]
fn mirror_urls_accept_a_mirrors_list_from_an_input_derivation() {
    let make_closure = || {
        let mut closure = with_source(|drv| {
            drv["inputs"]["srcs"] = json!([]);
            drv["inputs"]["drvs"][base(MIRRORS_DRV)] =
                json!({ "outputs": ["out"], "dynamicOutputs": {} });
            drv["structuredAttrs"]["urls"] = json!(["mirror://demo/src.txt"]);
            drv["structuredAttrs"]["mirrorsListFile"] = json!(MIRRORS);
        });
        closure.derivations.insert(
            MIRRORS_DRV.to_owned(),
            ClosureDerivation {
                outputs: BTreeMap::from([("out".to_owned(), MIRRORS.to_owned())]),
                json: derivation(
                    "mirrors-list",
                    Some(MIRRORS),
                    json!({}),
                    &[BUSYBOX_DRV],
                    &[BUILDER],
                ),
            },
        );
        closure
    };
    let closure = make_closure();

    // Missing from the signed binary cache: fails closed instead of building locally.
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let error = Dirs::new().plan_closure(&closure, &cache).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains(MIRRORS) && m.contains(SRC_DRV)),
        "{error}"
    );

    // Corrupt / non-UTF-8 cached list: fails closed through read_list/parse_mirrors.
    let mut bad = FakeCache::new();
    populate(&mut bad, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    bad.add(MIRRORS, Node::File(b"\xff\n".to_vec(), false), &[]);
    let error = Dirs::new().plan_closure(&closure, &bad).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains(MIRRORS) && m.contains(SRC_DRV)),
        "{error}"
    );

    // Undeclared mirrorsListFile (not in inputs.srcs or inputs.drvs): fails closed.
    let mut undeclared = closure.clone();
    undeclared.derivations.get_mut(SRC_DRV).unwrap().json["inputs"]["drvs"]
        .as_object_mut()
        .unwrap()
        .remove(base(MIRRORS_DRV));
    let list = b"declare -a _mirror_demo=(https://mirror.invalid/pub/)\n";
    cache.add(MIRRORS, Node::File(list.to_vec(), false), &[]);
    let error = Dirs::new().plan_closure(&undeclared, &cache).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains(SRC_DRV) && m.contains("mirrorsListFile")),
        "{error}"
    );

    // Signed binary cache substitutes the derivation output before the fetch.
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &cache).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    assert_eq!(plan.builds(), [ROOT_DRV]);
    assert!(plan.objects().any(|o| o.store_path == MIRRORS));
    assert!(
        plan.cached()
            .iter()
            .any(|c| c.drv == MIRRORS_DRV && c.output == "out" && c.store_path == MIRRORS)
    );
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

    // Malformed output paths on a fixed derivation's input derivations return Invalid rather than panicking.
    for bad_path in ["x", "/nix/store—bad"] {
        let mut malformed = make_closure();
        malformed
            .derivations
            .get_mut(MIRRORS_DRV)
            .unwrap()
            .outputs
            .insert("out".into(), bad_path.into());
        let error = Dirs::new().plan_closure(&malformed, &cache).err().unwrap();
        assert!(
            matches!(&error, BuildError::Invalid(m) if m.contains(bad_path)),
            "{bad_path}: {error}"
        );
    }

    // With the fixed output itself as the root, the substituted list downloads and verifies SRC_TEXT.
    let mut root_fetch = closure;
    root_fetch.drv_path = SRC_DRV.into();
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&root_fetch, &cache).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    assert!(plan.builds().is_empty());
    let upstream = Upstream::new("https://mirror.invalid/pub/src.txt", SRC_TEXT);
    let report = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url| upstream.get(url),
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    assert_eq!(upstream.requested(), ["https://mirror.invalid/pub/src.txt"]);
    assert_eq!(
        fs::read(&report.relocation.objects[0].path).unwrap(),
        SRC_TEXT
    );
}

#[test]
fn absent_mirrors_list_skips_mirror_urls_and_falls_back_to_https() {
    let mut closure = with_source(|drv| {
        drv["inputs"]["srcs"] = json!([]);
        drv["structuredAttrs"]
            .as_object_mut()
            .unwrap()
            .remove("mirrorsListFile");
        drv["structuredAttrs"]["urls"] = json!(["mirror://demo/src.txt", SRC_URL]);
    });
    closure.drv_path = SRC_DRV.into();

    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &FakeCache::new()).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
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
    assert_eq!(
        fs::read(&report.relocation.objects[0].path).unwrap(),
        SRC_TEXT
    );

    // With only mirror:// URLs and no mirrorsListFile, planning fails closed.
    closure.derivations.get_mut(SRC_DRV).unwrap().json["structuredAttrs"]["urls"] =
        json!(["mirror://demo/src.txt"]);
    let error = Dirs::new()
        .plan_closure(&closure, &FakeCache::new())
        .err()
        .unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains(SRC_DRV) && m.contains("mirrorsListFile")),
        "{error}"
    );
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

    // A poetry2nix PyPI download tries only a predicted URL, so a ready
    // sibling that lists its own URLs is used instead, even for the root.
    let mut pypi = closure.derivations[SRC_DRV].json.clone();
    as_pypi(&mut pypi);
    let document = json!({
        "version": 4,
        "derivations": {
            base(SRC_DRV): pypi,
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
    // Alone, it is used.
    let document = json!({"version": 4, "derivations": { base(SRC_DRV): document["derivations"][base(SRC_DRV)] }});
    let graph = BuildGraph::from_json(
        &serde_json::to_vec(&document).unwrap(),
        base(SRC_DRV),
        &dirs.builds,
        &StoreInputs::default(),
    )
    .unwrap();
    assert_eq!(graph.order().collect::<Vec<_>>(), [base(SRC_DRV)]);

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

const PYPI_SCRIPT: &str = "6m7bwwm1djc1358ca0s049jcw4ak9g1r-fetch-from-pypi.sh";

/// Turn a fixed output into a poetry2nix PyPI download of the same file.
fn as_pypi(drv: &mut Value) {
    drv.as_object_mut().unwrap().remove("structuredAttrs");
    drv["builder"] = json!("/nix/store/00000000000000000000000000000000-bash/bin/bash");
    drv["args"] = json!(["-e", format!("/nix/store/{PYPI_SCRIPT}")]);
    drv["inputs"] = json!({"srcs": [PYPI_SCRIPT], "drvs": {}});
    let out = drv["env"]["out"].clone();
    drv["env"] = json!({
        "out": out,
        "builder": drv["builder"],
        "name": drv["name"],
        "system": drv["system"],
        "curlOpts": "",
        "outputHashMode": "flat",
        "predictedURL": "https://files.pythonhosted.invalid/src.txt",
    });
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
    // A poetry2nix PyPI download only tries a predicted URL, so it is
    // used only when no sibling works.
    let pypi: fn(&mut Value) = as_pypi;
    for edit in [
        unsupported,
        uncached_mirrors,
        http_only,
        bad_port,
        bad_ip,
        pypi,
    ] {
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
            jdix_nix_build::Input::Source(base(MIRRORS).into()),
            MIRRORS.into(),
        )]),
        sandbox_paths: Default::default(),
        cores: None,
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

/// A mirrors list whose bases end before their hosts do, so that a recipe with
/// many files is over the limit on the URLs that it may make.
#[test]
fn a_recipe_with_too_many_mirror_urls_leaves_the_choice_to_a_sibling() {
    let list = format!(
        "declare -a _mirror_demo=({})\n",
        ["https:"; 1_000].join(" ")
    );
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    cache.add(MIRRORS, Node::File(list.into_bytes(), false), &[]);
    let over_limit = |closure: &mut FlakeClosure, drv: &str| {
        let json = &mut closure.derivations.get_mut(drv).unwrap().json;
        json["inputs"]["srcs"] = json!([base(MIRRORS)]);
        json["structuredAttrs"]["urls"] = json!(vec!["mirror://demo/src.txt"; 1_000]);
        json["structuredAttrs"]["mirrorsListFile"] = json!(MIRRORS);
    };
    let execute = |plan: ClosurePlan, dirs: &Dirs, upstream: &Upstream| {
        plan.execute_trusted(
            &mut BuildCache::default(),
            |url| upstream.get(url),
            &dirs.prefix,
            &dirs.prefix,
        )
        .err()
    };

    // The sibling is chosen in either order. Nothing else is requested, and its
    // download is checked against the pinned hash that both share.
    for (over, usable, url) in [(SRC_DRV, SRC2_DRV, SRC2_URL), (SRC2_DRV, SRC_DRV, SRC_URL)] {
        let mut closure = with_second_source();
        over_limit(&mut closure, over);
        let dirs = Dirs::new();
        let plan = dirs.plan_closure(&closure, &cache).unwrap();
        assert_eq!(plan.fetches(), [usable]);
        // The list is only read if the recipe that needs it comes first.
        let objects: Vec<_> = plan
            .objects()
            .filter(|object| object.store_path == MIRRORS)
            .cloned()
            .collect();
        assert_eq!(objects.len(), usize::from(over == SRC_DRV));
        let bindings = objects.iter().map(|_| {
            let input = jdix_nix_build::Input::Source(base(MIRRORS).into());
            (input, MIRRORS.to_owned())
        });
        // BuildGraph makes the same choice, with the list bound or not.
        let inputs = StoreInputs {
            bindings: bindings.collect(),
            objects,
            sandbox_paths: Default::default(),
            cores: None,
        };
        let document = json!({
            "version": 4,
            "derivations": {
                base(SRC_DRV): closure.derivations[SRC_DRV].json,
                base(SRC2_DRV): closure.derivations[SRC2_DRV].json,
            },
        });
        let graph = BuildGraph::from_json(
            &serde_json::to_vec(&document).unwrap(),
            base(over),
            &dirs.builds,
            &inputs,
        )
        .unwrap();
        assert_eq!(graph.order().collect::<Vec<_>>(), [base(usable)]);
        let upstream = Upstream::new(url, b"tampered source\n");
        let error = execute(plan, &dirs, &upstream).unwrap();
        assert!(
            matches!(&error, BuildError::Fixed { drv, .. } if drv == base(usable)),
            "{error}"
        );
        assert_eq!(upstream.requested(), [url]);
    }

    // A sibling that pins another hash cannot claim the same output.
    let mut closure = with_second_source();
    over_limit(&mut closure, SRC_DRV);
    let second = &mut closure.derivations.get_mut(SRC2_DRV).unwrap().json;
    let other = json!(format!(
        "sha256-{}",
        BASE64_STANDARD.encode(Sha256::digest(b"other\n"))
    ));
    second["outputs"]["out"]["hash"] = other.clone();
    second["structuredAttrs"]["outputHash"] = other;
    let error = Dirs::new().plan_closure(&closure, &cache).err().unwrap();
    assert!(matches!(&error, BuildError::Invalid(_)), "{error}");

    // With no usable sibling, planning fails with the reason of the first.
    let mut closure = with_second_source();
    over_limit(&mut closure, SRC_DRV);
    over_limit(&mut closure, SRC2_DRV);
    let dirs = Dirs::new();
    let error = dirs.plan_closure(&closure, &cache).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m)
            if m.contains(base(SRC_DRV)) && m.contains("too many mirror:// URLs")),
        "{error}"
    );
    assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
}

#[test]
fn a_nuget_package_is_fetched_without_its_signature() {
    // Only the script with nixpkgs' own `zip` call is known.
    let nupkg = |drv: &mut Value, zip: &str| {
        let attrs = &mut drv["structuredAttrs"];
        attrs["downloadToTemp"] = json!(true);
        attrs["postFetch"] = json!(format!(
            "mv $downloadedFile file.zip\n{zip}/bin/zip -d file.zip \".signature.p7s\"\nmv file.zip $out\n"
        ));
    };
    let mut closure = with_second_source();
    nupkg(
        &mut closure.derivations.get_mut(SRC_DRV).unwrap().json,
        "/usr",
    );
    nupkg(
        &mut closure.derivations.get_mut(SRC2_DRV).unwrap().json,
        "/nix/store/11111111111111111111111111111111-zip-3.0",
    );
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &cache).unwrap();
    assert_eq!(plan.fetches(), [SRC2_DRV]);
    let upstream = Upstream::new(SRC2_URL, b"not a package\n");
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
        matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("NuGet package")),
        "{error}"
    );
    assert_eq!(upstream.requested(), [SRC2_URL]);
}

#[test]
fn a_local_mirrors_list_is_staged_with_the_sources() {
    // The first sibling's mirrors list is not in the cache, but it is a local
    // source, as a copy from a flake input is. Planning reads it from its NAR
    // and chooses that sibling, and the graph fetches through the same list.
    let text = b"declare -a _mirror_demo=(https://mirror.invalid/pub/)\n";
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, &Node::File(text.to_vec(), false));
    let list = jdix_store::identity::nar("mirrors-list", Sha256::digest(&nar).into(), &[]).unwrap();
    let mut closure = with_second_source();
    let first = &mut closure.derivations.get_mut(SRC_DRV).unwrap().json;
    first["inputs"]["srcs"] = json!([base(&list)]);
    first["structuredAttrs"]["urls"] = json!(["mirror://demo/src.txt"]);
    first["structuredAttrs"]["mirrorsListFile"] = json!(list);
    closure.sources.insert(list.clone());

    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let plan_with = |nar: &[u8], dirs: &Dirs| {
        let sources = BTreeMap::from([(list.clone(), nar)]);
        ClosurePlan::new(
            &closure,
            Some("out"),
            &cache.client(),
            dirs.build_dirs(),
            ClosureOptions::new().with_sources(&sources),
            |key| cache.fetch(key),
        )
    };
    let dirs = Dirs::new();
    let plan = plan_with(&nar, &dirs).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    assert!(!cache.requested(&list));
    assert!(plan.objects().any(|o| o.store_path == list));
    let mirrored = "https://mirror.invalid/pub/src.txt";
    let upstream = Upstream::new(mirrored, b"tampered source\n");
    let error = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url| upstream.get(url),
            &dirs.prefix,
            &dirs.prefix,
        )
        .err()
        .unwrap();
    // The chosen sibling's mirror URL was fetched and hash-checked.
    assert!(
        matches!(&error, BuildError::Fixed { drv, .. } if drv == base(SRC_DRV)),
        "{error}"
    );
    assert_eq!(upstream.requested(), [mirrored]);

    // A local list whose bytes do not match its store path fails closed.
    let mut other = Vec::new();
    token(&mut other, b"nix-archive-1");
    encode(
        &mut other,
        &Node::File(
            b"declare -a _mirror_demo=(https://evil.invalid/)\n".to_vec(),
            false,
        ),
    );
    let error = plan_with(&other, &Dirs::new()).err().unwrap();
    assert!(
        matches!(&error, BuildError::Invalid(m) if m.contains(&list)),
        "{error}"
    );

    // An executable list is read like the cached one would be.
    let mut executable = Vec::new();
    token(&mut executable, b"nix-archive-1");
    encode(&mut executable, &Node::File(text.to_vec(), true));
    let list_x =
        jdix_store::identity::nar("mirrors-list", Sha256::digest(&executable).into(), &[]).unwrap();
    let mut closure_x = closure.clone();
    let first = &mut closure_x.derivations.get_mut(SRC_DRV).unwrap().json;
    first["inputs"]["srcs"] = json!([base(&list_x)]);
    first["structuredAttrs"]["mirrorsListFile"] = json!(list_x);
    closure_x.sources.insert(list_x.clone());
    let dirs = Dirs::new();
    let sources = BTreeMap::from([(list_x.clone(), executable.as_slice())]);
    let plan = ClosurePlan::new(
        &closure_x,
        Some("out"),
        &cache.client(),
        dirs.build_dirs(),
        ClosureOptions::new().with_sources(&sources),
        |key| cache.fetch(key),
    )
    .unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);

    // A local list that is not a single file leaves the choice to the
    // sibling, whose URL needs no list.
    let mut directory = Vec::new();
    token(&mut directory, b"nix-archive-1");
    encode(&mut directory, &Node::Dir(Vec::new()));
    let dirs = Dirs::new();
    let plan = plan_with(&directory, &dirs).unwrap();
    assert_eq!(plan.fetches(), [SRC2_DRV]);
    // So does a list larger than a cached one may be.
    let mut large = Vec::new();
    token(&mut large, b"nix-archive-1");
    encode(&mut large, &Node::File(vec![b'#'; (1 << 20) + 1], false));
    let dirs = Dirs::new();
    let plan = plan_with(&large, &dirs).unwrap();
    assert_eq!(plan.fetches(), [SRC2_DRV]);
}

#[test]
fn inline_shell_fixed_output_plans_and_realizes_without_network() {
    const INLINE_DRV: &str = "/nix/store/b5fp44kdp69c5dwk2nnh41zp0l77r1cg-cli-128-fixed-empty.drv";
    const INLINE_OUT: &str = "/nix/store/xfigz788kjqvyyxdnyvycs0bfc6cdjp3-cli-128-fixed-empty";
    const INLINE_HASH: &str = "sha256-bu6MtKc2APyhK/ltUbl1StrFDn2ZfBHWnbtm3whPSn8=";

    let mut closure = closure();
    closure.drv_path = INLINE_DRV.to_owned();
    closure.derivations = BTreeMap::from([(
        INLINE_DRV.to_owned(),
        ClosureDerivation {
            outputs: BTreeMap::from([("out".to_owned(), INLINE_OUT.to_owned())]),
            json: json!({
                "version": 4,
                "name": "cli-128-fixed-empty",
                "system": "x86_64-linux",
                "builder": "/bin/sh",
                "args": ["-c", "echo cli128 > $out"],
                "env": {
                    "builder": "/bin/sh",
                    "name": "cli-128-fixed-empty",
                    "out": INLINE_OUT,
                    "outputHash": INLINE_HASH,
                    "outputHashAlgo": "sha256",
                    "outputHashMode": "flat",
                    "system": "x86_64-linux"
                },
                "inputs": { "drvs": {}, "srcs": [] },
                "outputs": {
                    "out": {
                        "hash": INLINE_HASH,
                        "method": "flat"
                    }
                }
            }),
        },
    )]);
    closure.sources.clear();

    let empty = FakeCache::new();
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &empty).unwrap();
    assert_eq!(plan.fetches(), [INLINE_DRV]);
    assert!(plan.builds().is_empty());

    let report = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url: &str| -> io::Result<&'static [u8]> { panic!("unexpected upstream fetch {url}") },
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    assert_eq!(report.fetched.len(), 1);
    assert_eq!(report.fetched[0].drv, INLINE_DRV);
    assert_eq!(report.fetched[0].store_path, INLINE_OUT);
    assert_eq!(
        fs::read(&report.relocation.objects[0].path).unwrap(),
        b"cli128\n"
    );
}

/// An empty `outputHash` evaluates, as in Nix, but no output can satisfy it.
#[test]
fn an_empty_output_hash_evaluates_but_never_realizes() {
    let input = tempfile::tempdir().unwrap();
    fs::write(
        input.path().join("flake.nix"),
        r#"{ outputs = { self }: {
            packages.x86_64-linux.default = derivation {
                name = "unfilled"; system = "x86_64-linux"; builder = "/bin/sh";
                args = [ "-c" "echo contents > $out" ];
                outputHash = ""; outputHashAlgo = "sha256"; outputHashMode = "flat";
            };
        }; }"#,
    )
    .unwrap();
    let snapshot = LocalFlake::snapshot(input.path(), |_| true).unwrap();
    let inputs = snapshot
        .fetch::<io::Empty>(|_| panic!("unexpected input fetch"))
        .unwrap();
    let closure = snapshot
        .closure(&inputs, "x86_64-linux", "default")
        .unwrap();
    let json = &closure.derivations[&closure.drv_path].json;
    assert_eq!(json["env"]["outputHash"], "");
    assert_eq!(
        json["outputs"]["out"]["hash"],
        "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
    );

    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &FakeCache::new()).unwrap();
    assert_eq!(plan.fetches(), [closure.drv_path.as_str()]);
    let error = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url: &str| -> io::Result<&'static [u8]> { panic!("unexpected upstream fetch {url}") },
            &dirs.prefix,
            &dirs.prefix,
        )
        .err()
        .unwrap();
    assert!(error.to_string().contains("mismatch"), "{error}");
}

#[test]
fn mirror_urls_accept_legacy_mirrors_file_from_an_input_derivation() {
    let make_closure = |url: &str| {
        let mut closure = with_source(|drv| {
            drv["inputs"]["srcs"] = json!([]);
            drv["inputs"]["drvs"][base(MIRRORS_DRV)] =
                json!({ "outputs": ["out"], "dynamicOutputs": {} });
            drv["structuredAttrs"]["urls"] = json!([url]);
            drv["structuredAttrs"]
                .as_object_mut()
                .unwrap()
                .remove("mirrorsListFile");
            drv["structuredAttrs"]["mirrorsFile"] = json!(MIRRORS);
        });
        closure.derivations.insert(
            MIRRORS_DRV.to_owned(),
            ClosureDerivation {
                outputs: BTreeMap::from([("out".to_owned(), MIRRORS.to_owned())]),
                json: derivation(
                    "mirrors-list",
                    Some(MIRRORS),
                    json!({}),
                    &[BUSYBOX_DRV],
                    &[BUILDER],
                ),
            },
        );
        closure
    };

    // Missing from the signed binary cache: fails closed instead of building locally.
    let closure = make_closure("mirror://hackage/pkg-1.0.tar.gz");
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let error = Dirs::new().plan_closure(&closure, &cache).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains(MIRRORS) && m.contains(SRC_DRV)),
        "{error}"
    );

    // Cached legacy mirrorsFile (`write-mirror-list.sh` bash `set` format):
    // both unquoted single-URL and single-quoted multi-URL lines expand.
    let legacy_list = concat!(
        "gnu='https://a.invalid/gnu/ https://b.invalid/gnu/'\n",
        "hackage=https://hackage.invalid/package/\n",
    );
    cache.add(
        MIRRORS,
        Node::File(legacy_list.as_bytes().to_vec(), false),
        &[],
    );

    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &cache).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    let upstream = Upstream::new(
        "https://hackage.invalid/package/pkg-1.0.tar.gz",
        b"tampered\n",
    );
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
    assert_eq!(
        upstream.requested(),
        ["https://hackage.invalid/package/pkg-1.0.tar.gz"]
    );

    // Multi-URL single-quoted entry tries each mirror in order.
    let multi = make_closure("mirror://gnu/hello.tar.gz");
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&multi, &cache).unwrap();
    let upstream = Upstream::new("https://b.invalid/gnu/hello.tar.gz", b"tampered\n");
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
    assert_eq!(
        upstream.requested(),
        [
            "https://a.invalid/gnu/hello.tar.gz",
            "https://b.invalid/gnu/hello.tar.gz",
        ]
    );

    // Malformed legacy mirrorsFile fails closed.
    for bad_text in [
        "bad_site=https://a.invalid/\n",
        "gnu='https://a.invalid/'extra'\n",
        "gnu='https://a.invalid/ https://b.invalid/ '\n",
        "not-an-assignment\n",
    ] {
        let mut bad = FakeCache::new();
        populate(&mut bad, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
        bad.add(
            MIRRORS,
            Node::File(bad_text.as_bytes().to_vec(), false),
            &[],
        );
        let error = Dirs::new().plan_closure(&closure, &bad).err().unwrap();
        assert!(
            matches!(&error, BuildError::Unsupported(m) if m.contains(MIRRORS) && m.contains(SRC_DRV)),
            "{bad_text:?}: {error}"
        );
    }

    // Undeclared mirrorsFile (neither in inputs.srcs nor inputs.drvs) fails closed.
    let undeclared = with_source(|drv| {
        drv["inputs"]["srcs"] = json!([]);
        drv["structuredAttrs"]["urls"] = json!(["mirror://hackage/pkg-1.0.tar.gz"]);
        drv["structuredAttrs"]
            .as_object_mut()
            .unwrap()
            .remove("mirrorsListFile");
        drv["structuredAttrs"]["mirrorsFile"] = json!(MIRRORS);
    });
    let error = Dirs::new().plan_closure(&undeclared, &cache).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains("mirrorsFile") && m.contains(SRC_DRV)),
        "{error}"
    );
}

#[test]
fn zig2nix_write_text_mirrors_and_zls_plan_and_fetch_without_building_mirrors() {
    const WRAPPER: &str = "/nix/store/66666666666666666666666666666666-source-stdenv.sh";
    const DEFAULT_BUILDER: &str = "/nix/store/77777777777777777777777777777777-default-builder.sh";
    const BASH: &str = "/nix/store/88888888888888888888888888888888-bash-5.2/bin/bash";
    const ZIG_SCRIPT: &str = "/nix/store/09pncg31a52zh34vb6kl13yjpbf5n1f9-fetch_builder.sh";
    const ZLS_SCRIPT: &str = "/nix/store/0x5m23rzagc9px28ks917lyzpxilam4y-fetch_builder.sh";
    const WRITE_TEXT_CMD: &str = "target=$out$destination\nmkdir -p \"$(dirname \"$target\")\"\n\nif [ -e \"$textPath\" ]; then\n  mv \"$textPath\" \"$target\"\nelse\n  printf \"%s\" \"$text\" > \"$target\"\nfi\n\nif [ -n \"$executable\" ]; then\n  chmod +x \"$target\"\nfi\n\neval \"$checkPhase\"\n";

    let zig_file = "src.txt";
    let mirrors_text = "https://mirror1.invalid/zig\nhttps://mirror2.invalid\n";
    // As older nixpkgs write it, and as NixOS 24.05 to 25.11 do, which put an
    // empty destination into the command instead of an attribute.
    let echo_cmd = WRITE_TEXT_CMD.replace("printf \"%s\"", "echo -n");
    let inline_cmd = echo_cmd.replace("$out$destination", "$out''");
    assert!(inline_cmd.starts_with("target=$out''\nmkdir") && inline_cmd.contains("echo -n"));
    let make_zig_closure = |structured: bool, command: &str| {
        let mut closure = with_source(|drv| {
            drv.as_object_mut().unwrap().remove("structuredAttrs");
            drv["builder"] = json!(BASH);
            drv["args"] = json!(["-e", WRAPPER, ZIG_SCRIPT]);
            drv["inputs"]["srcs"] = json!([base(WRAPPER), base(ZIG_SCRIPT)]);
            drv["inputs"]["drvs"][base(MIRRORS_DRV)] =
                json!({ "outputs": ["out"], "dynamicOutputs": {} });
            let out = drv["env"]["out"].clone();
            drv["env"] = json!({
                "builder": BASH,
                "filename": zig_file,
                "mirrorFile": MIRRORS,
                "name": zig_file,
                "out": out,
                "outputHashMode": "flat",
                "urlQuery": "?source=zig2nix",
            });
        });
        let mut mirror_json = if structured {
            json!({
                "version": 4,
                "name": "community-mirrors.txt",
                "system": "x86_64-linux",
                "builder": BASH,
                "args": ["-e", WRAPPER, DEFAULT_BUILDER],
                "env": { "out": MIRRORS },
                "inputs": { "drvs": {}, "srcs": [base(WRAPPER), base(DEFAULT_BUILDER)] },
                "outputs": { "out": { "path": MIRRORS } },
                "structuredAttrs": {
                    "buildCommand": command,
                    "checkPhase": "",
                    "destination": "",
                    "executable": false,
                    "text": mirrors_text,
                }
            })
        } else {
            json!({
                "version": 4,
                "name": "community-mirrors.txt",
                "system": "x86_64-linux",
                "builder": BASH,
                "args": ["-e", DEFAULT_BUILDER],
                "env": {
                    "buildCommand": command,
                    "checkPhase": "",
                    "destination": "",
                    "executable": "",
                    "out": MIRRORS,
                    "passAsFile": "buildCommand text",
                    "text": mirrors_text,
                },
                "inputs": { "drvs": {}, "srcs": [base(DEFAULT_BUILDER)] },
                "outputs": { "out": { "path": MIRRORS } },
            })
        };
        if command.contains("$out''") {
            let attrs = if structured { "structuredAttrs" } else { "env" };
            let attrs = mirror_json[attrs].as_object_mut().unwrap();
            attrs.remove("destination").unwrap();
        }
        closure.derivations.insert(
            MIRRORS_DRV.to_owned(),
            ClosureDerivation {
                outputs: BTreeMap::from([("out".to_owned(), MIRRORS.to_owned())]),
                json: mirror_json,
            },
        );
        closure.drv_path = SRC_DRV.to_owned();
        closure
    };

    // Both structuredAttrs and unstructured writeText mirrors lists work without
    // being in the binary cache and without scheduling a local build for MIRRORS_DRV.
    let commands = [WRITE_TEXT_CMD, &echo_cmd, &inline_cmd];
    for (structured, command) in [true, false]
        .into_iter()
        .flat_map(|structured| commands.map(|command| (structured, command)))
    {
        let closure = make_zig_closure(structured, command);
        let dirs = Dirs::new();
        let plan = dirs.plan_closure(&closure, &FakeCache::new()).unwrap();
        assert_eq!(plan.fetches(), [SRC_DRV]);
        assert!(plan.builds().is_empty());
        assert!(!plan.objects().any(|o| o.store_path == MIRRORS));
        assert!(!plan.cached().iter().any(|c| c.store_path == MIRRORS));

        let url2 = "https://mirror2.invalid/src.txt?source=zig2nix";
        let upstream = Upstream::new(url2, SRC_TEXT);
        let report = plan
            .execute_trusted(
                &mut BuildCache::default(),
                |url| upstream.get(url),
                &dirs.prefix,
                &dirs.prefix,
            )
            .unwrap();
        assert_eq!(
            upstream.requested(),
            ["https://mirror1.invalid/zig/src.txt?source=zig2nix", url2]
        );
        assert_eq!(
            fs::read(&report.relocation.objects[0].path).unwrap(),
            SRC_TEXT
        );
    }

    // Non-pure writeText derivations (custom checkPhase, destination, or buildCommand)
    // still fail closed when missing from the binary cache.
    for edit in [
        (|drv: &mut Value| drv["structuredAttrs"]["checkPhase"] = json!("echo check"))
            as fn(&mut Value),
        |drv| drv["structuredAttrs"]["destination"] = json!("/share/mirrors.txt"),
        |drv| drv["structuredAttrs"]["buildCommand"] = json!("echo hi > $out"),
    ] {
        let mut closure = make_zig_closure(true, WRITE_TEXT_CMD);
        edit(&mut closure.derivations.get_mut(MIRRORS_DRV).unwrap().json);
        let error = Dirs::new()
            .plan_closure(&closure, &FakeCache::new())
            .err()
            .unwrap();
        assert!(
            matches!(&error, BuildError::Unsupported(m) if m.contains(MIRRORS) && m.contains(SRC_DRV)),
            "{error}"
        );
    }

    // So do other destinations and commands in the inline form.
    for command in [
        inline_cmd.replace("$out''", "$out/share/mirrors.txt"),
        inline_cmd.replace("$out''", "$out'/share/a b.txt'"),
        inline_cmd.replace("$out''", "$out"),
        format!("{inline_cmd}echo more >> \"$target\"\n"),
        format!("text=other\n{inline_cmd}"),
    ] {
        for structured in [true, false] {
            let error = Dirs::new()
                .plan_closure(&make_zig_closure(structured, &command), &FakeCache::new())
                .err()
                .unwrap();
            assert!(
                matches!(&error, BuildError::Unsupported(m) if m.contains(MIRRORS) && m.contains(SRC_DRV)),
                "{command}: {error}"
            );
        }
    }

    // The list is read only from the derivation whose output is `mirrorFile`.
    for command in commands {
        let mut closure = make_zig_closure(false, command);
        let other = MIRRORS.replace('d', "f");
        let drv = closure.derivations.get_mut(MIRRORS_DRV).unwrap();
        drv.json["env"]["out"] = json!(other);
        drv.json["outputs"]["out"]["path"] = json!(other);
        drv.outputs.insert("out".to_owned(), other);
        let error = Dirs::new()
            .plan_closure(&closure, &FakeCache::new())
            .err()
            .unwrap();
        assert!(
            matches!(&error, BuildError::Unsupported(m) if m.contains("mirrorFile among the inputs")),
            "{error}"
        );
    }

    // Cloudef/zig2nix src/zls/fetch_builder.sh needs no mirrorFile at all.
    let mut zls_closure = with_source(|drv| {
        drv.as_object_mut().unwrap().remove("structuredAttrs");
        drv["builder"] = json!(BASH);
        drv["args"] = json!(["-e", WRAPPER, ZLS_SCRIPT]);
        drv["inputs"]["srcs"] = json!([base(WRAPPER), base(ZLS_SCRIPT)]);
        let out = drv["env"]["out"].clone();
        drv["env"] = json!({
            "builder": BASH,
            "filename": zig_file,
            "name": zig_file,
            "out": out,
            "outputHashMode": "flat",
            "urlQuery": "?source=zig2nix",
        });
    });
    zls_closure.drv_path = SRC_DRV.to_owned();
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&zls_closure, &FakeCache::new()).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    assert!(plan.builds().is_empty());
    let zls_url = "https://builds.zigtools.org/src.txt?source=zig2nix";
    let upstream = Upstream::new(zls_url, SRC_TEXT);
    let report = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url| upstream.get(url),
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    assert_eq!(upstream.requested(), [zls_url]);
    assert_eq!(
        fs::read(&report.relocation.objects[0].path).unwrap(),
        SRC_TEXT
    );
}

/// nixpkgs' passt, which gives a fixed-output builder its network on Linux.
const PASST: &str = if cfg!(target_arch = "aarch64") {
    "/nix/store/xqm14smmw7l0xnqqvz0rdnqxq2c2nyvq-passt-2026_07_16.090d739"
} else {
    "/nix/store/k6swk5h15hxr6jnz0n514dlbwgwvggw1-passt-2026_07_16.090d739"
};
const GLIBC: &str = if cfg!(target_arch = "aarch64") {
    "/nix/store/amkplj84nzrafnrxdczmffbk89pw8h8r-glibc-2.44-79"
} else {
    "/nix/store/fnbham638axrrfpkmkhrmkhs50d76cyh-glibc-2.44-79"
};

/// A passt that connects nothing: its dynamic loader is a script.
fn add_passt(cache: &mut FakeCache) {
    let loader = if cfg!(target_arch = "aarch64") {
        "ld-linux-aarch64.so.1"
    } else {
        "ld-linux-x86-64.so.2"
    };
    let file = |text: &str| Node::File(text.into(), true);
    let lib = Node::Dir(vec![(loader, file("#!/bin/sh\nexit 0\n"))]);
    cache.add(GLIBC, Node::Dir(vec![("lib", lib)]), &[]);
    let bin = Node::Dir(vec![("pasta", file(""))]);
    cache.add(PASST, Node::Dir(vec![("bin", bin)]), &[GLIBC]);
}

/// The source, from a fetcher that jdix does not know: `script`.
fn with_custom_fetcher(script: &str) -> FlakeClosure {
    with_source(|drv| {
        drv.as_object_mut().unwrap().remove("structuredAttrs");
        drv["args"] = json!(["-c", script]);
        drv["env"]["outputHashMode"] = json!("flat");
        drv["env"]["ftp_proxy"] = json!("kept");
        drv["env"]["impureEnvVars"] = json!("ftp_proxy MISE_PKG_TEST_STATIC_SH");
    })
}

/// Whether the calling test can plan builders with network access here. If not,
/// it has run in a process without the proxies and Go settings of this one.
fn without_settings() -> bool {
    if settings().all(|key| key == "GOENV") {
        return true;
    }
    let status = child(std::thread::current().name().unwrap())
        .arg("--include-ignored")
        .status()
        .unwrap();
    assert!(status.success());
    false
}

fn plan_with_builders(
    dirs: &Dirs,
    closure: &FlakeClosure,
    cache: &FakeCache,
) -> Result<ClosurePlan, BuildError> {
    ClosurePlan::new(
        closure,
        Some("out"),
        &cache.client(),
        dirs.build_dirs(),
        ClosureOptions::new().with_unpinned_network_helper(),
        |key| cache.fetch(key),
    )
}

#[test]
fn unknown_fetchers_run_their_builder_only_if_the_host_allows_it() {
    if !without_settings() {
        return;
    }
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    add_passt(&mut cache);
    let closure = with_custom_fetcher("exit 1");
    let error = Dirs::new().plan_closure(&closure, &cache).err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains(SRC_DRV)),
        "{error}"
    );
    assert!(!cache.requested(PASST));

    let plan = plan_with_builders(&Dirs::new(), &closure, &cache).unwrap();
    assert!(plan.fetches().is_empty());
    assert_eq!(plan.builds(), [SRC_DRV, ROOT_DRV]);
    assert_eq!(plan.network_builds(), [SRC_DRV]);
    assert_eq!(cache.requested(PASST), cfg!(target_os = "linux"));

    // jdix's own fetchers come first, and need no such network.
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let plan = plan_with_builders(&Dirs::new(), &super::closure(), &cache).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    assert!(plan.network_builds().is_empty());
    assert!(!cache.requested(PASST));
}

/// jdix can't see which modules a builder asks for. Nothing is installed for it.
#[test]
fn a_builder_with_go_is_refused_if_modules_are_private() {
    const CHILD: &str = "JDIX_TEST_GO_BUILDER_CHILD";
    const NAME: &str = "fixed::a_builder_with_go_is_refused_if_modules_are_private";
    // The environment is that of a whole process.
    let Some(case) = std::env::var_os(CHILD) else {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("env");
        std::fs::write(&file, "GOPRIVATE=private.example\n").unwrap();
        let file = file.to_str().unwrap();
        for (case, goenv, goprivate) in [
            ("refused", "off", "private.example"),
            ("refused", file, ""),
            ("refused", "relative", ""),
            ("planned", "off", ""),
            ("planned", file, "none"),
        ] {
            let status = child(NAME)
                .env(CHILD, case)
                .env("GOENV", goenv)
                .env("GOPRIVATE", goprivate)
                .status()
                .unwrap();
            assert!(status.success(), "{case} {goenv} {goprivate}");
        }
        return;
    };
    let plan = |closure: &FlakeClosure, cached: &[&str]| {
        let mut cache = FakeCache::new();
        populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
        populate(&mut cache, b"", cached);
        add_passt(&mut cache);
        let plan = plan_with_builders(&Dirs::new(), closure, &cache);
        (plan, cache.requested(PASST))
    };
    let with_go = with_custom_fetcher("go mod download");
    let (result, helper) = plan(&with_go, &[]);
    if case == "refused" {
        let error = result.err().unwrap();
        assert!(
            matches!(&error, BuildError::Unsupported(m) if m.starts_with(SRC_DRV)
                && m.contains("may get Go modules (it runs go)")),
            "{error}"
        );
        assert!(!helper);
    } else {
        assert_eq!(result.unwrap().network_builds(), [SRC_DRV]);
    }
    // Any other builder still runs, and a cached output needs none.
    let (result, _) = plan(&with_custom_fetcher("npm ci"), &[]);
    assert_eq!(result.unwrap().network_builds(), [SRC_DRV]);
    let (result, _) = plan(&with_go, &[src()]);
    assert!(result.unwrap().network_builds().is_empty());
}

/// Nothing is installed for a builder that would go around the user's proxy.
#[test]
fn a_program_that_ignores_proxies_stops_the_plan() {
    const NAME: &str = "fixed::a_program_that_ignores_proxies_stops_the_plan";
    const PROXY: &str = "http://proxy.example:3128";
    // The environment is that of a whole process.
    if !is_child(NAME) {
        let status = child(NAME).env("https_proxy", PROXY).status().unwrap();
        assert!(status.success());
        return;
    }
    const FETCHER: &str = "/nix/store/wwwwwwwwwwwwwwwwwwwwwwwwwwwwwwww-yarn-berry-4-fetcher-1.2.3";
    let with_fetcher = |script: &str| {
        let mut closure = with_custom_fetcher(script);
        let source = &mut closure.derivations.get_mut(SRC_DRV).unwrap().json;
        let srcs = source["inputs"]["srcs"].as_array_mut().unwrap();
        srcs.push(json!(base(FETCHER)));
        closure
    };
    let plan = |closure: &FlakeClosure, cached: &[&str]| {
        let mut cache = FakeCache::new();
        populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
        cache.add(FETCHER, Node::Dir(vec![]), &[]);
        populate(&mut cache, b"", cached);
        add_passt(&mut cache);
        let plan = plan_with_builders(&Dirs::new(), closure, &cache);
        (plan, cache.requested(PASST))
    };
    let (result, helper) = plan(&with_fetcher("exit 1"), &[]);
    let error = result.err().unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m)
            if m.contains("yarn-berry-4-fetcher-1.2.3, which ignores proxies or")),
        "{error}"
    );
    assert!(!helper);
    // Any other program is given the proxy, and a cached output needs none.
    let (result, _) = plan(&with_custom_fetcher("exit 1"), &[]);
    assert_eq!(result.unwrap().network_builds(), [SRC_DRV]);
    let (result, _) = plan(&with_fetcher("exit 1"), &[src()]);
    assert!(result.unwrap().network_builds().is_empty());
}

/// Nothing is installed for a builder that can't reach the user's proxy.
#[test]
fn a_proxy_on_this_machine_stops_the_plan() {
    const NAME: &str = "fixed::a_proxy_on_this_machine_stops_the_plan";
    const PROXY: &str = "http://localhost:3128";
    // The environment is that of a whole process.
    if !is_child(NAME) {
        let status = child(NAME).env("all_proxy", PROXY).status().unwrap();
        assert!(status.success());
        return;
    }
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    add_passt(&mut cache);
    let error = plan_with_builders(&Dirs::new(), &with_custom_fetcher("exit 1"), &cache)
        .err()
        .unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains("the proxy in all_proxy")),
        "{error}"
    );
    assert!(!cache.requested(PASST));
    // No builder runs here, and jdix can use it for its own downloads.
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    plan_with_builders(&Dirs::new(), &super::closure(), &cache).unwrap();
}

/// `pasta` runs on the host, so a trusted key for packages is not enough.
#[cfg(target_os = "linux")]
#[test]
fn a_cache_cannot_replace_the_network_helper() {
    if !without_settings() {
        return;
    }
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    add_passt(&mut cache);
    let dirs = Dirs::new();
    let plan = ClosurePlan::new(
        &with_custom_fetcher("exit 1"),
        Some("out"),
        &cache.client(),
        dirs.build_dirs(),
        ClosureOptions::new().with_fixed_builders(),
        |key| cache.fetch(key),
    );
    assert!(cache.requested(PASST));
    // The host's own is the only other one. If it is missing, only a build is
    // refused.
    let plan = plan.unwrap();
    if !std::path::Path::new("/usr/bin/pasta").exists() {
        let result = plan.execute_trusted(
            &mut BuildCache::default(),
            |url: &str| Err::<&[u8], _>(std::io::Error::other(url.to_owned())),
            &dirs.prefix,
            &dirs.prefix,
        );
        let error = result.err().unwrap().to_string();
        assert!(error.contains("jdix needs pasta"), "{error}");
    }
}

#[test]
fn a_native_sibling_is_fetched_rather_than_built() {
    if !without_settings() {
        return;
    }
    let mut closure = with_second_source();
    let first = &mut closure.derivations.get_mut(SRC_DRV).unwrap().json;
    first.as_object_mut().unwrap().remove("structuredAttrs");
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let plan = plan_with_builders(&Dirs::new(), &closure, &cache).unwrap();
    assert_eq!(plan.fetches(), [SRC2_DRV]);
    assert!(plan.network_builds().is_empty());
}

/// The package does not need the second one, so it is no choice.
#[test]
fn a_sibling_that_the_package_does_not_need_is_left_out() {
    if !without_settings() {
        return;
    }
    let mut closure = with_second_source();
    let first = &mut closure.derivations.get_mut(SRC_DRV).unwrap().json;
    first.as_object_mut().unwrap().remove("structuredAttrs");
    let root = &mut closure.derivations.get_mut(ROOT_DRV).unwrap().json;
    let inputs = root["inputs"]["drvs"].as_object_mut().unwrap();
    inputs.remove(base(SRC2_DRV));
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
    add_passt(&mut cache);
    let plan = plan_with_builders(&Dirs::new(), &closure, &cache).unwrap();
    assert_eq!(plan.network_builds(), [SRC_DRV]);
    assert!(plan.fetches().is_empty());
}

/// The fetcher of the source copies its own input, which has the same name and
/// hash and so the same path.
#[test]
fn a_builder_that_copies_the_same_output_gives_way_to_its_input() {
    if !without_settings() {
        return;
    }
    for native in [true, false] {
        let mut closure = with_second_source();
        let outer = &mut closure.derivations.get_mut(SRC_DRV).unwrap().json;
        outer.as_object_mut().unwrap().remove("structuredAttrs");
        outer["args"] = json!(["-c", "cp $src $out"]);
        outer["inputs"]["drvs"][base(SRC2_DRV)] = json!({"outputs": ["out"], "dynamicOutputs": {}});
        // Only the fetcher needs it.
        let root = &mut closure.derivations.get_mut(ROOT_DRV).unwrap().json;
        root["inputs"]["drvs"]
            .as_object_mut()
            .unwrap()
            .remove(base(SRC2_DRV));
        if !native {
            let inner = &mut closure.derivations.get_mut(SRC2_DRV).unwrap().json;
            inner.as_object_mut().unwrap().remove("structuredAttrs");
        }
        let mut cache = FakeCache::new();
        populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV, TOOL]);
        add_passt(&mut cache);
        let plan = plan_with_builders(&Dirs::new(), &closure, &cache).unwrap();
        let expected: &[&str] = &[SRC2_DRV];
        let (chosen, other) = match native {
            true => (plan.fetches(), plan.network_builds()),
            false => (plan.network_builds(), plan.fetches()),
        };
        assert_eq!(chosen, expected);
        assert!(other.is_empty());
    }
}

#[test]
fn a_builder_never_runs_for_a_weak_hash() {
    let mut closure = with_custom_fetcher("exit 1");
    let hash = FixedHash::FlatSha1([0; 20]);
    let path = FixedOutput::from_hash("src.txt", hash).unwrap().path;
    let source = closure.derivations.get_mut(SRC_DRV).unwrap();
    source.json["outputs"]["out"] = json!({"hash": hash.sri(), "method": hash.method()});
    source.json["env"]["out"] = json!(path);
    source.outputs.insert("out".into(), path);
    closure.drv_path = SRC_DRV.into();
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX]);
    let error = plan_with_builders(&Dirs::new(), &closure, &cache)
        .err()
        .unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains("legacy output hash")),
        "{error}"
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn a_fixed_output_builder_is_held_to_its_hash() {
    const NAME: &str = "fixed::a_fixed_output_builder_is_held_to_its_hash";
    // The environment is that of a whole process.
    if !is_child(NAME) {
        for proxy in [None, Some("http://proxy.example:3128")] {
            let mut command = child(NAME);
            command.arg("--include-ignored");
            command.envs(proxy.map(|proxy| ("ftp_proxy", proxy)));
            assert!(command.status().unwrap().success(), "{proxy:?}");
        }
        return;
    }
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let mut cache = FakeCache::new();
    populate(&mut cache, &shell, &[BUSYBOX, BUILDER, STDENV, TOOL]);
    add_passt(&mut cache);
    // It has a name server, but no variable that jdix does not pass on.
    // One of the host replaces the derivation's.
    let proxy = std::env::var("ftp_proxy").unwrap_or("kept".into());
    let script = |text: &str| {
        format!(
            "test -z \"${{MISE_PKG_TEST_STATIC_SH+x}}\" || exit 3\n\
             test \"$ftp_proxy\" = '{proxy}' || exit 5\n\
             read -r key _ < /etc/resolv.conf\ntest \"$key\" = nameserver || exit 4\n\
             echo '{text}' > $out\n"
        )
    };
    let run = |closure: &FlakeClosure| {
        let dirs = Dirs::new();
        plan_with_builders(&dirs, closure, &cache)
            .unwrap()
            .execute_trusted(
                &mut BuildCache::default(),
                no_upstream,
                &dirs.prefix,
                &dirs.prefix,
            )
            .map(|package| package.built.len())
    };
    let good = with_custom_fetcher(&script("fetched source"));
    assert_eq!(run(&good).unwrap(), 2);
    let error = run(&with_custom_fetcher(&script("tampered"))).unwrap_err();
    assert!(
        matches!(&error, BuildError::Fixed { drv, reason } if drv == base(SRC_DRV)
            && reason.contains("hash mismatch") && reason.contains("but the builder produced")),
        "{error}"
    );
}

/// Go in a builder that nothing gave away fails rather than to send a private
/// name. The settings themselves are not for the builder either.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn a_builder_without_a_sign_of_go_gets_go_switched_off() {
    const NAME: &str = "fixed::a_builder_without_a_sign_of_go_gets_go_switched_off";
    // The environment is that of a whole process.
    if !is_child(NAME) {
        let run = |goprivate: &str| {
            let output = child(NAME)
                .args(["--include-ignored", "--nocapture"])
                .env("GOPRIVATE", goprivate)
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(output.status.success(), "{log}");
            let find = |start: &str| {
                let line = log.lines().find_map(|line| line.strip_prefix(start));
                line.unwrap_or_else(|| panic!("{log}")).to_owned()
            };
            (find("go is "), find("recipe "))
        };
        let (off, recipe) = run("private.example");
        assert_eq!(off, "off none off .");
        let (unset, same) = run("");
        assert_eq!(unset, "   .");
        // The recipe says nothing about the settings.
        assert_eq!(recipe, same);
        return;
    }
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let mut cache = FakeCache::new();
    populate(&mut cache, &shell, &[BUSYBOX, BUILDER, STDENV, TOOL]);
    add_passt(&mut cache);
    // Their names in the script would be a sign of Go.
    let closure = with_custom_fetcher(
        "go=GO; eval \"all=\\\"\\$\"$go\"PROXY \\$\"$go\"NOPROXY \\$\"$go\"SUMDB \\$\"$go\"PRIVATE.\\\"\"\n\
         echo \"go is $all\" >&2\necho 'fetched source' > $out\n",
    );
    let dirs = Dirs::new();
    let package = plan_with_builders(&dirs, &closure, &cache)
        .unwrap()
        .execute_trusted(
            &mut BuildCache::default(),
            no_upstream,
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    let built = package.built.iter().find(|built| built.drv == SRC_DRV);
    eprintln!("recipe {}", built.unwrap().recipe_id);
}
