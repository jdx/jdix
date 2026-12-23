//! `jdix build`.
use super::args::Build;
use super::flakeref::Installable;
use super::realise::select_outputs;
use super::realise::{self, Purpose, Realised, Session};
use super::{Context, Error, Result, store};
use jdix_nix_build::Installable as Select;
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
    let session = ctx.session()?;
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
            for (name, realised) in &b.outputs {
                let link = link_name(&base, i, name);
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

fn json(b: &Built) -> serde_json::Value {
    let outputs: BTreeMap<_, _> = b
        .outputs
        .iter()
        .map(|(name, r)| (name.clone(), r.path.display().to_string()))
        .collect();
    serde_json::json!({ "drvPath": b.drv_path, "outputs": outputs })
}

fn build_one(session: &Session, text: &str) -> Result<Built> {
    let (flake, attr, outputs) = match session.installable(text)? {
        Installable::Flake {
            flake,
            attr,
            outputs,
        } => (flake, attr, outputs),
        Installable::StorePath(path) => return built_store_path(session, &path),
    };
    let (flake, inputs) = session.open_available(&flake)?;
    let fetches = session.fetches();
    let resolved = session.resolve(&flake, &inputs, Select::Package(&attr), &fetches)?;
    let names = select_outputs(&resolved.closure, &outputs)?;
    let mut realised = Vec::new();
    for name in names {
        let r = session.realise(&flake, &inputs, &resolved, Purpose::Build(&name), &fetches)?;
        realised.push((name, r));
    }
    Ok(Built {
        drv_path: resolved.closure.drv_path.clone(),
        outputs: realised,
    })
}

// A store path installable names an object jdix already realised.
fn built_store_path(session: &Session, path: &str) -> Result<Built> {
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

fn dry_run(session: &Session, texts: &[String], as_json: bool) -> Result<()> {
    let mut entries = Vec::new();
    let mut to_build = Vec::new();
    for text in texts {
        let (flake, attr, outputs) = match session.installable(text)? {
            Installable::Flake {
                flake,
                attr,
                outputs,
            } => (flake, attr, outputs),
            // Nothing to build: report it as a build would, or fail as one.
            Installable::StorePath(path) => {
                entries.push(json(&built_store_path(session, &path)?));
                continue;
            }
        };
        let (flake, inputs) = session.open_available(&flake)?;
        let fetches = session.fetches();
        let resolved = session.resolve(&flake, &inputs, Select::Package(&attr), &fetches)?;
        let closure = &resolved.closure;
        let names = select_outputs(closure, &outputs)?;
        let mut map = BTreeMap::new();
        let mut cached = true;
        for name in &names {
            let logical = closure.outputs()[name].clone();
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
            map.insert(name.clone(), logical);
        }
        if !cached && !to_build.contains(&closure.drv_path) {
            to_build.push(closure.drv_path.clone());
        }
        entries.push(serde_json::json!({ "drvPath": closure.drv_path, "outputs": map }));
    }
    if !to_build.is_empty() {
        if to_build.len() == 1 {
            jdix_ui::progress::eprintln("this derivation will be built:");
        } else {
            jdix_ui::progress::eprintln(&format!(
                "these {} derivations will be built:",
                to_build.len()
            ));
        }
        for drv in &to_build {
            jdix_ui::progress::eprintln(&format!("  {drv}"));
        }
    }
    if as_json {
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
        assert_eq!(link_name(base, 0, "out"), Path::new("result"));
        assert_eq!(link_name(base, 0, "dev"), Path::new("result-dev"));
        assert_eq!(link_name(base, 1, "out"), Path::new("result-1"));
        assert_eq!(link_name(base, 1, "dev"), Path::new("result-1-dev"));
    }
}
