//! `jdix build`.
use super::args::Build;
use super::flakeref::Installable;
use super::flakeref::Outputs;
use super::realise::select_outputs;
use super::realise::{self, Purpose, Realised, Session};
use super::trust::one_line;
use super::{Context, Error, Result, store};
use jdix_flake::batch::{Evaluated, Package};
use jdix_flake::outputs::{Category, Unavailable};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// What to build, in order.
struct Wanted {
    /// The name of a package that `--all` found.
    name: Option<String>,
    selected: Selected,
}

enum Selected {
    Installable(jdix_flake::Result<Installable>),
    /// A package that `--all` leaves out, and why.
    Skipped(&'static str),
}

/// One built installable.
pub struct Built {
    pub drv_path: String,
    /// Output name, realised output, in the order upstream prints them.
    pub outputs: Vec<(String, Realised)>,
}

pub fn build(ctx: &Context, cmd: Build) -> Result<()> {
    let mut session = ctx.session()?;
    session.no_build |= cmd.dry_run;
    let wanted = references(&cmd)
        .into_iter()
        .map(|text| Wanted {
            name: None,
            selected: Selected::Installable(session.installable(&text)),
        })
        .collect();
    run(ctx, &session, &cmd, wanted, false)
}

/// `jdix build --all`: every package of each flake for this system.
pub fn build_all(ctx: &Context, cmd: Build) -> Result<()> {
    let mut session = ctx.session_once()?;
    // Not even what evaluation reads.
    session.no_build |= cmd.dry_run;
    let system = session.system();
    let mut wanted = Vec::new();
    let mut failed = false;
    for text in references(&cmd) {
        let Installable::Flake {
            flake,
            attr,
            outputs: Outputs::Default,
        } = session.installable(&text)?
        else {
            return Err(names_a_package(&text));
        };
        if !attr.is_empty() {
            return Err(names_a_package(&text));
        }
        let packages = match session.outputs(&flake, Category::Packages) {
            Ok(packages) => packages,
            Err(err) if ctx.globals.keep_going && !cmd.dry_run => {
                super::print_error(&err.into());
                failed = true;
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        if packages.is_empty() {
            ctx.warn(&format!("flake '{text}' has no packages for {system}"));
        }
        for package in packages {
            let selected = match package.unavailable {
                None => Selected::Installable(Ok(Installable::Flake {
                    flake: flake.clone(),
                    attr: package.attr,
                    outputs: Outputs::Default,
                })),
                Some(reason) => {
                    let (reason, text) = match reason {
                        Unavailable::Broken => ("broken", "nixpkgs marks it as broken".to_owned()),
                        Unavailable::Unsupported => (
                            "unsupported",
                            format!("nixpkgs marks it as unsupported on {system}"),
                        ),
                        _ => ("unavailable", "nixpkgs does not allow it".to_owned()),
                    };
                    ctx.warn(&format!(
                        "skipping package '{}': {text}",
                        one_line(&package.name)
                    ));
                    Selected::Skipped(reason)
                }
            };
            wanted.push(Wanted {
                name: Some(package.name),
                selected,
            });
        }
    }
    run(ctx, &session, &cmd, wanted, failed)
}

fn names_a_package(text: &str) -> Error {
    Error::Usage(format!(
        "--all builds every package of a flake, so '{text}' cannot select one"
    ))
}

/// The references as typed, or the flake here.
fn references(cmd: &Build) -> Vec<String> {
    if cmd.installables.is_empty() {
        vec![".".to_owned()]
    } else {
        cmd.installables.clone()
    }
}

/// Build `wanted`, then link and print the outputs. `failed` if something
/// already did.
fn run(
    ctx: &Context,
    session: &Session,
    cmd: &Build,
    wanted: Vec<Wanted>,
    mut failed: bool,
) -> Result<()> {
    if cmd.dry_run {
        return dry_run(session, wanted, cmd.json);
    }
    let mut built = Vec::new();
    let mut entries = Vec::new();
    each(session, wanted, |name, target| {
        if let Ok(Target::Skipped(reason)) = target {
            entries.push(skipped(name, reason));
            return Ok(());
        }
        if let Ok(Target::Package(package, _)) = &target {
            super::decide::build(ctx, package.flake);
        }
        match target.and_then(|target| build_one(session, target)) {
            Ok(b) => {
                entries.push(json(name, "built", &b));
                built.push(b);
            }
            Err(err) if ctx.globals.keep_going => {
                super::print_error(&in_package(name, err));
                failed = true;
            }
            Err(err) => return Err(in_package(name, err)),
        }
        Ok(())
    })?;
    if !cmd.no_link {
        let base = cmd
            .out_link
            .clone()
            .unwrap_or_else(|| PathBuf::from("result"));
        for (i, b) in built.iter().enumerate() {
            for (name, realised) in &b.outputs {
                let link = link_name(&base, i, name);
                store::link_root(&session.root, &link, &realised.path)?;
            }
        }
    }
    let mut out = std::io::stdout().lock();
    if cmd.json {
        writeln!(out, "{}", super::sorted(entries.into()))?;
    } else if cmd.print_out_paths {
        for b in &built {
            for (_, realised) in &b.outputs {
                writeln!(out, "{}", realised.path.display())?;
            }
        }
    }
    if failed { Err(Error::Exit(1)) } else { Ok(()) }
}

/// Say which package of `--all` failed. An installable is named already.
fn in_package(name: Option<&str>, err: Error) -> Error {
    match name {
        Some(name) => Error::msg(format!("package '{}': {err}", one_line(name))),
        None => err,
    }
}

// `result`, `result-dev`, `result-1`, `result-1-dev`: as the Nix manual
// describes, every output but `out` adds its name, whatever its position.
fn link_name(base: &Path, index: usize, output: &str) -> PathBuf {
    let mut name = base.as_os_str().to_owned();
    if index > 0 {
        name.push(format!("-{index}"));
    }
    if output != "out" {
        name.push(format!("-{output}"));
    }
    PathBuf::from(name)
}

fn json(name: Option<&str>, status: &str, b: &Built) -> serde_json::Value {
    let outputs: BTreeMap<_, _> = b
        .outputs
        .iter()
        .map(|(name, r)| (name.clone(), r.path.display().to_string()))
        .collect();
    entry(name, status, &b.drv_path, &outputs)
}

/// Only `--all` gives a name, and only then has the entry one and a status.
fn entry(
    name: Option<&str>,
    status: &str,
    drv_path: &str,
    outputs: &BTreeMap<String, String>,
) -> serde_json::Value {
    let mut entry = serde_json::json!({ "drvPath": drv_path, "outputs": outputs });
    if let Some(name) = name {
        entry["name"] = name.into();
        entry["status"] = status.into();
    }
    entry
}

fn skipped(name: Option<&str>, reason: &str) -> serde_json::Value {
    serde_json::json!({ "name": name, "status": "skipped", "reason": reason })
}

/// What an installable names, evaluated.
enum Target<'a> {
    Package(Box<Evaluated<'a>>, Outputs),
    StorePath(String),
    /// Nothing to do, and why.
    Skipped(&'static str),
}

/// Evaluate `wanted` concurrently and call `finish` with the name and target of
/// each in order, until it fails.
fn each(
    session: &Session,
    wanted: Vec<Wanted>,
    mut finish: impl FnMut(Option<&str>, Result<Target<'_>>) -> Result<()>,
) -> Result<()> {
    let packages: Vec<_> = wanted
        .iter()
        .map(|wanted| match &wanted.selected {
            Selected::Installable(Ok(Installable::Flake { flake, attr, .. })) => Some(Package {
                flake: flake.clone(),
                attr: attr.clone(),
            }),
            _ => None,
        })
        .collect();
    let mut wanted = wanted.into_iter();
    session.evaluate_packages(&packages, |_, evaluated| {
        let Wanted { name, selected } = wanted.next().expect("one result per installable");
        let installable = match selected {
            Selected::Installable(installable) => installable,
            Selected::Skipped(reason) => {
                return finish(name.as_deref(), Ok(Target::Skipped(reason)));
            }
        };
        let target = match (installable, evaluated) {
            (Ok(Installable::Flake { outputs, .. }), Some(evaluated)) => evaluated
                .map(|evaluated| Target::Package(Box::new(evaluated), outputs))
                .map_err(Error::from),
            (Ok(Installable::StorePath(path)), _) => Ok(Target::StorePath(path)),
            (Err(err), _) => Err(err.into()),
            (Ok(Installable::Flake { .. }), None) => unreachable!("every package is evaluated"),
        };
        finish(name.as_deref(), target)
    })
}

fn build_one(session: &Session, target: Target<'_>) -> Result<Built> {
    let (package, outputs) = match target {
        Target::Package(package, outputs) => (package, outputs),
        Target::StorePath(path) => return built_store_path(session, &path),
        Target::Skipped(_) => unreachable!("the caller reports it"),
    };
    let closure = &package.resolved.closure;
    let mut realised = Vec::new();
    for output in select_outputs(closure, &outputs)? {
        let r = session.realise_evaluated(&package, Purpose::Build(&output))?;
        realised.push((output, r));
    }
    Ok(Built {
        drv_path: closure.drv_path.clone(),
        outputs: realised,
    })
}

/// Say so if an earlier version of jdix made a realised path, which only the
/// flake can replace.
pub(super) fn warn_outdated(session: &Session, path: &str, realised: &Realised) {
    if store::is_outdated(&session.root, realised) {
        super::warn(&format!(
            "an earlier jdix relocated '{path}', and what that version got wrong stays broken: some programs can show wrong text, fail or not start, and R can fail to load packages; build it from its flake again"
        ));
    }
}

// A store path installable names an object jdix already realised.
fn built_store_path(session: &Session, path: &str) -> Result<Built> {
    let found = store::find_realised(&session.root, path)?.ok_or_else(|| {
        Error::msg(format!(
            "path '{path}' is not valid in jdix's store; build it from its flake first"
        ))
    })?;
    let found = match session.self_contained {
        false => found,
        true => store::find_self_contained(&session.root, path)?.ok_or_else(|| {
            Error::msg(format!(
                "path '{path}' uses files that it shares with other builds; build it from its flake with --self-contained first"
            ))
        })?,
    };
    warn_outdated(session, path, &found);
    Ok(Built {
        drv_path: String::new(),
        outputs: vec![("out".into(), found)],
    })
}

fn dry_run(session: &Session, wanted: Vec<Wanted>, as_json: bool) -> Result<()> {
    let mut entries = Vec::new();
    let mut to_build = Vec::new();
    each(session, wanted, |name, target| {
        let (package, outputs) = match target.map_err(|err| in_package(name, err))? {
            Target::Package(package, outputs) => (package, outputs),
            // Nothing to build: report it as a build would, or fail as one.
            Target::StorePath(path) => {
                entries.push(json(name, "planned", &built_store_path(session, &path)?));
                return Ok(());
            }
            Target::Skipped(reason) => {
                entries.push(skipped(name, reason));
                return Ok(());
            }
        };
        let planned = plan(session, &package, &outputs, &mut to_build)
            .map_err(|err| in_package(name, err))?;
        let drv_path = &package.resolved.closure.drv_path;
        entries.push(entry(name, "planned", drv_path, &planned));
        Ok(())
    })?;
    announce_builds(&to_build);
    if as_json {
        println!("{}", super::sorted(entries.into()));
    }
    Ok(())
}

/// The logical paths of the outputs a build of `package` would give. Adds its
/// derivation to `to_build` unless they are here or in a cache.
pub fn plan(
    session: &Session,
    package: &Evaluated<'_>,
    outputs: &Outputs,
    to_build: &mut Vec<String>,
) -> Result<BTreeMap<String, String>> {
    let closure = &package.resolved.closure;
    let mut map = BTreeMap::new();
    let mut cached = true;
    for name in select_outputs(closure, outputs)? {
        let logical = closure.outputs()[&name].clone();
        // A build reuses what it realised or can replay before it asks a cache.
        if !session.reusable(&logical)?
            && let Some(key) = realise::narinfo_key(&logical)
        {
            match session.substitute(&key) {
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => cached = false,
                Err(err) => return Err(err.into()),
            }
        }
        map.insert(name, logical);
    }
    if !cached && !to_build.contains(&closure.drv_path) {
        to_build.push(closure.drv_path.clone());
    }
    Ok(map)
}

/// Say which derivations a build would build here.
pub fn announce_builds(to_build: &[String]) {
    match to_build.len() {
        0 => return,
        1 => jdix_ui::progress::eprintln("this derivation will be built:"),
        n => jdix_ui::progress::eprintln(&format!("these {n} derivations will be built:")),
    }
    for drv in to_build {
        jdix_ui::progress::eprintln(&format!("  {drv}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_names() {
        let base = Path::new("result");
        assert_eq!(link_name(base, 0, "out"), Path::new("result"));
        assert_eq!(link_name(base, 0, "dev"), Path::new("result-dev"));
        assert_eq!(link_name(base, 1, "out"), Path::new("result-1"));
        assert_eq!(link_name(base, 1, "dev"), Path::new("result-1-dev"));
    }
}
