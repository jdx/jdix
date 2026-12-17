use super::*;
use mise_pkg_nix_build::PublicGoProxy;
use mise_pkg_store::source::nar_from_files;
use std::io::Write;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

const MODULE: &str = "github.com/Example/Lib";
const VERSION: &str = "v1.2.3";
const URL: &str = "https://proxy.golang.org/github.com/!example/!lib/@v/v1.2.3.zip";
const FETCH: &str = "q76cvp13zqrwsa3mg29zxf3171f15w2s-fetch.sh";
const WRAPPER: &str = "44444444444444444444444444444444-source-stdenv.sh";

fn fixture() -> (FlakeClosure, String) {
    let nar = nar_from_files([("go.mod", SRC_TEXT, false)]).unwrap();
    let hash = FixedHash::Nar(Sha256::digest(&nar).into());
    let name = "Lib_v1.2.3";
    let path = FixedOutput::from_hash(name, hash).unwrap().path;
    let mut closure = with_source(|drv| {
        drv.as_object_mut().unwrap().remove("structuredAttrs");
        drv["name"] = json!(name);
        drv["builder"] = json!(format!("{BUSYBOX}/bin/bash"));
        drv["args"] = json!([
            "-e",
            format!("/nix/store/{WRAPPER}"),
            format!("/nix/store/{FETCH}")
        ]);
        drv["env"] = json!({"out": path, "goPackagePath": MODULE, "version": VERSION});
        drv["inputs"]["srcs"] = json!([FETCH, WRAPPER]);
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
    ClosurePlan::with_public_go_proxy(
        closure,
        Some("out"),
        &cache.client(),
        (&dirs.store, &dirs.builds),
        &BTreeMap::new(),
        proxy,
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
