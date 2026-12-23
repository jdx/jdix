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
    let one = Node::Dir(vec![("composer.json", Node::File(b"{}".into(), false))]);
    let one = Node::Dir(vec![("one", Node::Dir(vec![("1.0", one)]))]);
    let lock = Node::File(LOCK.into(), false);
    Node::Dir(vec![("acme", one), ("composer.lock", lock)])
}

fn output() -> (String, String) {
    let mut nar = Vec::new();
    token(&mut nar, b"nix-archive-1");
    encode(&mut nar, &expected());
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
