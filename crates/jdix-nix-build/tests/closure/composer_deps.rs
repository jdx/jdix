//! ClosurePlan's choice among `mkComposerRepository` or `mkComposerVendor`
//! siblings with the same output, and what it realizes from a cached source.
use super::*;
use std::io::Write;
use zip::{ZipWriter, write::SimpleFileOptions};

const PHP_SRC: &str = "/nix/store/55555555555555555555555555555555-source";
const PHP_LOCK: &str = "/nix/store/88888888888888888888888888888888-composer.lock";
const UNCACHED: &str = "/nix/store/99999999999999999999999999999999-composer.lock";
const PHP_BUILDER: &str = "/nix/store/22222222222222222222222222222222-default-builder.sh";
const HOOK: &str = "/nix/store/33333333333333333333333333333333-composer-repository-hook.sh";
const REPOSITORY: &str = "app-composer-repository-1.0";
const ONE_URL: &str = "https://example.invalid/one.zip";
const LOCK: &str = r#"{"packages":[{"name":"acme/one","version":"1.0","dist":
{"type":"zip","url":"https://example.invalid/one.zip","shasum":""}}]}"#;

fn zip() -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file("one/composer.json", SimpleFileOptions::default())
        .unwrap();
    zip.write_all(b"{}").unwrap();
    zip.finish().unwrap().into_inner()
}

fn expected() -> Node {
    expected_with(LOCK)
}

fn expected_with(lock: &str) -> Node {
    let one = Node::Dir(vec![("composer.json", Node::File(b"{}".into(), false))]);
    let one = Node::Dir(vec![("one", Node::Dir(vec![("1.0", one)]))]);
    let lock = Node::File(lock.into(), false);
    Node::Dir(vec![("acme", one), ("composer.lock", lock)])
}

fn output() -> (String, String) {
    output_of(&expected())
}

fn output_of(expected: &Node) -> (String, String) {
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, expected);
    let hash = FixedHash::Nar(Sha256::digest(&nar).into());
    let path = FixedOutput::from_hash(REPOSITORY, hash).unwrap().path;
    (path, hash.sri())
}

/// `mkComposerRepository` with `lock` as a source, or from `lock_drv`.
fn repository(lock: &str, lock_drv: Option<&str>) -> Value {
    let (out, sri) = output();
    let phase = |name: &str| format!("runHook pre{name}\n\nrunHook post{name}\n");
    let mut drv = derivation(
        REPOSITORY,
        None,
        json!({
            "buildPhase": phase("Build"),
            "composerLock": lock,
            "composerNoDev": "1",
            "configurePhase": phase("Configure"),
            "dontPatchShebangs": "1",
            "installPhase": phase("Install"),
            "nativeBuildInputs": HOOK,
            "out": out,
            "outputHash": sri,
            "outputHashMode": "recursive",
            "src": PHP_SRC,
        }),
        lock_drv.as_slice(),
        &[PHP_BUILDER],
    );
    let mut srcs = vec![base(PHP_BUILDER), base(PHP_SRC)];
    if lock_drv.is_none() {
        srcs.push(base(lock));
    }
    drv["inputs"]["srcs"] = json!(srcs);
    drv["builder"] = json!(format!("{BUSYBOX}/bin/bash"));
    drv["args"] = json!(["-e", PHP_BUILDER]);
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
    let sources = [PHP_BUILDER, PHP_SRC, PHP_LOCK].map(Into::into);
    closure.sources.extend(sources);
    closure
}

fn cache() -> FakeCache {
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX, BUILDER, STDENV]);
    cache.add(PHP_SRC, Node::Dir(vec![]), &[]);
    cache.add(PHP_LOCK, Node::File(LOCK.into(), false), &[]);
    cache
}

#[test]
fn plans_the_first_sibling_whose_inputs_are_all_available() {
    let good = repository(PHP_LOCK, None);
    let mut patched = good.clone();
    patched["env"]["postPatch"] = json!("rm composer.lock");
    // TOOL_DRV stands in for a lockfile that this host cannot build.
    let from_tool = repository(TOOL, Some(TOOL_DRV));
    // The binary cache does not have this lockfile.
    let uncached = repository(UNCACHED, None);
    for (first, second, chosen) in [
        (good.clone(), good.clone(), SRC_DRV),
        (patched, good.clone(), SRC2_DRV),
        (from_tool, good.clone(), SRC2_DRV),
        (uncached, good, SRC2_DRV),
    ] {
        let mut closure = siblings(first, second);
        closure.sources.insert(UNCACHED.into());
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
        assert!(cache.requested(PHP_SRC) && cache.requested(PHP_LOCK));
    }
}

/// A lockfile whose development package has no archive, which is unsupported
/// unless `composerNoDev` leaves that package out.
const DEV_LOCK: &str = r#"{"packages":[{"name":"acme/one","version":"1.0","dist":
{"type":"zip","url":"https://example.invalid/one.zip","shasum":""}}],
"packages-dev":[{"name":"acme/dev","version":"1.0"}]}"#;

/// Two recipes with the same output and inputs. Only the second supports
/// [DEV_LOCK], which the first finds out when it reads it.
fn refusing_and_usable() -> [Value; 2] {
    let (out, sri) = output_of(&expected_with(DEV_LOCK));
    let mut usable = repository(PHP_LOCK, None);
    usable["env"]["out"] = json!(out);
    usable["env"]["outputHash"] = json!(sri);
    usable["outputs"]["out"]["hash"] = json!(sri);
    let mut refusing = usable.clone();
    let env = refusing["env"].as_object_mut().unwrap();
    env.remove("composerNoDev").unwrap();
    [refusing, usable]
}

/// [siblings] with the output of [refusing_and_usable].
fn sharing(first: Value, second: Value) -> FlakeClosure {
    let (out, _) = output_of(&expected_with(DEV_LOCK));
    let mut closure = siblings(first, second);
    closure.sources.insert(UNCACHED.into());
    for drv in [SRC_DRV, SRC2_DRV] {
        let outputs = &mut closure.derivations.get_mut(drv).unwrap().outputs;
        outputs.insert("out".into(), out.clone());
    }
    closure.derivations.get_mut(ROOT_DRV).unwrap().json["env"]["src"] = json!(out);
    closure
}

fn dev_cache() -> FakeCache {
    let mut cache = cache();
    cache.add(PHP_LOCK, Node::File(DEV_LOCK.into(), false), &[]);
    cache
}

/// Plan [siblings] of the output of [refusing_and_usable], then fetch it with
/// `get`. Returns the error and the requested URLs. The package itself never
/// builds here, as its shell is empty.
fn fetch_shared(
    first: Value,
    second: Value,
    get: impl Fn(&str) -> std::io::Result<Vec<u8>>,
) -> (BuildError, Vec<String>) {
    let closure = sharing(first, second);
    let mut cache = dev_cache();
    cache.add(UNCACHED, Node::File(DEV_LOCK.into(), false), &[]);
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &cache).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    let requested = RefCell::new(Vec::new());
    let result = plan.execute_trusted(
        &mut BuildCache::default(),
        |url: &str| {
            requested.borrow_mut().push(url.to_owned());
            get(url).map(Cursor::new)
        },
        &dirs.prefix,
        &dirs.prefix,
    );
    (result.map(|_| ()).unwrap_err(), requested.into_inner())
}

/// The graph of both recipes without the package. It realizes the first.
fn shared_graph(dirs: &Dirs, first: &Value, second: &Value) -> BuildGraph {
    let mut closure = siblings(repository(PHP_LOCK, None), repository(PHP_LOCK, None));
    closure.drv_path = SRC_DRV.into();
    let plan = dirs.plan_closure(&closure, &dev_cache()).unwrap();
    let bindings = [PHP_SRC, PHP_LOCK].map(|path| (Input::Source(base(path).into()), path.into()));
    let inputs = StoreInputs {
        objects: plan.objects().cloned().collect(),
        bindings: bindings.into(),
        ..Default::default()
    };
    let document = json!({
        "version": 4,
        "derivations": { base(SRC_DRV): first, base(SRC2_DRV): second },
    });
    let document = serde_json::to_vec(&document).unwrap();
    let graph = BuildGraph::from_json(&document, base(SRC2_DRV), &dirs.builds, &inputs).unwrap();
    assert_eq!(graph.order().collect::<Vec<_>>(), [base(SRC_DRV)]);
    graph
}

#[test]
fn a_recipe_that_refuses_its_input_leaves_the_output_to_a_sibling() {
    let [refusing, usable] = refusing_and_usable();
    let (error, requested) = fetch_shared(refusing.clone(), usable.clone(), |_| Ok(zip()));
    // The output is there, so the package's own build is what fails.
    assert!(
        !matches!(
            &error,
            BuildError::Unsupported(_) | BuildError::Fixed { .. }
        ),
        "{error}"
    );
    assert_eq!(requested, [ONE_URL]);

    // BuildGraph alone does the same.
    let dirs = Dirs::new();
    let graph = shared_graph(&dirs, &refusing, &usable);
    let fetched = graph
        .execute_trusted_with_fetcher(
            &mut BuildCache::default(),
            &mut Fetcher::new(|_: &str| Ok(Cursor::new(zip()))),
        )
        .unwrap();
    let expected = expected_with(DEV_LOCK);
    assert_eq!(fetched["out"].object.store_path, output_of(&expected).0);
    assert_eq!(fetched["out"].object.nar_hash, node_nar_hash(&expected));
}

/// The receipt names the planned recipe, which an offline replay plans again.
#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn an_output_from_a_sibling_replays() {
    let [refusing, usable] = refusing_and_usable();
    let mut closure = sharing(refusing, usable);
    // The package's own script expects a file as its source.
    closure.derivations.get_mut(ROOT_DRV).unwrap().json["env"]["role"] = json!("tool");
    let mut cache = dev_cache();
    populate(&mut cache, &build_shell(), &[BUSYBOX]);
    let (root, _) = replay::package("shared\n");
    let client = cache.client();
    let dirs = Dirs::new();
    let plan = root.plan_recorded(
        &closure,
        "out",
        &client,
        dirs.build_dirs(),
        PlanOptions::new(),
        |key| cache.fetch(key),
    );
    let get = |_: &str| Ok(Cursor::new(zip()));
    let (report, receipt) = plan
        .unwrap()
        .execute_trusted_with_downloads(get, &dirs.prefix, &dirs.prefix)
        .unwrap();
    assert_eq!(report.fetched[0].drv, SRC_DRV);
    assert_eq!(
        report.fetched[0].nar_hash,
        node_nar_hash(&expected_with(DEV_LOCK))
    );
    let copy = Dirs::new();
    let again = receipt.replay(
        &root,
        (&closure, "out"),
        &client,
        dirs.build_dirs(),
        PlanOptions::new(),
        (&copy.prefix, &copy.prefix),
    );
    assert_eq!(again.unwrap().fetched, report.fetched);
}

#[test]
fn only_a_refusal_leaves_the_output_to_a_sibling() {
    let [refusing, usable] = refusing_and_usable();
    // A download with other contents, also by the sibling that took over.
    let tampered = |_: &str| {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("one/other", SimpleFileOptions::default())?;
        Ok(zip.finish()?.into_inner())
    };
    for first in [&usable, &refusing] {
        let (error, requested) = fetch_shared(first.clone(), usable.clone(), tampered);
        assert!(
            matches!(&error, BuildError::Fixed { reason, .. } if reason.contains("hash mismatch")),
            "{error}"
        );
        assert_eq!(requested, [ONE_URL]);

        // A download that fails, whatever the transport calls it.
        for kind in [io::ErrorKind::NotFound, io::ErrorKind::Unsupported] {
            let (error, requested) =
                fetch_shared(first.clone(), usable.clone(), |_| Err(kind.into()));
            assert!(matches!(&error, BuildError::Fetch { .. }), "{error}");
            assert_eq!(requested, [ONE_URL]);
        }
    }
}

#[test]
fn a_cached_copy_wins_and_its_bad_signature_is_final() {
    let [refusing, usable] = refusing_and_usable();
    let expected = expected_with(DEV_LOCK);
    let (out, _) = output_of(&expected);
    let mut cached = FakeCache::new();
    cached.add(&out, expected, &[]);
    let other = Client::new(&format!("test:{}", BASE64_STANDARD.encode([9; 32]))).unwrap();
    for (client, trusted) in [(cached.client(), true), (other, false)] {
        let dirs = Dirs::new();
        let graph = shared_graph(&dirs, &refusing, &usable);
        let upstream = |url: &str| -> std::io::Result<Cursor<Vec<u8>>> {
            panic!("unexpected download of {url}")
        };
        let mut fetcher =
            Fetcher::new(upstream).with_binary_cache(&client, |key| cached.fetch(key));
        let fetched = graph.execute_trusted_with_fetcher(&mut BuildCache::default(), &mut fetcher);
        assert_eq!(fetched.is_ok(), trusted);
        if let Err(error) = fetched {
            assert!(matches!(&error, BuildError::Cache(_)), "{error:?}");
        }
    }
}

#[test]
fn a_refusal_stands_without_a_sibling_that_has_all_it_needs() {
    let [refusing, usable] = refusing_and_usable();
    // Another lockfile, which is in the binary cache but was not planned for.
    let mut elsewhere = usable.clone();
    elsewhere["env"]["composerLock"] = json!(UNCACHED);
    elsewhere["inputs"]["srcs"] = json!([base(PHP_BUILDER), base(PHP_SRC), base(UNCACHED)]);
    // A recipe that jdix doesn't know. Its builder never runs.
    let mut unknown = usable;
    unknown["env"]["postPatch"] = json!("rm composer.lock");
    for second in [refusing.clone(), elsewhere, unknown] {
        let (error, requested) = fetch_shared(refusing.clone(), second, |_| Ok(zip()));
        assert!(
            matches!(&error, BuildError::Unsupported(m)
                if m.contains(base(SRC_DRV)) && m.contains("has no dist of acme/dev")),
            "{error}"
        );
        assert!(requested.is_empty());
    }
}

#[test]
fn realizes_a_repository_from_cached_sources() {
    let mut closure = siblings(repository(PHP_LOCK, None), repository(PHP_LOCK, None));
    closure.drv_path = SRC_DRV.into();
    let cache = cache();
    let dirs = Dirs::new();
    let plan = dirs.plan_closure(&closure, &cache).unwrap();
    let report = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url: &str| {
                assert_eq!(url, ONE_URL);
                Ok(Cursor::new(zip()))
            },
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    assert_eq!(report.fetched[0].store_path, output().0);
    assert_eq!(report.fetched[0].nar_hash, node_nar_hash(&expected()));
}

const VENDOR_HOOKS: &str = "/nix/store/33333333333333333333333333333333-composer-2.8.11 /nix/store/33333333333333333333333333333333-composer-vendor-hook.sh";
const VENDOR: &str = "app-composer-vendor-1.0";
const VERSIONS_URL: &str =
    "https://raw.githubusercontent.com/composer/composer/2.8.11/src/Composer/InstalledVersions.php";
const INSTALLED_JSON: &str = r#"{
    "packages": [
        {
            "name": "acme/one",
            "version": "1.0",
            "version_normalized": "1.0.0.0",
            "dist": {
                "type": "zip",
                "url": "https://example.invalid/one.zip",
                "shasum": ""
            },
            "type": "library",
            "installation-source": "dist",
            "install-path": "../acme/one"
        }
    ],
    "dev": false,
    "dev-package-names": []
}
"#;
const INSTALLED_PHP: &str = r"<?php return array(
    'root' => array(
        'name' => '__root__',
        'pretty_version' => '2.0',
        'version' => '2.0.0.0',
        'reference' => null,
        'type' => 'library',
        'install_path' => __DIR__ . '/../../',
        'aliases' => array(),
        'dev' => false,
    ),
    'versions' => array(
        '__root__' => array(
            'pretty_version' => '2.0',
            'version' => '2.0.0.0',
            'reference' => null,
            'type' => 'library',
            'install_path' => __DIR__ . '/../../',
            'aliases' => array(),
            'dev_requirement' => false,
        ),
        'acme/one' => array(
            'pretty_version' => '1.0',
            'version' => '1.0.0.0',
            'reference' => null,
            'type' => 'library',
            'install_path' => __DIR__ . '/../acme/one',
            'aliases' => array(),
            'dev_requirement' => false,
        ),
    ),
);
";

fn expected_vendor() -> Node {
    let file = |text: &str| Node::File(text.into(), false);
    let one = Node::Dir(vec![("composer.json", file("{}"))]);
    let composer = Node::Dir(vec![
        ("InstalledVersions.php", file("<?php")),
        ("installed.json", file(INSTALLED_JSON)),
        ("installed.php", file(INSTALLED_PHP)),
    ]);
    let vendor = vec![
        ("acme", Node::Dir(vec![("one", one)])),
        ("composer", composer),
    ];
    Node::Dir(vec![
        ("composer.json", file("{}")),
        ("composer.lock", file(LOCK)),
        ("vendor", Node::Dir(vendor)),
    ])
}

/// `mkComposerVendor` of the same project.
fn vendor(lock: &str) -> (String, Value) {
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, &expected_vendor());
    let hash = FixedHash::Nar(Sha256::digest(&nar).into());
    let out = FixedOutput::from_hash(VENDOR, hash).unwrap().path;
    let mut drv = repository(lock, None);
    drv["name"] = json!(VENDOR);
    drv["outputs"]["out"]["hash"] = json!(hash.sri());
    for (key, value) in [
        ("name", VENDOR),
        ("version", "2.0"),
        ("composerNoPlugins", "1"),
        ("composerNoScripts", "1"),
        ("dontCheckForBrokenSymlinks", "1"),
        ("nativeBuildInputs", VENDOR_HOOKS),
        ("out", &out),
        ("outputHash", &hash.sri()),
    ] {
        drv["env"][key] = json!(value);
    }
    (out, drv)
}

#[test]
fn plans_and_realizes_a_vendor_directory_from_cached_sources() {
    let (out, good) = vendor(PHP_LOCK);
    let mut patched = good.clone();
    patched["env"]["postPatch"] = json!("rm composer.lock");
    for (first, second, chosen) in [
        (good.clone(), patched.clone(), SRC_DRV),
        (patched, good.clone(), SRC2_DRV),
        (vendor(UNCACHED).1, good, SRC2_DRV),
    ] {
        let mut closure = siblings(first, second);
        closure.sources.insert(UNCACHED.into());
        for drv in [SRC_DRV, SRC2_DRV] {
            let entry = closure.derivations.get_mut(drv).unwrap();
            entry.outputs.insert("out".into(), out.clone());
        }
        closure.derivations.get_mut(ROOT_DRV).unwrap().json["env"]["src"] = json!(out);
        let mut cache = cache();
        let project = Node::File(b"{}".into(), false);
        cache.add(PHP_SRC, Node::Dir(vec![("composer.json", project)]), &[]);
        let dirs = Dirs::new();
        let plan = dirs.plan_closure(&closure, &cache).unwrap();
        assert_eq!(plan.fetches(), [chosen]);

        closure.drv_path = chosen.into();
        let plan = dirs.plan_closure(&closure, &cache).unwrap();
        let get = |url: &str| {
            Ok(Cursor::new(match url {
                ONE_URL => zip(),
                VERSIONS_URL => b"<?php".to_vec(),
                other => panic!("unexpected download of {other}"),
            }))
        };
        let report = plan
            .execute_trusted(&mut BuildCache::default(), get, &dirs.prefix, &dirs.prefix)
            .unwrap();
        assert_eq!(report.fetched[0].store_path, out);
        assert_eq!(
            report.fetched[0].nar_hash,
            node_nar_hash(&expected_vendor())
        );
    }
}
