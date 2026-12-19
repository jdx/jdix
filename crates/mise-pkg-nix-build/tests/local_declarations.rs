#![cfg(any(target_os = "linux", target_os = "macos"))]
use mise_pkg_nix_build::{ClosureProfile, LocalFlake, SourceCache};
use mise_pkg_store::source::{nar_from_files, nar_hash};
use serde_json::json;
use std::{
    fs,
    io::{self, Read},
};

struct Cache<'a>(Option<&'a [u8]>);
impl SourceCache for Cache<'_> {
    fn open(&self, _: &str) -> io::Result<Option<Box<dyn Read + '_>>> {
        Ok(self.0.map(|bytes| Box::new(bytes) as Box<dyn Read>))
    }
    fn store(&self, _: &str, _: &[u8]) -> io::Result<()> {
        panic!("read only")
    }
}

fn root_manifest(flake: bool) -> String {
    format!(
        r#"{{
      inputs.lib.url = "github:team/lib?dir=sub";
      inputs.lib.flake = {flake};
      outputs = args: throw "must not evaluate";
    }}"#
    )
}

fn snapshot(input: &[u8], flake: bool) -> LocalFlake {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("selected");
    fs::create_dir(&sub).unwrap();
    let root = root_manifest(flake);
    fs::write(sub.join("flake.nix"), root).unwrap();
    let lock = json!({"version":7,"root":"top","nodes":{
        "top":{"inputs":{"lib":"child"}},
        "child":{"flake":flake,
            "original":{"type":"github","owner":"team","repo":"lib","dir":"sub"},
            "locked":{"type":"github","owner":"team","repo":"lib","dir":"sub",
                "rev":"a".repeat(40), "narHash":nar_hash(input)}
        }
    }});
    fs::write(sub.join("flake.lock"), lock.to_string()).unwrap();
    LocalFlake::snapshot_at(dir.path(), "selected", |_| true).unwrap()
}

fn archive(manifest: &[u8], body: &[u8]) -> Vec<u8> {
    nar_from_files([("sub/flake.nix", manifest, false), ("unused", body, false)]).unwrap()
}

#[test]
fn cached_declarations_use_the_snapshot_and_authenticate_unread_files() {
    let manifest = b"{ outputs = args: throw \"lazy\"; }";
    let nar = archive(manifest, b"payload");
    let root = snapshot(&nar, true);
    root.check_cached_declarations(&Cache(Some(&nar))).unwrap();
    assert!(root.check_cached_declarations(&Cache(None)).is_err());
    let changed = archive(manifest, b"changed");
    assert!(
        root.check_cached_declarations(&Cache(Some(&changed)))
            .is_err()
    );
}

#[test]
fn reject_nested_declaration_mismatches_and_invalid_text() {
    for file in [
        b"{ inputs.extra.url = \"github:org/new\"; outputs = args: {}; }".as_slice(),
        &[255],
    ] {
        let nar = archive(file, b"x");
        assert!(
            snapshot(&nar, true)
                .check_cached_declarations(&Cache(Some(&nar)))
                .is_err()
        );
    }
}

#[test]
fn closure_profiles_do_not_raise_the_cached_declaration_budget() {
    let mut manifest = b"{ outputs = args: {}; }".to_vec();
    manifest.resize((1 << 20) - root_manifest(true).len(), b' ');
    let exact = archive(&manifest, b"payload");
    manifest.push(b' ');
    let over = archive(&manifest, b"payload");

    for profile in [ClosureProfile::Standard, ClosureProfile::Nixpkgs] {
        snapshot(&exact, true)
            .with_closure_profile(profile)
            .check_cached_declarations(&Cache(Some(&exact)))
            .unwrap();
        let err = snapshot(&over, true)
            .with_closure_profile(profile)
            .check_cached_declarations(&Cache(Some(&over)))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("selected source file exceeds limit")
        );
    }
}

#[test]
fn non_flakes_require_an_authentic_tree_and_skip_manifest_parsing() {
    let nar = archive(&[255], b"payload");
    let root = snapshot(&nar, false);
    root.check_cached_declarations(&Cache(Some(&nar))).unwrap();
    let changed = archive(&[255], b"changed");
    assert!(
        root.check_cached_declarations(&Cache(Some(&changed)))
            .is_err()
    );
    let missing = nar_from_files([("other", b"ok".as_slice(), false)]).unwrap();
    assert!(
        snapshot(&missing, false)
            .check_cached_declarations(&Cache(Some(&missing)))
            .is_err()
    );
}

#[test]
fn shared_nars_are_read_once_and_charged_for_each_label() {
    struct Once<'a>(&'a [u8], std::cell::Cell<bool>);
    impl SourceCache for Once<'_> {
        fn open(&self, _: &str) -> io::Result<Option<Box<dyn Read + '_>>> {
            assert!(!self.1.replace(true));
            Ok(Some(Box::new(self.0)))
        }
        fn store(&self, _: &str, _: &[u8]) -> io::Result<()> {
            panic!("read only")
        }
    }
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("flake.nix"),
        r#"{inputs.a.url="github:team/lib";inputs.b.url="github:team/lib";outputs=args: {};}"#,
    )
    .unwrap();
    for long in [false, true] {
        let text = format!(
            "{{outputs=args: {{}};}}{}",
            " ".repeat(if long { 1 << 19 } else { 0 })
        );
        let data = nar_from_files([("flake.nix", text.as_bytes(), false)]).unwrap();
        let node = json!({"original":{"type":"github","owner":"team","repo":"lib"},
            "locked":{"type":"github","owner":"team","repo":"lib","rev":"a".repeat(40),"narHash":nar_hash(&data)}});
        let lock = json!({"version":7,"root":"top","nodes":{"top":{"inputs":{"a":"one","b":"two"}},"one":node,"two":node}});
        fs::write(root.path().join("flake.lock"), lock.to_string()).unwrap();
        let cache = Once(&data, std::cell::Cell::new(false));
        let result = LocalFlake::snapshot(root.path(), |_| true)
            .unwrap()
            .check_cached_declarations(&cache);
        assert!(cache.1.get());
        if long {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("selected source file exceeds limit")
            );
        } else {
            result.unwrap();
        }
    }
}

#[test]
fn raw_file_pin_requires_a_non_executable_file_nar() {
    let url = "https://github.com/demo/repo/raw/abcdef1/macosx-amd64/list.json";
    let hash = "sha256-nmmgzFQ32Jad9OstGKQiLskQ5FcrB7m4iPysE/TgdKY=";
    let file = mise_pkg_store::source::TarballLimits::default()
        .pin_file(br#"{"example":1}"#, hash)
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let lock = json!({"version":7,"root":"top","nodes":{"top":{"inputs":{"file":"child"}},"child":{"flake":false,
        "original":{"type":"file","url":url},"locked":{"type":"file","url":url,"narHash":hash}}}});
    fs::write(
        dir.path().join("flake.nix"),
        format!(r#"{{inputs.file={{url="{url}";flake=false;}};outputs=args: {{}};}}"#),
    )
    .unwrap();
    fs::write(dir.path().join("flake.lock"), lock.to_string()).unwrap();
    let root = LocalFlake::snapshot(dir.path(), |_| true).unwrap();
    root.check_cached_declarations(&Cache(Some(&file.nar().unwrap())))
        .unwrap();
    assert!(root.check_cached_declarations(&Cache(Some(b"{}"))).is_err());
}

#[test]
fn file_maps_cannot_bind_ancestor_inputs_or_enable_submodules() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("selected");
    fs::create_dir(&sub).unwrap();
    fs::write(dir.path().join("flake.nix"), "{ outputs = args: {}; }").unwrap();
    let parent = json!({"type":"path","path":".."});
    let lock = json!({"version":7,"root":"top","nodes":{
        "top":{"inputs":{"lib":"child"}},
        "child":{"original":parent, "locked":parent, "parent":[]}
    }});
    fs::write(sub.join("flake.lock"), lock.to_string()).unwrap();
    fs::write(
        sub.join("flake.nix"),
        r#"{ inputs.lib.url = "path:.."; outputs = args: {}; }"#,
    )
    .unwrap();
    let check = || {
        LocalFlake::snapshot_at(dir.path(), "selected", |_| true)
            .unwrap()
            .check_cached_declarations(&Cache(None))
    };
    assert!(check().is_err());
    fs::remove_file(sub.join("flake.lock")).unwrap();
    fs::write(
        sub.join("flake.nix"),
        "{ inputs.self.submodules = true; outputs = args: {}; }",
    )
    .unwrap();
    assert!(check().is_err());
}

#[test]
fn expanded_snapshots_cannot_claim_submodules_are_disabled() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("flake.nix"),
        "{ inputs.self.submodules = false; outputs = args: {}; }",
    )
    .unwrap();
    let root = LocalFlake::snapshot(dir.path(), |_| true).unwrap();
    root.check_cached_declarations(&Cache(None)).unwrap();
    let hash = root.nar_hash().to_owned();
    let expanded = root
        .with_git_submodules(&"a".repeat(40), 1, None, &hash)
        .unwrap();
    let err = expanded
        .check_cached_declarations(&Cache(None))
        .unwrap_err();
    assert!(err.to_string().contains("expanded Git snapshot"));
}
