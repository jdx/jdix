//! `jdix build`.
use super::args::Build;
use super::flakeref::{self, Installable, Outputs};
use super::realise::{self, Purpose, Realised, Session};
use super::{Context, Error, Result, store};
use mise_pkg_nix_build::{FlakeClosure, Installable as Select};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// One built installable.
pub struct Built {
    pub drv_path: String,
    /// Output name, realised output, in the order upstream prints them.
    pub outputs: Vec<(String, Realised)>,
}

pub fn build(ctx: &Context, cmd: Build) -> Result<()> {
    let session = Session::new(ctx)?;
    let texts = if cmd.installables.is_empty() {
        vec![".".to_owned()]
    } else {
        cmd.installables.clone()
    };
    if cmd.dry_run {
        return dry_run(&session, &texts, cmd.json);
    }
    let mut built = Vec::new();
    let mut failures = Vec::new();
    for text in &texts {
        match build_one(&session, text) {
            Ok(b) => built.push(b),
            Err(err) if ctx.globals.keep_going => {
                super::print_error(&err);
                failures.push(text.clone());
            }
            Err(err) => return Err(err),
        }
    }
    if !cmd.no_link {
        let base = cmd
            .out_link
            .clone()
            .unwrap_or_else(|| PathBuf::from("result"));
        for (i, b) in built.iter().enumerate() {
            for (j, (name, realised)) in b.outputs.iter().enumerate() {
                let link = link_name(&base, i, if j == 0 { None } else { Some(name) });
                store::link_root(&session.root, &link, &realised.path)?;
            }
        }
    }
    let mut out = std::io::stdout().lock();
    if cmd.json {
        let value: Vec<_> = built.iter().map(json).collect();
        writeln!(out, "{}", serde_json::to_string(&value)?)?;
    } else if cmd.print_out_paths {
        for b in &built {
            for (_, realised) in &b.outputs {
                writeln!(out, "{}", realised.path.display())?;
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(Error::Exit(1))
    }
}

// `result`, `result-dev`, `result-1`, `result-1-dev`, as the Nix manual
// describes for extra outputs and installables.
fn link_name(base: &Path, index: usize, output: Option<&str>) -> PathBuf {
    let mut name = base.as_os_str().to_owned();
    if index > 0 {
        name.push(format!("-{index}"));
    }
    if let Some(output) = output {
        name.push(format!("-{output}"));
    }
    PathBuf::from(name)
}

fn json(b: &Built) -> serde_json::Value {
    let outputs: BTreeMap<_, _> = b
        .outputs
        .iter()
        .map(|(name, r)| (name.clone(), r.path.display().to_string()))
        .collect();
    serde_json::json!({ "drvPath": b.drv_path, "outputs": outputs })
}

/// The outputs an installable selects, sorted by logical store path when
/// there are several, as upstream prints them.
pub fn select_outputs(closure: &FlakeClosure, outputs: &Outputs) -> Result<Vec<String>> {
    let all = closure.outputs();
    let mut names: Vec<String> = match outputs {
        Outputs::Default => vec![closure.output_name.clone().ok_or_else(|| {
            Error::msg(format!(
                "derivation '{}' has no usable 'outputName'; select an output with '^'",
                closure.drv_path
            ))
        })?],
        Outputs::All => all.keys().cloned().collect(),
        Outputs::Names(names) => names.clone(),
    };
    for name in &names {
        if !all.contains_key(name) {
            return Err(Error::msg(format!(
                "derivation '{}' does not have wanted outputs '{name}'",
                closure.drv_path
            )));
        }
    }
    names.sort_by(|a, b| all[a].cmp(&all[b]));
    names.dedup();
    Ok(names)
}

fn build_one(session: &Session<'_>, text: &str) -> Result<Built> {
    let (flake, attr, outputs) = match flakeref::parse_installable(text)? {
        Installable::Flake {
            flake,
            attr,
            outputs,
        } => (flake, attr, outputs),
        Installable::StorePath(path) => return built_store_path(session, &path),
    };
    let (flake, inputs) = session.open(&flake)?;
    let fetches = session.fetches();
    let resolved = session.resolve(&flake, &inputs, Select::Package(&attr), &fetches)?;
    let names = select_outputs(&resolved.closure, &outputs)?;
    let mut realised = Vec::new();
    for name in names {
        let r = session.realise(&flake, &resolved, Purpose::Build(&name), &fetches)?;
        realised.push((name, r));
    }
    Ok(Built {
        drv_path: resolved.closure.drv_path.clone(),
        outputs: realised,
    })
}

// A store path installable names an object jdix already realised.
fn built_store_path(session: &Session<'_>, path: &str) -> Result<Built> {
    let found = store::find_realised(&session.root, path)?.ok_or_else(|| {
        Error::msg(format!(
            "path '{path}' is not valid in jdix's store; build it from its flake first"
        ))
    })?;
    Ok(Built {
        drv_path: String::new(),
        outputs: vec![("out".into(), found)],
    })
}

fn dry_run(session: &Session<'_>, texts: &[String], json: bool) -> Result<()> {
    let mut entries = Vec::new();
    let mut to_build = Vec::new();
    for text in texts {
        let Installable::Flake {
            flake,
            attr,
            outputs,
        } = flakeref::parse_installable(text)?
        else {
            continue;
        };
        let (flake, inputs) = session.open(&flake)?;
        let fetches = session.fetches();
        let resolved = session.resolve(&flake, &inputs, Select::Package(&attr), &fetches)?;
        let closure = &resolved.closure;
        let names = select_outputs(closure, &outputs)?;
        let mut map = BTreeMap::new();
        let mut cached = true;
        for name in &names {
            let logical = closure.outputs()[name].clone();
            if let Some(key) = realise::narinfo_key(&logical) {
                match session.substitute(&key) {
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => cached = false,
                    Err(err) => return Err(err.into()),
                }
            }
            map.insert(name.clone(), logical);
        }
        if !cached && !to_build.contains(&closure.drv_path) {
            to_build.push(closure.drv_path.clone());
        }
        entries.push(serde_json::json!({ "drvPath": closure.drv_path, "outputs": map }));
    }
    if !to_build.is_empty() {
        if to_build.len() == 1 {
            eprintln!("this derivation will be built:");
        } else {
            eprintln!("these {} derivations will be built:", to_build.len());
        }
        for drv in &to_build {
            eprintln!("  {drv}");
        }
    }
    if json {
        println!("{}", serde_json::to_string(&entries)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_names() {
        let base = Path::new("result");
        assert_eq!(link_name(base, 0, None), Path::new("result"));
        assert_eq!(link_name(base, 0, Some("dev")), Path::new("result-dev"));
        assert_eq!(link_name(base, 1, None), Path::new("result-1"));
        assert_eq!(link_name(base, 1, Some("dev")), Path::new("result-1-dev"));
    }
}
