//! Expected store paths from offline Nix 2.36.0 with the same preloaded
//! NARs and --no-update-lock-file. No package builder is needed.
use super::{FetchedSources, FlakeSources, MemoryCache, REV, digest, flake_tarball};
use jdix_store::source::{nar_from_files, nar_hash};
use serde_json::{Value, json};
use std::io;

const DATA: &[u8] = br#"{"example":1}"#;
const HASH: &str = "sha256-nmmgzFQ32Jad9OstGKQiLskQ5FcrB7m4iPysE/TgdKY=";
const URL: &str = "https://github.com/demo/repo/raw/abcdef1/macosx-amd64/list.json";

fn file() -> Value {
    json!({"version":7,"root":"root","nodes":{"root":{"inputs":{"file":"child"}},"child":{"flake":false,"original":{"type":"file","url":URL},"locked":{"type":"file","url":URL,"narHash":HASH}}}})
}

fn check(inputs: &FetchedSources, flake: &str, expected: &str) {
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
fn reads_a_pinned_file_without_turning_it_into_a_directory() {
    let lock = file().to_string();
    let cache = MemoryCache::default();
    let inputs = FetchedSources::fetch_cached(&lock, digest(&lock), &cache, |url| {
        assert_eq!(url, URL);
        Ok(DATA)
    })
    .unwrap();
    let archives = inputs.archives().unwrap();
    let bound = FlakeSources::verify(&lock, digest(&lock), &super::borrowed(&archives)).unwrap();
    assert_eq!(bound.source("child").unwrap().file("").unwrap(), DATA);
    let hit =
        FetchedSources::fetch_cached(&lock, digest(&lock), &cache, |_| -> io::Result<io::Empty> {
            panic!("cache miss")
        })
        .unwrap();
    for (input, prefix) in [(&inputs, "file+"), (&hit, "")] {
        assert_eq!(
            input.source("child").unwrap().source_path().unwrap(),
            "/nix/store/xxmpw8903fhxs85flfqldv3yl2z6w1wy-source"
        );
        let flake=r#"{ inputs.file = { url = "URL"; flake = false; }; outputs = {self,file}: { packages.x86_64-linux.default = derivation { name="probe"; system="x86_64-linux"; builder="/bin/sh"; data=builtins.readFile file; src=file; metadata=builtins.toJSON (builtins.removeAttrs file.sourceInfo ["outPath"]); }; }; }"#.replace("URL",&format!("{prefix}{URL}"));
        let root = std::collections::BTreeMap::from([("flake.nix".to_owned(), flake.clone())]);
        bound
            .check_declarations(&root, crate::LockedFlakeBundle::digest(&root).unwrap())
            .unwrap();
        check(
            input,
            &flake,
            "/nix/store/xpfz4fmndvafwbnjbkvaswz3kpg48viy-probe.drv",
        );
    }
}

#[test]
fn a_file_over_its_limit_is_told_that_limit() {
    let lock = file().to_string();
    let err = FetchedSources::fetch(&lock, digest(&lock), |_| Ok(io::repeat(0)))
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("(limits: 64 MiB for a file input, "), "{err}");
}

#[test]
fn reads_a_pinned_file_from_other_hosts() {
    let raw = format!("https://raw.githubusercontent.com/demo/repo/{REV}/macosx-amd64/list.json");
    read_pinned(&raw, &["", "file+"]);
    let branch = raw.replace(REV, "refs/heads/main");
    read_pinned(&branch, &["", "file+"]);
    read_pinned("https://example.org/releases/active", &["", "file+"]);
    read_pinned("https://example.org/blob/raw?file=list.txt", &["", "file+"]);
    // Without `file+`, Nix unpacks this one.
    read_pinned("https://example.org/data.tar.gz", &["file+"]);
}

fn read_pinned(raw_url: &str, prefixes: &[&str]) {
    let lock = json!({
        "version": 7,
        "root": "root",
        "nodes": {
            "root": { "inputs": { "file": "child" } },
            "child": {
                "flake": false,
                "original": { "type": "file", "url": raw_url },
                "locked": { "type": "file", "url": raw_url, "narHash": HASH }
            }
        }
    })
    .to_string();
    let cache = MemoryCache::default();
    let inputs = FetchedSources::fetch_cached(&lock, digest(&lock), &cache, |url| {
        assert_eq!(url, raw_url);
        Ok(DATA)
    })
    .unwrap();
    let archives = inputs.archives().unwrap();
    let bound = FlakeSources::verify(&lock, digest(&lock), &super::borrowed(&archives)).unwrap();
    assert_eq!(bound.source("child").unwrap().file("").unwrap(), DATA);
    for prefix in prefixes {
        let flake = r#"{ inputs.file = { url = "URL"; flake = false; }; outputs = {self,file}: { packages.x86_64-linux.default = derivation { name="probe"; system="x86_64-linux"; builder="/bin/sh"; data=builtins.readFile file; src=file; metadata=builtins.toJSON (builtins.removeAttrs file.sourceInfo ["outPath"]); }; }; }"#.replace("URL", &format!("{prefix}{raw_url}"));
        let root = std::collections::BTreeMap::from([("flake.nix".to_owned(), flake.clone())]);
        bound
            .check_declarations(&root, crate::LockedFlakeBundle::digest(&root).unwrap())
            .unwrap();
        check(
            &inputs,
            &flake,
            "/nix/store/xpfz4fmndvafwbnjbkvaswz3kpg48viy-probe.drv",
        );
    }
}

#[test]
fn legacy_indirect_revisions_and_quoted_names() {
    let bytes = flake_tarball(br#"{ outputs = {self}: { name = self.rev or "no-rev"; }; }"#);
    let pin = |owner: &str, repo: &str, original: Value| json!({"locked":{"type":"github","owner":owner,"repo":repo,"rev":REV,"lastModified":1727825735,"narHash":"sha256-NB5oMeGIWt0KOJHHbV/SfRqHjI6D/OQWHUj80Iz8glA="},"original":original});
    let mut ghc = pin(
        "input-output-hk",
        "ghc",
        json!({"type":"github","owner":"input-output-hk","repo":"ghc","ref":"release/8.6.5-iohk"}),
    );
    ghc["flake"] = json!(false);
    let lock = json!({"version":7,"root":"root","nodes":{
        "root":{"inputs":{"ghc-8.6.5-iohk":"ghc","hydra":"hydra","pkgs":"pkgs"}},
        "ghc":ghc,
        "hydra":pin("NixOS","hydra",json!({"type":"indirect","id":"hydra"})),
        "pkgs":pin("NixOS","nixpkgs",json!({"type":"indirect","id":"nixpkgs","rev":REV}))
    }})
    .to_string();
    let inputs = FetchedSources::fetch(&lock, digest(&lock), |_| Ok(bytes.as_slice())).unwrap();
    let flake=r#"{ inputs."ghc-8.6.5-iohk" = {url="github:input-output-hk/ghc/release/8.6.5-iohk"; flake=false;}; inputs.pkgs.url = "nixpkgs/REV"; outputs = inputs@{self,pkgs,hydra,...}: { packages.x86_64-linux.default = derivation { name="probe"; system="x86_64-linux"; builder="/bin/sh"; src=inputs."ghc-8.6.5-iohk"; data=hydra.name+pkgs.name; }; }; }"#.replace("REV",REV);
    check(
        &inputs,
        &flake,
        "/nix/store/cva8lnsw7a86fgp8bn69wkrwvildcdg3-probe.drv",
    );
}

#[test]
fn reject_untrusted_or_mismatched_file_pins_before_transport() {
    let reject = |lock: Value| {
        let lock = lock.to_string();
        assert!(
            FetchedSources::fetch(&lock, digest(&lock), |_| -> io::Result<io::Empty> {
                panic!("unexpected download")
            })
            .is_err()
        );
    };
    for url in [
        URL.replace("demo/", "../"),
        URL.replace("github.com", "github.com@other.org"),
        URL.replace("macosx-amd64", "."),
        URL.replace("macosx-amd64", "%2e%2e"),
        URL.replace("list.json", "a+b.json"),
        format!("{URL}?token=test.json"),
    ] {
        let mut data = file();
        for side in ["locked", "original"] {
            data["nodes"]["child"][side]["url"] = json!(url);
        }
        reject(data);
    }
    let mut data = file();
    data["nodes"]["child"]["flake"] = json!(true);
    reject(data);
    for (side, key, value) in [
        ("locked", "narHash", json!("bad")),
        ("locked", "name", json!("other")),
        ("original", "url", json!(URL.replace("demo", "other"))),
    ] {
        let mut data = file();
        data["nodes"]["child"][side][key] = value;
        reject(data);
    }
}

#[test]
fn file_and_tarball_groups_cannot_share_a_transport_result() {
    let mut data = file();
    data["nodes"]["root"]["inputs"]["tar"] = json!("tar");
    data["nodes"]["tar"] =
        json!({"flake":false,"locked":{"type":"tarball","url":URL,"narHash":HASH}});
    let lock = data.to_string();
    assert!(FetchedSources::fetch(&lock, digest(&lock), |_| Ok(DATA)).is_err());
    let lock = file().to_string();
    assert!(FetchedSources::fetch(&lock, digest(&lock), |_| Ok(b"changed".as_slice())).is_err());
}

const EMPTY_HASH: &str = "sha256-d6xi4mKdjkX2JFicDIv5niSzpyI0m/Hnm8GGAIU04kY=";

fn null_lock(url: &str) -> Value {
    json!({"version":7,"root":"root","nodes":{"root":{"inputs":{"file":"child"}},"child":{"flake":false,"original":{"type":"file","url":url},"locked":{"type":"file","url":url,"narHash":EMPTY_HASH}}}})
}

// devenv templates declare `devenv-root` as file+file:///dev/null, and
// flake-parts projects declare `repo-git` as file+file:/dev/null.
#[test]
fn the_null_device_is_an_empty_file_that_is_never_opened() {
    for url in ["file:///dev/null", "file:/dev/null"] {
        let lock = null_lock(url).to_string();
        let cache = MemoryCache::default();
        for fetch in ["miss", "hit"] {
            let inputs = FetchedSources::fetch_cached(
                &lock,
                digest(&lock),
                &cache,
                |_| -> io::Result<io::Empty> { panic!("unexpected download: {fetch}") },
            )
            .unwrap();
            assert_eq!(inputs.downloads(), 0);
            assert_eq!(
                inputs.source("child").unwrap().source_path().unwrap(),
                "/nix/store/sy3ism981f9xcbcmdc7gbk0yz28w6yjz-source"
            );
            let archives = inputs.archives().unwrap();
            let bound =
                FlakeSources::verify(&lock, digest(&lock), &super::borrowed(&archives)).unwrap();
            assert_eq!(bound.source("child").unwrap().file("").unwrap(), b"");
            for prefix in ["", "file+"] {
                let flake = r#"{ inputs.file = { url = "URL"; flake = false; }; outputs = {self,file}: { packages.x86_64-linux.default = derivation { name="probe"; system="x86_64-linux"; builder="/bin/sh"; data=builtins.readFile file.outPath + builtins.readFileType file; src=file; metadata=builtins.toJSON (builtins.removeAttrs file.sourceInfo ["outPath"]); }; }; }"#.replace("URL", &format!("{prefix}{url}"));
                let root =
                    std::collections::BTreeMap::from([("flake.nix".to_owned(), flake.clone())]);
                bound
                    .check_declarations(&root, crate::LockedFlakeBundle::digest(&root).unwrap())
                    .unwrap();
                // Nix 2.36.0 gives this path for all four spellings.
                check(
                    &inputs,
                    &flake,
                    "/nix/store/q7i0cjbvfn32ps3683yxcyxicbkh9lz7-probe.drv",
                );
            }
        }
    }
}

#[test]
fn no_other_local_file_or_null_device_pin_is_accepted() {
    let reject = |lock: &Value| {
        let lock = lock.to_string();
        assert!(
            FetchedSources::fetch(&lock, digest(&lock), |_| -> io::Result<io::Empty> {
                panic!("unexpected download")
            })
            .is_err(),
            "{lock}"
        );
        assert!(
            jdix_nix_eval::locked_inputs::resolve(&lock).is_err(),
            "{lock}"
        );
    };
    for url in [
        "file:///etc/hostname",
        "file:/etc/hostname",
        "file:///dev/zero",
        "file:///dev/null/",
        "file:///dev/./null",
        "file:///dev/../dev/null",
        "file:////dev/null",
        "file://localhost/dev/null",
        "file:///dev/null?name=x",
        "file:///dev/nul%6c",
        "file:dev/null",
        "file+file:///dev/null",
        "/dev/null",
        "FILE:///dev/null",
    ] {
        reject(&null_lock(url));
    }
    let valid = null_lock("file:///dev/null");
    for (side, key, value) in [
        ("locked", "narHash", json!(HASH)),
        ("locked", "narHash", json!("bad")),
        ("locked", "url", json!("file:/dev/null")),
        ("locked", "lastModified", json!(1)),
        ("original", "url", json!("file:/dev/null")),
        ("original", "url", json!("file:///etc/hostname")),
        ("original", "narHash", json!(HASH)),
        ("original", "narHash", json!(1)),
        ("original", "lastModified", json!(1)),
    ] {
        let mut data = valid.clone();
        data["nodes"]["child"][side][key] = value;
        reject(&data);
    }
    let mut data = valid.clone();
    data["nodes"]["child"]["flake"] = json!(true);
    reject(&data);
    let mut data = valid.clone();
    data["nodes"]["child"]["locked"]
        .as_object_mut()
        .unwrap()
        .remove("narHash");
    reject(&data);
    // The declaration must spell the locked URL.
    let flake = |url: &str, flag: &str| {
        format!(
            r#"{{ inputs.file = {{ url = "{url}"; {flag} }}; outputs = {{ self, file }}: {{ }}; }}"#
        )
    };
    let lock = valid.to_string();
    let reconcile = jdix_nix_eval::locked_inputs::reconcile;
    assert!(reconcile(&flake("file:///dev/null", "flake = false;"), &lock).is_ok());
    for (url, flag) in [
        ("file:/dev/null", "flake = false;"),
        ("path:/dev/null", "flake = false;"),
        ("/dev/null", "flake = false;"),
        ("file+file+file:///dev/null", "flake = false;"),
        ("file:///dev/null", ""),
        ("file:///dev/null", "flake = true;"),
    ] {
        assert!(reconcile(&flake(url, flag), &lock).is_err(), "{url} {flag}");
    }
    // Where the declaration names the type, the lock's flag decides, as in
    // Nix 2.36.0.
    for flag in ["flake = false;", "", "flake = true;"] {
        for (url, flag) in [
            ("file+file:///dev/null", flag.to_owned()),
            ("file:///dev/null", format!(r#"type = "file"; {flag}"#)),
        ] {
            assert!(reconcile(&flake(url, &flag), &lock).is_ok(), "{url} {flag}");
        }
    }
}

#[test]
fn a_declared_null_device_pin_must_be_the_recorded_one() {
    let url = "file:///dev/null";
    let encoded = EMPTY_HASH.replace('+', "%2B").replace('=', "%3D");
    let plain = null_lock(url);
    let mut pinned = plain.clone();
    pinned["nodes"]["child"]["original"]["narHash"] = json!(EMPTY_HASH);
    let reconcile = |fields: &str, lock: &Value| {
        let flake = format!(
            "{{ inputs.file = {{ {fields} flake = false; }}; outputs = {{ self, file }}: {{ }}; }}"
        );
        jdix_nix_eval::locked_inputs::reconcile(&flake, &lock.to_string()).is_ok()
    };
    for fields in [
        format!(r#"url = "{url}";"#),
        format!(r#"url = "file+{url}";"#),
        format!(r#"type = "file"; url = "{url}";"#),
    ] {
        assert!(reconcile(&fields, &plain), "{fields}");
        assert!(!reconcile(&fields, &pinned), "{fields}");
    }
    for fields in [
        format!(r#"url = "{url}?narHash={encoded}";"#),
        format!(r#"url = "file+{url}?narHash={EMPTY_HASH}";"#),
        format!(r#"type = "file"; url = "{url}"; narHash = "{EMPTY_HASH}";"#),
    ] {
        assert!(reconcile(&fields, &pinned), "{fields}");
        assert!(!reconcile(&fields, &plain), "{fields}");
    }
    for fields in [
        format!(r#"url = "{url}"; narHash = "{HASH}";"#),
        format!(r#"url = "{url}?narHash={HASH}";"#),
        format!(r#"url = "{url}?narHash={encoded}&x=1";"#),
        format!(r#"url = "{url}?narHash=%zz";"#),
        // Nix 2.36.0 refuses a pin beside a URL without a type.
        format!(r#"url = "{url}"; narHash = "{EMPTY_HASH}";"#),
        format!(r#"url = "{url}?narHash={encoded}"; narHash = "{EMPTY_HASH}";"#),
        format!(r#"url = "{url}?narHash=x&x=1"; narHash = "{EMPTY_HASH}";"#),
        // With a type, it takes the prefix or the parameter as part of the URL.
        format!(r#"type = "file"; url = "file+{url}"; narHash = "{EMPTY_HASH}";"#),
        format!(r#"type = "file"; url = "{url}?narHash={encoded}";"#),
        format!(r#"type = "file"; url = "{url}?narHash=x&x=1"; narHash = "{EMPTY_HASH}";"#),
        format!(r#"url = "{url}?narHash=%é";"#),
        format!(r#"type = "tarball"; url = "{url}"; narHash = "{EMPTY_HASH}";"#),
        format!(r#"type = "git"; url = "{url}"; narHash = "{EMPTY_HASH}";"#),
        format!(r#"url = "{url}"; narHash = "{EMPTY_HASH}"; rev = "x";"#),
    ] {
        assert!(!reconcile(&fields, &pinned), "{fields}");
    }
}
