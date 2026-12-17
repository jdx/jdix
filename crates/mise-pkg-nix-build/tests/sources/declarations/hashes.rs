use super::{Files, PIN, archive, closure, file, library, lock, package, package_root};
use mise_pkg_nix_build::FlakeSources;
use mise_pkg_nix_eval::{Error, verified};
use mise_pkg_store::source::{LargeSource, nar_from_files, nar_hash};
use serde_json::json;
use std::collections::BTreeMap;

// Nix 2.36 path-input oracle for the complete archive, including name.nix
// outside the selected subdirectory. Both raw and flake nodes use this SRI.
const HASH: &str = "sha256-7cxL4ZP5rm4dEPZSvXmZZRrZCYHbRKYKRo0RAEbBadg=";

fn source() -> Vec<u8> {
    let mut entries = library();
    entries[0].1 =
        file(br#"{ outputs = { self }: { narHash = "user"; original = self.narHash; }; }"#);
    archive(&entries)
}

fn query(raw: bool, args: &str) -> Files {
    let mut root = package_root();
    let mut text = root["flake.nix"].replace(r#"(inputs.alias.read "via")"#, args);
    if raw {
        text = text.replace("inputs.lib.url", "inputs.lib.flake = false; inputs.lib.url");
    }
    root.insert("flake.nix".into(), text);
    root
}

#[test]
fn exposes_full_nar_hash_through_aliases_and_preserves_user_outputs() {
    let nar = source();
    let archives = BTreeMap::from([("child".into(), nar.as_slice())]);
    for raw in [false, true] {
        let mut lock = lock(HASH);
        if raw {
            lock["nodes"]["child"]["flake"] = false.into();
        }
        let text = lock.to_string();
        let args =
            r#"inputs.lib.narHash inputs.alias.narHash (builtins.hasAttr "narHash" inputs.lib)"#;
        let mut expected = vec!["root", HASH, HASH, "1"];
        let mut selection = args.to_owned();
        if !raw {
            // sourceInfo overrides an output of the same name, as in Nix.
            selection.push_str(" inputs.lib.outputs.narHash inputs.lib.original");
            expected.extend(["user", HASH]);
        }
        let result = closure(&text, &query(raw, &selection), &archives, "default").unwrap();
        assert_eq!(package(&result)["args"], json!(expected));
        // The rest of call-flake's source metadata for a locked GitHub input.
        let metadata = r#"inputs.lib.sourceInfo.narHash inputs.lib.rev inputs.lib.shortRev
            (inputs.lib.lastModified or 0) inputs.self.narHash"#;
        let result = closure(&text, &query(raw, metadata), &archives, "default").unwrap();
        let args = &package(&result)["args"];
        let rev = "a".repeat(40);
        assert_eq!(args[1], HASH);
        assert_eq!(args[2], rev.as_str());
        assert_eq!(args[3], &rev[..7]);
        assert_eq!(args[4], "0");
        assert!(args[5].as_str().unwrap().starts_with("sha256-"), "{args}");
        assert_ne!(args[5], HASH);
    }
}

#[test]
fn a_verified_archive_for_another_pin_cannot_supply_a_hash() {
    let nar = archive(&library());
    let different = LargeSource::verify(&nar, PIN).unwrap();
    assert_eq!(different.nar_hash(), PIN);
    assert_eq!(different.nar_size(), nar.len());
    let lock = lock(HASH).to_string();
    let files = query(false, "inputs.lib.narHash");
    let mut entries: Vec<(&str, &[u8], bool)> = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_bytes(), false))
        .collect();
    entries.push(("flake.lock", lock.as_bytes(), false));
    let root = nar_from_files(entries).unwrap();
    let root = LargeSource::verify(&root, &nar_hash(&root)).unwrap();
    for key in ["child", "wrong"] {
        let archives = BTreeMap::from([(key.into(), &different)]);
        assert!(matches!(
            verified::flake_closure(&lock, &root, &archives, "x86_64-linux", "default"),
            Err(Error::Inputs(_))
        ));
    }
    let mut changed = source();
    let index = changed
        .windows(7)
        .position(|bytes| bytes == b"outside")
        .unwrap();
    changed[index] = b'X';
    let archives = BTreeMap::from([("child".into(), changed.as_slice())]);
    assert!(FlakeSources::verify(&lock, super::digest(&lock), &archives).is_err());
    assert!(closure(&lock, &files, &archives, "default").is_err());
}
