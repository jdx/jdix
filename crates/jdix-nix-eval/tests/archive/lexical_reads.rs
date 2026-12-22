use super::{entry, file, link, tokens};
use jdix_nix_eval::Error;
use jdix_nix_eval::verified::{FlakeClosure, flake_closure};
use jdix_store::source::{LargeSource, nar_hash};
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
        r#"builtins.readFile (builtins.fromJSON (builtins.toJSON file))"#,
        r#"builtins.readFile (builtins.substring 0 (-1) file)"#,
        r#"builtins.readFile "/etc/passwd""#,
        r#"builtins.readFile (root + "/outside")"#,
        r#"builtins.readFile (root + "-other/plain.nix")"#,
        r#"builtins.readFile (toString ./su + "b/n")"#,
        r#"builtins.readDir (root + "/sub/../..")"#,
        r#"builtins.readFileType (root + "-other")"#,
        r#"builtins.pathExists (root + "/../sub")"#,
    ] {
        let flake = FLAKE.replace("(builtins.readFile file)", &format!("({expr})"));
        assert!(evaluate(&flake).is_err(), "{expr}");
    }
}

// Stock Nix 2.36.0 lists directories and reads file types through the
// same lexical strings. numtide/devshell walks its modules with
// `builtins.readDir "${toString ./extra}/${name}"`. readDir follows a final
// symlink; readFileType reports the entry itself and rejects a symlink
// ancestor. crane's `findCargoFiles` recurses through
// `unsafeDiscardStringContext (toString dir + "/${name}")`, which keeps the
// same text and so the same authority.
#[test]
fn lexical_directory_queries_match_paths() {
    let values = r#"value = builtins.toJSON [
          (builtins.readDir "${root}/sub")
          (builtins.attrNames (builtins.readDir root))
          (builtins.readDir (toString ./ok))
          (builtins.readFileType file)
          (builtins.readFileType root)
          (builtins.readFileType "${root}/alias")
          (builtins.readFileType (toString ./outside))
          (builtins.readDir (builtins.unsafeDiscardStringContext "${root}/sub"))
          (builtins.readFile text)
          (builtins.pathExists text)
          (import (builtins.unsafeDiscardStringContext "${root}/ok"))
          (builtins.readFile (root + "/sub//n"))
          (builtins.readDir (root + "/sub/"))
          (builtins.readDir (builtins.dirOf (toString ./sub/n)))
          (builtins.attrNames (builtins.readDir (builtins.dirOf (toString (./. + "/sub/")))))
          (builtins.readDir (builtins.dirOf (builtins.dirOf (toString ./sub/n))) ? sub)
        ];"#;
    let flake = FLAKE.replace(
        &FLAKE[FLAKE.find("value =").unwrap()..FLAKE.find("};\n    };").unwrap()],
        &format!("{values}\n      "),
    );
    let result = evaluate(&flake).unwrap();
    let env = &result.derivations[&result.drv_path].json["env"];
    assert_eq!(
        env["value"],
        concat!(
            r#"[{"n":"regular"},["absolute","alias","bad","flake.lock","flake.nix","ok","outside","plain.nix","sub"],"#,
            r#"{"body.nix":"regular","default.nix":"symlink","number.nix":"regular"},"#,
            r#""regular","directory","symlink","symlink",{"n":"regular"},"proof\n",true,42,"proof\n",{"n":"regular"},"#,
            r#"{"n":"regular"},["absolute","alias","bad","flake.lock","flake.nix","ok","outside","plain.nix","sub"],true]"#
        )
    );
    assert!(result.sources.is_empty());
    for expr in [
        r#"builtins.readDir "${root}/missing""#,
        r#"builtins.readDir file"#,
        r#"builtins.readDir (root + "/outside")"#,
        r#"builtins.readFileType "${root}/alias/n""#,
        // Above the tree is the store directory itself.
        r#"builtins.readDir (builtins.dirOf (toString ./.))"#,
        r#"builtins.readDir (builtins.dirOf (builtins.dirOf (toString ./sub)))"#,
    ] {
        let broken = flake.replace(r#"(builtins.readDir "${root}/sub")"#, &format!("({expr})"));
        assert!(evaluate(&broken).is_err(), "{expr}");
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
          (import (dir + "/../ok"))
          (import (dir + "/./number.nix"))
          (import "${root}/sub/../ok/body.nix")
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
        "/nix/store/bs2jhx4y0qw95b93jl5zsv57kpfwmsxr-lexical-import.drv"
    );
    let env = &result.derivations[&result.drv_path].json["env"];
    assert_eq!(env["value"], "[42,42,42,42,42,42,42]");
    for path in [
        r#"(root + "/absolute")"#,
        r#"(root + "/bad")"#,
        r#"(root + "/outside")"#,
        r#"(root + "-other/ok")"#,
        r#"(builtins.fromJSON (builtins.toJSON dir))"#,
        r#""/etc/passwd""#,
    ] {
        let flake = IMPORTS.replace("(import dir)", &format!("(import {path})"));
        assert!(evaluate(&flake).is_err(), "{path}");
    }
}

// Stock Nix 2.36 resolves `.`, `..` and empty components of a store path
// string lexically before reading it. naersk reads its Cargo manifests with
// `readDir "${root}/."` and `"${root}/./${name}"`; blueprint, given a
// prefix "nix/", reads `"${self}/nix/" + "/packages"`.
#[test]
fn copied_paths_resolve_lexical_components() {
    let values = r#"value = builtins.toJSON [
          (builtins.readFile "${./sub}/./n")
          (builtins.readFile "${./.}/./sub/./n")
          (builtins.attrNames (builtins.readDir "${./sub}/."))
          (builtins.readFileType "${./.}/sub/.")
          (builtins.pathExists "${./sub}/./missing")
          (import "${./ok}/.")
          (builtins.readFile "${./sub}/.//n")
          (builtins.readFile ("${./.}/sub/" + "/n"))
          (builtins.readFile "${./.}/ok/../sub/n")
          (builtins.attrNames (builtins.readDir "${./sub}/./"))
          (builtins.attrNames (builtins.readDir "${./.}//sub//"))
          (builtins.readFileType "${./.}/./")
          (builtins.readFile (builtins.unsafeDiscardStringContext "${./sub}/./n"))
        ];"#;
    let flake = FLAKE.replace(
        &FLAKE[FLAKE.find("value =").unwrap()..FLAKE.find("};\n    };").unwrap()],
        &format!("{values}\n      "),
    );
    let result = evaluate(&flake).unwrap();
    let env = &result.derivations[&result.drv_path].json["env"];
    assert_eq!(
        env["value"],
        concat!(
            r#"["proof\n","proof\n",["n"],"directory",false,42,"#,
            r#""proof\n","proof\n","proof\n",["n"],["n"],"directory","proof\n"]"#
        )
    );
    // A parent component never leaves the copy.
    for path in [
        r#""${./sub}/./../plain.nix""#,
        r#""${./sub}/..""#,
        r#""${./.}/sub/../..""#,
        r#""${./ok}//../plain.nix""#,
    ] {
        let flake = flake.replace(r#""${./sub}/./n""#, path);
        assert!(evaluate(&flake).is_err(), "{path}");
    }
}

// crane's source helpers, on a `builtins.path` copy with its own name:
// `findCargoFiles` lists directories through `unsafeDiscardStringContext
// (toString dir + "/${name}")`, `vendorCargoDeps` checks
// `src + "/Cargo.lock"`, and `mkDummySrc` reads `cargoToml + "/../src"`.
// Stock Nix 2.36.0 gives these values for the same tree.
#[test]
fn named_path_copies_read_like_crane_sources() {
    let values = r#"value = let
          src = builtins.path { name = "crate-src"; path = ./.; };
          plain = builtins.path { path = ./ok; };
          discard = builtins.unsafeDiscardStringContext;
          sub = discard ((toString src) + "/sub");
          file = discard ((toString src) + "/sub/n");
        in builtins.toJSON [
          (builtins.attrNames (builtins.readDir src))
          (builtins.readDir sub)
          (builtins.pathExists (src + "/sub/n"))
          (builtins.pathExists (src + "/missing"))
          (builtins.readFile (src + "/sub/n"))
          (builtins.readDir (file + "/../."))
          (builtins.readFileType (file + "/../../ok"))
          (builtins.readDir plain)
          (builtins.readFile "${discard (toString plain)}/number.nix")
        ];"#;
    let flake = FLAKE.replace(
        &FLAKE[FLAKE.find("value =").unwrap()..FLAKE.find("};\n    };").unwrap()],
        &format!("{values}\n      "),
    );
    let result = evaluate(&flake).unwrap();
    let env = &result.derivations[&result.drv_path].json["env"];
    assert_eq!(
        env["value"],
        concat!(
            r#"[["absolute","alias","bad","flake.lock","flake.nix","ok","outside","plain.nix","sub"],"#,
            r#"{"n":"regular"},true,false,"proof\n",{"n":"regular"},"directory","#,
            r#"{"body.nix":"regular","default.nix":"symlink","number.nix":"regular"},"42"]"#
        )
    );
    // A copy's text grants nothing outside it, and plain text nothing at all.
    for expr in [
        r#"builtins.readDir (file + "/../../..")"#,
        r#"builtins.readDir (discard (toString src) + "/..")"#,
        r#"builtins.readFile (builtins.replaceStrings ["crate-src"] ["source"] file)"#,
        r#"builtins.readDir (builtins.substring 0 (builtins.stringLength sub) sub)"#,
    ] {
        let broken = flake.replace("(builtins.readDir sub)", &format!("({expr})"));
        assert!(evaluate(&broken).is_err(), "{expr}");
    }
}

// Stock Nix 2.36.0. An absolute path spelled with an interpolated string
// is inert, like the literal it spells, until a source path absorbs it.
// nixos-unified lists its modules with `readDir (root + /${dir})`.
#[test]
fn interpolated_absolute_paths_extend_a_source_path() {
    let values = r#"value = builtins.toJSON [
          (toString /${"sub"})
          (toString /${"/a/../b//c/"})
          (toString /${""})
          (toString /${"x"}/${"y"})
          (builtins.typeOf /${"sub"})
          (builtins.readDir (./. + /${"sub"}))
          (map (fn: import "${./.}/ok/${fn}") (builtins.filter (n: n != "default.nix") (builtins.attrNames (builtins.readDir (./. + /${"ok"})))))
        ];"#;
    let flake = FLAKE.replace(
        &FLAKE[FLAKE.find("value =").unwrap()..FLAKE.find("};\n    };").unwrap()],
        &format!("{values}\n      "),
    );
    let result = evaluate(&flake).unwrap();
    let env = &result.derivations[&result.drv_path].json["env"];
    assert_eq!(
        env["value"],
        r#"["/sub","/b/c","/","/x/y","path",{"n":"regular"},[42,42]]"#
    );
    for expr in [
        r#"builtins.readDir /${"sub"}"#,
        r#"builtins.readDir /${builtins.unsafeDiscardStringContext (toString ./.)}"#,
        r#"builtins.readFile (./. + /${"outside"})"#,
        // The length limit applies whether or not another fragment follows.
        r#"toString /${builtins.concatStringsSep "" (builtins.genList (_: "x") 4096)}"#,
        r#"toString /${builtins.concatStringsSep "" (builtins.genList (_: "x") 4096)}${""}"#,
    ] {
        let broken = flake.replace(r#"(toString /${"sub"})"#, &format!("({expr})"));
        assert!(evaluate(&broken).is_err(), "{expr}");
    }
}

// Stock Nix 2.36.0. A set plus an absolute path literal coerces the set
// through outPath, appends the literal's text and keeps the source in the
// result's context. haskell-template imports
// `inputs.git-hooks + /flake-module.nix` from a `flake = false` input.
#[test]
fn a_set_plus_an_absolute_literal_names_a_file_in_its_source() {
    let values = r#"value = builtins.toJSON [
          (builtins.typeOf (self + /sub/n))
          (builtins.readFile (self + /sub/n))
          (import (self + /plain.nix))
          (self + /sub/n == "${self}/sub/n")
          (builtins.getContext (self + /sub/n) == builtins.getContext self.outPath)
        ];"#;
    let flake = FLAKE.replace(
        &FLAKE[FLAKE.find("value =").unwrap()..FLAKE.find("};\n    };").unwrap()],
        &format!("{values}\n      "),
    );
    let result = evaluate(&flake).unwrap();
    let env = &result.derivations[&result.drv_path].json["env"];
    assert_eq!(env["value"], r#"["string","proof\n",42,true,true]"#);
    let broken = flake.replace("(import (self + /plain.nix))", "(import (self + /outside))");
    assert!(evaluate(&broken).is_err());
}

// Stock Nix 2.36.0 drops a trailing slash, even after a file name.
#[test]
fn a_trailing_slash_names_the_path_itself() {
    let values = r#"value = builtins.toJSON [
          (builtins.baseNameOf (./sub + "/"))
          (builtins.readDir (./sub + "/"))
          (builtins.baseNameOf (./sub + "/" + "n"))
          (builtins.readDir ./sub/${""})
          (builtins.readDir ((toString ./sub) + "/"))
          (builtins.readFile ((toString ./sub) + "/n/"))
          (builtins.readDir (./. + "/") ? sub)
        ];"#;
    let flake = FLAKE.replace(
        &FLAKE[FLAKE.find("value =").unwrap()..FLAKE.find("};\n    };").unwrap()],
        &format!("{values}\n      "),
    );
    let result = evaluate(&flake).unwrap();
    let env = &result.derivations[&result.drv_path].json["env"];
    assert_eq!(
        env["value"],
        r#"["sub",{"n":"regular"},"subn",{"n":"regular"},{"n":"regular"},"proof\n",true]"#
    );
}

// Stock Nix 2.36.0. A set whose `outPath` is a relative path literal starts
// `+` concatenation with that path (as in flake-compat.nix:232's
// `import (sourceInfo + (if subdir != "" then "/" else "") + subdir + "/flake.nix")`).
#[test]
fn a_set_with_a_path_outpath_keeps_its_origin_when_concatenated() {
    let values = r#"value = builtins.toJSON [
          (import ({ outPath = ./.; } + "" + "" + "/plain.nix"))
          (import ({ outPath = ./.; } + "/" + "ok" + "/default.nix"))
          (builtins.readFile ({ outPath = ./sub; } + "/n"))
          (builtins.getContext ({ outPath = ./.; } + "/plain.nix"))
        ];"#;
    let flake = FLAKE.replace(
        &FLAKE[FLAKE.find("value =").unwrap()..FLAKE.find("};\n    };").unwrap()],
        &format!("{values}\n      "),
    );
    let result = evaluate(&flake).unwrap();
    let env = &result.derivations[&result.drv_path].json["env"];
    assert_eq!(env["value"], r#"[42,42,"proof\n",{}]"#);
    for bad in [
        r#"import ({ outPath = ./.; } + "/../plain.nix")"#,
        r#"import ({ outPath = ./.; } + "/outside")"#,
        r#"import ({ outPath = "/nix/store/00000000000000000000000000000000-source"; } + "/plain.nix")"#,
    ] {
        let broken = flake.replace(
            r#"(import ({ outPath = ./.; } + "" + "" + "/plain.nix"))"#,
            &format!("({bad})"),
        );
        assert!(evaluate(&broken).is_err(), "{bad}");
    }
}

#[test]
fn lexical_path_exists_with_trailing_dot_requires_a_directory() {
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    link(&mut nar, "dangling", b"absent");
    link(&mut nar, "dirlink", b"sub");
    link(&mut nar, "filelink", b"sub/n");
    file(&mut nar, "flake.lock", LOCK.as_bytes());
    let flake = r#"{
  outputs = { self }:
    let root = toString ./.;
    in {
      packages.x86_64-linux.default = derivation {
        name = "trailing-dot";
        system = "x86_64-linux";
        builder = "/nonexistent";
        value = builtins.toJSON [
          (builtins.pathExists "${root}/.")
          (builtins.pathExists "${root}/sub/.")
          (builtins.pathExists "${root}/dirlink/.")
          (builtins.pathExists "${root}/sub/n/.")
          (builtins.pathExists "${root}/filelink/.")
          (builtins.pathExists "${root}/dangling/.")
          (builtins.pathExists "${root}/dangling")
        ];
      };
    };
}
"#;
    file(&mut nar, "flake.nix", flake.as_bytes());
    entry(&mut nar, "sub", b"directory");
    file(&mut nar, "n", b"proof\n");
    tokens(&mut nar, &[b")", b")", b")"]);
    let source = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
    let result = flake_closure(LOCK, &source, &BTreeMap::new(), "x86_64-linux", "default").unwrap();
    let env = &result.derivations[&result.drv_path].json["env"];
    assert_eq!(env["value"], "[true,true,true,false,false,false,true]");
}

// Stock Nix 2.36.0. `/. + text` names the same entry as the text, so
// interpolating it copies that entry under its own name. The copy's context
// is its own path, not the source of the text. A copied root keeps its whole
// store name after the new hash.
#[test]
fn the_root_plus_an_issued_string_names_the_same_source_path() {
    let values = r#"value = let
          discard = builtins.unsafeDiscardStringContext;
          copy = builtins.path { name = "copy"; path = ./.; };
          at = suffix: /. + discard "${copy}${suffix}";
        in builtins.toJSON [
          ("${at "/sub"}" == "${./sub}")
          (builtins.getContext "${at "/sub"}" == builtins.getContext "${./sub}")
          ("${at "/sub/n"}" == "${./sub/n}")
          ("${at "/sub/"}" == "${./sub}")
          ("${at "/ok/../sub"}" == "${./sub}")
          ("${at "/su" + "b"}" == "${./sub}")
          ("${/. + toString ./sub}" == "${./sub}")
          (toString (at "/sub") == discard "${copy}/sub")
          ("${at ""}" == builtins.path { path = ./.; name = baseNameOf (discard copy); })
          ("${/. + toString ./.}" == "${./.}")
          (builtins.typeOf (at "/sub"))
          (builtins.readDir (at "/sub"))
          (import (at "/ok"))
          (builtins.pathExists (at "/missing"))
          (at "/sub" == at "/sub")
        ];"#;
    let flake = FLAKE.replace(
        &FLAKE[FLAKE.find("value =").unwrap()..FLAKE.find("};\n    };").unwrap()],
        &format!("{values}\n      "),
    );
    let result = evaluate(&flake).unwrap();
    let env = &result.derivations[&result.drv_path].json["env"];
    assert_eq!(
        env["value"],
        concat!(
            "[true,true,true,true,true,true,true,true,true,true,",
            r#""path",{"n":"regular"},42,false,true]"#
        )
    );
    // Text that leaves the copy, or that was only spelled out, stays inert.
    for expr in [
        r#""${at "/missing"}""#,
        r#""${at "-other"}""#,
        r#""${at "/../x"}""#,
        r#""${/. + "/etc/passwd"}""#,
        r#""${/. + "/nix" + builtins.substring 4 999 (discard "${copy}/sub")}""#,
        r#"/. + "${copy}/sub""#,
    ] {
        let broken = flake.replace(r#"(builtins.typeOf (at "/sub"))"#, &format!("({expr})"));
        assert!(evaluate(&broken).is_err(), "{expr}");
    }
}
