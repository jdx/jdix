//! `jdix check`.
use super::build::{announce_builds, plan};
use super::flakeref::{self, Outputs};
use super::native::Check;
use super::realise::{Purpose, Session, select_outputs};
use super::trust::one_line;
use super::{Context, Error, Result, error_text, redact_text};
use jdix_core::printable::printable_lines;
use jdix_flake::batch::{Evaluated, Package};
use jdix_flake::outputs::{Category, Output};
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Passed,
    Failed,
    /// Not reached after a failure with `--fail-fast`.
    Skipped,
    /// Evaluated by a dry run.
    Planned,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Planned => "planned",
        }
    }
}

/// What became of one check.
struct Outcome {
    status: Status,
    /// Absent when the check did not evaluate or was skipped.
    drv_path: Option<String>,
    error: Option<Error>,
}

/// Why the run ended before the last check.
enum Stop {
    FailFast,
    Error(Error),
}

pub fn check(ctx: &Context, cmd: &Check) -> Result<()> {
    let mut session = ctx.session_once()?;
    // Not even what evaluation reads.
    session.no_build |= cmd.dry_run;
    let system = session.system();
    let flake = flakeref::parse_flake(
        cmd.flake.as_deref().unwrap_or("."),
        super::flake::home().as_deref(),
    )?;
    let checks = select(
        session.outputs(&flake, Category::Checks)?,
        &cmd.names,
        &system,
    )?;
    if checks.is_empty() {
        ctx.warn(&format!("the flake has no checks for {system}"));
    }
    let packages: Vec<_> = checks
        .iter()
        .map(|check| {
            Some(Package {
                flake: flake.clone(),
                attr: check.attr.clone(),
            })
        })
        .collect();

    let mut results = Vec::new();
    let mut to_build = Vec::new();
    let mut failed = Vec::new();
    let mut finish = |name: &str, outcome: &Outcome| -> Result<()> {
        // The flake chooses the names, and must not add lines with them.
        let shown = one_line(name);
        if let Some(err) = &outcome.error {
            let text = error_text(&format!("check '{shown}': {err}"));
            jdix_ui::progress::eprintln(&text);
            failed.push(shown.clone());
        }
        if cmd.json {
            results.push(entry(name, outcome));
        } else {
            jdix_ui::progress::println(&format!("{} {shown}", outcome.status.name()))?;
        }
        Ok(())
    };
    let mut done = 0;
    let run = session.evaluate_packages(&packages, |i, evaluated| {
        let evaluated = evaluated.expect("every check is evaluated");
        let outcome = match evaluated {
            Ok(package) if cmd.dry_run => dry_run(&session, &package, &mut to_build),
            Ok(package) => build(&session, &package),
            Err(err) => Outcome {
                status: Status::Failed,
                drv_path: None,
                error: Some(err.into()),
            },
        };
        done = i + 1;
        finish(&checks[i].name, &outcome).map_err(Stop::Error)?;
        if cmd.fail_fast && outcome.status == Status::Failed {
            return Err(Stop::FailFast);
        }
        Ok(())
    });
    if let Err(Stop::Error(err)) = run {
        return Err(err);
    }
    for check in &checks[done..] {
        let skipped = Outcome {
            status: Status::Skipped,
            drv_path: None,
            error: None,
        };
        finish(&check.name, &skipped)?;
    }

    announce_builds(&to_build);
    if cmd.json {
        println!(
            "{}",
            super::sorted(json!({ "system": system, "checks": results }))
        );
    }
    if !checks.is_empty() && ctx.globals.verbosity >= 0 {
        let text = summary(checks.len(), &failed, cmd.dry_run);
        jdix_ui::progress::eprintln(&redact_text(&text));
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(Error::Exit(1))
    }
}

/// The checks to run, in name order: all of them, or those `names` asks for.
fn select(all: Vec<Output>, names: &[String], system: &str) -> Result<Vec<Output>> {
    if names.is_empty() {
        return Ok(all);
    }
    let wanted: BTreeSet<&str> = names.iter().map(String::as_str).collect();
    let missing: Vec<&str> = wanted
        .iter()
        .copied()
        .filter(|name| all.iter().all(|check| check.name != *name))
        .collect();
    if missing.is_empty() {
        return Ok(all
            .into_iter()
            .filter(|check| wanted.contains(check.name.as_str()))
            .collect());
    }
    let mut text = format!(
        "the flake has no {} for {system}",
        missing
            .iter()
            .map(|name| format!("check '{}'", one_line(name)))
            .collect::<Vec<_>>()
            .join(" or ")
    );
    if all.is_empty() {
        text += ", and no other checks";
    } else {
        let names: Vec<_> = all.iter().map(|check| one_line(&check.name)).collect();
        text += &format!("; it has {}", names.join(", "));
    }
    // It looks like the reference that other commands take there.
    if missing
        .iter()
        .any(|name| *name == "." || name.contains(['#', ':', '/']))
    {
        text += "\nArguments are names of checks. To check another flake, use --flake <ref>";
    }
    Err(Error::msg(text))
}

fn build(session: &Session, package: &Evaluated<'_>) -> Outcome {
    let closure = &package.resolved.closure;
    let built = select_outputs(closure, &Outputs::Default).and_then(|names| {
        for name in names {
            session.realise_evaluated(package, Purpose::Build(&name))?;
        }
        Ok(())
    });
    outcome(
        &closure.drv_path,
        Status::Passed,
        built.map_err(Error::from),
    )
}

fn dry_run(session: &Session, package: &Evaluated<'_>, to_build: &mut Vec<String>) -> Outcome {
    let planned = plan(session, package, &Outputs::Default, to_build).map(|_| ());
    outcome(&package.resolved.closure.drv_path, Status::Planned, planned)
}

fn outcome(drv_path: &str, success: Status, result: Result<()>) -> Outcome {
    let error = result.err();
    Outcome {
        status: if error.is_some() {
            Status::Failed
        } else {
            success
        },
        drv_path: Some(drv_path.to_owned()),
        error,
    }
}

fn entry(name: &str, outcome: &Outcome) -> Value {
    let mut entry = json!({ "name": name, "status": outcome.status.name() });
    if let Some(drv_path) = &outcome.drv_path {
        entry["drvPath"] = drv_path.as_str().into();
    }
    if let Some(err) = &outcome.error {
        entry["error"] = printable_lines(&redact_text(&err.to_string())).into();
    }
    entry
}

fn summary(total: usize, failed: &[String], dry_run: bool) -> String {
    let checks = if total == 1 { "check" } else { "checks" };
    if !failed.is_empty() {
        format!(
            "{} of {total} {checks} failed: {}",
            failed.len(),
            failed.join(", ")
        )
    } else if dry_run {
        format!("{total} {checks} planned")
    } else {
        format!("{total} {checks} passed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_has_the_error_as_it_is_printed() {
        let outcome = Outcome {
            status: Status::Failed,
            drv_path: None,
            error: Some(Error::msg("a\u{1b}[2J\n\tb")),
        };
        let entry = entry("x\u{1b}", &outcome);
        assert_eq!(entry["error"], "a\\u{1b}[2J\n\tb");
        assert_eq!(entry["name"], "x\u{1b}");
    }

    #[test]
    fn summaries() {
        assert_eq!(summary(1, &[], false), "1 check passed");
        assert_eq!(summary(3, &[], true), "3 checks planned");
        assert_eq!(
            summary(14, &["clippy".into(), "fmt".into()], false),
            "2 of 14 checks failed: clippy, fmt"
        );
    }
}
