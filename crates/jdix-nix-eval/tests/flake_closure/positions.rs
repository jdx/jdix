use super::{Error, archive, closure, github, json, lock};

const DEP: &str = r#"{
  outputs = { self }: { pkg = import ./tool/package.nix; here = __curPos; };
}
"#;

// Shaped like nixpkgs' gradle.fetchDeps: the package's position names its
// directory, and a file next to it is read through that plain string.
const PACKAGE: &str = r#"let
  self = { pname = "tool"; };
  pos = builtins.unsafeGetAttrPos "pname" self;
in self // { file = pos.file; position = pos.file + ":" + toString pos.line; }
"#;

const ROOT: &str = r#"{
  inputs.dep.url = "github:example/dep";
  outputs = { self, dep }:
    let
      dir = dirOf dep.pkg.position;
      own = dirOf __curPos.file;
      value = VALUE;
    in {
      packages.x86_64-linux.default = derivation {
        name = "positions";
        system = "x86_64-linux";
        builder = "/nonexistent";
        value = builtins.toJSON value;
      };
    };
}
"#;

fn value(expr: &str) -> Result<serde_json::Value, Error> {
    let dep = archive(&[
        ("flake.nix", DEP),
        ("tool/package.nix", PACKAGE),
        ("tool/data/deps.json", r#"{"a":1}"#),
        ("tool/number.nix", "7\n"),
        ("toolx/number.nix", "7\n"),
        ("top", "top\n"),
    ]);
    let lock = lock(
        json!({ "dep": github("dep", &dep.hash) }),
        json!({ "dep": "dep" }),
    );
    let flake = ROOT.replace("VALUE", expr);
    let result = closure(&flake, &lock, &[("dep", &dep)], "default")?;
    let env = &result.derivations[&result.drv_path].json["env"];
    Ok(serde_json::from_str(env["value"].as_str().unwrap()).unwrap())
}

// Stock Nix 2.36.0, in pure evaluation of a flake with a locked input.
#[test]
fn position_strings_read_the_source_they_name() {
    let got = value(
        r#"[
          (builtins.fromJSON (builtins.readFile "${dir}/data/deps.json"))
          (builtins.getContext dir)
          (builtins.getContext (builtins.readFile "${dir}/data/deps.json"))
          (map builtins.pathExists [ "${dir}/data/deps.json" "${dir}/none" dir ])
          (builtins.readDir "${dir}/data")
          (builtins.readFileType "${dir}/data")
          (import "${dir}/number.nix")
          (builtins.readFile "${dir}/../top")
          (builtins.readFile (dirOf (dirOf dep.pkg.file) + "/top"))
          (builtins.stringLength (builtins.readFile dep.here.file))
          (builtins.attrNames (builtins.readDir own))
          (import "${own}/flake.nix" ? outputs)
        ]"#,
    )
    .unwrap();
    assert_eq!(
        got,
        json!([
            {"a": 1}, {}, {}, [true, false, true], {"deps.json": "regular"}, "directory",
            7, "top\n", "top\n", DEP.len(), ["flake.lock", "flake.nix"], true
        ])
    );
}

#[test]
fn position_strings_grant_nothing_outside_their_source() {
    for expr in [
        // Nix refuses these too.
        r#"builtins.readFile dep.pkg.position"#,
        r#"builtins.readFile "${dir}/none""#,
        r#"builtins.readFile "${dir}/../../../../etc/passwd""#,
        r#"builtins.readFile "/etc/passwd""#,
        // Nix reads any text that spells a locked source, and lists the
        // store. Here only the issued string has access, to its own tree.
        r#"builtins.readDir "${dir}/../..""#,
        r#"builtins.readFile (builtins.substring 0 (-1) "${dir}/number.nix")"#,
        r#"builtins.readFile (builtins.fromJSON (builtins.toJSON dep.pkg.file))"#,
        r#"builtins.readFile "${dir}/../../${baseNameOf own}/flake.nix""#,
    ] {
        assert!(value(expr).is_err(), "{expr}");
    }
    // Text right after the string names another path, which here exists.
    for expr in [
        r#"builtins.readFile "${dir}x/number.nix""#,
        r#"builtins.readFile "${dirOf dir}x/top""#,
    ] {
        let err = value(expr).unwrap_err();
        assert!(
            matches!(err, Error::At { error, .. } if *error == Error::InvalidSourcePath),
            "{expr}"
        );
    }
}
