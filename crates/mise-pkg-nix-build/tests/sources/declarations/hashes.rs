use super::{Files, PIN, archive, bind, file, library, lock, package_root};
use mise_pkg_nix_build::{FlakeSources, LockedFlakeBundle};
use mise_pkg_nix_eval::{Error, verified};
use mise_pkg_store::source::VerifiedSource;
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
    for raw in [false, true] {
        let mut lock = lock(HASH);
        if raw {
            lock["nodes"]["child"]["flake"] = false.into();
        }
        let text = lock.to_string();
        let sources = bind(&text, &nar);
        let args =
            r#"inputs.lib.narHash inputs.alias.narHash (builtins.hasAttr "narHash" inputs.lib)"#;
        let mut expected = vec!["root", HASH, HASH, "1"];
        let mut selection = args.to_owned();
        if !raw {
            selection.push_str(" inputs.lib.outputs.narHash inputs.lib.original");
            expected.extend(["user", HASH]);
        }
        let root = query(raw, &selection);
        let digest = LockedFlakeBundle::digest(&root).unwrap();
        let plan = sources
            .plan_package(&root, digest, "x86_64-linux", "default")
            .unwrap();
        assert_eq!(plan.args, expected);
        for expr in [
            r#"(inputs.self.narHash or "unknown")"#,
            r#"(inputs.lib.sourceInfo.narHash or "unknown")"#,
            r#"(inputs.lib.rev or "unknown")"#,
            r#"(inputs.lib.lastModified or 0)"#,
        ] {
            let invalid = query(raw, expr);
            assert!(
                sources
                    .plan_package(
                        &invalid,
                        LockedFlakeBundle::digest(&invalid).unwrap(),
                        "x86_64-linux",
                        "default"
                    )
                    .is_err(),
                "{expr}"
            );
        }
    }
}

#[test]
fn a_verified_archive_for_another_pin_cannot_supply_a_hash() {
    let nar = archive(&library());
    let different = VerifiedSource::verify(&nar, PIN).unwrap();
    assert_eq!(different.nar_hash(), PIN);
    assert_eq!(different.nar_size(), nar.len());
    let lock = lock(HASH).to_string();
    let root = query(false, "inputs.lib.narHash");
    for key in ["child", "wrong"] {
        let archives = BTreeMap::from([(key.into(), &different)]);
        assert!(matches!(
            verified::plan_package(&root, &lock, &archives, "x86_64-linux", "default"),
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
}
