//! Optional end-to-end checks for a trusted, locally available Nix.
use mise_pkg_nix_runtime::NixRuntime;
use std::fs;
use std::path::Path;

#[test]
#[ignore = "requires MISE_PKG_TEST_NIX pointing to a trusted Nix 2.35 or 2.36 and a working OS sandbox"]
fn official_nix_plans_without_building() {
    let runtime = NixRuntime::new(std::env::var_os("MISE_PKG_TEST_NIX").unwrap()).unwrap();
    #[cfg(target_os = "linux")]
    let runtime = match std::env::var_os("MISE_PKG_TEST_NIX_STORE") {
        Some(store) => runtime.with_linux_store(Path::new(&store)).unwrap(),
        None => runtime,
    };
    assert_expected_plans(&runtime);
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");

    let error = runtime
        .plan(&fixtures.join("ifd"), "x86_64-linux", "default")
        .unwrap_err();
    assert!(
        error.to_string().contains("allow-import-from-derivation"),
        "{error}"
    );

    // Both lock flags together would allow Nix to resolve the new input in
    // memory and successfully return the simple derivation.
    let stale = tempfile::tempdir().unwrap();
    let input = stale.path().join("input");
    fs::create_dir(&input).unwrap();
    for name in ["flake.nix", "flake.lock"] {
        fs::copy(fixtures.join("simple").join(name), input.join(name)).unwrap();
    }
    fs::copy(input.join("flake.lock"), stale.path().join("flake.lock")).unwrap();
    fs::write(
        stale.path().join("flake.nix"),
        r#"{
        inputs.local.url = "path:./input";
        outputs = { self, local }: { inherit (local) packages; };
    }"#,
    )
    .unwrap();
    let error = runtime
        .plan(stale.path(), "x86_64-linux", "default")
        .unwrap_err();
    assert!(
        error.to_string().contains("--no-update-lock-file"),
        "{error}"
    );
    assert_eq!(
        fs::read(input.join("flake.lock")).unwrap(),
        fs::read(stale.path().join("flake.lock")).unwrap()
    );
}

fn assert_expected_plans(runtime: &NixRuntime) {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let plan = runtime
        .plan(&fixtures.join("simple"), "x86_64-linux", "default")
        .unwrap();
    assert_eq!(
        plan.drv_path,
        "/nix/store/qw3n8l2v1xj2nwg4vkzdl0kyg6kpvnlx-mise-pkg-simple-fixture.drv"
    );
    assert_eq!(
        plan.outputs["out"],
        "/nix/store/2lga3zmpbh30kqlvw89adiqpf239966x-mise-pkg-simple-fixture"
    );
    let fixed = runtime
        .plan(&fixtures.join("simple"), "x86_64-linux", "fixed")
        .unwrap();
    assert_eq!(fixed.derivation["system"], "builtin");
    assert_eq!(
        fixed.outputs["out"],
        "/nix/store/w2ixa5y7vlzwc8v74f3hzgg5vd9sasf8-mise-pkg-fixed"
    );
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
#[ignore = "requires MISE_PKG_TEST_NIX_ARCHIVE with the official Nix 2.36.0 archive for this Linux architecture"]
fn provisioned_official_nix_plans_and_reuses_offline() {
    use std::fs::File;
    use std::io;

    let archive = std::env::var_os("MISE_PKG_TEST_NIX_ARCHIVE")
        .expect("set MISE_PKG_TEST_NIX_ARCHIVE to a local official archive");
    let archive = Path::new(&archive);
    let cache = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir()
        .unwrap();
    let cache_path = cache.path().join("private-nix-cache");

    let runtime = NixRuntime::provision_linux(&cache_path, |_: &str| File::open(archive)).unwrap();
    assert_expected_plans(&runtime);

    let reused = NixRuntime::provision_linux(&cache_path, |_: &str| -> io::Result<File> {
        panic!("offline reuse must not fetch the archive")
    })
    .unwrap();
    assert_expected_plans(&reused);
}
