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

#[test]
fn absolute_option_paths_are_lexical_and_cannot_open_files() {
    let test = |expr: &str| {
        let flake = FLAKE.replace("name = nested.name;", &format!("name = {expr};"));
        plan(&flake, NESTED)
    };
    let result = test(
        r#"let
        p = /. + builtins.unsafeDiscardStringContext "/opt//app/../tool";
        q = /. + toString ./dev/name.nix;
      in if builtins.isPath p && toString p == "/opt/tool"
          && baseNameOf p == "tool" && dirOf (dirOf p) == /.
          && !(builtins.hasContext (toString p)) && q == ./dev/name.nix
          then "lexical" else throw "incorrect path""#,
    )
    .unwrap();
    assert!(result.drv_path.ends_with("-lexical.drv"));
    for path in [
        r#""/etc/hosts""#,
        r#"toString ./dev/name.nix + "/../../../etc/hosts""#,
        r#""/nix/store/" + baseNameOf copy"#,
        r#""${copy}-other/name.nix""#,
        r#"builtins.unsafeDiscardStringContext copy + "-other""#,
    ] {
        for action in [
            "import p",
            "builtins.readFile p",
            "builtins.readDir p",
            "builtins.path {path = p;}",
            r#""${p}""#,
        ] {
            let expr = format!(r#"let p = /. + ({path}); in builtins.seq ({action}) "bad""#);
            assert!(test(&expr).is_err(), "{expr}");
        }
    }
    // Text issued for a verified source still names it, as in Nix 2.36.0.
    // A copy of a root adds that root's whole name to the new hash.
    let result = test(
        r#"let
        file = /. + toString ./dev/name.nix;
        dir = /. + builtins.unsafeDiscardStringContext copy;
      in if import file == "flattened-root" && import (dir + "/name.nix") == import file
          && builtins.pathExists dir && (builtins.readDir dir)."name.nix" == "regular"
          && "${file}" == "${./dev/name.nix}" && "${dir + "/name.nix"}" == "${file}"
          && "${dir}" != copy
          && "${dir}" == builtins.path { path = ./dev; name = baseNameOf (toString dir); }
          then "issued" else throw "incorrect path""#,
    )
    .unwrap();
    assert!(result.drv_path.ends_with("-issued.drv"));
    let result = test(
        r#"let p = /. + "/etc/hosts";
      in if builtins.pathExists p then throw "exists" else "lexical""#,
    )
    .unwrap();
    assert!(result.drv_path.ends_with("-lexical.drv"));
}

// Stock Nix 2.36.0. `unsafeDiscardStringContext` copies a path to coerce it,
// and its text still names that copy. opam-nix calls it with `./.` and then
// copies the path the text spells.
#[test]
fn text_of_a_path_coerced_without_context_names_its_copy() {
    let test = |expr: &str| {
        let flake = FLAKE.replace("name = nested.name;", &format!("name = {expr};"));
        plan(&flake, NESTED)
    };
    let result = test(
        r#"let
        discard = builtins.unsafeDiscardStringContext;
        named = path: name: "${builtins.path { inherit path name; }}";
        root = /. + discard ./.;
        set = /. + discard { outPath = ./.; };
        dir = /. + discard ./dev;
      in if toString root == "${./.}" && toString dir == "${./dev}"
          && discard ./. == "${./.}" && !(builtins.hasContext (discard ./.))
          && "${root}" == named ./. (baseNameOf (toString root))
          && "${set}" == "${root}"
          && "${dir}" == named ./dev (baseNameOf (toString dir))
          && "${root + "/dev"}" == "${./dev}"
          && builtins.attrNames (builtins.readDir root)
            == builtins.attrNames (builtins.readDir ./.)
          && import (dir + "/name.nix") == "flattened-root"
          && builtins.readFile (discard ./dev + "/name.nix")
            == builtins.readFile ./dev/name.nix
          && !(builtins.pathExists (root + "/missing"))
          then "copied" else throw "incorrect path""#,
    )
    .unwrap();
    assert!(result.drv_path.ends_with("-copied.drv"));
    for expr in [
        r#""${/. + (builtins.unsafeDiscardStringContext ./. + "-other")}""#,
        r#""${/. + (builtins.unsafeDiscardStringContext ./dev + "/../name.nix")}""#,
    ] {
        assert!(test(expr).is_err(), "{expr}");
    }
}

// Stock Nix 2.36.0, also when the store directory has entries with these
// names. A store hash covers the name, so no store object has a copy's hash
// under another name. zig2nix looks for `"${./build.zig.zon}2json-lock"`.
#[test]
fn path_exists_reports_a_renamed_copy_as_missing() {
    let test = |expr: &str| {
        let flake = FLAKE.replace("name = nested.name;", &format!("name = {expr};"));
        plan(&flake, NESTED)
    };
    let result = test(
        r#"let
        file = "${./name.nix}";
        dir = "${./dev}";
        empty = builtins.substring 0 0;
        renamed = builtins.replaceStrings [ "name.nix" ] [ "other.nix" ] file;
      in if builtins.any builtins.pathExists [
          "${file}2json-lock" "${file}2json-lock/sub" "${file}2json-lock/"
          "${dir}-x" "${dir}-x/name.nix" "${./.}-x" "${self}-x" (self.outPath + "-x/name.nix")
          "${file}/../${baseNameOf file}-x" "${file}-x${empty dir}" renamed
        ] then throw "exists" else "missing""#,
    )
    .unwrap();
    assert!(result.drv_path.ends_with("-missing.drv"));
    // Other names with a store hash stay refused: this evaluation has not
    // shown whether such a path exists.
    for path in [
        r#""/nix/store/00000000000000000000000000000000-x""#,
        r#""/nix/store/00000000000000000000000000000000-x" + builtins.substring 0 0 copy"#,
        r#"builtins.unsafeDiscardStringContext "${./name.nix}" + "-x""#,
        r#"builtins.appendContext (builtins.unsafeDiscardStringContext copy)
          (builtins.getContext copy) + "-x""#,
        r#""${builtins.toFile "name.nix" "x"}-x""#,
    ] {
        let error = test(&format!(
            r#"if builtins.pathExists ({path}) then "a" else "b""#
        ))
        .err()
        .unwrap();
        assert_eq!(
            error.root(),
            &Error::Unsupported("pathExists on a store path string"),
            "{path}"
        );
    }
    // Only pathExists has an answer for a missing entry.
    for op in ["import", "builtins.readFile", "builtins.readDir"] {
        assert!(
            test(&format!(
                r#"builtins.seq ({op} "${{./name.nix}}-x") "exists""#
            ))
            .is_err(),
            "{op}"
        );
    }
}

// Stock Nix 2.36.0. The `/` that `dirOf` reaches from a source path is the
// same path as `/.`, so issued text added to it names the text's own source.
#[test]
fn the_ancestor_root_plus_an_issued_string_names_its_source() {
    let test = |expr: &str| {
        let flake = FLAKE.replace("name = nested.name;", &format!("name = {expr};"));
        plan(&flake, NESTED)
    };
    let result = test(
        r#"let
        up = builtins.dirOf;
        slash = up (up (up ./.));
        discard = builtins.unsafeDiscardStringContext;
        dir = slash + discard copy;
      in if slash == /. && toString dir == discard copy
          && import (dir + "/name.nix") == "flattened-root"
          && builtins.readDir dir == builtins.readDir copy
          && "${dir}" == "${/. + discard copy}"
          && "${slash + discard "${copy}/name.nix"}" == "${./dev/name.nix}"
          && slash + toString ./. == ./.
          && slash + toString ./dev == ./dev
          then "joined" else throw "incorrect path""#,
    )
    .unwrap();
    assert!(result.drv_path.ends_with("-joined.drv"));
    // Any other text stays inert.
    for text in [
        r#""/etc/hosts""#,
        r#""/nix/store/" + baseNameOf copy"#,
        r#"builtins.unsafeDiscardStringContext copy + "-other""#,
        r#"builtins.unsafeDiscardStringContext copy + "/../x""#,
    ] {
        let expr = format!(
            r#"let p = dirOf (dirOf (dirOf ./.)) + ({text}); in builtins.seq (builtins.readDir p) "bad""#
        );
        assert!(test(&expr).is_err(), "{expr}");
    }
}

#[test]
fn typed_ancestors_join_lexically_as_in_nix_2_36() {
    // dirOf of an archive root keeps that root as its origin here. Joins
    // from it are lexical and inert, except one that spells the root.
    let flake = FLAKE.replace(
        "name = nested.name;",
        r#"name = let store = dirOf ./.; root = dirOf store; in
          if toString (store + "lib/n") == "/nix/storelib/n"
            && toString (root + "/etc/../opt") == "/nix/opt"
            && builtins.isPath (store + "/unverified")
            && store + ("/" + baseNameOf ./.) == ./.
            && (builtins.readDir (store + ("/" + baseNameOf ./.))).dev == "directory"
            && toString (store + "/" + baseNameOf ./.) == "/nix/store" + baseNameOf ./.
            && (builtins.readDir (root + "/store" + ("/" + baseNameOf ./.))).dev == "directory"
          then "joined" else throw "incorrect join";"#,
    );
    let result = plan(&flake, NESTED).unwrap();
    assert!(result.drv_path.ends_with("-joined.drv"));
    for expr in [
        r#"builtins.readFile (dirOf ./. + "/unverified")"#,
        r#"import (dirOf (dirOf ./.) + "/etc/passwd")"#,
    ] {
        let flake = FLAKE.replace(
            "name = nested.name;",
            &format!(r#"name = builtins.seq ({expr}) "bad";"#),
        );
        assert!(plan(&flake, NESTED).is_err(), "{expr}");
    }
}

#[test]
fn fileset_can_reconstruct_its_own_archive_from_typed_ancestors() {
    // lib.path.splitRoot walks to /, then lib.path.append reconstructs
    // the common base (or a confined descendant under that same root)
    // before lib.fileset enumerates its files.
    let rebuilt = r#"let
        root = dirOf (dirOf (dirOf (dirOf ./dev)));
        base = root + ("/." + toString ./.);
        dev = dirOf (dirOf (dirOf ./.)) + (toString ./. + "/dev");
    in if (builtins.readDir base).dev == "directory"
          && (builtins.readDir dev)."name.nix" == "regular"
          && import (dev + "/name.nix") == import (base + "/dev/name.nix")
       then import (base + "/dev/name.nix")
       else throw "missing directory""#;
    let flake = FLAKE.replace("nested.name", &format!("({rebuilt})"));
    let result = plan(&flake, NESTED).unwrap();
    assert!(result.drv_path.ends_with("-flattened-root.drv"));
}

#[test]
fn a_parent_join_can_return_to_its_own_archive_only() {
    let test = |expr: &str| plan(&FLAKE.replace("nested.name", &format!("({expr})")), NESTED);
    // Nix 2.36.0 reads through the parent when the name is the source's own.
    let name = "${baseNameOf (toString ./.)}";
    for expr in [
        format!(r#"import (./. + "/../{name}/dev/name.nix")"#),
        format!(r#"import (./dev + "/../.." + "/{name}/dev/name.nix")"#),
    ] {
        let result = test(&expr).unwrap();
        assert!(result.drv_path.ends_with("-flattened-root.drv"), "{expr}");
    }
    // The path limit counts only the part below the root, so a join through
    // the parent can still read the longest path.
    let long = format!("{0}/{0}/name.nix", "a".repeat(240));
    let flake = FLAKE.replace(
        "nested.name",
        &format!(r#"(import (./. + ("/../{name}" + "/{long}")))"#),
    );
    let lock = lock(json!({}), json!({}));
    let root = archive(&[
        ("flake.nix", &flake),
        ("flake.lock", &lock),
        ("dev/flake.nix", NESTED),
        ("dev/name.nix", "\"unrelated\"\n"),
        (&long, "\"long\"\n"),
    ]);
    let source = LargeSource::verify(&root.nar, &root.hash).unwrap();
    let result = flake_closure(&lock, &source, &BTreeMap::new(), SYSTEM, "default").unwrap();
    assert!(result.drv_path.ends_with("-long.drv"));
    for expr in [
        format!(r#"import (./. + "/../{name}-other/dev/name.nix")"#),
        r#"builtins.seq nested.name (import (./. + "/../${baseNameOf (builtins.unsafeDiscardStringContext copy)}/name.nix"))"#.into(),
        format!(r#"import (./. + "/../{name}/../../../etc/passwd")"#),
    ] {
        let err = test(&expr).expect_err("forged path was readable");
        assert!(
            matches!(
                err.root(),
                Error::InvalidSourcePath
                    | Error::Unsupported(
                        "expected an archive path" | "import requires a relative path value"
                    )
            ),
            "{expr} gave {err:?}"
        );
    }
}

#[test]
fn ancestor_reconstruction_cannot_switch_archives_or_read_from_literal_root() {
    for invalid in [
        r#"(/. + ("/." + toString ./.))"#,
        r#"(dirOf (dirOf (dirOf ./.)) + ("/." + nested.lexical))"#,
        r#"(dirOf (dirOf (dirOf ./.)) + (toString ./. + "-other/dev"))"#,
        r#"(dirOf (dirOf (dirOf ./.)) + (toString ./. + "/dev/../../etc"))"#,
        r#"(dirOf (dirOf (dirOf ./.)) + (nested.lexical + "/../dev"))"#,
        // The text names its own source, which has no such directory.
        r#"(dirOf (dirOf (dirOf ./.)) + (nested.lexical + "/dev"))"#,
    ] {
        let flake = FLAKE.replace(
            "nested.name",
            &format!(
                r#"builtins.seq nested.name (builtins.seq (builtins.readDir {invalid}) "leak")"#
            ),
        );
        let err = plan(&flake, NESTED).expect_err("forged path was readable");
        assert!(
            match err.root() {
                Error::MissingSource(path) =>
                    path == "dev" && invalid.ends_with(r#"(nested.lexical + "/dev"))"#),
                error => matches!(
                    error,
                    Error::InvalidSourcePath | Error::Unsupported("expected an archive path")
                ),
            },
            "{invalid} gave {err:?}"
        );
    }
}

#[test]
fn a_string_can_extend_a_public_archive_filename() {
    let with_path = |value: &str| {
        let flake = FLAKE.replace(
            "nested.lexical",
            &format!("builtins.path {{ path = {value}; }}"),
        );
        plan(&flake, NESTED).unwrap()
    };
    let suffixed = with_path(r#""${toString ./name}.nix""#);
    let direct = with_path("./name.nix");
    assert_eq!(suffixed.drv_path, direct.drv_path);
    assert_eq!(suffixed.sources, direct.sources);
}
