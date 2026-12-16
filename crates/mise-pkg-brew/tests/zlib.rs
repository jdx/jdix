#![cfg(any(target_os = "linux", target_os = "macos"))]

//! Offline smoke test. Supply formula.json, the raw pinned OCI index (manifest.json)
//! and zlib.bottle.tar.gz under BREW_FIXTURES. No package code is executed.
use mise_pkg_brew::Index;
use mise_pkg_core::{Availability, PackageRequest};
use std::{fs, path::PathBuf};

#[test]
#[ignore = "requires a local Homebrew core snapshot and pinned Linux zlib inputs"]
fn pinned_zlib() {
    let fixtures = PathBuf::from(std::env::var_os("BREW_FIXTURES").unwrap());
    let index = Index::from_reader(fs::File::open(fixtures.join("formula.json")).unwrap()).unwrap();
    let request = PackageRequest {
        name: "zlib".into(),
        version: "1.4".into(),
        outputs: vec![],
    };
    let Availability::Available(plan) = index.plan("x86_64_linux", &[request]).unwrap() else {
        panic!("missing zlib 1.4")
    };
    assert_eq!(plan.len(), 1);
    let bottle = &plan[0];
    assert_eq!(
        bottle.sha256,
        "b3eb31f74b7bdd08a084eef995399d27553b97f9639aa59eb525c402db67becc"
    );
    assert_eq!(
        bottle.manifest_sha256.as_deref(),
        Some("09d7fd0d1f76273a83caad182c3021f5f30fb8818f0a3c5134e829939555c232")
    );
    let parent = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir()
        .unwrap();
    let prefix = parent.path().join("private");
    let installed = bottle
        .install_linux_x86_64(
            &fs::read(fixtures.join("manifest.json")).unwrap(),
            &fs::read(fixtures.join("zlib.bottle.tar.gz")).unwrap(),
            (2, 39),
            &prefix,
        )
        .unwrap();
    let lib = fs::read(installed.environment.library_dirs[0].join("libz.so")).unwrap();
    use object::read::elf::{Dyn, FileHeader, ProgramHeader};
    use object::{LittleEndian as LE, elf};
    let header = elf::FileHeader64::<LE>::parse(&*lib).unwrap();
    let dynamic = header
        .program_headers(LE, &*lib)
        .unwrap()
        .iter()
        .find_map(|p| p.dynamic(LE, &*lib).unwrap())
        .unwrap();
    assert!(
        !dynamic
            .iter()
            .any(|d| matches!(d.tag(LE), elf::DT_RPATH | elf::DT_RUNPATH))
    );
    assert!(
        installed.environment.include_dirs[0]
            .join("zlib.h")
            .is_file()
    );
}
