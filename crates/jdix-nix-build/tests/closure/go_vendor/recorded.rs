use super::*;
use jdix_nix_build::{GoVendorPackage, LocalBuildReceipt};

fn vendor(closure: &FlakeClosure) -> &str {
    closure
        .derivations
        .keys()
        .find(|drv| drv.ends_with("-go-modules.drv"))
        .unwrap()
}

fn approved_sum() -> String {
    let digest = hex::encode(Sha256::digest(b"module example.org/demo\n"));
    let pin = BASE64_STANDARD.encode(Sha256::digest(format!("{digest}  go.mod\n")));
    format!("example.org/demo v1.0.0/go.mod h1:{pin}\n")
}

fn approved() -> PublicGoProxy {
    PublicGoProxy::new([("example.org/demo", "v1.0.0")]).unwrap()
}

#[test]
fn rejects_an_unapproved_module_or_unrelated_input_before_planning() {
    let sums = approved_sum();
    let (root, closure, go, _) = select("package", &sums);
    let package = (&closure, "out");
    let drv = vendor(&closure);
    let policy = approved();
    assert!(GoVendorPackage::new(&root, package, drv, &go, &policy).is_ok());
    assert!(GoVendorPackage::new(&root, package, drv, &go, &PublicGoProxy::default()).is_err());
    assert!(GoVendorPackage::new(&root, package, drv, BUSYBOX, &policy).is_err());
    assert!(GoVendorPackage::new(&root, package, &closure.drv_path, &go, &policy).is_err());
    let mut changed = closure.clone();
    changed.derivations.get_mut(&changed.drv_path).unwrap().json["inputs"]["drvs"][base(drv)] =
        serde_json::Value::Null;
    assert!(GoVendorPackage::new(&root, (&changed, "out"), drv, &go, &policy).is_err());
    let sums = format!(
        "{sums}{}",
        sums.replace("example.org/demo", "private.example/team")
    );
    let (root, closure, go, _) = select("package", &sums);
    assert!(matches!(
        GoVendorPackage::new(&root, (&closure, "out"), vendor(&closure), &go, &policy),
        Err(BuildError::Unsupported(_))
    ));
}

fn package_cache(closure: &FlakeClosure, shell: &[u8]) -> FakeCache {
    let env = &closure.derivations[&closure.drv_path].json["env"];
    let boot = env["builder"]
        .as_str()
        .unwrap()
        .strip_suffix("/bin/sh")
        .unwrap();
    let mut cache = FakeCache::new();
    cache.add(
        boot,
        Node::Dir(vec![(
            "bin",
            Node::Dir(vec![("sh", Node::File(shell.to_vec(), true))]),
        )]),
        &[],
    );
    cache.add(env["stdenv"].as_str().unwrap(), Node::Dir(vec![]), &[boot]);
    cache
}

#[test]
fn only_a_definite_miss_requests_go_and_signed_vendor_hits_skip_the_proxy() {
    let (root, closure, go, nar) = select("package", &approved_sum());
    let policy = approved();
    let drv = vendor(&closure);
    let request = GoVendorPackage::new(&root, (&closure, "out"), drv, &go, &policy).unwrap();
    let dirs = Dirs::new();
    let mut cache = package_cache(&closure, b"not run");
    let path = &closure.derivations[drv].outputs["out"];
    let plan = |cache: &FakeCache, timeout: bool| {
        request.plan_trusted(
            &cache.client(),
            (&dirs.store, &dirs.builds),
            Default::default(),
            |key| {
                if timeout && key == narinfo_key(path) {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                cache.fetch(key)
            },
            |_| -> io::Result<io::Empty> { panic!("no module requests") },
        )
    };
    assert!(matches!(plan(&cache, true), Err(BuildError::Fetch { .. })));
    assert!(!cache.requested(&go));
    // Approvals for ZIP-only module fetchers cannot authorize vendoring.
    assert!(
        root.plan_recorded(
            &closure,
            "out",
            &cache.client(),
            dirs.build_dirs(),
            PlanOptions::new().with_public_go_proxy(&policy),
            |key| cache.fetch(key)
        )
        .is_err()
    );
    cache
        .files
        .insert(narinfo_key(path), b"bad narinfo".to_vec());
    assert!(plan(&cache, false).is_err());
    assert!(!cache.requested(&go));
    cache.add_nar(path, nar, &[]);
    let recorded = plan(&cache, false).unwrap();
    assert_eq!(recorded.plan().builds(), [closure.drv_path]);
    assert!(!cache.requested(&go));
    assert!(recorded.plan().fetches().is_empty());
}

#[test]
fn refusing_a_module_or_returning_bad_bytes_stops_before_execution() {
    let (root, closure, go, _) = select("package", &approved_sum());
    let policy = approved();
    let drv = vendor(&closure);
    let request = GoVendorPackage::new(&root, (&closure, "out"), drv, &go, &policy).unwrap();
    let mut cache = package_cache(&closure, b"not run");
    cache.add(
        &go,
        Node::Dir(vec![(
            "bin",
            Node::Dir(vec![("go", Node::File(b"not run".to_vec(), true))]),
        )]),
        &[],
    );
    for refuse in [true, false] {
        let dirs = Dirs::new();
        let mut calls = 0;
        let result = request.plan_trusted(
            &cache.client(),
            (&dirs.store, &dirs.builds),
            Default::default(),
            |key| cache.fetch(key),
            |url| {
                calls += 1;
                assert_eq!(
                    url,
                    "https://proxy.golang.org/example.org/demo/@v/v1.0.0.mod"
                );
                if refuse {
                    Err(io::ErrorKind::PermissionDenied.into())
                } else {
                    Ok(&b"wrong module"[..])
                }
            },
        );
        assert_eq!(calls, 1);
        assert!(result.is_err());
        assert!(
            !dirs
                .store
                .join(base(&closure.derivations[drv].outputs["out"]))
                .exists()
        );
        assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
    }
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static shell"]
fn a_single_receipt_replays_without_the_proxy_or_toolchain() {
    let (root, closure, go, _) = select("package", &approved_sum());
    let policy = approved();
    let drv = vendor(&closure);
    let request = GoVendorPackage::new(&root, (&closure, "out"), drv, &go, &policy).unwrap();
    let dirs = Dirs::new();
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let mut cache = package_cache(&closure, &shell);
    populate(&mut cache, &shell, &[BUSYBOX]);
    let script = format!(
        r#"#!{BUSYBOX}/bin/sh
set -eu
test -f /proxy/example.org/demo/@v/v1.0.0.mod
{BUSYBOX}/bin/mkdir "$4"
printf 'example.org/module\n' > "$4/modules.txt"
"#
    );
    cache.add(
        &go,
        Node::Dir(vec![(
            "bin",
            Node::Dir(vec![("go", Node::File(script.into_bytes(), true))]),
        )]),
        &[BUSYBOX],
    );
    let client = cache.client();
    let paths = (dirs.store.as_path(), dirs.builds.as_path());
    let plan = request
        .plan_trusted(
            &client,
            paths,
            Default::default(),
            |key| cache.fetch(key),
            |url| {
                assert_eq!(
                    url,
                    "https://proxy.golang.org/example.org/demo/@v/v1.0.0.mod"
                );
                Ok(&b"module example.org/demo\n"[..])
            },
        )
        .unwrap();
    assert_eq!(
        plan.plan().builds(),
        std::slice::from_ref(&closure.drv_path)
    );
    assert!(plan.plan().fetches().is_empty());
    let (_, receipt) = plan.execute_trusted(&dirs.prefix, &dirs.prefix).unwrap();
    let dir = dirs.store.parent().unwrap();
    let file = dir.join("receipt");
    let digest = receipt.publish(&file).unwrap();
    let record: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(record["version"], 8);
    assert_eq!(record["inputs"]["target"]["GoVendor"]["drv"], drv);
    assert_eq!(record["inputs"]["target"]["GoVendor"]["toolchain"], go);
    drop(cache);
    fs::rename(dirs.store.join(base(&go)), dirs.store.join("unavailable")).unwrap();
    let receipt = LocalBuildReceipt::open(&file, digest).unwrap();
    let destination = Dirs::new();
    let dest = (destination.prefix.as_path(), destination.prefix.as_path());
    assert!(
        receipt
            .replay(
                &root,
                (&closure, "out"),
                &client,
                dirs.build_dirs(),
                PlanOptions::new(),
                dest,
            )
            .is_err()
    );
    let report = request.replay(&receipt, &client, paths, dest).unwrap();
    assert_eq!(
        fs::read(&report.relocation.objects[0].path).unwrap(),
        MODULES
    );
    let vendor = dirs
        .store
        .join(base(&closure.derivations[drv].outputs["out"]));
    fs::rename(&vendor, dirs.store.join("original")).unwrap();
    fs::create_dir(&vendor).unwrap();
    fs::write(vendor.join("modules.txt"), b"changed").unwrap();
    let next = Dirs::new();
    assert!(
        request
            .replay(&receipt, &client, paths, (&next.prefix, &next.prefix))
            .is_err()
    );
    assert_eq!(next.prefix.read_dir().unwrap().count(), 0);
}

#[test]
fn vendor_toolchain_cannot_replace_an_import_before_fetching_modules() {
    let (root, mut closure, go, _) = select("package", &approved_sum());
    // This is only a runtime reference in the signed toolchain, so the
    // derivation graph alone cannot rule out the overlap.
    closure.imported_outputs.insert(
        BUSYBOX.into(),
        crate::node_nar_hash(&Node::File(b"evaluated".to_vec(), false)),
    );
    let policy = approved();
    let request =
        GoVendorPackage::new(&root, (&closure, "out"), vendor(&closure), &go, &policy).unwrap();
    let dirs = Dirs::new();
    let mut cache = FakeCache::new();
    cache.add(BUSYBOX, Node::File(b"runtime".to_vec(), false), &[]);
    cache.add(&go, Node::Dir(vec![]), &[BUSYBOX]);
    let result = request.plan_trusted(
        &cache.client(),
        (&dirs.store, &dirs.builds),
        Default::default(),
        |key| cache.fetch(key),
        |_| -> io::Result<io::Empty> { panic!("no module requests") },
    );
    assert!(matches!(result, Err(BuildError::Invalid(msg)) if msg.contains(BUSYBOX)));
    assert!(dirs.store.read_dir().unwrap().next().is_none());
}
