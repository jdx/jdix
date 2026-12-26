use jdix_nix_eval::Error as EvalError;
use jdix_nix_eval::locked_inputs::{Error, reconcile, resolve};

const LOCK: &str = r#"{"nodes":{"root":{}},"root":"root","version":7}"#;
const HINTS: &str = r#"
    nixConfig = {
        commit-lock-file-summary = "update lock";
        allow-import-from-derivation = false;
        extra-trusted-public-keys = [ "example.invalid:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=" ];
        extra-substituters = [ "https://example.invalid" ];
        substituters = [ "https://example.invalid" ];
        trusted-public-keys = [ ];
        bash-prompt = "shell> ";
        bash-prompt-prefix = "(dev) ";
        bash-prompt-suffix = "";
        warn-dirty = false;
        max-jobs = 4;
    };
"#;

#[test]
fn literal_settings_leave_lock_checks_intact() {
    let graph = resolve(LOCK).unwrap();
    for settings in [HINTS, "nixConfig.extra-substituters = [];"] {
        let flake = format!("{{ {settings} outputs = {{ self }}: {{}}; }}");
        assert_eq!(reconcile(&flake, LOCK).unwrap(), graph);
        let stale = flake.replace(
            "outputs =",
            r#"inputs.lib.url = "github:tools/helpers"; outputs ="#,
        );
        assert_eq!(
            reconcile(&stale, LOCK),
            Err(Error::DeclarationMismatch("lib".into()))
        );
    }
}

#[test]
fn scalar_cache_hints_and_paths_in_outputs_are_inert() {
    let source = r#"{
        nixConfig.extra-substituters = "https://a.invalid https://b.invalid";
        nixConfig.extra-trusted-public-keys = "a.invalid:key b.invalid:key";
        outputs = { self }: { module = self.modules + /module.nix; };
    }"#;
    assert_eq!(reconcile(source, LOCK).unwrap(), resolve(LOCK).unwrap());
    for nonliteral in ["/module.nix", "builtins.readFile /module.nix"] {
        let bad = source.replace(r#""a.invalid:key b.invalid:key""#, nonliteral);
        assert!(matches!(
            reconcile(&bad, LOCK),
            Err(Error::Flake(EvalError::Unsupported(_)))
        ));
    }
}

#[test]
fn a_flake_may_ask_for_the_default_of_import_from_derivation() {
    for value in ["true", "false"] {
        let flake = format!(
            "{{ nixConfig.allow-import-from-derivation = {value}; outputs = {{ self }}: {{}}; }}"
        );
        assert_eq!(reconcile(&flake, LOCK).unwrap(), resolve(LOCK).unwrap());
    }
}

#[test]
fn config_cannot_evaluate_values_or_set_other_options() {
    for value in [
        r#"{ commit-lock-file-summary = ["text"]; }"#,
        r#"{ commit-lock-file-summary = "${throw "do not evaluate"}"; }"#,
        r#"{ allow-import-from-derivation = "false"; }"#,
        r#"{ allow-import-from-derivation = !true; }"#,
        r#"{ warn-dirty = !false; }"#,
        r#"{ warn-dirty = [ false ]; }"#,
        r#"{ max-jobs = 1 + 1; }"#,
        r#"{ pure-eval = false; }"#,
        r#"{ allow-import-from-derivation = throw "do not evaluate"; }"#,
        r#"{ substituters = [ "${throw "untrusted"}" ]; }"#,
        r#"{ trusted-public-keys = 7; }"#,
        r#"{ bash-prompt = [ "x" ]; }"#,
        r#"{ bash-prompt-suffix = "${throw "untrusted"}"; }"#,
        r#"{ allow-unsafe-native-code-during-evaluation = true; }"#,
        r#"{ extra-substituters = []; builders = []; }"#,
        r#"{ extra-substituters = [ "${throw "untrusted"}" ]; }"#,
        r#"{ extra-substituters = [ ./local ]; }"#,
        r#"{ extra-trusted-public-keys = [ 7 ]; }"#,
        r#"{ extra-substituters = "${throw "do not evaluate"}"; }"#,
        r#"{ extra-trusted-public-keys = 7; }"#,
        r#"{ extra-substituters = builtins.readFile ./file; }"#,
        r#"{ ${name} = []; }"#,
        r#"rec { extra-substituters = []; }"#,
        r#"{ inherit extra-substituters; }"#,
    ] {
        let flake = format!("{{ nixConfig = {value}; outputs = {{ self }}: {{}}; }}");
        assert!(
            matches!(
                reconcile(&flake, LOCK),
                Err(Error::Flake(EvalError::Unsupported(_)))
            ),
            "{value}"
        );
    }
}

#[cfg(feature = "verified-sources")]
#[test]
fn ignored_names_are_safe_to_report_and_shell_matches_nix_2_36() {
    use jdix_nix_eval::verified::{Installable, resolve_installable};
    use jdix_store::source::{LargeSource, nar_from_files, nar_hash};
    use std::collections::BTreeMap;

    let resolve = |flake: &str| {
        let nar = nar_from_files([("flake.nix", flake.as_bytes(), false)]).unwrap();
        let root = LargeSource::verify(&nar, &nar_hash(&nar)).unwrap();
        resolve_installable(
            LOCK,
            &root,
            &BTreeMap::new(),
            "x86_64-linux",
            Installable::DevShell(None),
        )
        .unwrap()
    };
    let flake = include_str!("fixtures/dev-shell/flake.nix");
    let original = resolve(flake);
    assert!(original.ignored_nix_config.is_empty());
    let result = resolve(&flake.replacen('{', &format!("{{{HINTS}"), 1));
    assert_eq!(
        result.ignored_nix_config,
        [
            "allow-import-from-derivation",
            "bash-prompt",
            "bash-prompt-prefix",
            "bash-prompt-suffix",
            "commit-lock-file-summary",
            "extra-substituters",
            "extra-trusted-public-keys",
            "max-jobs",
            "substituters",
            "trusted-public-keys",
            "warn-dirty"
        ]
    );
    assert_eq!(result.closure, original.closure);
    assert_eq!(
        result.closure.drv_path,
        "/nix/store/ph2nkd4j4fy4gc8xgnv04skr79ql2z09-tool-shell.drv"
    );
}
