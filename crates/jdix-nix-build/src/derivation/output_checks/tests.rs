use super::*;
use crate::derivation::{Derivation, host_system};
use serde_json::json;

const OUT: &str = "55555555555555555555555555555555-checked";
const DEV: &str = "44444444444444444444444444444444-checked-dev";
const A: &str = "/nix/store/33333333333333333333333333333333-a";
const B: &str = "/nix/store/22222222222222222222222222222222-b";
const DRV: &str = "66666666666666666666666666666666-checked.drv";

fn outputs() -> BTreeMap<&'static str, &'static str> {
    BTreeMap::from([("out", OUT), ("dev", DEV)])
}

fn full(name: &str) -> String {
    format!("{STORE}{name}")
}

fn set(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|path| (*path).to_owned()).collect()
}

/// Parse `outputChecks` of a derivation with the outputs `out` and `dev`.
fn structured(checks: Value) -> Result<BTreeMap<String, OutputChecks>, BuildError> {
    let attrs = json!({ "outputChecks": checks });
    OutputChecks::parse(attrs.as_object().unwrap(), &outputs())
}

fn ordinary(lists: &[(&str, &str)]) -> Result<BTreeMap<String, OutputChecks>, BuildError> {
    let env = lists
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    OutputChecks::parse_legacy(&env, &outputs())
}

fn invalid<T: std::fmt::Debug>(result: Result<T, BuildError>) -> String {
    match result {
        Err(Invalid(message)) => message,
        other => panic!("{other:?}"),
    }
}

/// The paths a check named, or nothing if it passed.
fn disallowed(result: Result<(), BuildError>) -> Vec<String> {
    match result {
        Ok(()) => Vec::new(),
        Err(BuildError::Disallowed { paths, .. }) => paths,
        Err(error) => panic!("{error}"),
    }
}

#[test]
fn only_an_exact_store_path_is_one() {
    let long = format!("{}-{}", &OUT[..32], "x".repeat(211));
    let path = |text: &str| match item(text, "list") {
        Ok(Item::Path(path)) => Some(path),
        Ok(Item::Output(name)) => {
            assert_eq!(name, text);
            None
        }
        Err(error) => panic!("{text}: {error}"),
    };
    assert_eq!(path(&full(&long)), Some(full(&long)));
    for text in [A.to_owned(), format!("{A}//"), format!("{A}/x/..")] {
        assert_eq!(path(&text).as_deref(), Some(A), "{text}");
    }
    // The name comes from the text as written.
    assert_eq!(path(&format!("{A}/../{}", &B[11..])).as_deref(), Some(A));
    for text in [
        "",
        "out",
        "/",
        "/nix/store",
        "/nix/store/foo",
        &A[11..],
        &A[1..],
        &format!("{A}/bin/x"),
        &full(&format!("{long}x")),
        &full(&format!("{}-.", &OUT[..32])),
        &full(&format!("{}-..-x", &OUT[..32])),
        &format!("{A}\u{e9}"),
    ] {
        assert_eq!(path(text), None, "{text}");
    }
    for text in [
        format!("/nix/store//{}", &A[11..]),
        format!("/nix/../nix/store/{}", &A[11..]),
        format!("/{A}"),
    ] {
        let message = invalid(item(&text, "list").map(|_| ()));
        assert!(message.starts_with("list: "), "{message}");
    }
}

#[test]
fn requisites_include_the_output_only_with_structured_attributes() {
    let (own, closure) = (full(OUT), set(&[&full(OUT), A]));
    let requisites = |checks: BTreeMap<String, OutputChecks>| {
        disallowed(checks["out"].check_paths(&own, 0, &set(&[A]), &closure))
    };
    let allowed = "allowedRequisites";
    let forbidden = "disallowedRequisites";
    assert!(requisites(ordinary(&[(allowed, A)]).unwrap()).is_empty());
    assert!(requisites(ordinary(&[(forbidden, "out")]).unwrap()).is_empty());
    let structured = |list: &str, items: Value| structured(json!({"out": {list: items}})).unwrap();
    assert_eq!(requisites(structured(allowed, json!([A]))), [full(OUT)]);
    assert!(requisites(structured(allowed, json!([A, "out"]))).is_empty());
    assert_eq!(
        requisites(structured(forbidden, json!(["out"]))),
        [full(OUT)]
    );

    // A sibling is a requisite like any other, in both kinds.
    let checks = ordinary(&[(forbidden, "out")]).unwrap();
    let closure = set(&[&full(OUT), &full(DEV)]);
    let result = checks["dev"].check_paths(&full(DEV), 0, &set(&[&full(OUT)]), &closure);
    assert_eq!(disallowed(result), [full(OUT)]);
}

#[test]
fn unknown_output_names_matter_only_where_a_list_applies() {
    // Nix ignores the entry, but still parses it.
    let checks = structured(json!({"lib": {"allowedReferences": ["bogus"]}})).unwrap();
    assert!(checks.is_empty());
    assert_eq!(
        invalid(structured(json!({"lib": {"allowedReferences": [1]}}))),
        "outputChecks.lib.allowedReferences: expected a list of strings"
    );
    // The smallest name, not the first.
    let message =
        "allowedReferences: \"lib\" is neither a store path nor an output of this derivation";
    assert_eq!(
        invalid(structured(
            json!({"dev": {"allowedReferences": ["out", "man", "lib"]}})
        )),
        format!("outputChecks.dev.{message}")
    );
    assert_eq!(
        invalid(ordinary(&[("allowedReferences", "out man lib")])),
        message
    );
}

/// The same error is reported whatever the order of the attributes, and a
/// malformed check before anything jdix does not support.
#[test]
fn errors_do_not_depend_on_attribute_order() {
    let limit = json!({"maxClosureSize": 1});
    let unknown = json!({"disallowedReferences": ["bogus"]});
    let malformed = json!({"maxSize": "1"});
    for (dev, out, expected) in [
        (&limit, &malformed, "outputChecks.out.maxSize"),
        (&unknown, &malformed, "outputChecks.out.maxSize"),
        (&limit, &unknown, "outputChecks.out.disallowedReferences"),
        (&unknown, &unknown, "outputChecks.dev.disallowedReferences"),
    ] {
        for text in [
            format!(r#"{{"dev":{dev},"out":{out}}}"#),
            format!(r#"{{"out":{out},"dev":{dev}}}"#),
        ] {
            let message = invalid(structured(serde_json::from_str(&text).unwrap()));
            assert!(message.starts_with(expected), "{text}: {message}");
        }
    }
    let error = structured(json!({"out": limit, "dev": limit})).unwrap_err();
    assert!(matches!(error, Unsupported(key) if key == "outputChecks.dev.maxClosureSize"));
}

#[test]
fn closure_limits_fail_only_where_nix_applies_them() {
    for limit in [
        json!(0),
        json!(1),
        json!(-0.5),
        json!(u64::MAX),
        json!(1e300),
    ] {
        let result = structured(json!({"out": {"maxClosureSize": limit}}));
        assert!(matches!(result, Err(Unsupported(_))), "{limit}");
    }
    structured(json!({"out": {"maxClosureSize": -1}})).unwrap();
    structured(json!({"lib": {"maxClosureSize": 1}})).unwrap();
}

#[test]
fn size_limits_are_inclusive_and_checked_first() {
    let limit = |text: &str| size_limit(&serde_json::from_str(text).unwrap(), "maxSize").unwrap();
    for (text, expected) in [
        ("18446744073709551615", Some(u64::MAX)),
        ("18446744073709551616", Some(0)),
        ("271.5", Some(271)),
        ("-0", Some(0)),
        ("-0.9", Some(0)),
        ("-1.5", None),
        ("-9223372036854775809", None),
    ] {
        assert_eq!(limit(text), expected, "{text}");
    }
    let checks = structured(json!({"out": {"maxSize": 5, "allowedReferences": []}})).unwrap();
    let run = |size| checks["out"].check_paths(&full(OUT), size, &set(&[B, A]), &set(&[]));
    assert_eq!(disallowed(run(5)), [B, A]);
    match run(6) {
        Err(BuildError::TooLarge {
            output,
            size,
            limit,
        }) => {
            assert_eq!((output, size, limit), (full(OUT), 6, 5));
        }
        other => panic!("{other:?}"),
    }
}

fn derivation(lists: &[(&str, &str)], structured_attrs: Option<Value>) -> Derivation {
    let builder = format!("{A}/bin/sh");
    let mut env = json!({ "out": full(OUT), "dev": full(DEV) });
    let attrs = structured_attrs.map(|checks| {
        json!({
            "builder": builder,
            "name": "checked",
            "system": host_system(),
            "outputs": ["out", "dev"],
            "outputChecks": checks,
        })
    });
    if attrs.is_none() {
        env["builder"] = json!(builder);
        env["name"] = json!("checked");
        env["system"] = json!(host_system());
        env["outputs"] = json!("out dev");
    }
    for (key, value) in lists {
        env[*key] = json!(value);
    }
    serde_json::from_value(json!({
        "version": 4,
        "name": "checked",
        "system": host_system(),
        "builder": builder,
        "args": [],
        "env": env,
        "inputs": { "srcs": [], "drvs": {} },
        "outputs": { "out": { "path": OUT }, "dev": { "path": DEV } },
        "structuredAttrs": attrs,
    }))
    .unwrap()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn validation_accepts_the_lists_where_they_are_enforced_or_unused() {
    for list in LISTS {
        for value in ["", "out", A, "bogus", "/nix/store//x"] {
            let drv = derivation(&[(list, value)], None);
            // The root of a development shell is never built.
            drv.validate_dev_root(DRV).unwrap();
            let store = drv.validate_store_build(DRV);
            if value == "bogus" || value == "/nix/store//x" {
                assert!(invalid(store).starts_with(list));
            } else {
                store.unwrap();
            }
            // Pre-relocated builds enforce nothing, so they accept only a
            // list that checks nothing.
            match drv.validate(DRV) {
                Ok(()) => assert!(list.starts_with("disallowed") && value.is_empty()),
                Err(Unsupported(key)) => assert_eq!(key, list),
                Err(error) => panic!("{error}"),
            }
        }
        let spelled = format!("/nix/store//{}", &A[11..]);
        let drv = derivation(&[(list, &spelled)], None);
        drv.validate_dev_root(DRV).unwrap();
        assert!(invalid(drv.validate_store_build(DRV)).contains("badly spelled"));
    }

    let drv = derivation(&[], Some(json!({"out": {"allowedReferences": "out"}})));
    drv.validate_dev_root(DRV).unwrap();
    assert_eq!(
        invalid(drv.validate_store_build(DRV)),
        "outputChecks.out.allowedReferences: expected a list of strings"
    );
}

#[test]
fn a_derivation_reads_its_own_kind_of_checks() {
    let limit = json!({"dev": {"maxSize": 1}});
    let checks = |drv: Derivation| drv.output_checks(&outputs()).unwrap();
    let found = checks(derivation(&[], Some(limit.clone())));
    assert_eq!(found.keys().collect::<Vec<_>>(), ["dev"]);
    let found = checks(derivation(&[("allowedReferences", "")], None));
    assert_eq!(found.keys().collect::<Vec<_>>(), ["dev", "out"]);
    assert!(checks(derivation(&[], None)).is_empty());

    // Each kind ignores the other's attributes.
    let mut mixed = derivation(&[], Some(json!({})));
    let attrs = mixed.structured_attrs.as_mut().unwrap();
    attrs.insert("allowedReferences".into(), json!(5));
    attrs.insert("maxSize".into(), json!("x"));
    assert!(checks(mixed).is_empty());
    let text = limit.to_string();
    assert!(
        checks(derivation(
            &[("outputChecks", &text), ("maxSize", "1")],
            None
        ))
        .is_empty()
    );
}
