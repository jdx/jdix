//! One-time Linux compatibility probe. See README.md for the measurement boundary.
mod composition;

use mise_pkg_nix_eval::{Value, evaluate, evaluate_output, plan_locked_package};
use mise_pkg_nix_runtime::NixRuntime;
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Error};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Instant;

const LOCK: &str = include_str!("../fixtures/simple/flake.lock");
const UNBOUND: &str = "args = if true then [] else probeUndefined;";
const SYSTEM: &str = "x86_64-linux";
const NATIVE_RUNS: usize = 101;
const REFERENCE_RUNS: usize = 3;
type Outcome = Result<Json, String>;

fn plain(value: Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(v) => v.into(),
        Value::Int(v) => v.into(),
        Value::String(v) => v.into(),
        Value::List(v) => Json::Array(v.into_iter().map(plain).collect()),
        Value::Attrs(v) => Json::Object(v.into_iter().map(|(k, v)| (k, plain(v))).collect()),
    }
}

fn flake(body: &str) -> String {
    format!(
        r#"{{
      outputs = {{ self }}: {{
        packages.{SYSTEM}.default = builtins.derivation {{
          name = "probe";
          system = "{SYSTEM}";
          builder = "/never/run/this";
          {body}
        }};
        checks = throw "unselected";
      }};
    }}"#
    )
}

enum Probe<'a> {
    Expression(&'a str),
    Output(&'a str),
    Package(&'a str),
    Flake(&'a str),
}

impl Probe<'_> {
    fn source(&self) -> String {
        match self {
            Self::Expression(expr) => flake(&format!("args = [ (builtins.toJSON ({expr})) ];")),
            Self::Output(src) => flake(&format!(
                r#"args = [ (builtins.toJSON ((({src}).outputs {{ release = "r1"; }}).chosen)) ];"#
            )),
            Self::Package(body) => flake(body),
            Self::Flake(src) => (*src).to_owned(),
        }
    }

    fn native(&self, source: &str) -> Outcome {
        match self {
            Self::Expression(expr) => evaluate(expr).map(plain),
            Self::Output(src) => evaluate_output(
                src,
                &[("release".into(), Value::String("r1".into()))].into(),
                &["chosen"],
            )
            .map(plain),
            Self::Package(_) | Self::Flake(_) => {
                plan_locked_package(source, LOCK, SYSTEM, "default")
                    .map(|plan| json!([plan.name, plan.system, plan.builder, plan.args]))
            }
        }
        .map_err(|e| e.to_string())
    }

    fn reference(&self, runtime: &NixRuntime, dir: &Path) -> io::Result<Outcome> {
        let plan = match runtime.plan(dir, SYSTEM, "default") {
            Ok(plan) => plan.derivation,
            // Only the deliberately unbound name in the negative case is expected.
            // A failed sandbox, unsupported JSON, etc. must abort the run.
            Err(e)
                if matches!(self, Self::Package(UNBOUND))
                    && e.to_string()
                        .contains("error: undefined variable 'probeUndefined'") =>
            {
                return Ok(Err("undefined variable probeUndefined".into()));
            }
            Err(e) => return Err(e),
        };
        Ok(Ok(match self {
            Self::Expression(_) | Self::Output(_) => {
                let encoded = plan["args"][0]
                    .as_str()
                    .ok_or_else(|| Error::other("missing reference argument"))?;
                serde_json::from_str(encoded)?
            }
            Self::Package(_) | Self::Flake(_) => {
                json!([plan["name"], plan["system"], plan["builder"], plan["args"]])
            }
        }))
    }
}

fn median<T: PartialEq>(
    runs: usize,
    mut run: impl FnMut() -> io::Result<T>,
) -> io::Result<(T, u128)> {
    let mut times = Vec::with_capacity(runs);
    let mut previous = None;
    for _ in 0..runs {
        let start = Instant::now();
        let value = run()?;
        times.push(start.elapsed().as_nanos());
        if previous.as_ref().is_some_and(|v| v != &value) {
            return Err(Error::other("inconsistent results across repetitions"));
        }
        previous = Some(value);
    }
    times.sort_unstable();
    Ok((previous.unwrap(), times[runs / 2]))
}

fn status(native: &Outcome, reference: &Outcome) -> &'static str {
    match (native, reference) {
        (Ok(a), Ok(b)) if a == b => "match",
        (Ok(_), Ok(_)) => "value-mismatch",
        (Ok(_), Err(_)) => "native-only",
        (Err(_), Ok(_)) => "native-rejected",
        (Err(_), Err(_)) => "both-rejected",
    }
}

fn compare(runtime: &NixRuntime, dir: &Path, name: &str, probe: Probe) -> io::Result<()> {
    let source = probe.source();
    fs::write(dir.join("flake.nix"), &source)?;
    let (reference, reference_ns) = median(REFERENCE_RUNS, || probe.reference(runtime, dir))
        .map_err(|e| Error::other(format!("{name}: {e}")))?;
    let (native, native_ns) = median(NATIVE_RUNS, || Ok(probe.native(&source)))?;
    let outcome = status(&native, &reference);
    if outcome == "value-mismatch" {
        eprintln!("value-mismatch in {name}: native {native:?}, reference {reference:?}");
    }
    println!(
        "{}",
        json!({
            "case": name, "status": outcome,
            "native": native, "reference": reference,
            "native_ns": native_ns, "reference_ns": reference_ns
        })
    );
    Ok(())
}

fn baseline(runtime: &NixRuntime, dir: &Path) -> io::Result<()> {
    let expressions: BTreeMap<String, String> =
        serde_json::from_str(include_str!("expressions.json"))?;
    for (name, expr) in &expressions {
        compare(runtime, dir, name, Probe::Expression(expr))?;
    }
    for (name, src) in [
        (
            "output-lazy",
            r#"{ outputs = { release }: { chosen = release + "-test"; other = throw "unused"; }; }"#,
        ),
        (
            "output-recursive",
            r#"{ outputs = inputs: rec { chosen = [ tag inputs.release ]; tag = "tool"; }; }"#,
        ),
    ] {
        compare(runtime, dir, name, Probe::Output(src))?;
    }
    for (name, body) in [
        ("plan-default-args", ""),
        (
            "plan-lazy-args",
            r#"args = let word = "head"; in [ "${word}!" ] ++ [ "tail" ];"#,
        ),
        ("plan-coercion", "args = [ 42 true ];"),
        ("plan-environment", r#"mode = "debug";"#),
        ("plan-multiple-outputs", r#"outputs = [ "out" "doc" ];"#),
        ("plan-unused-name", UNBOUND),
    ] {
        compare(runtime, dir, name, Probe::Package(body))?;
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let run = match (args.next().as_deref(), args.next()) {
        (None | Some("baseline"), None) => baseline,
        (Some("composition"), None) => composition::run,
        _ => return Err(Error::other("usage: run.sh [baseline|composition]")),
    };
    let archive = std::env::var_os("MISE_PKG_TEST_NIX_ARCHIVE").ok_or_else(|| {
        Error::other("set MISE_PKG_TEST_NIX_ARCHIVE to a local official Linux Nix 2.36.0 tar.xz")
    })?;
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let runtime = NixRuntime::provision_linux(&root.path().join("cache"), |_| File::open(archive))?;
    let dir = root.path().join("source");
    fs::create_dir(&dir)?;
    fs::write(dir.join("flake.lock"), LOCK)?;

    run(&runtime, &dir)?;
    root.close()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inconsistent_samples_and_infrastructure_errors_fail() {
        let mut n = 0;
        assert!(
            median(3, || {
                n += 1;
                Ok(n)
            })
            .is_err()
        );
        assert!(median::<()>(3, || Err(Error::other("sandbox unavailable"))).is_err());
    }

    #[test]
    fn compare_structured_values_and_preserve_rejections() {
        let value = plain(evaluate(r#"{ a = [ null true 3 "4" ]; }"#).unwrap());
        let good = Ok(json!({"a": [null, true, 3, "4"]}));
        let wrong = Ok(json!({"a": [null, true, 3, 4]}));
        let error = Err("no result".into());
        assert_eq!(status(&Ok(value), &good), "match");
        assert_eq!(status(&good, &wrong), "value-mismatch");
        assert_eq!(status(&good, &error), "native-only");
        assert_eq!(status(&error, &good), "native-rejected");
        assert_eq!(status(&error, &error), "both-rejected");
    }
}
