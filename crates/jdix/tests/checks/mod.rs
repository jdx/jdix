//! `jdix check` and `jdix build --all`. Every output is substituted from the
//! signed cache or refused with `--no-build`, so no builder runs.
use crate::support::{Fixture, Node, assert_failure, assert_success, stderr, stdout, system};
use serde_json::{Value, json};
use std::fs;
use std::process::Output;

/// Add `outputs` to the fixture's flake. They see its `system`, `mk`, `hello`
/// and `fail`.
fn add(fx: &Fixture, outputs: &str) {
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    let text = text.replacen(
        "      number = 42;",
        &format!("      number = 42;\n{outputs}"),
        1,
    );
    assert!(text.contains(outputs));
    fs::write(&path, text).unwrap();
}

/// Replace the fixture's packages.
fn packages(fx: &Fixture, packages: &str) {
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    let (before, rest) = text.split_once("packages.${system} = {").unwrap();
    let (_, after) = rest.split_once("};").unwrap();
    let text = format!("{before}packages.${{system}} = {{\n{packages}\n}};{after}");
    fs::write(&path, text).unwrap();
}

fn run(fx: &Fixture, args: &[&str]) -> Output {
    fx.jdix().args(args).output().unwrap()
}

fn json(out: &Output) -> Value {
    serde_json::from_str(&stdout(out)).unwrap()
}

/// `a.b` and `ok` are cached, `uncached` is not, and `throws` does not evaluate.
const CHECKS: &str = r#"
      checks.${system} = {
        "a.b" = hello;
        ok = fail;
        uncached = mk "uncached" { };
        throws = throw "no such luck";
      };
      checks.other-system.elsewhere = throw "another system";
"#;

#[test]
fn check_runs_every_check_and_reports_all_failures() {
    let fx = Fixture::cached();
    add(&fx, CHECKS);
    let out = run(&fx, &["check", "--no-build"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stdout(&out),
        "passed a.b\npassed ok\nfailed throws\nfailed uncached\n"
    );
    let text = stderr(&out);
    assert!(text.contains("error: check 'throws': "), "{text}");
    assert!(text.contains("no such luck"), "{text}");
    assert!(
        text.contains("error: check 'uncached': refusing to build"),
        "{text}"
    );
    assert!(
        text.ends_with("2 of 4 checks failed: throws, uncached\n"),
        "{text}"
    );
}

#[test]
fn check_runs_only_the_named_checks() {
    let fx = Fixture::cached();
    add(&fx, CHECKS);
    // In name order and once each, whatever the arguments.
    let out = run(&fx, &["check", "ok", "a.b", "ok"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "passed a.b\npassed ok\n");
    assert_eq!(stderr(&out), "2 checks passed\n");

    let url = fx.flake_url();
    let out = fx
        .jdix()
        .current_dir(&fx.base)
        .args(["check", "ok", "--flake", &url, "--quiet"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(
        (stdout(&out).as_str(), stderr(&out).as_str()),
        ("passed ok\n", "")
    );
}

#[test]
fn check_refuses_unknown_names_before_it_runs_any() {
    let fx = Fixture::cached();
    add(&fx, CHECKS);
    let system = system();
    assert_failure(
        &run(&fx, &["check", "ok", "nope"]),
        1,
        &format!(
            "error: the flake has no check 'nope' for {system}; it has a.b, ok, throws, uncached\n"
        ),
    );
    let out = run(&fx, &["check", ".#ok"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("use --flake <ref>"),
        "{}",
        stderr(&out)
    );
    assert!(fx.prefixes().is_empty(), "{:?}", fx.prefixes());
}

#[test]
fn check_can_stop_at_the_first_failure() {
    let fx = Fixture::cached();
    add(&fx, CHECKS);
    let out = run(&fx, &["check", "--no-build", "--fail-fast"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stdout(&out),
        "passed a.b\npassed ok\nfailed throws\nskipped uncached\n"
    );
    assert!(stderr(&out).ends_with("1 of 4 checks failed: throws\n"));
}

#[test]
fn check_prints_json() {
    let fx = Fixture::cached();
    add(&fx, CHECKS);
    let drv = |name: &str| fx.eval_raw(&format!(".#checks.{}.{name}.drvPath", system()));
    let out = run(&fx, &["check", "--no-build", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let mut value = json(&out);
    let errors: Vec<String> = value["checks"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .filter_map(|check| check.as_object_mut()?.remove("error"))
        .map(|error| error.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(errors.len(), 2);
    assert!(errors[0].contains("no such luck"), "{errors:?}");
    assert!(errors[1].contains("--no-build"), "{errors:?}");
    assert_eq!(
        value,
        json!({ "system": system(), "checks": [
            { "name": "a.b", "status": "passed", "drvPath": drv("\"a.b\"") },
            { "name": "ok", "status": "passed", "drvPath": drv("ok") },
            { "name": "throws", "status": "failed" },
            { "name": "uncached", "status": "failed", "drvPath": drv("uncached") },
        ] })
    );
}

#[test]
fn check_dry_run_evaluates_and_builds_nothing() {
    let fx = Fixture::cached();
    add(&fx, CHECKS);
    let drv = fx.eval_raw(&format!(".#checks.{}.uncached.drvPath", system()));
    let out = run(&fx, &["check", "--dry-run", "ok", "uncached"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "planned ok\nplanned uncached\n");
    assert_eq!(
        stderr(&out),
        format!("this derivation will be built:\n  {drv}\n2 checks planned\n")
    );
    let out = run(&fx, &["check", "--dry-run", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let statuses: Vec<Value> = json(&out)["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|check| check["status"].clone())
        .collect();
    assert_eq!(statuses, ["planned", "planned", "failed", "planned"]);
    assert!(fx.prefixes().is_empty(), "{:?}", fx.prefixes());
}

#[test]
fn no_checks_is_a_warning_but_a_malformed_set_is_an_error() {
    let fx = Fixture::cached();
    let warning = format!("warning: the flake has no checks for {}\n", system());
    let out = run(&fx, &["check"]);
    assert_success(&out);
    assert_eq!((stdout(&out).as_str(), stderr(&out)), ("", warning));
    let out = run(&fx, &["check", "--json"]);
    assert_success(&out);
    assert_eq!(json(&out), json!({ "system": system(), "checks": [] }));

    add(&fx, "checks = 5;");
    let out = run(&fx, &["check"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
}

#[test]
fn a_check_that_is_broken_or_no_derivation_fails() {
    let fx = Fixture::cached();
    add(
        &fx,
        r#"
      checks.${system} = {
        broken = { type = "derivation"; meta = { available = false; broken = true; };
          drvPath = throw "marked as broken"; outPath = throw "marked as broken"; };
        set = { a = hello; };
      };"#,
    );
    let out = run(&fx, &["check"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout(&out), "failed broken\nfailed set\n");
}

/// No fragment selects these names, so they must not pass or be left out, nor
/// select `a`.
#[test]
fn a_check_with_a_name_that_no_fragment_can_express_fails() {
    let fx = Fixture::cached();
    add(
        &fx,
        r#"checks.${system} = { a = hello // { b = fail; }; "" = hello; "a^out" = hello; "a\"b" = hello; "a\".\"b" = hello; };"#,
    );
    let out = run(&fx, &["check"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stdout(&out),
        "failed \npassed a\nfailed a\".\"b\nfailed a\"b\nfailed a^out\n",
        "{}",
        stderr(&out)
    );
}

/// The flake chooses the names, and must not add lines to the report with them.
#[test]
fn a_name_with_control_characters_stays_on_its_line() {
    let fx = Fixture::cached();
    let name = r#""a\npassed b\r""#;
    add(&fx, &format!("checks.${{system}}.{name} = 5;"));
    let out = run(&fx, &["check"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout(&out), "failed a\\npassed b\\r\n");
    let text = stderr(&out);
    assert!(text.contains(r"error: check 'a\npassed b\r': "), "{text}");
    assert!(
        text.ends_with("1 of 1 check failed: a\\npassed b\\r\n"),
        "{text}"
    );
    let out = run(&fx, &["check", "--json"]);
    assert_eq!(json(&out)["checks"][0]["name"], "a\npassed b\r");
    let out = run(&fx, &["check", "x"]);
    let text = stderr(&out);
    assert!(text.contains(r"it has a\npassed b\r"), "{text}");
}

/// Packages as nixpkgs marks them. Only `legacyPackages` has `never`.
const PACKAGES: &str = r#"
        inherit hello;
        zfail = fail;
        broken = refused { broken = true; };
        unsupported = refused { unsupported = true; };
        allowed = hello // { meta = { available = true; broken = true; }; };
"#;

fn with_refused(fx: &Fixture, extra: &str) {
    packages(fx, &format!("{PACKAGES}{extra}"));
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap().replacen(
        "      hello = mk",
        r#"      refused = meta: {
        type = "derivation";
        name = "refused";
        meta = { available = false; } // meta;
        drvPath = throw "refusing to evaluate";
        outPath = throw "refusing to evaluate";
      };
      hello = mk"#,
        1,
    );
    fs::write(&path, text).unwrap();
    add(fx, "legacyPackages.${system}.never = throw \"legacy\";");
}

#[test]
fn build_all_builds_every_package_nixpkgs_allows() {
    let fx = Fixture::cached();
    with_refused(&fx, "");
    let path = |attr: &str| {
        let out = run(&fx, &["build", attr]);
        assert_success(&out);
        stdout(&out)
    };
    let (hello, fail) = (path(".#hello"), path(".#zfail"));
    let skipped = format!(
        "warning: skipping package 'broken': nixpkgs marks it as broken\n\
         warning: skipping package 'unsupported': nixpkgs marks it as unsupported on {}\n",
        system()
    );
    let out = run(&fx, &["build", "--all"]);
    assert_success(&out);
    assert_eq!(stdout(&out), format!("{hello}{hello}{fail}"));
    assert_eq!(stderr(&out), skipped);

    let out = run(&fx, &["build", "--all", "--json", "."]);
    assert_success(&out);
    let value = json(&out);
    let entry = |name: &str, status: &str, out: &str| {
        let drv = fx.eval_raw(&format!(".#{name}.drvPath"));
        json!({ "name": name, "status": status, "drvPath": drv, "outputs": { "out": out } })
    };
    let skip = |name: &str| json!({ "name": name, "status": "skipped", "reason": name });
    let (hello, fail) = (hello.trim_end(), fail.trim_end());
    assert_eq!(
        value,
        json!([
            entry("allowed", "built", hello),
            skip("broken"),
            entry("hello", "built", hello),
            skip("unsupported"),
            entry("zfail", "built", fail),
        ])
    );
    let out = run(&fx, &["build", "--all", "--json", "--dry-run"]);
    assert_success(&out);
    let (hello, fail) = (fx.out_path("hello"), fx.out_path("zfail"));
    assert_eq!(
        json(&out),
        json!([
            entry("allowed", "planned", &hello),
            skip("broken"),
            entry("hello", "planned", &hello),
            skip("unsupported"),
            entry("zfail", "planned", &fail),
        ])
    );

    // Named, a package is never skipped, and its JSON has no new fields.
    assert_eq!(run(&fx, &["build", ".#broken"]).status.code(), Some(1));
    let out = run(&fx, &["build", ".#hello", "--json"]);
    assert_eq!(json(&out)[0].as_object().unwrap().len(), 2);
}

#[test]
fn build_all_stops_at_a_failure_unless_told_to_keep_going() {
    let fx = Fixture::cached();
    // Neither unfree nor a type error in `meta` is a reason to skip.
    with_refused(
        &fx,
        "b1 = refused { unfree = true; }; b2 = hello // { meta = 1 + \"\"; }; b3 = { a = hello; };",
    );
    let out = run(&fx, &["build", "--all"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout(&out), "");
    assert!(
        stderr(&out).contains("error: package 'b1': "),
        "{}",
        stderr(&out)
    );

    let out = run(&fx, &["build", "--all", "-k"]);
    assert_eq!(out.status.code(), Some(1));
    // The error in b2's `meta` does not hide that others are to be skipped.
    for name in ["broken", "unsupported"] {
        assert!(stderr(&out).contains(&format!("skipping package '{name}'")));
        assert!(!stderr(&out).contains(&format!("error: package '{name}'")));
    }
    // allowed, b2, hello and zfail.
    assert_eq!(stdout(&out).lines().count(), 4, "{}", stderr(&out));
    assert!(stderr(&out).contains("error: package 'b1': "));
    assert!(stderr(&out).contains("error: package 'b3': "));
}

#[test]
fn build_all_dry_run_names_what_would_be_built() {
    let fx = Fixture::cached();
    packages(&fx, "inherit hello; new = mk \"new\" { };");
    let out = run(&fx, &["build", "--all", "--dry-run", "--json"]);
    assert_success(&out);
    let drv = fx.eval_raw(".#new.drvPath");
    assert_eq!(
        stderr(&out),
        format!("this derivation will be built:\n  {drv}\n")
    );
    assert_eq!(json(&out)[1]["name"], "new");
    assert!(fx.prefixes().is_empty(), "{:?}", fx.prefixes());
}

#[test]
fn build_all_takes_flakes_and_no_link() {
    let fx = Fixture::cached();
    for reference in [
        ".#hello",
        ".#^dev",
        "/nix/store/00000000000000000000000000000000-x",
    ] {
        let out = run(&fx, &["build", "--all", reference]);
        assert_eq!(out.status.code(), Some(1));
        assert!(
            stderr(&out).contains("--all builds every package of a flake"),
            "{reference}: {}",
            stderr(&out)
        );
    }
    let out = run(&fx, &["build", "--all", "-o", "result"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("--all does not take --out-link"));

    packages(&fx, "");
    let out = run(&fx, &["build", "--all"]);
    assert_success(&out);
    assert_eq!(
        stderr(&out),
        format!("warning: flake '.' has no packages for {}\n", system())
    );
    // Upstream has no such flag.
    let out = fx.shim().args(["build", "--all"]).output().unwrap();
    assert_failure(
        &out,
        1,
        "error: unrecognised flag '--all'\nTry 'nix --help' for more information.\n",
    );
}

#[test]
fn a_flake_is_warned_about_once() {
    let fx = Fixture::cached();
    add(
        &fx,
        r#"checks.${system} = { a = hello; b = fail; c = hello; };"#,
    );
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    let text = text.replacen(
        "{\n",
        "{\n  nixConfig.extra-substituters = [ \"https://example.invalid\" ];\n",
        1,
    );
    fs::write(&path, text).unwrap();
    for args in [&["check"][..], &["build", "--all"]] {
        let out = run(&fx, args);
        let text = stderr(&out);
        let warning = "ignoring the caches and keys of flake";
        assert_eq!(text.matches(warning).count(), 1, "{text}");
        let value = "JDIX_EXTRA_SUBSTITUTERS=https://example.invalid";
        assert_eq!(text.matches(value).count(), 1, "{text}");
    }
}

/// Checks that run in the sandbox: the failure of one does not stop the next,
/// and its log is shown.
#[test]
fn checks_are_built_in_the_sandbox() {
    let Some(shell) = crate::sandbox_shell() else {
        return;
    };
    let fx = Fixture::new();
    packages(&fx, "inherit sh stdenv;");
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap().replacen(
        "      fail = mk",
        r#"      sh = mk "sh-${hello.name}" { };
      stdenv = mk "stdenv-${hello.name}" { shell = "${sh}/bin/sh"; };
      run = name: script: derivation {
        name = "${name}-${hello.name}";
        inherit system stdenv;
        builder = "${sh}/bin/sh";
        args = [ "-c" script ];
      };
      fail = mk"#,
        1,
    );
    fs::write(&path, text).unwrap();
    add(
        &fx,
        r#"checks.${system} = {
        lint = run "lint" "echo fine > $out";
        test = run "test" "echo assertion failed; exit 3";
        unit = run "unit" "echo fine > $out";
      };"#,
    );
    let bin = Node::Dir(vec![("sh", Node::File(shell, true))]);
    fx.publish("sh", &Node::Dir(vec![("bin", bin)]), &fx.trusted);
    fx.publish("stdenv", &Node::Dir(vec![]), &fx.trusted);

    let out = run(&fx, &["check", "--offline"]);
    assert_eq!(out.status.code(), Some(1));
    let text = stderr(&out);
    assert_eq!(
        stdout(&out),
        "passed lint\nfailed test\npassed unit\n",
        "{text}"
    );
    assert!(text.contains("error: check 'test': "), "{text}");
    assert!(text.contains("assertion failed"), "{text}");
    assert!(text.ends_with("1 of 3 checks failed: test\n"), "{text}");
}
