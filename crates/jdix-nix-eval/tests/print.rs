#![cfg(feature = "verified-sources")]
//! `nix eval` style evaluation and printing. Expected text was recorded
//! from Nix 2.36.1 where noted.

use jdix_nix_eval::verified::{
    Attribute, AttributeRequest, EvaluatedAttribute, SourceOptions, evaluate_attribute,
};
use jdix_nix_eval::{ArchiveProfile, CompatibilityTarget, Error, Expression, Output, Printed};
use jdix_store::source::{LargeSource, nar_from_files, nar_hash};
use serde_json::json;
use std::collections::BTreeMap;

const SYSTEM: &str = "x86_64-linux";
const REV: &str = "0123456789abcdef0123456789abcdef01234567";
const ROOT_LOCK: &str = r#"{"nodes":{"root":{}},"root":"root","version":7}"#;

fn expr(source: &str) -> Result<Printed, Error> {
    CompatibilityTarget::Nix2_36.evaluate_printed(&Expression::new(source))
}

fn expr_for(source: &str, output: Output) -> Result<Printed, Error> {
    let mut expression = Expression::new(source);
    expression.output = output;
    CompatibilityTarget::Nix2_36.evaluate_printed(&expression)
}

fn json(source: &str) -> String {
    expr_for(source, Output::Json).unwrap().to_json().unwrap()
}

fn raw(source: &str) -> Result<String, String> {
    expr_for(source, Output::Raw)
        .unwrap()
        .to_raw()
        .map_err(|err| err.to_string())
}

fn show(source: &str) -> String {
    expr(source).unwrap().to_string()
}

fn archive(files: &[(&str, &str)]) -> (Vec<u8>, String) {
    let nar = nar_from_files(files.iter().map(|(p, t)| (*p, t.as_bytes(), false))).unwrap();
    let hash = nar_hash(&nar);
    (nar, hash)
}

fn flake_with(
    flake: &str,
    lock: &str,
    inputs: &[(&str, &(Vec<u8>, String))],
    request: AttributeRequest<'_>,
) -> Result<EvaluatedAttribute, Error> {
    let mut files = vec![("flake.nix", flake)];
    if lock != ROOT_LOCK {
        files.push(("flake.lock", lock));
    }
    let (nar, hash) = archive(&files);
    let root = LargeSource::verify(&nar, &hash).unwrap();
    let verified: Vec<(String, LargeSource<'_>)> = inputs
        .iter()
        .map(|(label, (nar, hash))| (label.to_string(), LargeSource::verify(nar, hash).unwrap()))
        .collect();
    let map = verified.iter().map(|(l, s)| (l.clone(), s)).collect();
    evaluate_attribute(
        lock,
        &root,
        "",
        &map,
        SYSTEM,
        request,
        SourceOptions::default(),
    )
}

fn flake(outputs: &str, request: AttributeRequest<'_>) -> Result<EvaluatedAttribute, Error> {
    let source = format!("{{ outputs = {{ self }}: {outputs}; }}");
    flake_with(&source, ROOT_LOCK, &[], request)
}

fn fragment(outputs: &str, path: &str) -> Result<EvaluatedAttribute, Error> {
    flake(outputs, AttributeRequest::new(Attribute::Fragment(path)))
}

#[test]
fn an_evaluation_is_reported_as_a_task() {
    use jdix_core::progress::{Outcome, Recorder, outcomes};
    let outputs = "{ packages.x86_64-linux.hello = 1; }";
    let (found, events) = Recorder::record(|| fragment(outputs, "hello"));
    found.unwrap();
    assert_eq!(
        outcomes(&events),
        [("evaluating hello".to_owned(), Outcome::Done)]
    );
    let (missing, events) = Recorder::record(|| fragment(outputs, "nope"));
    missing.unwrap_err();
    assert_eq!(
        outcomes(&events),
        [("evaluating nope".to_owned(), Outcome::Failed)]
    );
    let (_, events) =
        Recorder::record(|| flake(outputs, AttributeRequest::new(Attribute::Outputs)));
    assert_eq!(
        jdix_core::progress::labels(&events),
        ["evaluating flake outputs"]
    );
}

#[test]
fn print_plain_values_as_nix_2_36_does() {
    for (source, printed) in [
        ("42", "42"),
        (r#""hi""#, r#""hi""#),
        (
            r#"{ a = 1; b = [ true null "x" ]; }"#,
            r#"{ a = 1; b = [ true null "x" ]; }"#,
        ),
        ("{ }", "{ }"),
        (r#"[ 1 "a" [ ] { } ]"#, r#"[ 1 "a" [ ] { } ]"#),
        ("null", "null"),
        ("true", "true"),
        (
            "{ a.b.c = 1; l = [ [ 1 ] ]; }",
            "{ a = { b = { c = 1; }; }; l = [ [ 1 ] ]; }",
        ),
        ("/tmp/x", "/tmp/x"),
        (
            r#"{ "a.b" = 1; "if" = 2; x-y' = 3; }"#,
            r#"{ "a.b" = 1; "if" = 2; x-y' = 3; }"#,
        ),
    ] {
        assert_eq!(show(source), printed, "{source}");
    }
}

#[test]
fn escape_only_what_nix_escapes_in_strings() {
    assert_eq!(show(r#""a\"b\\c\${x}""#), r#""a\"b\\c\${x}""#);
    assert_eq!(show(r#""line1\nline2""#), r#""line1\nline2""#);
    assert_eq!(
        show(r#""cr\r$ $x tab\there é""#),
        r#""cr\r$ $x tab\there é""#
    );
}

#[test]
fn print_floats_like_c_general_format() {
    assert_eq!(show("1.0 / 3"), "0.333333");
    assert_eq!(
        show("[ 1.5 100000000.0 1.0e-7 2.0 ]"),
        "[ 1.5 1e+08 1e-07 2 ]"
    );
    assert_eq!(
        expr("[ 1.5 100000000.0 1.0e-7 2.0 0.1 ]")
            .unwrap()
            .to_json()
            .unwrap(),
        "[1.5,100000000.0,1e-07,2.0,0.1]"
    );
}

#[test]
fn mark_the_second_use_of_a_shared_value_as_repeated() {
    let shared = "let x = { a = 1; }; in { y = x; z = x; }";
    let value = expr(shared).unwrap();
    assert_eq!(value.to_string(), "{ y = { a = 1; }; z = «repeated»; }");
    assert_eq!(value.to_json().unwrap(), r#"{"y":{"a":1},"z":{"a":1}}"#);
    // Equal values from separate expressions are not shared, nor are empty ones.
    assert_eq!(
        show("{ y = { a = 1; }; z = { a = 1; }; e = { }; f = { }; }"),
        "{ e = { }; f = { }; y = { a = 1; }; z = { a = 1; }; }"
    );
    let list = "let l = [ 1 ]; in [ l { inherit l; } ]";
    assert_eq!(show(list), "[ [ 1 ] { l = «repeated»; } ]");
    assert_eq!(expr(list).unwrap().to_json().unwrap(), r#"[[1],{"l":[1]}]"#);
    // A cycle prints, but has no JSON form.
    let cycle = expr("let x = { a = 1; self = x; }; in x").unwrap();
    assert_eq!(cycle.to_string(), "{ a = 1; self = «repeated»; }");
    assert_eq!(
        cycle.to_json().unwrap_err().to_string(),
        "infinite recursion encountered"
    );
}

#[test]
fn describe_functions_by_binding_name_and_position() {
    assert_eq!(show("x: x"), "«lambda @ «string»:1:1»");
    let source = r#"{ a = 1; b = [ true null "x" ]; c = "hi"; f = x: x; g = { y }: y; }"#;
    let column = source.find("x: x").unwrap() + 1;
    let pattern = source.find("{ y }").unwrap() + 1;
    assert_eq!(
        show(source),
        format!(
            r#"{{ a = 1; b = [ true null "x" ]; c = "hi"; f = «lambda f @ «string»:1:{column}»; g = «lambda g @ «string»:1:{pattern}»; }}"#
        )
    );
    assert_eq!(
        show("let\n  id =\n    v: v;\nin id"),
        "«lambda id @ «string»:3:5»"
    );
    // A function that a named function directly returns has the same name.
    assert_eq!(
        show(
            "let s = { f = x: (y: { a }: x); g = x: { h = y: x; }; }; in [ (s.f 1) (s.f 1 2) (s.g 1) ]"
        ),
        "[ «lambda f @ «string»:1:19» «lambda f @ «string»:1:22» { h = «lambda h @ «string»:1:46»; } ]"
    );
    assert_eq!(
        show("{ f = let z = 1; in x: z; g = (x: y: x) 1; }"),
        "{ f = «lambda @ «string»:1:21»; g = «lambda @ «string»:1:35»; }"
    );
    assert_eq!(
        show(r#"{ "a b" = x: x; "if" = x: x; or = x: x; }"#),
        r#"{ "a b" = «lambda "a b" @ «string»:1:11»; "if" = «lambda "if" @ «string»:1:24»; or = «lambda or @ «string»:1:35»; }"#
    );
    // A function in a list or returned by a call keeps its own name, if any.
    assert_eq!(
        show("[ (a: a) ((f: f) (b: b)) ]"),
        "[ «lambda @ «string»:1:4» «lambda @ «string»:1:19» ]"
    );
    assert_eq!(show("builtins.map"), "«primop»");
    let mut request = Expression::new("x: x");
    request.file = "/work/eval.nix";
    let printed = CompatibilityTarget::Nix2_36
        .evaluate_printed(&request)
        .unwrap();
    assert_eq!(
        printed,
        Printed::Lambda {
            name: None,
            position: Some("/work/eval.nix:1:1".into())
        }
    );
    assert_eq!(
        printed.to_json().unwrap_err().to_string(),
        "cannot convert a function to JSON"
    );
}

#[test]
fn render_raw_output_only_for_strings_and_store_paths() {
    assert_eq!(expr(r#""hi""#).unwrap().to_raw().unwrap(), "hi");
    for (source, message) in [
        ("42", "cannot coerce an integer to a string: 42"),
        ("{ }", "cannot coerce a set to a string: { }"),
        ("1.5", "cannot coerce a float to a string: 1.5"),
        ("[ 1 ]", "cannot coerce a list to a string: [ 1 ]"),
        ("true", "cannot coerce a Boolean to a string: true"),
        ("null", "cannot coerce null to a string: null"),
    ] {
        assert_eq!(
            expr(source).unwrap().to_raw().unwrap_err().to_string(),
            message
        );
    }
    assert_eq!(
        expr(r#"{ outPath = "/nix/store/x"; }"#)
            .unwrap()
            .to_raw()
            .unwrap(),
        "/nix/store/x"
    );
    // A shared set is still the same value when it is coerced.
    let shared = expr(r#"let p = { outPath = "x"; }; in { a = p; outPath = p; }"#).unwrap();
    assert_eq!(
        shared.to_string(),
        r#"{ a = { outPath = "x"; }; outPath = «repeated»; }"#
    );
    assert_eq!(shared.to_raw().unwrap(), "x");
    assert_eq!(shared.to_json().unwrap(), r#""x""#);
    let cycle = expr("let s = { outPath = s; }; in s").unwrap();
    assert_eq!(
        cycle.to_raw().unwrap_err().to_string(),
        "infinite recursion encountered"
    );
}

// Recorded from Nix 2.36.1 (`nix eval --json` and `--raw`).
#[test]
fn json_uses_out_path_without_forcing_other_fields() {
    assert_eq!(
        json(r#"{ outPath = "ok"; ignored = throw "unused"; }"#),
        r#""ok""#
    );
}

#[test]
fn raw_uses_out_path_without_forcing_other_fields() {
    assert_eq!(
        raw(r#"{ outPath = "ok"; ignored = throw "unused"; }"#).unwrap(),
        "ok"
    );
}

#[test]
fn raw_describes_a_set_it_cannot_coerce_without_forcing_it() {
    assert_eq!(
        raw(r#"{ a = throw "unused"; }"#).unwrap_err(),
        "cannot coerce a set to a string: { a = «thunk»; }"
    );
    assert_eq!(
        raw("[ 1 ]").unwrap_err(),
        "cannot coerce a list to a string: [ 1 ]"
    );
    assert_eq!(
        raw("42").unwrap_err(),
        "cannot coerce an integer to a string: 42"
    );
}

#[test]
fn json_prefers_to_string_over_out_path() {
    assert_eq!(
        json(r#"{ __toString = s: "t"; outPath = "ok"; ignored = throw "unused"; }"#),
        r#""t""#
    );
    assert_eq!(raw(r#"{ __toString = s: "t"; }"#).unwrap(), "t");
}

#[test]
fn json_coerces_nested_sets_without_forcing_siblings() {
    assert_eq!(
        json(r#"{ a = { outPath = "x"; b = throw "u"; }; }"#),
        r#"{"a":"x"}"#
    );
    assert_eq!(
        json(r#"[ { outPath = "x"; b = throw "u"; } 1 ]"#),
        r#"["x",1]"#
    );
}

#[test]
fn flake_attributes_take_the_output_mode() {
    let mut request = AttributeRequest::new(Attribute::Fragment("value"));
    request.output = Output::Json;
    let value = flake(
        r#"{ value = { outPath = "ok"; ignored = throw "unused"; }; }"#,
        request,
    )
    .unwrap()
    .value;
    assert_eq!(value.to_json().unwrap(), r#""ok""#);
}

#[test]
fn expressions_see_the_whole_builtins_set() {
    assert_eq!(
        show(r#"builtins.elem "attrNames" (builtins.attrNames builtins)"#),
        "true"
    );
    assert_eq!(show("builtins.builtins.null"), "null");
    assert_eq!(
        show(r#"builtins.notABuiltin or "fallback""#),
        r#""fallback""#
    );
    assert_eq!(show(r#"builtins ? notABuiltin"#), "false");
}

#[test]
fn print_derivations_without_entering_them() {
    let source = format!(
        r#"let d = derivation {{ name = "hello-1.0"; system = "{SYSTEM}"; builder = "/bin/sh"; }};
           in {{ inherit d; again = d; }}"#
    );
    let value = expr(&source).unwrap();
    let Printed::Attrs(attrs) = &value else {
        panic!("expected a set: {value}");
    };
    let Printed::Derivation {
        drv_path: Some(drv),
        out_path: Some(out),
    } = &attrs["d"]
    else {
        panic!("expected a derivation: {value}");
    };
    assert!(drv.starts_with("/nix/store/") && drv.ends_with("-hello-1.0.drv"));
    assert!(out.starts_with("/nix/store/") && out.ends_with("-hello-1.0"));
    // A derivation is never tracked as a repeated value.
    assert_eq!(
        value.to_string(),
        format!("{{ again = «derivation {drv}»; d = «derivation {drv}»; }}")
    );
    assert_eq!(
        value.to_json().unwrap(),
        json!({ "again": out, "d": out }).to_string()
    );
    assert_eq!(attrs["d"].to_raw().unwrap(), *out);
}

#[test]
fn read_the_environment_only_when_impure() {
    let source = r#"builtins.getEnv "JDIX_TEST""#;
    assert_eq!(show(source), r#""""#);
    let vars = BTreeMap::from([("JDIX_TEST".to_owned(), "set".to_owned())]);
    let mut impure = Expression::new(source);
    impure.environment = Some(&vars);
    let value = CompatibilityTarget::Nix2_36
        .evaluate_printed(&impure)
        .unwrap();
    assert_eq!(value, Printed::String("set".into()));
    // An unset variable still reads as empty.
    let mut other = Expression::new(r#"builtins.getEnv "OTHER""#);
    other.environment = Some(&vars);
    assert_eq!(
        CompatibilityTarget::Nix2_36.evaluate_printed(&other),
        Ok(Printed::String(String::new()))
    );
}

#[test]
fn select_and_apply_in_an_expression() {
    let mut request = Expression::new(r#"{ a."b.c" = { d = 2; }; }"#);
    request.attribute = r#"a."b.c".d"#;
    request.apply = Some("x: x * 21");
    assert_eq!(
        CompatibilityTarget::Nix2_36.evaluate_printed(&request),
        Ok(Printed::Int(42))
    );
    request.attribute = "a.missing.d";
    assert_eq!(
        CompatibilityTarget::Nix2_36.evaluate_printed(&request),
        Err(Error::MissingAttribute(vec!["a.missing".into()]))
    );
}

#[test]
fn locate_errors_in_expression_bindings() {
    let error = expr(r#"{ a = throw "boom"; }.a"#).unwrap_err();
    assert_eq!(error.root(), &Error::Throw("boom".into()));
    assert!(
        matches!(&error, Error::At { file, line: 1, column: 3, .. } if file == "«string»"),
        "{error:?}"
    );
    // Also a name that is not there, at the place that uses it.
    let used = [
        ("let a = { }; in a.fdd", Error::Missing("fdd".into()), 17),
        ("with { }; fdd", Error::Undefined("fdd".into()), 11),
    ];
    for (source, missing, column) in used {
        let error = expr(source).unwrap_err();
        assert_eq!(error.root(), &missing);
        assert_eq!(
            error.to_string(),
            format!("{missing}\n  while evaluating the code at «string»:1:{column}")
        );
    }
    // In display mode, failing attributes print inline instead of aborting.
    assert_eq!(show(r#"{ a = throw "boom"; }"#), "{ a = «error: boom»; }");
    // Relative paths need a verified source tree.
    assert!(expr("builtins.readFile ./x").is_err());
}

#[test]
fn search_attributes_in_nix_eval_order() {
    let outputs = r#"{
        packages.x86_64-linux.default = 1;
        defaultPackage.x86_64-linux = 2;
        packages.x86_64-linux.both = 3;
        legacyPackages.x86_64-linux.both = 4;
        legacyPackages.x86_64-linux.legacy = 5;
        legacy = 6;
        top = 7;
        packages.x86_64-linux.skip = throw "unselected";
      }"#;
    for (path, attribute, value) in [
        ("", "packages.x86_64-linux.default", 1),
        ("both", "packages.x86_64-linux.both", 3),
        ("legacy", "legacyPackages.x86_64-linux.legacy", 5),
        ("top", "top", 7),
        (".legacy", "legacy", 6),
    ] {
        let found = fragment(outputs, path).unwrap();
        assert_eq!(found.attribute.as_deref(), Some(attribute), "{path}");
        assert_eq!(found.value, Printed::Int(value), "{path}");
    }
    let fallback = fragment("{ defaultPackage.x86_64-linux = [ 2 ]; }", "").unwrap();
    assert_eq!(
        fallback.attribute.as_deref(),
        Some("defaultPackage.x86_64-linux")
    );
    assert_eq!(fallback.value.to_string(), "[ 2 ]");
}

#[test]
fn report_every_path_tried_on_a_miss() {
    let error = fragment("{ packages.x86_64-linux.a = 1; }", "nope").unwrap_err();
    assert_eq!(
        error,
        Error::MissingAttribute(vec![
            "packages.x86_64-linux.nope".into(),
            "legacyPackages.x86_64-linux.nope".into(),
            "nope".into(),
        ])
    );
    assert_eq!(
        error.to_string(),
        "does not provide attribute 'packages.x86_64-linux.nope', \
         'legacyPackages.x86_64-linux.nope' or 'nope'"
    );
    assert_eq!(
        fragment("{ }", "").unwrap_err().to_string(),
        "does not provide attribute 'packages.x86_64-linux.default' or \
         'defaultPackage.x86_64-linux'"
    );
    // An error inside a matching path does not fall back.
    assert_eq!(
        fragment(r#"{ packages = throw "broken"; top = 1; }"#, "top")
            .unwrap_err()
            .root(),
        &Error::Throw("broken".into())
    );
}

#[test]
fn print_a_flake_package_and_apply_a_function() {
    let outputs = format!(
        r#"{{
        packages.{SYSTEM}.default = derivation {{
          name = "hello-1.0"; system = "{SYSTEM}"; builder = "/bin/sh";
        }};
        lib = {{ f = x: x; n = 1.0 / 3; }};
      }}"#
    );
    let package = fragment(&outputs, "").unwrap();
    let Printed::Derivation {
        drv_path: Some(drv),
        ..
    } = &package.value
    else {
        panic!("expected a derivation: {}", package.value);
    };
    assert!(drv.ends_with("-hello-1.0.drv"));
    assert_eq!(package.value.to_string(), format!("«derivation {drv}»"));
    // The same derivation as the closure planner computes.
    let source = format!("{{ outputs = {{ self }}: {outputs}; }}");
    let (nar, hash) = archive(&[("flake.nix", &source)]);
    let root = LargeSource::verify(&nar, &hash).unwrap();
    let closure =
        jdix_nix_eval::verified::flake_closure(ROOT_LOCK, &root, &BTreeMap::new(), SYSTEM, "")
            .unwrap();
    assert_eq!(&closure.drv_path, drv);

    let mut request = AttributeRequest::new(Attribute::Fragment("default"));
    request.apply = Some("p: p.name");
    let name = flake(&outputs, request).unwrap();
    assert_eq!(name.value, Printed::String("hello-1.0".into()));

    let lib = fragment(&outputs, "lib").unwrap();
    let offset = source.find("x: x").unwrap();
    let line = source[..offset].matches('\n').count() + 1;
    let column = offset - source[..offset].rfind('\n').unwrap();
    let file = format!("{}/flake.nix", root.source_path().unwrap());
    assert_eq!(
        lib.value.to_string(),
        format!("{{ f = «lambda f @ {file}:{line}:{column}»; n = 0.333333; }}")
    );
    let mut request = AttributeRequest::new(Attribute::Fragment("lib"));
    request.apply = Some("lib: y: lib.n");
    assert_eq!(
        flake(&outputs, request).unwrap().value.to_string(),
        "«lambda @ «string»:1:6»"
    );
}

// The classifier a CLI can pass for `flake show`. It never forces a value
// it skips, such as other systems or legacyPackages.
const CLASSIFY: &str = r#"outputs: builtins.mapAttrs (group: value:
    if group == "legacyPackages" then "omitted"
    else if group == "packages" then builtins.mapAttrs (system: packages:
      if system != "x86_64-linux" then builtins.attrNames packages
      else builtins.mapAttrs (_: p: {
        kind = p.type or null;
        inherit (p) name;
        description = p.meta.description or "";
      }) packages) value
    else if builtins.isFunction value then "function"
    else if builtins.isAttrs value then "attrs"
    else "unknown") outputs"#;

#[test]
fn apply_a_classifier_to_the_outputs_without_forcing_skipped_values() {
    let outputs = format!(
        r#"{{
        packages.{SYSTEM}.a = derivation {{
          name = "a-1"; system = "{SYSTEM}"; builder = "/bin/sh";
        }} // {{ meta.description = "A"; }};
        packages.aarch64-darwin.a = throw "other system";
        legacyPackages = throw "legacy";
        overlays.default = final: prev: {{ }};
        nixosModules.default = {{ config, ... }}: {{ }};
        other = 1;
      }}"#
    );
    let mut request = AttributeRequest::new(Attribute::Outputs);
    request.apply = Some(CLASSIFY);
    let shown = flake(&outputs, request).unwrap();
    assert_eq!(shown.attribute, None);
    assert_eq!(
        shown.value.to_string(),
        "{ legacyPackages = \"omitted\"; nixosModules = \"attrs\"; other = \"unknown\"; \
         overlays = \"attrs\"; packages = { aarch64-darwin = [ \"a\" ]; x86_64-linux = \
         { a = { description = \"A\"; kind = \"derivation\"; name = \"a-1\"; }; }; }; }"
    );
    assert_eq!(
        shown.value.to_json().unwrap(),
        json!({
            "legacyPackages": "omitted",
            "nixosModules": "attrs",
            "other": "unknown",
            "overlays": "attrs",
            "packages": {
                "aarch64-darwin": ["a"],
                "x86_64-linux": { "a": { "description": "A", "kind": "derivation", "name": "a-1" } }
            }
        })
        .to_string()
    );
    // Printing the outputs themselves forces everything: display mode prints
    // failing attributes inline, while JSON mode fails on the error.
    let all = flake(&outputs, AttributeRequest::new(Attribute::Outputs)).unwrap();
    assert!(
        all.value
            .to_string()
            .contains("legacyPackages = «error: legacy»;"),
        "{}",
        all.value
    );
    let mut json_request = AttributeRequest::new(Attribute::Outputs);
    json_request.output = Output::Json;
    let err = flake(&outputs, json_request).unwrap_err();
    assert!(matches!(err.root(), Error::Throw(_)), "{err:?}");
}

#[test]
fn evaluate_through_locked_inputs_and_environment() {
    let dep = archive(&[(
        "flake.nix",
        r#"{ outputs = { self }: { lib.greeting = "hello"; }; }"#,
    )]);
    let lock = json!({
        "version": 7,
        "root": "root",
        "nodes": {
            "root": { "inputs": { "dep": "dep" } },
            "dep": {
                "locked": {
                    "type": "github", "owner": "example", "repo": "dep", "rev": REV,
                    "narHash": dep.1, "lastModified": 1_700_000_000
                },
                "original": { "type": "github", "owner": "example", "repo": "dep" }
            }
        }
    })
    .to_string();
    let source = r#"{
      inputs.dep.url = "github:example/dep";
      outputs = { self, dep }: {
        message = dep.lib.greeting + " " + builtins.getEnv "USER";
        rev = dep.rev;
      };
    }"#;
    let mut request = AttributeRequest::new(Attribute::Fragment("message"));
    let pure = flake_with(source, &lock, &[("dep", &dep)], request).unwrap();
    assert_eq!(pure.value, Printed::String("hello ".into()));
    let vars = BTreeMap::from([("USER".to_owned(), "jdix".to_owned())]);
    request.environment = Some(&vars);
    let impure = flake_with(source, &lock, &[("dep", &dep)], request).unwrap();
    assert_eq!(impure.value, Printed::String("hello jdix".into()));
    let rev = flake_with(
        source,
        &lock,
        &[("dep", &dep)],
        AttributeRequest::new(Attribute::Fragment("rev")),
    )
    .unwrap();
    assert_eq!(rev.value, Printed::String(REV.into()));
}

#[test]
fn print_failing_members_inline_in_display_mode() {
    assert_eq!(
        show(r#"{ outPath = "ok"; ignored = throw "unused"; }"#),
        r#"{ ignored = «error: unused»; outPath = "ok"; }"#
    );
    assert_eq!(
        show(r#"{ a.bad = assert false; 1; a.ok = 2; }"#),
        "{ a = { bad = «error: assertion failed»; ok = 2; }; }"
    );
    assert_eq!(show(r#"[ 1 (throw "bad") 3 ]"#), "[ 1 «error: bad» 3 ]");
    assert_eq!(
        show(r#"{ miss = ({ }).x; div = 1 / 0; ty = 1 + "a"; }"#),
        r#"{ div = «error: division by zero»; miss = «error: missing attribute "x"»; ty = «error: expected two numbers or two strings»; }"#
    );
    assert_eq!(
        show(r#"{ type = throw "bad-type"; ok = 1; }"#),
        "{ ok = 1; type = «error: bad-type»; }"
    );

    // Top-level throw and abort inside a set still fail.
    assert!(matches!(
        expr(r#"throw "top""#).unwrap_err().root(),
        Error::Throw(_)
    ));
    assert!(matches!(
        expr(r#"{ a = abort "stop"; b = 1; }"#).unwrap_err().root(),
        Error::Abort(_)
    ));

    // --json fails when a required field throws; --raw fails when coerced value throws.
    assert!(matches!(
        expr_for(r#"{ a = 1; ignored = throw "unused"; }"#, Output::Json)
            .unwrap_err()
            .root(),
        Error::Throw(_)
    ));
    assert!(matches!(
        expr_for(r#"{ outPath = throw "bad"; }"#, Output::Raw)
            .unwrap_err()
            .root(),
        Error::Throw(_)
    ));

    // Direct conversion of Printed::Error fails closed.
    let err = Printed::Error("unused".into());
    assert_eq!(err.to_json().unwrap_err().to_string(), "unused");
    assert_eq!(err.to_raw().unwrap_err().to_string(), "unused");
}

#[test]
fn paths_below_the_root_directory_compare_by_their_text() {
    for source in [
        "!(./b < /a) && /a < ./b && ./b < /c",
        "./b == /b && /b == ./b && ./b != /c && !(./b < /b)",
        "./. == /. && ./. < /b && !(./b < /.)",
    ] {
        let mut expression = Expression::new(source);
        expression.root_dir = Some(std::path::Path::new("/"));
        let printed = CompatibilityTarget::Nix2_36
            .evaluate_printed(&expression)
            .unwrap();
        assert_eq!(printed.to_string(), "true", "{source}");
    }
}

#[test]
fn printing_asks_for_the_outputs_it_reads() {
    use jdix_nix_eval::verified::{FlakeClosure, ImportedOutput, OutputRealizer};
    use std::cell::OnceCell;

    struct Known<'a> {
        producer: OnceCell<(FlakeClosure, String)>,
        output: &'a LargeSource<'a>,
    }
    impl<'a> OutputRealizer<'a> for &'a Known<'a> {
        fn realize(&self, producer: &FlakeClosure) -> Option<ImportedOutput<'a>> {
            let this: &'a Known<'a> = self;
            let path = producer.outputs()["out"].clone();
            let known = (producer.clone(), path);
            assert!(this.producer.set(known).is_ok(), "asked twice");
            let (producer, path) = this.producer.get().unwrap();
            Some(ImportedOutput::from_trusted_output(producer, path, this.output).unwrap())
        }
    }
    struct Refuse;
    impl<'a> OutputRealizer<'a> for Refuse {
        fn realize(&self, _: &FlakeClosure) -> Option<ImportedOutput<'a>> {
            None
        }
    }

    let (nar, hash) = archive(&[("default.nix", "{ a = 1; }")]);
    let output = LargeSource::verify(&nar, &hash).unwrap();
    let source = r#"{ outputs = { self }: rec {
        generated = derivation {
          name = "generated";
          system = "x86_64-linux";
          builder = "/never-run";
        };
        value = [ (import generated) (import generated).a ];
      }; }"#;
    let (nar, hash) = archive(&[("flake.nix", source)]);
    let root = LargeSource::verify(&nar, &hash).unwrap();
    fn print(
        root: &LargeSource<'_>,
        (attribute, apply): (Attribute<'_>, Option<&str>),
        options: SourceOptions<'_>,
    ) -> Result<EvaluatedAttribute, Error> {
        let mut request = AttributeRequest::new(attribute);
        request.apply = apply;
        let inputs = BTreeMap::new();
        evaluate_attribute(ROOT_LOCK, root, "", &inputs, SYSTEM, request, options)
    }
    for (attribute, apply, expected) in [
        (Attribute::Fragment("value"), None, "[ { a = 1; } 1 ]"),
        (
            Attribute::Fragment("generated"),
            Some("x: (import x).a"),
            "1",
        ),
        (Attribute::Outputs, Some("x: x.value"), "[ { a = 1; } 1 ]"),
    ] {
        let known = Known {
            producer: OnceCell::new(),
            output: &output,
        };
        let known = &known;
        let options = SourceOptions {
            realizer: Some(&known),
            ..Default::default()
        };
        let printed = print(&root, (attribute, apply), options).unwrap();
        assert_eq!(printed.value.to_string(), expected);
        assert!(known.producer.get().is_some());

        for realizer in [None, Some(&Refuse as &dyn OutputRealizer<'_>)] {
            let options = SourceOptions {
                realizer,
                ..Default::default()
            };
            let error = print(&root, (attribute, apply), options).unwrap_err();
            assert!(
                matches!(error.root(), Error::UnrealizedOutput { output, .. } if output == "out"),
                "{error}"
            );
        }
    }
}

/// With the limits of the command line.
fn deep(source: &str, output: Output) -> Result<Printed, Error> {
    let mut expression = Expression::new(source);
    expression.output = output;
    expression.profile = ArchiveProfile::Nixpkgs;
    CompatibilityTarget::Nix2_36.evaluate_printed(&expression)
}

/// Run `check` as a caller with a small stack of its own.
fn on_small_stack(check: impl FnOnce() + Send) {
    // Without optimization a frame is several times as large.
    let mib = if cfg!(debug_assertions) { 24 } else { 4 };
    std::thread::scope(|scope| {
        let caller = std::thread::Builder::new().stack_size(mib << 20);
        let caller = caller.spawn_scoped(scope, check).unwrap();
        caller.join().unwrap();
    });
}

#[test]
fn a_printed_value_is_no_deeper_than_its_caller_can_render() {
    on_small_stack(|| {
        for (open, close) in [("[ ", " ]"), ("{ a = ", "; }")] {
            let nested = |levels: usize| {
                format!(
                    "let v = builtins.foldl' (a: _: {open}a{close}) 7
                       (builtins.genList (x: x) {levels}); in builtins.deepSeq v v"
                )
            };
            for output in [Output::Display, Output::Json, Output::Raw] {
                let value = deep(&nested(8191), output).unwrap();
                let text = format!("{}7{}", open.repeat(8191), close.repeat(8191));
                assert!(value.to_string() == text, "{output:?}");
                let json = text.replace("a = ", "\"a\":").replace([' ', ';'], "");
                assert!(value.to_json().unwrap() == json, "{output:?}");
                let raw = value.to_raw().unwrap_err().to_string();
                assert!(raw.ends_with(&text), "{output:?}");
                drop(value);
                let err = deep(&nested(8192), output).unwrap_err();
                assert_eq!(err.root(), &Error::Limit, "{output:?}");
            }
        }
    });
}

/// Each value holds the one before it, which is only a mark where it is used
/// again. Together they are deeper than any of them.
#[test]
fn repeated_values_take_no_stack_to_render() {
    on_small_stack(|| {
        for (open, close) in [("[", "]"), ("{ outPath = ", "; }")] {
            let source = format!(
                "let nest = v: builtins.foldl' (a: _: {open}a{close}) v (builtins.genList (x: x) 100);
                     more = l: _: l ++ [ (nest (builtins.elemAt l (builtins.length l - 1))) ];
                 in builtins.foldl' more [ \"x\" ] (builtins.genList (x: x) 200)"
            );
            let value = deep(&source, Output::Display).unwrap();
            let json = value.to_json().unwrap();
            let last = if open == "[" {
                format!("{}\"x\"{}]", "[".repeat(20_000), "]".repeat(20_000))
            } else {
                "\"x\",\"x\"]".to_owned()
            };
            assert!(json.ends_with(&last));
            let Printed::List(items) = value else {
                panic!("a list");
            };
            assert_eq!(items.len(), 201);
        }
        let cycle = "let a = { outPath = b; }; b = { outPath = a; }; in a";
        let value = expr(cycle).unwrap();
        for err in [value.to_json(), value.to_raw()] {
            let err = err.unwrap_err().to_string();
            assert_eq!(err, "infinite recursion encountered");
        }
    });
}
