use mise_pkg_brew::{Bottle, Index, Target};
use mise_pkg_core::{Availability, PackageRequest};
use serde_json::{Value, json};
use std::io;

const PLATFORM: &str = "x86_64_linux";

fn formula(name: &str, dependencies: &[&str]) -> Value {
    let digest = "a".repeat(64);
    json!({
        "name": name,
        "versions": {"stable": "1.0"},
        "revision": 0,
        "disabled": false,
        "post_install_defined": false,
        "dependencies": dependencies,
        "uses_from_macos": [],
        "aliases": [],
        "bottle": {"stable": {
            "rebuild": 0,
            "files": {(PLATFORM): {
                "cellar": ":any",
                "url": format!("https://ghcr.io/v2/homebrew/core/{name}/blobs/sha256:{digest}"),
                "sha256": digest
            }}
        }}
    })
}

fn plan(formulae: Vec<Value>, names: &[&str]) -> io::Result<Availability<Vec<Bottle>>> {
    let bytes = serde_json::to_vec(&formulae)?;
    let index = Index::from_reader(bytes.as_slice())?;
    let requests = names
        .iter()
        .map(|name| PackageRequest {
            name: (*name).into(),
            version: "latest".into(),
            outputs: vec![],
        })
        .collect::<Vec<_>>();
    index.plan(PLATFORM, &requests)
}

fn unsupported(result: io::Result<Availability<Vec<Bottle>>>) -> String {
    match result.unwrap() {
        Availability::Unsupported(reason) => reason,
        Availability::Available(_) => panic!("expected unsupported plan"),
    }
}

#[test]
fn rejects_fixed_cellar_deep_in_transitive_chain() {
    let mut c = formula("c", &[]);
    c["bottle"]["stable"]["files"][PLATFORM]["cellar"] = json!("/usr/local/Cellar");
    let reason = unsupported(plan(
        vec![formula("a", &["b"]), formula("b", &["c"]), c],
        &["a"],
    ));
    assert!(reason.contains("a -> b -> c"), "{reason}");
}

#[test]
fn rejects_conditional_pour_and_disabled_formulae() {
    let mut conditional = formula("conditional", &[]);
    conditional["pour_bottle_only_if"] = json!("build.with? \"gui\"");
    let conditional_reason = unsupported(plan(vec![conditional], &["conditional"]));
    assert!(
        conditional_reason.contains("conditional"),
        "{conditional_reason}"
    );

    let mut disabled = formula("disabled", &[]);
    disabled["disabled"] = json!(true);
    let disabled_reason = unsupported(plan(vec![disabled], &["disabled"]));
    assert!(disabled_reason.contains("disabled"), "{disabled_reason}");
}

#[test]
fn rejects_formula_with_post_install_behavior() {
    let mut defined = formula("defined", &[]);
    defined["post_install_defined"] = json!(true);
    let reason = unsupported(plan(vec![defined], &["defined"]));
    assert!(reason.contains("defined"), "{reason}");

    let mut steps = formula("steps", &[]);
    steps["post_install_steps"] = json!([{"command": "touch marker"}]);
    let reason = unsupported(plan(vec![steps], &["steps"]));
    assert!(reason.contains("steps"), "{reason}");
}

#[test]
fn missing_platform_bottle_is_unsupported() {
    let mut item = formula("no-linux", &[]);
    item["bottle"]["stable"]["files"] = json!({"all": item["bottle"]["stable"]["files"][PLATFORM]});
    let reason = unsupported(plan(vec![item], &["no-linux"]));
    assert!(reason.contains("no-linux"), "{reason}");
}

#[test]
fn dependency_cycle_is_an_error() {
    let error = plan(vec![formula("a", &["b"]), formula("b", &["a"])], &["a"]).unwrap_err();
    assert!(error.to_string().contains("a -> b -> a"));
}

#[test]
fn alias_diamond_is_deduplicated_in_stable_order() {
    let mut root = formula("root", &["left", "right"]);
    root["aliases"] = json!(["entry"]);
    let result = plan(
        vec![
            root,
            formula("left", &["shared"]),
            formula("right", &["shared"]),
            formula("shared", &[]),
        ],
        &["entry"],
    )
    .unwrap();
    let Availability::Available(bottles) = result else {
        panic!("expected available plan")
    };
    let names = bottles
        .into_iter()
        .map(|bottle| bottle.name)
        .collect::<Vec<_>>();
    assert_eq!(names, ["shared", "left", "right", "root"]);
}

#[test]
fn one_ineligible_member_makes_the_explicit_group_unsupported() {
    let mut bad = formula("bad", &[]);
    bad["disabled"] = json!(true);
    let reason = unsupported(plan(vec![formula("good", &[]), bad], &["good", "bad"]));
    assert!(reason.contains("bad"), "{reason}");
}

#[test]
fn variations_replace_fields_even_when_null_or_empty() {
    let mut root = formula("root", &["wrong"]);
    root["pour_bottle_only_if"] = json!("default_prefix");
    root["uses_from_macos"] = json!(["wrong"]);
    root["variations"] = json!({(PLATFORM): {
        "dependencies": [], "pour_bottle_only_if": null,
        "uses_from_macos": ["dep", {"docs":"build"}, {"test":["build","test"]},
                            {"other":"optional"}, {"data":"no_linkage"}]
    }});
    let Availability::Available(bottles) = plan(
        vec![root, formula("dep", &[]), formula("data", &[])],
        &["root"],
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(bottles.last().unwrap().dependencies, ["dep", "data"]);
}

#[test]
fn macos_provides_dependencies_only_since_the_declared_release() {
    let mut root = formula("root", &[]);
    root["uses_from_macos"] = json!(["always", "old", "new"]);
    root["uses_from_macos_bounds"] = json!([{}, {"since":"catalina"}, {"since":"tahoe"}]);
    for tag in ["arm64_sequoia", "arm64_tahoe"] {
        root["bottle"]["stable"]["files"][tag] =
            root["bottle"]["stable"]["files"][PLATFORM].clone();
    }
    let index = Index::from_reader(json!([root]).to_string().as_bytes()).unwrap();
    let requests = [PackageRequest {
        name: "root".into(),
        version: "1.0".into(),
        outputs: vec![],
    }];
    assert!(unsupported(index.plan("arm64_sequoia", &requests)).contains("root -> new"));
    assert!(matches!(
        index.plan("arm64_tahoe", &requests),
        Ok(Availability::Available(_))
    ));
}

#[test]
fn macos_targets_fall_back_to_the_newest_older_release_bottle() {
    let mut root = formula("root", &[]);
    let file = root["bottle"]["stable"]["files"][PLATFORM].clone();
    for tag in [
        "arm64_sonoma",
        "arm64_sequoia",
        "arm64_golden_gate",
        "sequoia",
    ] {
        root["bottle"]["stable"]["files"][tag] = file.clone();
    }
    let index = Index::from_reader(json!([root]).to_string().as_bytes()).unwrap();
    let requests = [PackageRequest {
        name: "root".into(),
        version: "1.0".into(),
        outputs: vec![],
    }];
    let tag = |target| match index.plan_for(target, &requests).unwrap() {
        Availability::Available(plan) => Some(plan[0].tag.clone()),
        Availability::Unsupported(_) => None,
    };
    let macos = |major| tag(Target::MacOsArm64 { major });
    assert_eq!(macos(14).as_deref(), Some("arm64_sonoma"));
    assert_eq!(macos(15).as_deref(), Some("arm64_sequoia"));
    assert_eq!(macos(26).as_deref(), Some("arm64_sequoia"));
    assert_eq!(macos(27).as_deref(), Some("arm64_golden_gate"));
    // Never a newer release, an Intel bottle or an unknown release.
    assert_eq!(macos(13), None);
    assert_eq!(macos(16), None);
    assert_eq!(
        tag(Target::LinuxX86_64 { glibc: (2, 39) }).as_deref(),
        Some(PLATFORM)
    );
    // Planning by tag stays exact.
    assert!(unsupported(index.plan("arm64_tahoe", &requests)).contains("no bottle"));
    assert_eq!(
        Target::MacOsArm64 { major: 26 }.tag().as_deref(),
        Some("arm64_tahoe")
    );
}

#[test]
fn explicit_constraints_apply_even_to_already_planned_dependencies() {
    let index = Index::from_reader(
        json!([formula("root", &["dep"]), formula("dep", &[])])
            .to_string()
            .as_bytes(),
    )
    .unwrap();
    let mut requests = ["root", "dep"].map(|name| PackageRequest {
        name: name.into(),
        version: "latest".into(),
        outputs: vec![],
    });
    requests[1].version = "1".into();
    assert!(unsupported(index.plan(PLATFORM, &requests)).contains("stable is 1.0"));
    requests[1].version = "1.0".into();
    requests[1].outputs.push("dev".into());
    assert!(unsupported(index.plan(PLATFORM, &requests)).contains("outputs"));
}

#[test]
fn bad_digest_or_unrelated_url_stops_selection() {
    for (field, value) in [("sha256", "abc"), ("url", "https://example.org/file")] {
        let mut dep = formula("dep", &[]);
        dep["bottle"]["stable"]["files"][PLATFORM][field] = json!(value);
        let err = plan(vec![formula("root", &["dep"]), dep], &["root"]).unwrap_err();
        assert!(err.to_string().contains("root -> dep"));
    }
}
