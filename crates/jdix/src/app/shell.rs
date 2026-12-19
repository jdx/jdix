//! `jdix run`, `shell`, `develop` and `print-dev-env`.
use super::args::{Develop, PrintDevEnv, Run, Shell};
use super::flakeref::Installable;
use super::realise::Purpose;
use super::realise::select_outputs;
use super::{Context, Error, Result, devenv, store};
use mise_pkg_nix_build::{AppProgram, Installable as Select};
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

/// An OS error as `strerror` prints it, without Rust's `(os error N)`.
pub fn strerror(err: &std::io::Error) -> String {
    let text = err.to_string();
    match text.rfind(" (os error ") {
        Some(i) => text[..i].to_owned(),
        None => text,
    }
}

/// Replace this process with `program`. Returns only on failure.
fn exec(mut command: Command, shown: &OsStr) -> Result<()> {
    let err = command.exec();
    Err(Error::msg(format!(
        "unable to execute '{}': {}",
        shown.to_string_lossy(),
        strerror(&err)
    )))
}

pub fn run(ctx: &Context, cmd: Run, trailing: Option<Vec<OsString>>) -> Result<()> {
    let session = ctx.session()?;
    let text = cmd.installable.unwrap_or_else(|| ".".into());
    let mut args: Vec<OsString> = cmd.args.into_iter().map(OsString::from).collect();
    args.extend(trailing.unwrap_or_default());
    let (flake, attr) = match session.installable(&text)? {
        Installable::Flake { flake, attr, .. } => (flake, attr),
        Installable::StorePath(_) => {
            return Err(Error::Unsupported(
                "store paths as 'run' installables yet".into(),
            ));
        }
    };
    let (flake, inputs) = session.open(&flake)?;
    let fetches = session.fetches();
    let selected = (!attr.is_empty()).then_some(attr.as_str());
    let resolved = session.resolve(&flake, &inputs, Select::App(selected), &fetches)?;
    let app = AppProgram::new(&resolved)?;
    let realised = session.realise(&flake, &resolved, Purpose::Run(&app), &fetches)?;
    drop(fetches);
    let mut command = Command::new(&realised.path);
    command.args(&args);
    exec(command, realised.path.as_os_str())
}

pub fn shell(ctx: &Context, cmd: Shell, trailing: Option<Vec<OsString>>) -> Result<()> {
    let session = ctx.session()?;
    let texts = if cmd.installables.is_empty() {
        vec![".".to_owned()]
    } else {
        cmd.installables
    };
    let mut bins: Vec<PathBuf> = Vec::new();
    for text in &texts {
        match session.installable(text)? {
            Installable::Flake {
                flake,
                attr,
                outputs,
            } => {
                let (flake, inputs) = session.open(&flake)?;
                let fetches = session.fetches();
                let resolved =
                    session.resolve(&flake, &inputs, Select::Package(&attr), &fetches)?;
                for name in select_outputs(&resolved.closure, &outputs)? {
                    let r = session.realise(&flake, &resolved, Purpose::Build(&name), &fetches)?;
                    bins.push(r.path.join("bin"));
                }
            }
            Installable::StorePath(path) => {
                let r = store::find_realised(&session.root, &path)?.ok_or_else(|| {
                    Error::msg(format!("path '{path}' is not valid in jdix's store"))
                })?;
                bins.push(r.path.join("bin"));
            }
        }
    }
    let mut path =
        std::env::join_paths(&bins).map_err(|_| Error::msg("an output path contains ':'"))?;
    if let Some(old) = std::env::var_os("PATH").filter(|p| !p.is_empty()) {
        path.push(":");
        path.push(old);
    }
    let argv = match trailing {
        Some(argv) if !argv.is_empty() => argv,
        _ => vec![std::env::var_os("SHELL").unwrap_or_else(|| "bash".into())],
    };
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]).env("PATH", path);
    exec(command, &argv[0])
}

pub fn develop(ctx: &Context, cmd: Develop, trailing: Option<Vec<OsString>>) -> Result<()> {
    let session = ctx.session()?;
    let captured = devenv::capture(&session, cmd.installable.as_deref())?;
    if let Some(profile) = &cmd.profile {
        devenv::write_profile(&session.root, profile, &captured)?;
    }
    let cwd = std::env::current_dir()?;
    let mut script = captured.script(&cwd);
    script += &format!(
        "export NIX_GCROOT={}\n",
        devenv::quote(&captured.dir(&session.root).display().to_string())
    );
    script += &prompt(ctx, &session.applied.borrow());
    let mut rcfile = tempfile::Builder::new()
        .prefix("jdix-develop-")
        .suffix(".sh")
        .tempfile()?;
    // The file removes itself as soon as bash reads it, with or without -c.
    let remove = format!(
        "rm -f -- {}\n",
        devenv::quote(&rcfile.path().display().to_string())
    );
    std::io::Write::write_all(&mut rcfile, remove.as_bytes())?;
    std::io::Write::write_all(&mut rcfile, script.as_bytes())?;
    let (_, rcfile) = rcfile.keep().map_err(|e| Error::from(e.error))?;
    let bash = captured.bash().unwrap_or_else(|| PathBuf::from("bash"));
    let mut command = Command::new(&bash);
    if cmd.ignore_environment {
        let kept: Vec<(String, OsString)> = cmd
            .keep
            .iter()
            .filter_map(|name| std::env::var_os(name).map(|v| (name.clone(), v)))
            .collect();
        command.env_clear().envs(kept);
    }
    match trailing {
        Some(argv) if !argv.is_empty() => {
            // Save the command first: the shell hook may run `set --`.
            command.args(["--noprofile", "--norc", "-c"]);
            command.arg("jdix_command=(\"$@\"); source \"$0\"; exec \"${jdix_command[@]}\"");
            command.arg(&rcfile).args(&argv);
        }
        _ => {
            command.arg("--rcfile").arg(&rcfile);
        }
    }
    exec(command, bash.as_os_str())
}

pub fn print_dev_env(ctx: &Context, cmd: PrintDevEnv) -> Result<()> {
    let session = ctx.session()?;
    let captured = devenv::capture(&session, cmd.installable.as_deref())?;
    if let Some(profile) = &cmd.profile {
        devenv::write_profile(&session.root, profile, &captured)?;
    }
    let mut out = std::io::stdout().lock();
    if cmd.json {
        writeln!(out, "{}", captured.json())?;
    } else {
        let cwd = std::env::current_dir()?;
        // Upstream ends the script with an empty line.
        writeln!(out, "{}", captured.script(&cwd))?;
    }
    Ok(())
}

/// `bash-prompt` replaces PS1; the prefix and suffix wrap it. A flake's
/// setting wins over nix.conf.
fn prompt(ctx: &Context, applied: &mise_pkg_flake::nix_config::Applied) -> String {
    let pick =
        |flake: &Option<String>, conf: &Option<String>| flake.clone().or_else(|| conf.clone());
    let mut out = String::new();
    if let Some(ps1) = pick(&applied.bash_prompt, &ctx.config.bash_prompt) {
        out += &format!("PS1={}\n", devenv::quote(&ps1));
    }
    if let Some(prefix) = pick(&applied.bash_prompt_prefix, &ctx.config.bash_prompt_prefix) {
        out += &format!("PS1={}\"$PS1\"\n", devenv::quote(&prefix));
    }
    if let Some(suffix) = pick(&applied.bash_prompt_suffix, &ctx.config.bash_prompt_suffix) {
        out += &format!("PS1=\"$PS1\"{}\n", devenv::quote(&suffix));
    }
    out
}
