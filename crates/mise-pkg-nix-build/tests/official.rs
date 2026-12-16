//! Opt-in test with an authenticated Nix distribution, a local nixpkgs
//! snapshot and a file mirror of the pinned Linux cache objects.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use mise_pkg_nix_build::{BuildPlan, Input, StagedInput};
use mise_pkg_nix_runtime::NixRuntime;
use mise_pkg_relocate::{StoreObject, relocate};
use mise_pkg_store::Client;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

struct Extracted(tempfile::TempDir);

impl Drop for Extracted {
    fn drop(&mut self) {
        // The cache installer seals directories read-only. Restore owner
        // access for TempDir removal without following symlinks.
        let mut stack = vec![self.0.path().to_owned()];
        while let Some(dir) = stack.pop() {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    if entry.file_type().is_ok_and(|t| t.is_dir()) {
                        stack.push(entry.path());
                    }
                }
            }
        }
    }
}

fn setting(key: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(key).unwrap_or_else(|| panic!("missing {key}")))
}

// Pinned direct edges and outputs for nixpkgs dd3cfcafd3168dacca0c76edcb40f60247041ade.
// Never infer a dependency's output path by searching the builder text.
const ROOTS: [(&str, &str, &str); 2] = [
    (
        "y4y6sfl3xlq6rwy04zmn47ljgjlgjm2b-bash-5.3p20.drv",
        "out",
        "/nix/store/1cyiaq51190ixf0i9zs3rk4wqrfcxsvl-bash-5.3p20",
    ),
    (
        "5c9g00v8bsa7nh8hy7jc0akirfxp04i4-jq-1.8.2.drv",
        "bin",
        "/nix/store/0vvpq4547vfdln9nqsxvk8fmhvjl72np-jq-1.8.2-bin",
    ),
];

#[test]
#[ignore = "requires a trusted official Nix, pinned nixpkgs and local binary cache (see README)"]
fn local_answer() {
    let runtime = NixRuntime::new(setting("MISE_PKG_TEST_NIX"))
        .unwrap()
        .with_linux_store(&setting("MISE_PKG_TEST_NIX_STORE"))
        .unwrap();
    let source = setting("MISE_PKG_TEST_FLAKE");
    assert_eq!(
        fs::read(source.join("flake.nix")).unwrap(),
        include_bytes!("fixtures/answer/flake.nix")
    );
    assert_eq!(
        fs::read(source.join("flake.lock")).unwrap(),
        include_bytes!("fixtures/answer/flake.lock")
    );
    let plan = runtime.plan(&source, "x86_64-linux", "default").unwrap();
    eprintln!(
        "{} -> {}: {}",
        plan.drv_path, plan.outputs["out"], plan.derivation["inputs"]
    );

    assert_eq!(
        plan.drv_path,
        "/nix/store/j8mfx4d9zqi93ic363hbas8bg9am6s2v-mise-pkg-answer.drv"
    );
    assert_eq!(
        plan.outputs["out"],
        "/nix/store/f82595kpljlw7s9xbp7w9hpkjlacwxya-mise-pkg-answer"
    );
    let cache = setting("MISE_PKG_TEST_CACHE");
    let mut temp = tempfile::Builder::new();
    temp.permissions(fs::Permissions::from_mode(0o700));
    let scratch = Extracted(temp.tempdir().unwrap());
    let extracted = scratch.0.path().join("objects");
    let mut objects = BTreeMap::new();
    for (_, _, path) in ROOTS {
        let installed = Client::default()
            .install(path, &extracted, |key| fs::File::open(cache.join(key)))
            .unwrap();
        for entry in installed {
            let source = entry.object;
            objects.insert(
                source.store_path.clone(),
                StoreObject {
                    store_path: source.store_path,
                    nar_hash: source.nar_hash,
                },
            );
        }
    }
    let store = temp.tempdir().unwrap();
    let closure: Vec<_> = objects.into_values().collect();
    let report = relocate(&extracted, store.path(), store.path(), &closure).unwrap();
    assert!(report.elf_files_changed > 0);
    let staged = ROOTS.map(|(drv, output, path)| {
        StagedInput::from_relocation(
            Input::Output {
                drv: drv.into(),
                output: output.into(),
            },
            path,
            &report,
        )
        .unwrap()
    });
    let build = BuildPlan::from_runtime(&plan, store.path(), &staged).unwrap();
    let artifact = build.execute_trusted().unwrap();
    let actual: serde_json::Value =
        serde_json::from_slice(&fs::read(&artifact.path).unwrap()).unwrap();
    eprintln!(
        "{} inputs, {} rewritten ELF files: {actual}",
        report.objects.len(),
        report.elf_files_changed
    );
    assert_eq!(
        actual,
        serde_json::json!({
            "answer": 42, "output": artifact.path, "jq": staged[1].path.join("bin/jq")
        })
    );
}
