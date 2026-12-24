use super::*;
use jdix_nix_build::PublicGoProxy;
use jdix_store::source::nar_from_files;
use std::io::Write;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

const MODULE: &str = "github.com/Example/Lib";
const VERSION: &str = "v1.2.3";
const URL: &str = "https://proxy.golang.org/github.com/!example/!lib/@v/v1.2.3.zip";
pub(super) const FETCH: &str = "q76cvp13zqrwsa3mg29zxf3171f15w2s-fetch.sh";
const FETCH_EARLY_DS_STORE: &str = "qyiynyc5g9vbwwwv4vni9h1l2dn46n35-fetch.sh";
const FETCH_UNREVIEWED: &str = "9ssdwclnwmvfysikzsr9acmdrdlmfzd3-fetch.sh";
pub(super) const WRAPPER: &str = "44444444444444444444444444444444-source-stdenv.sh";

fn fixture() -> (FlakeClosure, String) {
    fixture_with_script(FETCH, true)
}

fn fixture_with_script(script: &str, with_wrapper: bool) -> (FlakeClosure, String) {
    let nar = nar_from_files([("go.mod", SRC_TEXT, false)]).unwrap();
    let hash = FixedHash::Nar(Sha256::digest(&nar).into());
    let name = "Lib_v1.2.3";
    let path = FixedOutput::from_hash(name, hash).unwrap().path;
    let mut closure = with_source(|drv| {
        drv.as_object_mut().unwrap().remove("structuredAttrs");
        drv["name"] = json!(name);
        drv["builder"] = json!(format!("{BUSYBOX}/bin/bash"));
        if with_wrapper {
            drv["args"] = json!([
                "-e",
                format!("/nix/store/{WRAPPER}"),
                format!("/nix/store/{script}")
            ]);
            drv["inputs"]["srcs"] = json!([script, WRAPPER]);
        } else {
            drv["args"] = json!(["-e", format!("/nix/store/{script}")]);
            drv["inputs"]["srcs"] = json!([script]);
        }
        drv["env"] = json!({"out": path, "goPackagePath": MODULE, "version": VERSION});
        drv["outputs"]["out"] = json!({"hash": hash.sri(), "method": hash.method()});
    });
    closure.drv_path = SRC_DRV.into();
    closure
        .derivations
        .get_mut(SRC_DRV)
        .unwrap()
        .outputs
        .insert("out".into(), path.clone());
    (closure, path)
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

fn archive(name: &str, data: &[u8]) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o755);
    zip.start_file(format!("{MODULE}@{VERSION}/{name}"), options)
        .unwrap();
    zip.write_all(data).unwrap();
    zip.start_file(format!("{MODULE}@{VERSION}/.DS_Store"), options)
        .unwrap();
    zip.write_all(b"ignored").unwrap();
    zip.finish().unwrap().into_inner()
}

#[test]
fn public_go_proxy_is_opt_in_for_exact_module_versions() {
    let (mut closure, _) = fixture();
    let dirs = Dirs::new();
    let cache = FakeCache::new();
    assert!(matches!(
        dirs.plan_closure(&closure, &cache),
        Err(BuildError::Unsupported(m)) if m.contains("requires host approval")
    ));
    let wrong = PublicGoProxy::new([(MODULE, "v1.2.4")]).unwrap();
    assert!(matches!(
        plan(&dirs, &closure, &cache, &wrong),
        Err(BuildError::Unsupported(m)) if m.contains("requires host approval")
    ));
    let approved = PublicGoProxy::new([(MODULE, VERSION)]).unwrap();
    let mut private = closure.clone();
    private.derivations.get_mut(SRC_DRV).unwrap().json["env"]["goPackagePath"] =
        json!("git.private.example/team/Lib");
    assert!(matches!(
        plan(&dirs, &private, &cache, &approved),
        Err(BuildError::Unsupported(m)) if m.contains("requires host approval")
    ));
    closure.derivations.get_mut(SRC_DRV).unwrap().json["args"][2] = json!(BUILDER);
    assert!(matches!(
        plan(&dirs, &closure, &cache, &approved),
        Err(BuildError::Unsupported(m)) if m.contains("unsupported fetcher")
    ));
}

#[test]
fn allowlists_gomod2nix_fetch_scripts_across_both_stdenv_arg_shapes() {
    let approved = PublicGoProxy::new([(MODULE, VERSION)]).unwrap();
    let wrong = PublicGoProxy::new([(MODULE, "v1.2.4")]).unwrap();
    for with_wrapper in [true, false] {
        let (unreviewed, _) = fixture_with_script(FETCH_UNREVIEWED, with_wrapper);
        let dirs = Dirs::new();
        let cache = FakeCache::new();
        assert!(matches!(
            plan(&dirs, &unreviewed, &cache, &approved),
            Err(BuildError::Unsupported(m)) if m.contains("unsupported fetcher")
        ));

        for script in [FETCH, FETCH_EARLY_DS_STORE] {
            let (closure, path) = fixture_with_script(script, with_wrapper);
            let dirs = Dirs::new();
            let cache = FakeCache::new();
            assert!(matches!(
                dirs.plan_closure(&closure, &cache),
                Err(BuildError::Unsupported(m)) if m.contains("requires host approval")
            ));
            assert!(matches!(
                plan(&dirs, &closure, &cache, &wrong),
                Err(BuildError::Unsupported(m)) if m.contains("requires host approval")
            ));

            let mut unbound = closure.clone();
            unbound.derivations.get_mut(SRC_DRV).unwrap().json["inputs"]["srcs"] = if with_wrapper {
                json!([WRAPPER])
            } else {
                json!([])
            };
            assert!(matches!(
                plan(&dirs, &unbound, &cache, &approved),
                Err(BuildError::Unsupported(m)) if m.contains("unsupported fetcher")
            ));
            if with_wrapper {
                let mut unbound_wrapper = closure.clone();
                unbound_wrapper.derivations.get_mut(SRC_DRV).unwrap().json["inputs"]["srcs"] =
                    json!([script]);
                assert!(matches!(
                    plan(&dirs, &unbound_wrapper, &cache, &approved),
                    Err(BuildError::Unsupported(m)) if m.contains("unsupported fetcher")
                ));
            }

            let planned = plan(&dirs, &closure, &cache, &approved).unwrap();
            assert_eq!(planned.fetches(), [SRC_DRV]);
            assert!(!cache.requested(&format!("/nix/store/{script}")));
            let upstream = Upstream::new(URL, &archive("go.mod", SRC_TEXT));
            let report = planned
                .execute_trusted(
                    &mut BuildCache::default(),
                    |url| upstream.get(url),
                    &dirs.prefix,
                    &dirs.prefix,
                )
                .unwrap();
            assert_eq!(upstream.requested(), [URL]);
            assert_eq!(report.origins[&path], Origin::Fetched);
            assert_eq!(
                fs::read(report.relocation.objects[0].path.join("go.mod")).unwrap(),
                SRC_TEXT
            );
        }
    }
}

#[test]
fn downloads_a_go_archive_and_verifies_its_recursive_pin() {
    let (closure, path) = fixture();
    let cache = FakeCache::new();
    let proxy = PublicGoProxy::new([(MODULE, VERSION)]).unwrap();
    let dirs = Dirs::new();
    let plan = plan(&dirs, &closure, &cache, &proxy).unwrap();
    assert_eq!(plan.fetches(), [SRC_DRV]);
    assert!(plan.builds().is_empty());
    assert!(cache.requested(&path));
    assert!(!cache.requested(&format!("/nix/store/{FETCH}")));
    let deep = format!("{}go.mod", "sub/".repeat(65));
    for (file, data, expected) in [
        ("../go.mod", SRC_TEXT, "invalid Go module ZIP path"),
        (&deep, SRC_TEXT, "archive depth limit"),
        ("go.mod", b"changed".as_slice(), "NAR digest mismatch"),
    ] {
        let upstream = Upstream::new(URL, &archive(file, data));
        assert!(matches!(
            plan.execute_trusted(
                &mut BuildCache::default(),
                |url| upstream.get(url),
                &dirs.prefix,
                &dirs.prefix,
            ),
            Err(BuildError::Fixed { reason, .. }) if reason.contains(expected)
        ));
        assert_eq!(upstream.requested(), [URL]);
        assert_eq!(dirs.builds.read_dir().unwrap().count(), 0);
    }
    let upstream = Upstream::new(URL, &archive("go.mod", SRC_TEXT));
    let report = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url| upstream.get(url),
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    assert_eq!(upstream.requested(), [URL]);
    assert_eq!(report.origins[&path], Origin::Fetched);
    assert_eq!(
        fs::read(report.relocation.objects[0].path.join("go.mod")).unwrap(),
        SRC_TEXT
    );
}

#[cfg(target_os = "linux")]
#[test]
fn replays_approved_go_module_from_authenticated_receipt_offline() {
    use jdix_nix_build::{LocalBuildReceipt, LocalFlake};

    let (closure, path) = fixture();
    let dirs = Dirs::new();
    fs::write(
        dirs.tmp.path().join("flake.nix"),
        "{ outputs = { self }: {}; }",
    )
    .unwrap();
    let root = LocalFlake::snapshot(dirs.tmp.path(), |p| p == Path::new("flake.nix")).unwrap();
    let cache = FakeCache::new();
    let client = cache.client();
    let proxy = PublicGoProxy::new([(MODULE, VERSION)]).unwrap();
    let directories = dirs.build_dirs();
    let plan = |policy| {
        root.plan_recorded(
            &closure,
            "out",
            &client,
            directories,
            PlanOptions::new().with_public_go_proxy(policy),
            |key| cache.fetch(key),
        )
    };
    let denied = PublicGoProxy::default();
    let changed = PublicGoProxy::new([(MODULE, "v1.2.4")]).unwrap();
    for policy in [&denied, &changed] {
        assert!(
            matches!(plan(policy), Err(BuildError::Unsupported(reason)) if reason.contains("requires host approval"))
        );
    }
    let recorded = plan(&proxy).unwrap();
    assert_eq!(recorded.plan().fetches(), [SRC_DRV]);
    assert!(recorded.plan().builds().is_empty());

    assert!(matches!(
        recorded.execute_trusted(&dirs.prefix, &dirs.prefix),
        Err(BuildError::Unsupported(_))
    ));
    let recorded = plan(&proxy).unwrap();
    let upstream = Upstream::new(URL, &archive("go.mod", SRC_TEXT));
    let (first, receipt) = recorded
        .execute_trusted_with_downloads(|url| upstream.get(url), &dirs.prefix, &dirs.prefix)
        .unwrap();
    assert_eq!(upstream.requested(), [URL]);
    assert_eq!(first.origins[&path], Origin::Fetched);
    let receipt_path = dirs.tmp.path().join("receipt.json");
    let pin = receipt.publish(&receipt_path).unwrap();
    let receipt = LocalBuildReceipt::open(&receipt_path, pin).unwrap();

    let prefix = dirs.tmp.path().join("r");
    fs::create_dir(&prefix).unwrap();
    fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(
        receipt.replay(
            &root,
            (&closure, "out"),
            &client,
            directories,
            PlanOptions::new(),
            (&prefix, &prefix),
        ),
        Err(BuildError::Unsupported(reason)) if reason.contains("requires host approval")
    ));
    let replay = |policy: &PublicGoProxy, destination: &Path| {
        receipt.replay(
            &root,
            (&closure, "out"),
            &client,
            directories,
            PlanOptions::new().with_public_go_proxy(policy),
            (destination, destination),
        )
    };
    for policy in [&denied, &changed] {
        assert!(
            matches!(replay(policy, &prefix), Err(BuildError::Unsupported(reason)) if reason.contains("requires host approval"))
        );
        assert_eq!(prefix.read_dir().unwrap().count(), 0);
    }
    let second = replay(&proxy, &prefix).unwrap();
    assert_eq!(second.fetched, first.fetched);
    assert_eq!(second.origins, first.origins);
    assert_eq!(
        fs::read(second.relocation.objects[0].path.join("go.mod")).unwrap(),
        SRC_TEXT
    );

    let mut recipes: Vec<_> = dirs
        .builds
        .read_dir()
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|dir| dir.join(base(&path)).exists())
        .collect();
    assert_eq!(recipes.len(), 1);
    let recipe = recipes.pop().unwrap();
    let module = recipe.join(base(&path));
    let hidden = dirs.tmp.path().join("removed");
    fs::rename(&recipe, &hidden).unwrap();
    let next = Dirs::new();
    assert!(replay(&proxy, &next.prefix).is_err());
    fs::rename(&hidden, &recipe).unwrap();
    let file = module.join("go.mod");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&file, b"changed").unwrap();
    assert!(matches!(
        replay(&proxy, &next.prefix),
        Err(BuildError::Fixed { .. })
    ));
    assert_eq!(upstream.requested(), [URL]);
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to trusted static BusyBox"]
fn broader_approval_does_not_switch_shared_output_on_replay() {
    use jdix_nix_build::LocalFlake;
    let other = "example.org/Other/Lib";
    let original = PublicGoProxy::new([(MODULE, VERSION)]).unwrap();
    let broader = PublicGoProxy::new([(MODULE, VERSION), (other, VERSION)]).unwrap();
    let (mut closure, path) = fixture();
    closure.drv_path = ROOT_DRV.into();
    let mut sibling = with_second_source();
    let mut package = sibling.derivations.remove(ROOT_DRV).unwrap();
    package.json["env"]["src"] = json!(format!("{path}/go.mod"));
    // An unrelated structured fetchurl can carry fields that look like
    // the first sibling. Its metadata must not influence Go eligibility.
    let plain = "/nix/store/gggggggggggggggggggggggggggggggg-src.txt.drv";
    let mut non_go = sibling.derivations.remove(SRC_DRV).unwrap();
    non_go.json["env"]["goPackagePath"] = json!(other);
    non_go.json["env"]["version"] = json!(VERSION);
    closure.derivations.insert(plain.into(), non_go);
    package.json["inputs"]["drvs"][base(plain)] = json!({"outputs":["out"], "dynamicOutputs":{}});
    closure.derivations.insert(ROOT_DRV.into(), package);
    let mut first = closure.derivations.remove(SRC_DRV).unwrap();
    closure.derivations.insert(
        SRC2_DRV.into(),
        ClosureDerivation {
            outputs: first.outputs.clone(),
            json: first.json.clone(),
        },
    );
    first.json["env"]["goPackagePath"] = json!(other);
    closure.derivations.insert(SRC_DRV.into(), first);

    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let mut cache = FakeCache::new();
    populate(&mut cache, &shell, &[BUSYBOX, BUILDER, STDENV, TOOL]);
    let client = cache.client();
    let dirs = Dirs::new();
    let directories = dirs.build_dirs();
    fs::write(dirs.tmp.path().join("flake.nix"), "{}").unwrap();
    let root = LocalFlake::snapshot(dirs.tmp.path(), |p| p == Path::new("flake.nix")).unwrap();
    let record = |policy| {
        root.plan_recorded(
            &closure,
            "out",
            &client,
            directories,
            PlanOptions::new().with_public_go_proxy(policy),
            |key| cache.fetch(key),
        )
        .unwrap()
    };
    assert_eq!(record(&broader).plan().fetches(), [SRC_DRV, plain]);
    let recorded = record(&original);
    assert_eq!(recorded.plan().fetches(), [SRC2_DRV, plain]);
    let upstream = Upstream::new(URL, &archive("go.mod", SRC_TEXT));
    let text = Upstream::new(SRC_URL, SRC_TEXT);
    let (first, receipt) = recorded
        .execute_trusted_with_downloads(
            |url| {
                if url == SRC_URL {
                    text.get(url)
                } else {
                    upstream.get(url)
                }
            },
            &dirs.prefix,
            &dirs.prefix,
        )
        .unwrap();
    let next = Dirs::new();
    let second = receipt
        .replay(
            &root,
            (&closure, "out"),
            &client,
            directories,
            PlanOptions::new().with_public_go_proxy(&broader),
            (&next.prefix, &next.prefix),
        )
        .unwrap();
    assert_eq!(first.fetched, second.fetched);
}

/// The development shell of [closure] whose fixed-output input is the
/// public Go module of [fixture] instead of a plain `fetchurl`.
fn shell_fixture() -> (FlakeClosure, String) {
    let (mut shell, path) = fixture();
    shell.drv_path = ROOT_DRV.into();
    shell.derivations.get_mut(ROOT_DRV).unwrap().json["env"]["src"] = json!(path);
    (shell, path)
}

/// A source cache without entries, for shells that fetch nothing while
/// evaluating.
struct NoSources;

impl jdix_nix_build::SourceCache for NoSources {
    fn open(&self, _: &str) -> io::Result<Option<Box<dyn io::Read + '_>>> {
        Ok(None)
    }

    fn store(&self, _: &str, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_dev_shell_downloads_an_approved_go_module_then_restores_offline() {
    use jdix_nix_build::{LocalBuildReceipt, LockedFetchPolicy, LockedFetches, Request};

    let (root, _) = super::replay::package("root\n");
    let (shell, path) = shell_fixture();
    let mut cache = FakeCache::new();
    populate(
        &mut cache,
        b"not executed",
        &[BUSYBOX, TOOL, STDENV, BUILDER],
    );
    let client = cache.client();
    let dirs = Dirs::new();
    let directories = dirs.build_dirs();
    let proxy = PublicGoProxy::new([(MODULE, VERSION)]).unwrap();
    let denied = PublicGoProxy::default();
    let changed = PublicGoProxy::new([(MODULE, "v1.2.4")]).unwrap();

    // Without an approval for the exact module version the shell cannot
    // be planned, so nothing is requested from the Go proxy.
    let unapproved =
        root.plan_dev_shell_recorded(&shell, &client, directories, PlanOptions::new(), |key| {
            cache.fetch(key)
        });
    assert!(
        matches!(&unapproved, Err(BuildError::Unsupported(m)) if m.contains("requires host approval"))
    );
    let plan = |policy| {
        root.plan_dev_shell_recorded(
            &shell,
            &client,
            directories,
            PlanOptions::new().with_public_go_proxy(policy),
            |key| cache.fetch(key),
        )
    };
    for policy in [&denied, &changed] {
        assert!(
            matches!(plan(policy), Err(BuildError::Unsupported(m)) if m.contains("requires host approval"))
        );
    }
    // The unrecorded planner takes the same approvals.
    let direct = root
        .plan_dev_shell(
            &shell,
            &client,
            directories,
            PlanOptions::new().with_public_go_proxy(&proxy),
            |key| cache.fetch(key),
        )
        .unwrap();
    assert_eq!(direct.fetches(), [SRC_DRV]);
    assert!(direct.builds().is_empty());
    assert_eq!((direct.output(), direct.store_path()), ("", ""));

    let recorded = plan(&proxy).unwrap();
    assert_eq!(recorded.plan().fetches(), [SRC_DRV]);
    assert!(recorded.plan().builds().is_empty());
    // The shell's own output is never requested, and neither is the Go
    // fetcher's script.
    assert!(!cache.requested(OUT));
    assert!(!cache.requested(&format!("/nix/store/{FETCH}")));
    let upstream = Upstream::new(URL, &archive("go.mod", SRC_TEXT));
    let (_, receipt) = recorded
        .realize_dev_shell_trusted_with_downloads(&shell, |url| upstream.get(url))
        .unwrap();
    assert_eq!(upstream.requested(), [URL]);
    assert_eq!(receipt.fetched().len(), 1);
    assert_eq!(receipt.fetched()[0].store_path, path);

    // Persist the receipt, then restore it with no transport at all.
    // On macOS, `/tmp` is a link.
    let receipt_path = dirs.tmp.path().canonicalize().unwrap().join("receipt.json");
    let pin = receipt.publish(&receipt_path).unwrap();
    let receipt = LocalBuildReceipt::open(&receipt_path, pin).unwrap();
    // The receipt grants no approval of its own.
    assert!(matches!(
        receipt.restore_dev_shell(&root, &shell, &client, directories, PlanOptions::new()),
        Err(BuildError::Unsupported(m)) if m.contains("requires host approval")
    ));
    let restore = |policy: &PublicGoProxy| {
        receipt.restore_dev_shell(
            &root,
            &shell,
            &client,
            directories,
            PlanOptions::new().with_public_go_proxy(policy),
        )
    };
    for policy in [&denied, &changed] {
        assert!(
            matches!(restore(policy), Err(BuildError::Unsupported(m)) if m.contains("requires host approval"))
        );
    }
    restore(&proxy).unwrap();
    // A shell receipt is not a package receipt.
    assert!(
        receipt
            .restore_package(
                &root,
                &shell,
                "out",
                &client,
                directories,
                PlanOptions::new().with_public_go_proxy(&proxy),
            )
            .is_err()
    );

    // The fetch-aware options agree when evaluation fetched nothing.
    let fetches = LockedFetches::new(
        &NoSources,
        LockedFetchPolicy::default(),
        |_: &Request<'_>| -> io::Result<io::Empty> { Err(io::Error::other("no fetches")) },
    );
    let with_fetches = PlanOptions::new()
        .with_public_go_proxy(&proxy)
        .with_fetches(&fetches);
    receipt
        .restore_dev_shell(&root, &shell, &client, directories, with_fetches)
        .unwrap();
    let next = Dirs::new();
    let again = root
        .plan_dev_shell_recorded(&shell, &client, next.build_dirs(), with_fetches, |key| {
            cache.fetch(key)
        })
        .unwrap();
    assert_eq!(again.plan().fetches(), [SRC_DRV]);

    // A damaged module fails closed instead of downloading again.
    let module = dirs
        .builds
        .read_dir()
        .unwrap()
        .map(|d| d.unwrap().path().join(base(&path)).join("go.mod"))
        .find(|p| p.is_file())
        .unwrap();
    fs::set_permissions(&module, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&module, b"changed").unwrap();
    assert!(restore(&proxy).is_err());
    assert_eq!(upstream.requested(), [URL]);
}

/// A builder would contact the proxy without the approval.
#[test]
fn fixed_builders_do_not_replace_the_approval() {
    let (closure, _) = fixture();
    let mut cache = FakeCache::new();
    populate(&mut cache, b"", &[BUSYBOX]);
    let dirs = Dirs::new();
    let error = ClosurePlan::new(
        &closure,
        Some("out"),
        &cache.client(),
        dirs.build_dirs(),
        ClosureOptions::new().with_fixed_builders(),
        |key| cache.fetch(key),
    )
    .err()
    .unwrap();
    assert!(
        matches!(&error, BuildError::Unsupported(m) if m.contains("requires host approval")),
        "{error}"
    );
}
