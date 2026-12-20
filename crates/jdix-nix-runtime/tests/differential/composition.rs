//! Each isolated case computes a derivation's argument vector. Keeping features
//! separate lets the full flakes expose interactions without masking all gaps
//! behind the first unsupported syntax error.
use super::{NixRuntime, Probe, compare};
use std::{io, path::Path};

const ARGUMENTS: &[(&str, &str)] = &[
    // A lexical binding outranks a with-scope. The most recent with wins
    // among dynamic bindings. Unneeded scopes should stay unforced.
    (
        "with-shadow",
        r#"let mode = "debug"; in with { mode = "release"; flag = "-g"; }; [ mode flag ]"#,
    ),
    (
        "with-nested",
        r#"with { mode = "debug"; target = "cli"; }; with { mode = "release"; }; [ mode target ]"#,
    ),
    (
        "with-unused",
        r#"let flags = [ "--local" ]; in with (throw "unused"); flags"#,
    ),
    (
        "with-helper",
        r#"with { flag = name: "--enable-${name}"; }; [ (flag "docs") ]"#,
    ),
    (
        "equal-version",
        r#"if ("v" + "2") == "v2" then [ "--stable" ] else throw "wrong version""#,
    ),
    (
        "equal-record",
        r#"let x = { flags = [ "-g" ]; debug = true; }; in if x == { debug = true; flags = [ "-g" ]; } then x.flags else []"#,
    ),
    (
        "equal-early-exit",
        r#"if [ "a" (throw "unused") ] != [ "b" "c" ] then [ "--changed" ] else []"#,
    ),
    (
        "equal-type",
        r#"if 2 == "2" then [ "--coerced" ] else [ "--typed" ]"#,
    ),
    (
        "map-capture",
        r#"let prefix = "-I"; in builtins.map (dir: prefix + dir) [ "src" "include" ]"#,
    ),
    (
        "map-global",
        r#"map (p: p.name) [ { name = "api"; } { name = "cli"; } ]"#,
    ),
    (
        "map-lazy",
        r#"let names = builtins.map (p: p.name) [ (throw "unused") { name = "cli"; } ]; in [ (builtins.elemAt names 1) ]"#,
    ),
    (
        "map-empty",
        r#"[ "--base" ] ++ builtins.map (throw "unused") []"#,
    ),
    (
        "coerce-version",
        r#"let n = 6 + 1; in [ "--version=${builtins.toString n}" ]"#,
    ),
    (
        "coerce-list",
        r#"[ (builtins.toString [ "tool" [ 2 true ] false null ]) ]"#,
    ),
    (
        "coerce-custom",
        r#"let spec = { name = "cli"; __toString = x: x.name; }; in [ (builtins.toString spec) ]"#,
    ),
    (
        "coerce-arguments",
        r#"[ "--jobs" 4 "--enabled" true false null ]"#,
    ),
    (
        "indent-blank",
        "[ ''\n    first\n\n      second\n    last\n  '' ]",
    ),
    (
        "indent-interpolation",
        r#"let tool = "formatter"; in [ ''
      name=${tool}
      mode=fast
    '' ]"#,
    ),
    (
        "indent-literal",
        r#"[ ''literal ''${HOME} and ${"expanded"}'' ]"#,
    ),
    ("indent-quotes", r#"[ ''label = "build"; marker = ''';'' ]"#),
    (
        "pattern-forward",
        r#"({ prefix ? name, name ? "cli" }: [ prefix ]) {}"#,
    ),
    (
        "pattern-lazy",
        r#"({ extra ? throw "unused", name, ... }: [ name ]) { name = "cli"; debug = true; }"#,
    ),
    (
        "pattern-alias",
        r#"(spec@{ name, ... }: [ name spec.mode ]) { name = "cli"; mode = "release"; }"#,
    ),
    (
        "pattern-raw-default",
        r#"({ mode ? "fast" }@spec: [ mode (spec.mode or "absent") ]) {}"#,
    ),
    (
        "list-filter",
        r#"let flags = builtins.filter (s: s.enabled) [ { enabled = false; } { enabled = true; flag = "-g"; } ]; in [ (builtins.elemAt flags 0).flag ]"#,
    ),
    (
        "list-join",
        r#"[ (builtins.concatStringsSep "," [ "api" "cli" ]) ]"#,
    ),
    (
        "attr-keys",
        r#"builtins.attrNames { search = throw "unused"; index = true; }"#,
    ),
    (
        "attr-table",
        r#"let tools = builtins.listToAttrs [ { name = "cli"; value = "first"; } { name = "cli"; value = "second"; } ]; in [ tools.cli ]"#,
    ),
];

const FLAKES: &[(&str, &str)] = &[
    ("flake-defaults", include_str!("composition/defaults.nix")),
    ("flake-profiles", include_str!("composition/profiles.nix")),
    ("flake-release", include_str!("composition/release.nix")),
    ("flake-manifest", include_str!("composition/manifest.nix")),
];

pub(super) fn run(runtime: &NixRuntime, dir: &Path) -> io::Result<()> {
    for &(name, args) in ARGUMENTS {
        compare(
            runtime,
            dir,
            name,
            Probe::Package(&format!("args = {args};")),
        )?;
    }
    for &(name, source) in FLAKES {
        compare(runtime, dir, name, Probe::Flake(source))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;

    #[test]
    fn composition_cases_have_distinct_names() {
        let names: BTreeSet<_> = ARGUMENTS
            .iter()
            .chain(FLAKES)
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names.len(), ARGUMENTS.len() + FLAKES.len());
        assert_eq!(names.len(), 32);
    }

    #[test]
    fn full_flakes_use_their_own_package_names_and_arguments() {
        for (name, expected_name, expected_args) in [
            (
                "flake-defaults",
                "reporter",
                vec!["--format", "json", "--output", "reporter.json"],
            ),
            ("flake-profiles", "reporter-lean", vec!["--strip"]),
        ] {
            let (_, src) = FLAKES.iter().find(|(key, _)| *key == name).unwrap();
            let probe = Probe::Flake(src);
            assert_eq!(
                probe.native(&probe.source()).unwrap(),
                json!([
                    expected_name,
                    "x86_64-linux",
                    "/never/run/this",
                    expected_args
                ])
            );
        }
    }
}
