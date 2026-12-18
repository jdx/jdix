use super::{Error, closure, json, lock};

fn recipe_reference(expr: &str) -> Result<super::FlakeClosure, Error> {
    let flake = r#"{
      outputs = { self }: let
        mk = name: attrs: derivation ({ inherit name; builder = "/none"; system = "x86_64-linux"; } // attrs);
        d = mk "child" {};
        leaf = mk "leaf" { outputs = ["out" "dev"]; };
        text = builtins.toFile "text" "foo";
        file = builtins.toFile "file" text;
        child = mk "child" { input = leaf.dev; inherit file; };
        opaque = mk "opaque" { input = discard leaf.drvPath; };
        discard = builtins.unsafeDiscardOutputDependency;
      in {
        packages.x86_64-linux.default = derivation {
          name = "parent"; builder = "/none"; system = "x86_64-linux";
          data = EXPRESSION;
        };
      };
    }"#;
    closure(
        &flake.replace("EXPRESSION", expr),
        &lock(json!({}), json!({})),
        &[],
        "default",
    )
}

const CHILD: &str = "i8nnw4w1kr0xriz85f3ka6cny4956c9g-child.drv";

#[test]
fn discarded_recipe_is_listed_recursively_as_a_source() {
    // Nix 2.36.0 derivation show --recursive on the expression above.
    let result = recipe_reference("discard d.drvPath").unwrap();
    assert_eq!(
        result.drv_path,
        "/nix/store/nhnqi7bkzn0irc3swn4cr7vj12xm0gfk-parent.drv"
    );
    let child = format!("/nix/store/{CHILD}");
    assert_eq!(result.sources, [child.clone()].into());
    assert!(result.generated_sources.is_empty());
    assert_eq!(result.derivations.len(), 2);
    assert!(result.derivations.contains_key(&child));
    let parent = &result.derivations[&result.drv_path].json;
    assert_eq!(parent["env"]["data"], child);
    assert_eq!(parent["inputs"], json!({"srcs":[CHILD],"drvs":{}}));
}

#[test]
fn discarding_deep_dependencies_preserves_explicit_outputs_and_plain_text() {
    let result = recipe_reference(
        r#"__unsafeDiscardOutputDependency (discard (d.drvPath + "/" + d.outPath))"#,
    )
    .unwrap();
    let parent = &result.derivations[&result.drv_path].json;
    assert_eq!(parent["inputs"]["srcs"], json!([CHILD]));
    assert_eq!(parent["inputs"]["drvs"][CHILD]["outputs"], json!(["out"]));
    let result = recipe_reference("discard d").unwrap();
    assert!(result.sources.is_empty());
    assert_eq!(result.derivations.len(), 2);
    let plain =
        recipe_reference("discard (builtins.unsafeDiscardStringContext d.drvPath)").unwrap();
    assert!(plain.sources.is_empty());
    assert_eq!(plain.derivations.len(), 1);
}

#[test]
fn discard_converts_all_recipe_references_and_keeps_other_sources() {
    let result = recipe_reference(
        r#"let
      second = derivation { name = "other"; builder = "/none"; system = "x86_64-linux"; };
      text = builtins.toFile "source" "x";
      refs = discard (d.drvPath + second.drvPath + text);
    in if builtins.all (entry: entry == { path = true; })
      (builtins.attrValues (builtins.getContext refs))
    then refs else throw "unexpected context""#,
    )
    .unwrap();
    assert_eq!(result.sources.len(), 3);
    assert_eq!(result.derivations.len(), 3);
    assert!(result.sources.iter().any(|path| path.ends_with("-source")));
}

#[test]
fn deep_references_include_sources_and_every_output_of_indirect_recipes() {
    // Nix 2.36.0 includes both leaf outputs although child uses only dev.
    let result = recipe_reference("child.drvPath").unwrap();
    assert_eq!(
        result.drv_path,
        "/nix/store/hn3i48rs9kfxgcfjwwabfcc4dan546sx-parent.drv"
    );
    let inputs = &result.derivations[&result.drv_path].json["inputs"];
    let leaf = "xag6f7fnv0lz6xcjqj88g3x4fw2c02vd-leaf.drv";
    assert_eq!(inputs["drvs"][leaf]["outputs"], json!(["dev", "out"]));
    assert_eq!(
        inputs["srcs"],
        json!([
            "32cxq2fzlmad5g312gz88h8i04zk45f1-file",
            "9z3m5dz533hi561d3macy3fb472vc7g9-text",
            "dpjmmh87cz716k2b45rsgh49nq7435ki-child.drv",
            leaf
        ])
    );
    for expr in [
        "builtins.addDrvOutputDependencies (discard child.drvPath)",
        "__addDrvOutputDependencies child.drvPath",
    ] {
        assert_eq!(recipe_reference(expr).unwrap(), result);
    }
    let opaque = recipe_reference("opaque.drvPath").unwrap();
    assert_eq!(
        opaque.drv_path,
        "/nix/store/dpw3dbgw1pk4d8l43lrpc115czq4wzj0-parent.drv"
    );
}

#[test]
fn recipe_referenced_through_text_is_listed_without_an_output_dependency() {
    let result =
        recipe_reference(r#"builtins.toFile "a" (builtins.toFile "b" (discard child.drvPath))"#)
            .unwrap();
    assert_eq!(
        result.drv_path,
        "/nix/store/yf5cb4hzy83vshr1sdbra75082d57vzi-parent.drv"
    );
    let parent = &result.derivations[&result.drv_path].json;
    assert_eq!(parent["inputs"]["drvs"], json!({}));
    assert_eq!(parent["inputs"]["srcs"].as_array().unwrap().len(), 1);
    assert_eq!(super::names(&result), ["child", "leaf", "parent"]);
}

#[test]
fn recipe_contexts_reject_reads_and_invalid_promotions() {
    for expr in [
        "builtins.readFile (discard d.drvPath)",
        "import (discard d.drvPath)",
        "builtins.readFile (builtins.addDrvOutputDependencies (discard d.drvPath))",
        "discard 42",
        "builtins.addDrvOutputDependencies text",
        "builtins.addDrvOutputDependencies (builtins.unsafeDiscardStringContext d.drvPath)",
        "builtins.addDrvOutputDependencies d.outPath",
        "builtins.addDrvOutputDependencies (d.drvPath + d.outPath)",
        "builtins.addDrvOutputDependencies (discard (d.drvPath + leaf.drvPath))",
    ] {
        assert!(recipe_reference(expr).is_err(), "{expr}");
    }
}

#[test]
fn deep_reference_rejects_text_named_like_a_recipe() {
    // Nix 2.35.2 reads every `.drv`-named object in a deep closure as a
    // recipe and fails with "error parsing derivation" on this text object.
    let named = r#"(mk "named" { src = builtins.toFile "note.drv" "hello"; }).drvPath"#;
    let error = recipe_reference(named).unwrap_err();
    assert!(
        error.to_string().contains("unknown input derivation"),
        "{error}"
    );
    let plain = r#"(mk "named" { src = builtins.toFile "note.txt" "hello"; }).drvPath"#;
    recipe_reference(plain).unwrap();
}
