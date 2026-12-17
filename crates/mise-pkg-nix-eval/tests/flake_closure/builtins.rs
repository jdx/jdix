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
        "builtins.getFlake or null",
        "merged.getFlake or null",
        "if builtins ? getFlake then merged.getFlake else null",
    ] {
        let flake = FLAKE.replace("override.getFlake", &format!("({expr})"));
        let err = closure(&flake, &lock, &[], "default").unwrap_err();
        assert_eq!(err.root(), &Error::UnsupportedBuiltin("getFlake".into()));
    }
}
