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
    entry(&mut nar, "absolute", b"directory");
    link(&mut nar, "default.nix", b"/etc/passwd");
    tokens(&mut nar, &[b")", b")"]);
    link(&mut nar, "alias", b"sub/n");
    entry(&mut nar, "bad", b"directory");
    link(&mut nar, "default.nix", b"../../ok/number.nix");
    tokens(&mut nar, &[b")", b")"]);
    file(&mut nar, "flake.lock", LOCK.as_bytes());
    file(&mut nar, "flake.nix", flake.as_bytes());
    entry(&mut nar, "ok", b"directory");
    file(&mut nar, "body.nix", b"import ./number.nix");
    link(&mut nar, "default.nix", b"body.nix");
    file(&mut nar, "number.nix", b"42");
    tokens(&mut nar, &[b")", b")"]);
    link(&mut nar, "outside", b"../outside");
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
        r#"import (builtins.unsafeDiscardStringContext root + "/plain.nix")"#,
        r#"builtins.pathExists text"#,
        r#"builtins.pathExists (root + "/../sub")"#,
    ] {
        let flake = FLAKE.replace("(builtins.readFile file)", &format!("({expr})"));
        assert!(evaluate(&flake).is_err(), "{expr}");
    }
}

const IMPORTS: &str = r#"{
  outputs = { self }:
    let root = toString ./.;
        dir = "${root}/ok";
    in {
      packages.x86_64-linux.default = derivation {
        name = "lexical-import";
        system = "x86_64-linux";
        builder = "/nonexistent";
        value = builtins.toJSON [
          (import dir)
          (import (toString ./ok))
          (import "${dir}/body.nix")
          (import (dir + "/number.nix"))
        ];
      };
    };
}
"#;

#[test]
fn lexical_imports_confine_default_modules_and_relative_imports() {
    // Stock Nix 2.36.0 resolves a confined default.nix symlink and a
    // relative import in the target module.
    let result = evaluate(IMPORTS).unwrap();
    assert_eq!(
        result.drv_path,
        "/nix/store/83slb8y5qdij5sshr749kfxcapq8y9l0-lexical-import.drv"
    );
    let env = &result.derivations[&result.drv_path].json["env"];
    assert_eq!(env["value"], "[42,42,42,42]");
    for path in [
        r#"(root + "/absolute")"#,
        r#"(root + "/bad")"#,
        r#"(root + "/outside")"#,
        r#"(dir + "/../ok")"#,
        r#"(dir + "/./number.nix")"#,
        r#"(root + "-other/ok")"#,
        r#"(builtins.unsafeDiscardStringContext dir)"#,
        r#"(builtins.fromJSON (builtins.toJSON dir))"#,
        r#"(builtins.appendContext (builtins.unsafeDiscardStringContext dir) (builtins.getContext dir))"#,
        r#""/etc/passwd""#,
    ] {
        let flake = IMPORTS.replace("(import dir)", &format!("(import {path})"));
        assert!(evaluate(&flake).is_err(), "{path}");
    }
}

// Nix 2.36 canonicalizes a store path string before reading it, so `.`
// components inside an issued copy are harmless. naersk reads its Cargo
// manifests with `readDir "${root}/."` and `"${root}/./${name}"`.
#[test]
fn copied_paths_ignore_dot_components() {
    let values = r#"value = builtins.toJSON [
          (builtins.readFile "${./sub}/./n")
          (builtins.readFile "${./.}/./sub/./n")
          (builtins.attrNames (builtins.readDir "${./sub}/."))
          (builtins.readFileType "${./.}/sub/.")
          (builtins.pathExists "${./sub}/./missing")
          (import "${./ok}/.")
        ];"#;
    let flake = FLAKE.replace(
        &FLAKE[FLAKE.find("value =").unwrap()..FLAKE.find("};\n    };").unwrap()],
        &format!("{values}\n      "),
    );
    let result = evaluate(&flake).unwrap();
    let env = &result.derivations[&result.drv_path].json["env"];
    assert_eq!(
        env["value"],
        r#"["proof\n","proof\n",["n"],"directory",false,42]"#
    );
    for path in [
        r#""${./sub}/./../plain.nix""#,
        r#""${./sub}/.//n""#,
        r#"builtins.unsafeDiscardStringContext "${./sub}/./n""#,
    ] {
        let flake = flake.replace(r#""${./sub}/./n""#, path);
        assert!(evaluate(&flake).is_err(), "{path}");
    }
    // An empty component never collapses to the copy root, for subpath and
    // whole-root copies alike, even where a directory query on the root
    // itself would succeed.
    for (path, valid) in [
        (r#""${./sub}/./""#, false),
        (r#""${./sub}/.//.""#, false),
        (r#""${./sub}/.""#, true),
        (r#""${./.}/./""#, false),
        (r#""${./.}/.""#, true),
    ] {
        let flake = flake.replace(r#""${./sub}/.""#, path);
        assert_eq!(evaluate(&flake).is_ok(), valid, "{path}");
    }
}
