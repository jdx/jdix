use super::{Error, closure, json, lock};

const FLAKE: &str = r#"{
  outputs = { self }: let
    left = { extra = "preserved"; true = throw "shadowed"; };
    merged = left // builtins;
    override = builtins // { getFlake = "override"; };
  in {
    packages.x86_64-linux.default = derivation {
      name = "builtin-set";
      system = "x86_64-linux";
      builder = "/nonexistent";
      v = builtins.toJSON (builtins.attrNames builtins);
      checks = builtins.toJSON [
        (builtins ? getFlake) (builtins ? currentSystem)
        (builtins ? missing) (merged ? getFlake)
        (builtins.hasAttr "getFlake" builtins)
        (builtins.missing or "fallback")
        merged.extra merged.true merged.false merged.null
        (merged.builtins.length [ 4 ]) override.getFlake
      ];
    };
  };
}
"#;

#[test]
fn pure_builtin_names_and_updates_match_nix_2_36() {
    // Nix 2.36.0 derivation show on FLAKE. The drv includes the complete
    // ordered list of pure builtins, including those we cannot evaluate.
    let lock = lock(json!({}), json!({}));
    let result = closure(FLAKE, &lock, &[], "default").unwrap();
    assert_eq!(
        result.drv_path,
        "/nix/store/3h4jjyraqnmxhgm7i7i4k78izg33l2qw-builtin-set.drv"
    );
}

#[test]
fn selecting_a_known_unsupported_field_still_fails() {
    let lock = lock(json!({}), json!({}));
    for expr in [
        "builtins.parseFlakeRef or null",
        "merged.parseFlakeRef or null",
        "if builtins ? parseFlakeRef then merged.parseFlakeRef else null",
    ] {
        let flake = FLAKE.replace("override.getFlake", &format!("({expr})"));
        let err = closure(&flake, &lock, &[], "default").unwrap_err();
        assert_eq!(
            err.root(),
            &Error::UnsupportedBuiltin("parseFlakeRef".into())
        );
    }
}

#[test]
fn builtin_fields_retain_the_global_identity_inside_containers() {
    // Nix 2.36.0 distinguishes using an existing field thunk from evaluating
    // a fresh selection like builtins.map. This includes internal __ aliases.
    let flake = r#"{
  outputs = { self }: let
    selected = builtins.intersectAttrs { map = null; } builtins;
    values = builtins.attrValues selected;
  in {
    packages.x86_64-linux.default = derivation {
      name = "aliases";
      builder = "/nonexistent"; system = "x86_64-linux";
      aliases = builtins.toJSON [
        (builtins.elem map values)
        (let map = "shadowed"; in builtins.elem map values)
        (let map = "shadowed"; in builtins.head (builtins.map (x: x + 1) [ 2 ]))
        (builtins.elem builtins.map values)
        (builtins.elem map [ builtins.map ])
        (map == builtins.map)
        ([map] == values)
        (builtins.elem __elem (builtins.attrValues (builtins.intersectAttrs { elem = null; } builtins)))
        (builtins.elem __div (builtins.attrValues (builtins.intersectAttrs { div = null; } builtins)))
        (builtins.elem throw (builtins.attrValues (builtins.intersectAttrs { throw = null; } builtins)))
        (builtins.elem abort (builtins.attrValues (builtins.intersectAttrs { abort = null; } builtins)))
        (builtins.elem import (builtins.attrValues (builtins.intersectAttrs { import = null; } builtins)))
        (builtins.elem derivation (builtins.attrValues (builtins.intersectAttrs { derivation = null; } builtins)))
      ];
    };
  };
}
"#;
    let lock = lock(json!({}), json!({}));
    let result = closure(flake, &lock, &[], "default").unwrap();
    assert_eq!(
        result.derivations[&result.drv_path].json["env"]["aliases"],
        "[true,false,3,false,false,false,true,true,true,true,true,true,true]"
    );
    assert_eq!(
        result.drv_path,
        "/nix/store/mysbajv9fkrril6jbckxkbj3hr0cr2xw-aliases.drv"
    );
}
