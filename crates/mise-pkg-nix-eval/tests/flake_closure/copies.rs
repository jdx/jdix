use super::{
    BTreeMap, Error, FlakeClosure, LargeSource, SYSTEM, archive, flake_closure, json, lock,
};

const FLAKE: &str = r#"{
  outputs = { self }:
    let copy = "${./dev}";
        nested = import (copy + "/flake.nix");
    in {
      packages.x86_64-linux.default = derivation {
        name = nested.name;
        system = "x86_64-linux";
        builder = "/nonexistent";
        lexical = nested.lexical;
        copied = copy;
      };
    };
}
"#;

const NESTED: &str = "{ name = import ./name.nix; lexical = toString ./.; }\n";

fn plan(flake: &str, module: &str) -> Result<FlakeClosure, Error> {
    let lock = lock(json!({}), json!({}));
    let root = archive(&[
        ("flake.nix", flake),
        ("flake.lock", &lock),
        ("dev/flake.nix", module),
        ("dev/name.nix", "\"flattened-root\"\n"),
        ("name.nix", "\"unrelated\"\n"),
    ]);
    let source = LargeSource::verify(&root.nar, &root.hash).unwrap();
    flake_closure(&lock, &source, &BTreeMap::new(), SYSTEM, "default")
}

#[test]
fn copied_subdirectory_has_its_own_origin_and_relative_imports() {
    // Nix 2.36.0 derivation show on this synthetic copied-directory flake.
    let result = plan(FLAKE, NESTED).unwrap();
    let root = "/nix/store/9pk2icxlgp7z1dyxyik7bbpk2qmzrgl7-dev";
    assert_eq!(
        result.drv_path,
        "/nix/store/nwib22jjf85dfbqgbqid5fx7wii8rcdb-flattened-root.drv"
    );
    let env = &result.derivations[&result.drv_path].json["env"];
    assert_eq!(env["lexical"], root);
    assert_eq!(env["copied"], root);
    assert!(result.sources.contains(root));
}

#[test]
fn copies_cannot_open_parent_files_or_transfer_authority_to_forged_context() {
    for expr in [
        r#"import (copy + "/../name.nix")"#,
        r#"import (copy + "suffix/name.nix")"#,
        r#"import (builtins.unsafeDiscardStringContext copy + "/name.nix")"#,
        r#"import (builtins.appendContext (builtins.unsafeDiscardStringContext copy) (builtins.getContext copy) + "/name.nix")"#,
        r#"import ("/etc/passwd" + builtins.substring 0 0 copy)"#,
    ] {
        // Register the genuine copy first. Knowledge of its store path and
        // of its public string context still cannot authorize another read.
        let flake = FLAKE.replace(
            "name = nested.name;",
            &format!("name = builtins.seq nested.name ({expr});"),
        );
        assert!(plan(&flake, NESTED).is_err(), "{expr}");
    }
    let escaping = NESTED.replace("./name.nix", "../name.nix");
    assert!(plan(FLAKE, &escaping).is_err());
}
