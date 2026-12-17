#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

//! Offline smoke test with a real Apple silicon bottle. Supply the raw pinned
//! OCI index (manifest.json) and libyaml.bottle.tar.gz for libyaml 0.2.7 under
//! BREW_FIXTURES. No package code is executed.
use mise_pkg_brew::{Index, Target};
use mise_pkg_core::{Availability, PackageRequest};
use std::{fs, path::PathBuf};

const BOTTLE: &str = "af43cbb6cfc13515a520e8491b9a7e8a73fdac42a5a45f53e7c803eb3c99dcb5";
const MANIFEST: &str = "43b294e5074573d4b88447b9bb02bbba9fd984b081e8059f6a2e691b76efc22e";

#[test]
#[ignore = "requires pinned libyaml 0.2.7 arm64_golden_gate inputs"]
fn pinned_libyaml() {
    let fixtures = PathBuf::from(std::env::var_os("BREW_FIXTURES").unwrap());
    let formula = serde_json::json!([{
        "name": "libyaml",
        "versions": {"stable": "0.2.7"},
        "revision": 0,
        "disabled": false,
        "post_install_defined": false,
        "dependencies": [],
        "uses_from_macos": [],
        "aliases": [],
        "bottle": {"stable": {"rebuild": 0, "files": {"arm64_golden_gate": {
            "cellar": ":any",
            "url": format!("https://ghcr.io/v2/homebrew/core/libyaml/blobs/sha256:{BOTTLE}"),
            "sha256": BOTTLE
        }}}}
    }]);
    let index = Index::from_reader(formula.to_string().as_bytes()).unwrap();
    let request = PackageRequest {
        name: "libyaml".into(),
        version: "0.2.7".into(),
        outputs: vec![],
    };
    let target = Target::MacOsArm64 { major: 27 };
    let Availability::Available(plan) = index.plan_for(target, &[request]).unwrap() else {
        panic!("missing libyaml 0.2.7")
    };
    let parent = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir()
        .unwrap();
    let prefix = parent.path().canonicalize().unwrap().join("private");
    let installed = plan[0]
        .install(
            MANIFEST,
            &fs::read(fixtures.join("manifest.json")).unwrap(),
            &fs::read(fixtures.join("libyaml.bottle.tar.gz")).unwrap(),
            target,
            &prefix,
        )
        .unwrap();
    let lib = &installed.environment.library_dirs[0];
    let dylib = fs::read(lib.join("libyaml-0.2.dylib")).unwrap();
    assert!(
        dylib
            .windows(25)
            .any(|w| w == b"@rpath/libyaml-0.2.dylib\0")
    );
    let status = std::process::Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(lib.join("libyaml.dylib"))
        .status()
        .unwrap();
    assert!(status.success());
    assert!(
        installed.environment.include_dirs[0]
            .join("yaml.h")
            .is_file()
    );
}
