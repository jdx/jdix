use mise_pkg_nix_eval::{Error, PackagePlan, plan_locked_package, plan_locked_package_bundle};

#[path = "self_packages/structure.rs"]
mod structure;
const LOCK: &str = include_str!("fixtures/self-packages/flake.lock");
const SYSTEM: &str = "x86_64-linux";
const SOURCE: &str = include_str!("fixtures/locked/flake.nix");

fn plan(source: &str) -> Result<PackagePlan, Error> {
    plan_locked_package(source, LOCK, SYSTEM, "default")
}

fn alias(pattern: &str, target: &str) -> String {
    SOURCE.replace("{ self }", pattern).replace(
        "packages.x86_64-linux.default =",
        &format!("packages.x86_64-linux.default = {target}; packages.x86_64-linux.tool ="),
    )
}

#[test]
fn aliases_follow_lexical_bindings_and_preserve_the_selected_recipe() {
    let expected = plan(SOURCE).unwrap();
    for (pattern, target) in [
        ("{ self }", "self.packages.x86_64-linux.tool"),
        ("{ self }", "self.outputs.packages.x86_64-linux.tool"),
        ("args", "args.self.outputs.packages.x86_64-linux.tool"),
        (
            "{ self }",
            "let inherit (self) outputs; in outputs.packages.x86_64-linux.tool",
        ),
        (
            "{ self }",
            r#"(builtins.getAttr "outputs" self).packages.x86_64-linux.tool"#,
        ),
        (
            "{ self }",
            "({ packages, ... }: packages.x86_64-linux.tool) self.outputs",
        ),
        (
            "{ self ? throw \"not supplied\" }",
            "self.packages.x86_64-linux.tool",
        ),
        ("{ self, ... }@args", "args.self.packages.x86_64-linux.tool"),
        ("inputs@{ ... }", "inputs.self.packages.x86_64-linux.tool"),
        ("args", "args.self.packages.x86_64-linux.tool"),
        (
            "{ self }",
            "let inherit (self) packages; in packages.x86_64-linux.tool",
        ),
        (
            "{ self }",
            "self.packages.x86_64-linux.absent or self.packages.x86_64-linux.tool",
        ),
        (
            "{ self }",
            r#"(builtins.getAttr "packages" self).x86_64-linux.tool"#,
        ),
    ] {
        assert_eq!(
            plan(&alias(pattern, target)),
            Ok(expected.clone()),
            "{pattern}: {target}"
        );
    }
    // A plain argument named self holds the entire argument set.
    assert_eq!(
        plan(&alias("self", "self.packages.x86_64-linux.tool")),
        Err(Error::Missing("packages".into()))
    );
    let local = SOURCE.replace(
        "name = tool",
        r#"name = let self = { rev = "local"; }; in self.rev"#,
    );
    assert_eq!(plan(&local).unwrap().name, "local");
}

#[test]
fn outputs_contain_only_declared_fields_and_cannot_shadow_the_root() {
    let source = alias("{ self }", "self.outputs.packages.x86_64-linux.tool")
        .replace("in {", r#"in { outputs = throw "unused";"#);
    assert_eq!(plan(&source), plan(SOURCE));

    let declared = SOURCE.replace("in {", r#"in { outputs = "custom"; rev = "declared";"#);
    let name = |source: &str, expr| {
        plan(&source.replace("name = tool", &format!("name = {expr}"))).map(|p| p.name)
    };
    assert_eq!(name(&declared, "self.outputs.outputs").unwrap(), "custom");
    assert_eq!(name(&declared, "self.outputs.rev").unwrap(), "declared");
    assert!(matches!(
        name(&declared, "self.rev"),
        Err(Error::Unsupported(_))
    ));
    assert_eq!(
        name(SOURCE, "toString (builtins.attrNames self.outputs)").unwrap(),
        "packages"
    );
    assert_eq!(
        name(SOURCE, r#"self.outputs.outputs or "missing""#).unwrap(),
        "missing"
    );
}

#[test]
fn field_presence_does_not_force_the_packages_field() {
    let source = r#"{
        outputs = { self }: {
            packages = if self ? packages && builtins.hasAttr "packages" self
                && self ? outputs.packages && builtins.hasAttr "outputs" self then {
                x86_64-linux = {
                    default = self.packages.x86_64-linux.tool;
                    tool = derivation {
                        name = "ready";
                        system = "x86_64-linux";
                        builder = "/bin/echo";
                    };
                };
            } else throw "missing";
        };
    }"#;
    assert_eq!(plan(source).unwrap().name, "ready");
}

#[test]
fn aliases_still_require_a_root_only_lock_and_valid_selected_recipe() {
    let source = alias("{ self }", "self.outputs.packages.x86_64-linux.tool");
    let external = LOCK.replace("{}", r#"{"inputs":{"dep":"other"}}"#);
    assert_eq!(
        plan_locked_package(&source, &external, SYSTEM, "default"),
        Err(Error::InvalidLock)
    );
    assert_eq!(
        plan(&source.replace("{ self }", "{ self, dep }")),
        Err(Error::Unsupported("implicit flake inputs"))
    );
    assert!(matches!(
        plan(&source.replace("/bin/sh", "builtin:fetchurl")),
        Err(Error::Unsupported(_))
    ));
    let wrong = source.replace(r#"system = "x86_64-linux""#, r#"system = "aarch64-linux""#);
    assert!(matches!(plan(&wrong), Err(Error::InvalidPackage(_))));
    let failing = alias(
        "{ self }",
        "self.packages.x86_64-linux.other or self.packages.x86_64-linux.tool",
    );
    assert_eq!(plan(&failing), Err(Error::Throw("unselected".into())));
}

#[test]
fn strict_cycles_fail_and_long_alias_chains_are_bounded() {
    for source in [
        "{ outputs = { self }: if self ? packages then {} else {}; }".into(),
        "{ outputs = { self }: { packages = self.packages; }; }".into(),
        "{ outputs = { self }: self.outputs; }".into(),
        "{ outputs = { self }: { packages = self.outputs.packages; }; }".into(),
        alias("{ self }", "self.packages.x86_64-linux.default"),
        alias("{ self }", "self.outputs.packages.x86_64-linux.other").replace(
            r#"throw "unselected""#,
            "self.packages.x86_64-linux.default",
        ),
        alias("{ self }", "self.packages.x86_64-linux.other").replace(
            r#"throw "unselected""#,
            "self.packages.x86_64-linux.default",
        ),
    ] {
        assert_eq!(plan(&source), Err(Error::Recursion), "{source}");
    }
    let mut chain = "self.packages.x86_64-linux.p0".to_owned();
    for n in 0..150 {
        chain.push_str(&format!(
            "; packages.x86_64-linux.p{n} = self.outputs.packages.x86_64-linux.p{}",
            n + 1
        ));
    }
    chain.push_str("; packages.x86_64-linux.p150 = self.packages.x86_64-linux.tool");
    // The standalone planner runs on the caller's stack. Unoptimized frames
    // use about 2 MiB to reach its depth cap, which is all of a default test
    // thread's stack. Release builds use about 200 KiB.
    let source = alias("{ self }", &chain);
    let result = std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(move || plan(&source))
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(result, Err(Error::Limit));
}

#[test]
fn no_metadata_can_be_assumed_absent_or_converted_to_data() {
    for expr in [
        r#"self.rev or "fallback""#,
        r#"self.outPath or "fallback""#,
        r#"self.sourceInfo.narHash or "fallback""#,
        r#"self.outputs.packages.x86_64-linux.absent or self.rev"#,
        r#"if self ? lastModified then "present" else "absent""#,
        r#"if builtins.hasAttr "rev" self then "present" else "absent""#,
        r#"builtins.getAttr "outPath" self"#,
        "toString (builtins.attrNames self)",
        "toString self",
        r#""${self}""#,
        r#"if [ self ] == [ self ] then "same" else "different""#,
        "self",
    ] {
        let source = SOURCE.replace("name = tool", &format!("name = {expr}"));
        assert!(
            matches!(plan(&source), Err(Error::Unsupported(_))),
            "{expr}: {:?}",
            plan(&source)
        );
    }
}

#[test]
fn direct_user_outputs_share_their_original_lazy_bindings() {
    let other = SOURCE
        .replace("in {", r#"in { revision = "user-output";"#)
        .replace("name = tool", "name = self.revision");
    assert_eq!(plan(&other).unwrap().name, "user-output");

    let source = SOURCE
        .replace(
            "in {",
            r#"in {
            config = { app = self.prefix + "-tool"; loop = self.config; };
            prefix = "tiny";
            unused = throw "unused";
            pick = x: x.config.app;
        "#,
        )
        .replace("name = tool", "name = self.pick self");
    assert_eq!(plan(&source).unwrap().name, "tiny-tool");
    let cycle = source.replace(r#"prefix = "tiny""#, "prefix = self.config.app");
    assert_eq!(plan(&cycle), Err(Error::Recursion));
}

#[test]
fn structural_self_fields_shadow_only_direct_lookups() {
    let source = SOURCE
        .replace("in {", r#"in { inputs = "user"; _type = "custom";"#)
        .replace(
            "args = flags",
            r#"args = [
            (builtins.typeOf self) (builtins.isAttrs self) self._type
            (builtins.length (builtins.attrNames self.inputs))
            (self.inputs.dep or "absent") self.outputs.inputs self.outputs._type
        ]"#,
        );
    let result = plan(&source).unwrap();
    assert_eq!(
        &result.args[..7],
        ["set", "1", "flake", "0", "absent", "user", "custom"]
    );
    let with_input = source.replace(
        "description =",
        r#"inputs.dep.url = "github:demo/data"; description ="#,
    );
    assert!(matches!(plan(&with_input), Err(Error::Unsupported(_))));
}

#[test]
fn imported_helpers_need_explicit_access_and_unused_errors_stay_lazy() {
    let mut files = std::collections::BTreeMap::from([
        (
            "flake.nix".into(),
            include_str!("fixtures/self-packages/flake.nix").into(),
        ),
        (
            "package.nix".into(),
            include_str!("fixtures/self-packages/package.nix").into(),
        ),
        (
            "select.nix".into(),
            include_str!("fixtures/self-packages/select.nix").into(),
        ),
    ]);
    let select = |files: &_, package| plan_locked_package_bundle(files, LOCK, SYSTEM, package);
    let expected = PackagePlan {
        name: "tool-1.2".into(),
        system: SYSTEM.into(),
        builder: "/bin/echo".into(),
        args: vec!["build".into(), SYSTEM.into()],
    };
    for name in ["default", "tool", "current"] {
        assert_eq!(select(&files, name), Ok(expected.clone()));
    }
    assert_eq!(select(&files, "cycle"), Err(Error::Recursion));
    assert_eq!(
        select(&files, "broken"),
        Err(Error::Throw("unrequested".into()))
    );
    assert!(matches!(
        select(&files, "metadata"),
        Err(Error::Unsupported(_))
    ));
    files.insert(
        "select.nix".into(),
        "_: self.packages.x86_64-linux.tool".into(),
    );
    assert_eq!(
        select(&files, "current"),
        Err(Error::Undefined("self".into()))
    );
    assert_eq!(select(&files, "default"), Ok(expected));
}
