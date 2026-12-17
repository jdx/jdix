use super::digest;
use super::fixture::{directory, file, from_entries, symlink};
use mise_pkg_nix_build::{BuildError, FlakeSources, LockedFlakeBundle};
use serde_json::{Value, json};
use std::collections::BTreeMap;

type Files = BTreeMap<String, String>;

const ROOT: &str = r#"{
    inputs.lib.url = "github:team/lib?dir=sub";
    inputs.alias.follows = "lib";
    outputs = args: throw "must stay lazy";
}"#;
const CHILD: &[u8] = b"{ outputs = { self }: { read = import ./read.nix; }; }";
const READ: &[u8] = br#"prefix: prefix + "-" + (import ./name.nix)"#;
const PIN: &str = "sha256-+oS3d0C5+nrMqsZgvhS5R5cMIroRT+Sr/rfiX7kZQCs=";

fn root() -> Files {
    BTreeMap::from([
        ("flake.nix".into(), ROOT.into()),
        ("name.nix".into(), r#""root""#.into()),
    ])
}

fn library() -> Vec<(&'static [u8], Vec<u8>)> {
    vec![
        (b"flake.nix", file(CHILD)),
        (b"name.nix", file(br#""library""#)),
        (b"read.nix", file(READ)),
    ]
}

fn archive(entries: &[(&[u8], Vec<u8>)]) -> Vec<u8> {
    from_entries(&[
        (b"name.nix", file(br#""outside""#)),
        (b"sub", directory(entries)),
    ])
}

fn lock(pin: &str) -> Value {
    json!({"version":7,"root":"top","nodes":{
        "top":{"inputs":{"lib":"child", "alias":["lib"]}},
        "child":{
            "original":{"type":"github","owner":"team","repo":"lib","dir":"sub"},
            "locked":{"type":"github","owner":"team","repo":"lib","dir":"sub",
                "rev":"a".repeat(40), "narHash":pin}
        }
    }})
}

fn bind<'a>(lock: &'a str, nar: &'a [u8]) -> FlakeSources<'a> {
    let archives = BTreeMap::from([("child".into(), nar)]);
    FlakeSources::verify(lock, digest(lock), &archives).unwrap()
}

#[test]
fn preflight_checks_the_entire_root_bundle_without_forcing_outputs() {
    // A symlink beside sub/ is outside the selected view despite the common prefix.
    let nar = from_entries(&[
        (b"name.nix", file(br#""outside""#)),
        (b"sub", directory(&library())),
        (b"submarine", symlink(b"sub")),
    ]);
    let lock = lock("sha256-Kf4LWyozeQUXfPNW3TVV24S3zyz7xhLhwt0Z61U/biY=").to_string();
    let sources = bind(&lock, &nar);
    let mut root = root();
    let pin = LockedFlakeBundle::digest(&root).unwrap();
    sources.check_declarations(&root, pin).unwrap();
    root.insert("name.nix".into(), "changed".into());
    let err = sources.check_declarations(&root, pin).unwrap_err();
    assert!(err.to_string().contains("digest mismatch"));
}

#[test]
fn rejects_unrepresentable_members_even_if_an_input_never_imports_them() {
    let mut link = library();
    link[1].1 = symlink(b"read.nix");
    let mut binary = library();
    binary.push((b"unused", file(&[0xff])));
    let mut invalid = library();
    invalid.insert(0, (b"bad name", file(b"")));
    let root = root();
    let pin = LockedFlakeBundle::digest(&root).unwrap();
    for (entries, hash, reason) in [
        (
            link,
            "sha256-qFDdjlZJt4A6YuM5wzGuvQafJe97i7X7ciHtGywLf+w=",
            "symlink",
        ),
        (
            binary,
            "sha256-F3mFOq+haUlqHwT0LZiNm3PHETdHAfPVW+ZomAdkCTI=",
            "UTF-8",
        ),
        (
            invalid,
            "sha256-3ZcJwb2E9RLKB+kX+Yp+TiJp7PYYu+PKVQEe9sssqiA=",
            "source path",
        ),
    ] {
        let nar = archive(&entries);
        let mut lock = lock(hash);
        for flake in [true, false] {
            lock["nodes"]["child"]["flake"] = json!(flake);
            let raw = lock.to_string();
            let result = bind(&raw, &nar).check_declarations(&root, pin);
            assert!(matches!(result, Err(BuildError::Invalid(s))
                if s.contains(reason) && s.contains(r#"node "child""#)));
        }
    }
}

#[test]
fn file_and_text_limits_are_shared_by_the_root_and_selected_trees() {
    let entries = library();
    let nar = archive(&entries);
    let lock = lock(PIN).to_string();
    let sources = bind(&lock, &nar);
    let check = |files: &Files| {
        sources.check_declarations(files, LockedFlakeBundle::digest(files).unwrap())
    };
    let mut files = root();
    let used = files.values().map(String::len).sum::<usize>()
        + CHILD.len()
        + READ.len()
        + br#""library""#.len();
    files.insert("padding".into(), " ".repeat((1 << 20) - used));
    check(&files).unwrap();
    files.get_mut("padding").unwrap().push(' ');
    assert!(check(&files).unwrap_err().to_string().contains("limits"));
    let mut files = root();
    for i in files.len()..(128 - entries.len()) {
        files.insert(format!("unused-{i}"), String::new());
    }
    check(&files).unwrap();
    files.insert("excess".into(), String::new());
    assert!(check(&files).unwrap_err().to_string().contains("limits"));
}

#[test]
fn rejects_mismatched_root_declarations_and_source_only_flags() {
    let nar = archive(&library());
    let mut lock = lock(PIN);
    let raw = lock.to_string();
    let mut root = root();
    root.insert("flake.nix".into(), ROOT.replace("team/lib", "team/other"));
    let pin = LockedFlakeBundle::digest(&root).unwrap();
    assert!(bind(&raw, &nar).check_declarations(&root, pin).is_err());
    lock["nodes"]["child"]["flake"] = json!(false);
    let raw = lock.to_string();
    root.insert("flake.nix".into(), ROOT.into());
    let pin = LockedFlakeBundle::digest(&root).unwrap();
    assert!(bind(&raw, &nar).check_declarations(&root, pin).is_err());
}

#[test]
fn checks_unused_children_and_original_follows_paths() {
    let mut parent = library();
    parent[0].1 = file(br#"{ inputs.leaf.url = "github:team/leaf"; inputs.also.follows = "leaf"; outputs = args: throw "never"; }"#);
    let child = archive(&parent);
    let leaf = from_entries(&library());
    let archives = BTreeMap::from([
        ("child".into(), child.as_slice()),
        ("last".into(), leaf.as_slice()),
    ]);
    let root = root();
    let pin = LockedFlakeBundle::digest(&root).unwrap();
    let mut lock = lock("sha256-nFaMH6X53hNucZn3YVlWCx0ZUedEkGUA7haxAEx7Ahs=");
    lock["nodes"]["last"] = json!({
        "original":{"type":"github","owner":"team","repo":"leaf"},
        "locked":{"type":"github","owner":"team","repo":"leaf","rev":"b".repeat(40),
            "narHash":"sha256-wmxSoom1yTIDMuz8S9g0E1/bXAsB7oFX7pfVS+BmOmk="}
    });
    lock["nodes"]["child"]["inputs"] = json!({"leaf":"last","also":["lib","leaf"]});
    let check = |lock: &Value| {
        let raw = lock.to_string();
        let sources = FlakeSources::verify(&raw, digest(&raw), &archives).unwrap();
        sources.check_declarations(&root, pin)
    };
    check(&lock).unwrap();
    // Both edges still resolve to the same label, but only one spelling is declared.
    lock["nodes"]["child"]["inputs"]["also"] = json!(["alias", "leaf"]);
    assert!(check(&lock).is_err());
    lock["nodes"]["child"]["inputs"]["also"] = json!(["lib", "leaf"]);
    lock["nodes"]["last"]["locked"]["repo"] = json!("other");
    lock["nodes"]["last"]["original"]["repo"] = json!("other");
    assert!(check(&lock).is_err());

    // Planning must also reject the stale child before forcing the throwing root.
    let raw = lock.to_string();
    let sources = FlakeSources::verify(&raw, digest(&raw), &archives).unwrap();
    let err = sources
        .plan_package(&root, pin, "x86_64-linux", "default")
        .unwrap_err();
    assert!(err.to_string().contains(r#"flake node "child""#), "{err}");
}

fn package_root() -> Files {
    let mut files = root();
    let package = r#"inputs: {
        packages.x86_64-linux.default = builtins.derivation {
            name = "multisource-probe";
            system = "x86_64-linux";
            builder = "/never/run/this";
            args = [ (import ./name.nix) (inputs.alias.read "via") ];
        };
    }"#;
    files.insert(
        "flake.nix".into(),
        ROOT.replace(r#"args: throw "must stay lazy""#, package),
    );
    files
}

#[test]
fn plans_from_pinned_sources_and_keeps_the_child_closure_in_its_own_tree() {
    let nar = archive(&library());
    let lock = lock(PIN).to_string();
    let sources = bind(&lock, &nar);
    let mut root = package_root();
    let pin = LockedFlakeBundle::digest(&root).unwrap();
    let plan = sources
        .plan_package(&root, pin, "x86_64-linux", "default")
        .unwrap();
    assert_eq!(plan.args, ["root", "via-library"]);
    assert_eq!(plan.name, "multisource-probe");
    assert_eq!(plan.system, "x86_64-linux");
    assert_eq!(plan.builder, "/never/run/this");
    root.insert("name.nix".into(), r#""changed""#.into());
    assert!(
        sources
            .plan_package(&root, pin, "x86_64-linux", "default")
            .is_err()
    );
    let wrong = root["flake.nix"].replace("team/lib", "team/other");
    root.insert("flake.nix".into(), wrong);
    let pin = LockedFlakeBundle::digest(&root).unwrap();
    assert!(
        sources
            .plan_package(&root, pin, "x86_64-linux", "default")
            .is_err()
    );
}

#[test]
fn missing_imports_cannot_reach_the_root_or_the_parent_of_a_selected_directory() {
    let mut missing = library();
    missing.remove(1);
    let mut parent = library();
    parent[2].1 = file(br#"prefix: prefix + "-" + (import ../name.nix)"#);
    let root = package_root();
    let pin = LockedFlakeBundle::digest(&root).unwrap();
    for (files, hash, reason) in [
        (
            missing,
            "sha256-pz0105PL3lE7Zj+9IYla6uHWcTkFNWaBlJ1WvAidA4g=",
            "missing source file",
        ),
        (
            parent,
            "sha256-YddrRvFu+VAZqStXF5WZCXPLK2sonBe6UDQKU228m3E=",
            "invalid virtual source path",
        ),
    ] {
        let nar = archive(&files);
        let lock = lock(hash).to_string();
        let sources = bind(&lock, &nar);
        sources.check_declarations(&root, pin).unwrap();
        let err = sources
            .plan_package(&root, pin, "x86_64-linux", "default")
            .unwrap_err();
        assert!(err.to_string().contains(reason), "{err}");
    }
}

#[test]
fn raw_imports_and_reads_share_the_verified_selected_directory() {
    let nar = archive(&library());
    let mut lock = lock(PIN);
    lock["nodes"]["child"]["flake"] = json!(false);
    let raw = lock.to_string();
    let sources = bind(&raw, &nar);
    let mut root = package_root();
    let source = root["flake.nix"]
        .replace("inputs.lib.url", "inputs.lib.flake = false; inputs.lib.url")
        .replace(r#"(inputs.alias.read "via")"#,
            r#"((import (inputs.alias + "/read.nix")) "via") (builtins.readFile (inputs.lib.outPath + "/name.nix"))"#);
    let check = |root: &Files| {
        let pin = LockedFlakeBundle::digest(root).unwrap();
        sources.plan_package(root, pin, "x86_64-linux", "default")
    };
    root.insert("flake.nix".into(), source.clone());
    assert_eq!(
        check(&root).unwrap().args,
        ["root", "via-library", r#""library""#]
    );
    root.insert(
        "flake.nix".into(),
        source.replace("/name.nix\"", "/../name.nix\""),
    );
    assert!(check(&root).is_err());
}

#[path = "declarations/hashes.rs"]
mod hashes;

#[test]
fn github_ref_is_bound_to_the_exact_lock_and_selected_subdirectory() {
    let mut root = package_root();
    let flake = root.get_mut("flake.nix").unwrap();
    *flake = flake.replace("team/lib?", "team/lib/release-1?");
    let pin = LockedFlakeBundle::digest(&root).unwrap();
    let mut lock = lock(PIN);
    lock["nodes"]["child"]["original"]["ref"] = json!("release-1");
    let raw = lock.to_string();
    let nar = archive(&library());
    let plan = bind(&raw, &nar)
        .plan_package(&root, pin, "x86_64-linux", "default")
        .unwrap();
    assert_eq!(plan.args, ["root", "via-library"]);

    let changed = raw.replace("release-1", "release-2");
    let archives = BTreeMap::from([("child".into(), nar.as_slice())]);
    assert!(FlakeSources::verify(&changed, digest(&raw), &archives).is_err());
    assert!(
        bind(&changed, &nar)
            .plan_package(&root, pin, "x86_64-linux", "default")
            .is_err()
    );
}
