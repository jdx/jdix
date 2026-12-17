use super::{entry, file, link, tokens};
use mise_pkg_nix_eval::Error;
use mise_pkg_nix_eval::verified::{FlakeClosure, flake_closure};
use mise_pkg_store::source::{LargeSource, nar_hash};
use std::collections::BTreeMap;

const LOCK: &str = r#"{"nodes":{"root":{}},"root":"root","version":7}"#;
const FLAKE: &str = r#"{
  outputs = { self }:
    let root = toString ./.;
        file = "${root}/sub/n";
        text = builtins.unsafeDiscardStringContext file;
    in {
      packages.x86_64-linux.default = derivation {
        name = "lexical";
        system = "x86_64-linux";
        builder = "/nonexistent";
        value = builtins.toJSON [
          (builtins.readFile file)
          (builtins.readFile (toString ./sub + "/n"))
          (builtins.readFile (toString ./alias))
          (builtins.pathExists file)
          (builtins.pathExists "${root}/missing")
          (builtins.hasContext file)
          (builtins.getContext file)
          (text == file)
          (builtins.lessThan text file)
          (builtins.toJSON text == builtins.toJSON file)
        ];
      };
    };
}
"#;

fn evaluate(flake: &str) -> Result<FlakeClosure, Error> {
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    link(&mut nar, "alias", b"sub/n");
    file(&mut nar, "flake.lock", LOCK.as_bytes());
    file(&mut nar, "flake.nix", flake.as_bytes());
    link(&mut nar, "outside", b"../escape");
    file(&mut nar, "plain.nix", b"42");
    entry(&mut nar, "sub", b"directory");
    file(&mut nar, "n", b"proof\n");
    tokens(&mut nar, &[b")", b")", b")"]);
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    flake_closure(LOCK, &source, &BTreeMap::new(), "x86_64-linux", "default")
}

#[test]
fn file_reads_preserve_context_free_string_semantics() {
    // Stock Nix 2.36.0. The lexical strings compare and serialize just
    // like their untagged copies. Reading contributes no source inputs.
    let result = evaluate(FLAKE).unwrap();
    assert_eq!(
        result.drv_path,
        "/nix/store/b7cnnmv8n9hh72awx16nz78z5ni59rpf-lexical.drv"
    );
    let env = &result.derivations[&result.drv_path].json["env"];
    assert_eq!(
        env["value"],
        r#"["proof\n","proof\n","proof\n",true,false,false,{},true,false,true]"#
    );
    assert!(result.sources.is_empty());
}

#[test]
fn lexical_reads_require_an_issued_prefix_and_confined_child() {
    for expr in [
        r#"builtins.readFile text"#,
        r#"builtins.readFile (builtins.fromJSON (builtins.toJSON file))"#,
        r#"builtins.readFile (builtins.substring 0 (-1) file)"#,
        r#"builtins.readFile (builtins.appendContext text (builtins.getContext file))"#,
        r#"builtins.readFile "/etc/passwd""#,
        r#"builtins.readFile (root + "/sub/../plain.nix")"#,
        r#"builtins.readFile (root + "/outside")"#,
        r#"builtins.readFile (root + "-other/plain.nix")"#,
        r#"builtins.readFile (toString ./su + "b/n")"#,
        r#"builtins.readDir root"#,
        r#"import (root + "/plain.nix")"#,
        r#"builtins.pathExists text"#,
        r#"builtins.pathExists (root + "/../sub")"#,
    ] {
        let flake = FLAKE.replace("(builtins.readFile file)", &format!("({expr})"));
        assert!(evaluate(&flake).is_err(), "{expr}");
    }
}
