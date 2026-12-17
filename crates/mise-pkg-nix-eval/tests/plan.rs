use mise_pkg_nix_eval::{Error, PackagePlan, plan_locked_package};

const SOURCE: &str = include_str!("fixtures/locked/flake.nix");
const LOCK: &str = include_str!("fixtures/locked/flake.lock");
const SYSTEM: &str = "x86_64-linux";

fn plan(source: &str) -> Result<PackagePlan, Error> {
    plan_locked_package(source, LOCK, SYSTEM, "default")
}

#[test]
fn recursive_root_bindings_are_visible_in_outputs() {
    let source = SOURCE.replace("args = flags", "args = [ description ] ++ flags");
    let plan = plan(&format!("rec {source}")).unwrap();
    assert_eq!(plan.args[0], "Offline package plan");
}

#[test]
fn extract_one_package_without_running_a_builder() {
    assert_eq!(
        plan(SOURCE),
        Ok(PackagePlan {
            name: "sample-2.4".into(),
            system: SYSTEM.into(),
            builder: "/bin/sh".into(),
            args: vec!["-c".into(), "printf '%s' 'sample-2.4' > $out".into()],
        })
    );
    assert_eq!(
        plan_locked_package(SOURCE, LOCK, SYSTEM, "other"),
        Err(Error::Throw("unselected".into()))
    );
    assert_eq!(
        plan_locked_package(SOURCE, LOCK, SYSTEM, "missing"),
        Err(Error::Missing("missing".into()))
    );
}

#[test]
fn reject_invalid_or_nonempty_locks_before_evaluation() {
    for lock in [
        String::new(),
        LOCK.replace('7', "6"),
        LOCK.replace("\"root\": \"root\"", "\"root\": \"elsewhere\""),
        LOCK.replace("{}", r#"{"inputs":{"remote":"remote"}}"#),
        LOCK.replace("{}", r#"{}, "extra":{}"#),
        LOCK.replace("{}", r#"{"inputs":{},"inputs":{}}"#),
        LOCK.replace("{}", "[]"),
        LOCK.replace("{}", r#"{"inputs":null}"#),
        LOCK.replace("{}", r#"{"inputs":[]}"#),
        LOCK.replace("{}", r#"{"locked":{}}"#),
        LOCK.replace('7', r#"7, "version": 7"#),
    ] {
        assert_eq!(
            plan_locked_package("throw \"never\"", &lock, SYSTEM, "default"),
            Err(Error::InvalidLock),
            "{lock}"
        );
    }
    let explicit_empty = LOCK.replace("{}", r#"{"inputs":{}}"#);
    assert_eq!(
        plan_locked_package(SOURCE, &explicit_empty, SYSTEM, "default"),
        plan(SOURCE)
    );
}

#[test]
fn fail_closed_on_unsupported_inputs_or_derivation_fields() {
    for source in [
        SOURCE.replace(
            "outputs =",
            "inputs.dep.url = \"github:example/dep\"; outputs =",
        ),
        SOURCE.replace("outputs =", r#"${"in" + "puts"} = {}; outputs ="#),
        SOURCE.replace("outputs =", r#"inputs.${null} = {}; outputs ="#),
        SOURCE.replace("outputs =", "inherit ({}); outputs ="),
        SOURCE.replace("outputs =", "inherit inputs; outputs ="),
        SOURCE.replace("{ self }", "{ self, dep }"),
        SOURCE.replace("{ self }", "{ self, dep ? {} }"),
        SOURCE.replace("name = tool", "name = self.rev or tool"),
        SOURCE.replace("name = tool", "name = builtins.getEnv or tool"),
        SOURCE.replace("name = tool", "name = builtins.currentSystem or tool"),
        SOURCE.replace("name = tool", "name = builtins.currentTime or tool"),
        SOURCE.replace("name = tool", "name = self.rev"),
        SOURCE.replace("name = tool", "name = builtins.readFile \"data\""),
        SOURCE.replace("name = tool", "name = tool; outputs = [ \"out\" \"dev\" ]"),
    ] {
        assert!(
            matches!(
                plan(&source),
                Err(Error::Unsupported(_) | Error::UnsupportedBuiltin(_))
            ),
            "{source}"
        );
    }
    assert!(matches!(
        plan(&SOURCE.replace("builtins.derivation", "")),
        Err(Error::Type(_))
    ));
    assert!(matches!(
        plan(&SOURCE.replace("system = \"x86_64-linux\"", "system = \"aarch64-linux\"")),
        Err(Error::InvalidPackage(_))
    ));
    assert!(matches!(
        plan(&SOURCE.replace("flags ++", "[ {} ] ++")),
        Err(Error::Type(_))
    ));
    assert!(matches!(
        plan(&SOURCE.replace("sample-", "sample-\0")),
        Err(Error::InvalidPackage(_))
    ));
}

#[test]
fn defaults_to_no_arguments() {
    let source = r#"{
      outputs = { ... }: {
        packages.x86_64-linux.default = derivation {
          name = "demo";
          system = "x86_64-linux";
          builder = "/bin/true";
        };
      };
    }"#;
    assert!(plan(source).unwrap().args.is_empty());
}

#[test]
fn require_an_ordinary_store_object_name() {
    for name in [
        "",
        ".",
        "..",
        ".-",
        "..-x",
        "data.drv",
        "two words",
        "a/b",
        &"a".repeat(208),
    ] {
        let source = SOURCE.replace("name = tool", &format!("name = \"{name}\""));
        assert!(
            matches!(plan(&source), Err(Error::InvalidPackage(_))),
            "{name}"
        );
    }
    for name in [".x", "...-x", &"a".repeat(207)] {
        let source = SOURCE.replace("name = tool", &format!("name = \"{name}\""));
        assert_eq!(plan(&source).unwrap().name, name);
    }
}

#[test]
fn plan_multi_system_flake_with_computed_packages_and_shared_metadata() {
    let source = include_str!("fixtures/systems/flake.nix");
    let lock = include_str!("fixtures/systems/flake.lock");
    for system in [SYSTEM, "aarch64-darwin"] {
        assert_eq!(
            plan_locked_package(source, lock, system, "default"),
            Ok(PackagePlan {
                name: "platform".into(),
                system: system.into(),
                builder: "/bin/sh".into(),
                args: vec!["-c".into(), format!("printf '%s' '{system}' > $out")],
            })
        );
    }
    assert_eq!(
        plan_locked_package(source, lock, "aarch64-linux", "default"),
        Err(Error::Missing("aarch64-linux".into()))
    );
}

#[test]
fn plan_variants_from_a_shared_recipe_without_importing_inputs() {
    let source = include_str!("fixtures/composition/flake.nix");
    let lock = include_str!("fixtures/composition/flake.lock");
    for (package, name, greeting) in [
        ("default", "hello", "hello"),
        ("french", "bonjour", "salut"),
    ] {
        assert_eq!(
            plan_locked_package(source, lock, SYSTEM, package),
            Ok(PackagePlan {
                name: name.into(),
                system: SYSTEM.into(),
                builder: "/bin/sh".into(),
                args: vec!["-c".into(), format!("printf '%s' '{greeting}' > $out")],
            })
        );
    }
}

#[test]
fn argument_coercion_does_not_apply_to_required_attributes() {
    for (field, replacement) in [
        ("name = tool", "name = 42"),
        (r#"system = "x86_64-linux""#, "system = true"),
        (r#"builder = "/bin/sh""#, "builder = [ 1 ]"),
    ] {
        assert!(
            matches!(
                plan(&SOURCE.replace(field, replacement)),
                Err(Error::Type(_))
            ),
            "{field}"
        );
    }
}
