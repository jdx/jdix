use super::{Error, archive, closure, github, json, lock, root_lock};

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
    let outside = || Error::InvalidSourcePath;
    // Text that carries no source at all, whatever it spells.
    let plain = || Error::Unsupported("readFile requires a source path");
    for (expr, expected) in [
        // Nix refuses these too. Only the first names a path in the source.
        (
            r#"builtins.readFile "${dir}/none""#,
            Error::MissingSource("tool/none".into()),
        ),
        (r#"builtins.readFile dep.pkg.position"#, outside()),
        (
            r#"builtins.readFile "${dir}/../../../../etc/passwd""#,
            outside(),
        ),
        (r#"builtins.readFile "/etc/passwd""#, plain()),
        // Nix reads any text that spells a locked source, and lists the
        // store. Here only the issued string has access, to its own tree.
        (r#"builtins.readDir "${dir}/../..""#, outside()),
        (
            r#"builtins.readFile "${dir}/../../${baseNameOf own}/flake.nix""#,
            outside(),
        ),
        (
            r#"builtins.readFile (builtins.substring 0 (-1) "${dir}/number.nix")"#,
            plain(),
        ),
        (
            r#"builtins.readFile (builtins.fromJSON (builtins.toJSON dep.pkg.file))"#,
            plain(),
        ),
        // Text right after the string names a sibling. The source has this
        // file, toolx/number.nix, but the string was issued below tool.
        (r#"builtins.readFile "${dir}x/number.nix""#, outside()),
        // After the root it names another store path, outside the source.
        (r#"builtins.readFile "${dirOf dir}x/top""#, outside()),
    ] {
        let error = value(expr).unwrap_err();
        assert_eq!(error.root(), &expected, "{expr}");
    }
}

// Inputs that lock one nixpkgs revision share the parsed fields of a large
// module. Its positions still have to name the input that was imported.
#[test]
fn equal_large_modules_name_their_own_source() {
    const FLAKE: &str = r#"{
  outputs = { self }: { pkg = import ./tool/large.nix; };
}
"#;
    let mut module = r#"{ a = { here = __curPos; }; b = 1; }"#.to_owned();
    module.push_str(&" ".repeat((3 << 20) + 1));
    let [one, two] = ["1", "2"].map(|near| {
        archive(&[
            ("flake.nix", FLAKE),
            ("tool/large.nix", &module),
            ("tool/near", near),
        ])
    });
    let root = r#"{
  inputs.one.url = "github:example/one";
  inputs.two.url = "github:example/two";
  outputs = { self, one, two }:
    let
      near = pos: builtins.readFile "${dirOf pos.file}/near";
      read = { pkg, ... }: near pkg.a.here + near (builtins.unsafeGetAttrPos "b" pkg);
    in {
      packages.x86_64-linux.default = derivation {
        name = "positions";
        system = "x86_64-linux";
        builder = "/nonexistent";
        value = "${read one} ${read two} ${read one}";
      };
    };
}
"#;
    let lock = lock(
        json!({ "one": github("one", &one.hash), "two": github("two", &two.hash) }),
        json!({ "one": "one", "two": "two" }),
    );
    let result = closure(root, &lock, &[("one", &one), ("two", &two)], "default").unwrap();
    let env = &result.derivations[&result.drv_path].json["env"];
    assert_eq!(env["value"], "11 22 11");
}

#[test]
fn a_name_that_is_not_there_is_named_where_the_users_flake_has_it() {
    // The list is only read inside of nixpkgs, which is where the innermost binding is.
    let pkgs = archive(&[(
        "flake.nix",
        "{ outputs = { self }: {
          legacyPackages.x86_64-linux = rec {
            tool = mk { packages = [ ]; };
            broken = mk { packages = [ inner.absent ]; };
            inner = { }; bad = _: inner.absent;
            mk = { packages }: derivation {
              name = \"shell\"; system = \"x86_64-linux\";
              builder = \"/bin/sh\";
              inputs = toString packages;
            };
          };
        }; }",
    )]);
    let lock = root_lock(&pkgs);
    let evaluate = |package: &str| {
        let flake = format!(
            "{{ inputs.nixpkgs.url = \"github:example/pkgs\";
  outputs = {{ self, nixpkgs }}: let
    pkgs = nixpkgs.legacyPackages.x86_64-linux;
  in {{
    packages.x86_64-linux.default = pkgs.mk {{
      packages = with pkgs; [
        pkgs.tool
        {package}
      ];
    }};
  }};
}}"
        );
        closure(&flake, &lock, &[("nixpkgs", &pkgs)], "default")
    };
    for (package, missing, column) in [
        ("pkgs.fdd", Error::Missing("fdd".into()), 9),
        ("pkgs.inner.fdd", Error::Missing("fdd".into()), 9),
        ("pkgs.\"fdd\"", Error::Missing("fdd".into()), 9),
        ("fdd", Error::Undefined("fdd".into()), 9),
        ("(fdd)", Error::Undefined("fdd".into()), 10),
        ("(with pkgs; fdd)", Error::Undefined("fdd".into()), 21),
    ] {
        let error = match evaluate(package) {
            Err(error) => error,
            Ok(_) => panic!("{package} evaluates"),
        };
        let Error::At {
            file,
            line,
            column: found,
            error,
        } = error
        else {
            panic!("{package}: {error:?}");
        };
        assert!(file.ends_with("-source/flake.nix"), "{file}");
        assert_eq!((line, found, *error), (8, column, missing), "{package}");
    }
    // An error inside of a package keeps the place in the package's own source.
    // So does one inside of a fallback, even for the name that the flake looked for.
    for package in ["pkgs.broken", "(pkgs.absent or (pkgs.bad null))"] {
        let error = evaluate(package).err().unwrap();
        let Error::At { line, error, .. } = error else {
            panic!("{package}: {error:?}");
        };
        let missing = Error::Missing("absent".into());
        assert_eq!((line, *error), (9, missing), "{package}");
    }
    // Found names and fallbacks evaluate as always.
    assert!(evaluate("(pkgs.fdd or pkgs.tool)").is_ok());
    assert!(evaluate("pkgs.tool").is_ok());
}
