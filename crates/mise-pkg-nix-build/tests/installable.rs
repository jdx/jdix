use mise_pkg_nix_build::{FetchedSources, Installable};
use mise_pkg_store::source::{nar_from_files, nar_hash};
use sha2::{Digest, Sha256};

#[test]
fn fetched_sources_reverify_the_root_for_shells_and_packages() {
    let lock = r#"{"nodes":{"root":{}},"root":"root","version":7}"#;
    let fetched = FetchedSources::fetch::<&[u8]>(lock, Sha256::digest(lock).into(), |_| {
        panic!("no downloads for a self-contained flake")
    })
    .unwrap();
    let system = "x86_64-linux";
    let flake = br#"{
        outputs = {self}: {
            apps.x86_64-linux.default = {
                type = "app";
                program = "${self.packages.x86_64-linux.default}/bin/app";
            };
            devShells.x86_64-linux.dev = self.packages.x86_64-linux.default;
            packages.x86_64-linux.default = derivation {
                name = "demo"; system = "x86_64-linux"; builder = "/never-built";
                src = builtins.path {
                    name = "app-data"; path = self.outPath;
                    filter = path: kind: builtins.baseNameOf path == "payload";
                };
            };
        };
    }"#;
    let data = ("payload", b"app input".as_slice(), false);
    let root = nar_from_files([("flake.nix", flake.as_slice(), false), data]).unwrap();
    let hash = nar_hash(&root);
    let shell = Installable::DevShell(Some("dev"));
    let selected = fetched
        .installable_closure(&root, &hash, system, shell)
        .unwrap();
    assert_eq!(selected.attribute, "devShells.x86_64-linux.dev");
    let package = fetched.closure(&root, &hash, system, "default").unwrap();
    assert_eq!(package.attribute, "packages.x86_64-linux.default");
    assert_eq!(package.to_json(), selected.to_json());
    let app = fetched
        .resolve_installable(&root, &hash, system, Installable::App(None))
        .unwrap();
    assert_eq!(app.closure.to_json(), package.to_json());
    let src = app.closure.derivations[&app.closure.drv_path].json["env"]["src"]
        .as_str()
        .unwrap();
    assert_eq!(
        app.closure.generated_sources[src],
        nar_from_files([data]).unwrap()
    );
    assert_eq!(app.closure.generated_sources, selected.generated_sources);
    assert_eq!(app.closure.generated_sources, package.generated_sources);
    assert_eq!(
        app.program.unwrap(),
        format!("{}/bin/app", package.outputs()["out"])
    );
    assert_eq!(
        fetched
            .installable_closure(&root, &hash, system, Installable::App(None))
            .unwrap(),
        app.closure
    );
    assert!(
        fetched
            .installable_closure(&root, &nar_hash(b"other"), system, shell)
            .is_err()
    );
    let stale = nar_from_files([
        ("flake.nix", flake.as_slice(), false),
        ("flake.lock", b"{}", false),
        data,
    ])
    .unwrap();
    assert!(
        fetched
            .installable_closure(&stale, &nar_hash(&stale), system, shell)
            .is_err()
    );
}
