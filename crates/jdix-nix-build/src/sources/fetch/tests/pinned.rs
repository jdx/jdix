//! Synthetic lock entries. Stock Nix 2.36.0 used the same preloaded
//! child NAR, with lock updates disabled, to compute the expected paths.
use super::{FetchedSources, MemoryCache, REV, URL, digest, expected_nar, flake_tarball, github};
use jdix_store::source::{LargeSource, nar_from_files, nar_hash};
use serde_json::{Value, json};
use std::io;

const CHILD: &[u8] = br#"{ outputs = {self}: { name = self.rev or "no-rev"; }; }"#;

fn child() -> Vec<u8> {
    nar_from_files([("flake.nix", CHILD, false)]).unwrap()
}

fn graph(locked: Value, original: Value) -> Value {
    json!({"root":"root","version":7,"nodes":{
        "root":{"inputs":{"nixpkgs":"src"}},
        "src":{"original":original,"locked":locked}
    }})
}

fn check(inputs: &FetchedSources, declaration: &str, expected: &str) {
    let flake = format!(
        r#"{{ {declaration} outputs = {{ self, nixpkgs }}: {{
        packages.x86_64-linux.default = derivation {{
            name = "probe";
            system = "x86_64-linux";
            builder = "/bin/sh";
            metadata = builtins.toJSON (builtins.removeAttrs nixpkgs.sourceInfo ["outPath"]);
        }};
    }}; }}"#
    );
    let root = nar_from_files([
        ("flake.lock", inputs.lock().as_bytes(), false),
        ("flake.nix", flake.as_bytes(), false),
    ])
    .unwrap();
    let result = inputs
        .closure(&root, &nar_hash(&root), "x86_64-linux", "default")
        .unwrap();
    assert_eq!(result.drv_path, expected);
}

#[test]
fn pinned_tarballs_keep_only_the_revision_metadata_supplied_by_the_lock() {
    let bytes = flake_tarball(CHILD);
    let hash = nar_hash(&child());
    let hub = format!(
        "https://api.flakehub.com/f/pinned/DeterminateSystems/nixpkgs-weekly/0.1.123%2Brev-{REV}/01a1e7ff-6305-7ad2-bb1f-9855526cb446/source.tar.gz"
    );
    for (url, original, declaration, expected) in [
        (
            URL,
            json!({"type":"tarball","url":URL}),
            format!(r#"inputs.nixpkgs.url = "{URL}";"#),
            "/nix/store/my6i233qaj5zagn76cxa0i83pjfrjr3q-probe.drv",
        ),
        (
            hub.as_str(),
            json!({"type":"indirect","id":"nixpkgs"}),
            String::new(),
            "/nix/store/x7y5852ka1xkgg6y5x9ni35hbhrgfpvb-probe.drv",
        ),
    ] {
        let mut locked =
            json!({"type":"tarball","url":url,"lastModified":1727825735,"narHash":hash});
        if url == hub {
            locked["rev"] = json!(REV);
            locked["revCount"] = json!(123);
        }
        let lock = graph(locked, original).to_string();
        let inputs = FetchedSources::fetch(&lock, digest(&lock), |u| {
            assert_eq!(u, url);
            Ok(bytes.as_slice())
        })
        .unwrap();
        check(&inputs, &declaration, expected);
    }
}

#[test]
fn gitlab_inputs_use_the_declared_host() {
    let bytes = flake_tarball(CHILD);
    let original = json!({"type":"gitlab","host":"gitlab.example.org","owner":"team","repo":"lib"});
    let mut locked = original.clone();
    locked["rev"] = json!(REV);
    locked["narHash"] = json!(nar_hash(&child()));
    locked["lastModified"] = json!(1727825735);
    let lock = graph(locked, original).to_string();
    let fetch = |bytes: &[u8]| {
        FetchedSources::fetch(&lock, digest(&lock), |url| {
            assert_eq!(
                url,
                format!(
                    "https://gitlab.example.org/api/v4/projects/team%2Flib/repository/archive.tar.gz?sha={REV}"
                )
            );
            Ok(io::Cursor::new(bytes.to_vec()))
        })
    };
    check(
        &fetch(&bytes).unwrap(),
        r#"inputs.nixpkgs.url = "gitlab:team/lib?host=gitlab.example.org";"#,
        "/nix/store/s91in2plg9lqq588kns8aziy6780mbn4-probe.drv",
    );
    let err = fetch(&flake_tarball(b"{ outputs = _: { }; }"))
        .err()
        .unwrap();
    assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");
}

#[test]
fn store_paths_require_preexisting_verified_bytes_before_any_download() {
    let nar = child();
    let hash = nar_hash(&nar);
    let path = LargeSource::verify(&nar, &hash)
        .unwrap()
        .source_path()
        .unwrap();
    let cache = MemoryCache::default();
    let mut data = graph(
        json!({"type":"path","path":path,"narHash":hash,"lastModified":0}),
        json!({"type":"indirect","id":"nixpkgs"}),
    );
    let fetch = |lock: &str| {
        FetchedSources::fetch_cached(lock, digest(lock), &cache, |_| -> io::Result<io::Empty> {
            panic!("unexpected transport request")
        })
    };
    // Another source in the same lock cannot populate the cache for
    // the path input, even when it happens to have the same NAR hash.
    let mut mixed = data.clone();
    mixed["nodes"]["root"]["inputs"]["other"] = json!("other");
    mixed["nodes"]["other"] = github(&hash, json!({}));
    assert!(fetch(&mixed.to_string()).is_err());
    cache.0.borrow_mut().insert(hash.clone(), expected_nar());
    assert!(fetch(&mixed.to_string()).is_err());
    cache.0.borrow_mut().insert(hash, nar);
    for wrong in [
        "/etc/passwd",
        "/nix/store/00000000000000000000000000000000-source",
        "../..",
        "/nix/store/../source",
    ] {
        let mut changed = data.clone();
        changed["nodes"]["src"]["locked"]["path"] = json!(wrong);
        assert!(fetch(&changed.to_string()).is_err());
    }
    check(
        &fetch(&data.to_string()).unwrap(),
        "",
        "/nix/store/gyzpxpg7l9p2h3f8il20az8x4z3ccrq5-probe.drv",
    );
    data["nodes"]["src"]["locked"]["rev"] = json!(REV);
    check(
        &fetch(&data.to_string()).unwrap(),
        "",
        "/nix/store/adcz3bldnh2s50cql12sc1fpx8qgds96-probe.drv",
    );
}
