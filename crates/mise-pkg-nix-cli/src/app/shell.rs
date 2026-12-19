//! `jdix run`, `shell`, `develop` and `print-dev-env`.
use super::args::{Develop, PrintDevEnv, Run, Shell};
use super::build::select_outputs;
use super::flakeref::{self, Installable};
use super::realise::{Purpose, Session};
use super::{Context, Error, Result, store};
use mise_pkg_nix_build::{AppProgram, Installable as Select};
use std::ffi::{OsStr, OsString};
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
    let session = Session::new(ctx)?;
    let text = cmd.installable.unwrap_or_else(|| ".".into());
    let mut args: Vec<OsString> = cmd.args.into_iter().map(OsString::from).collect();
    args.extend(trailing.unwrap_or_default());
    let (flake, attr) = match flakeref::parse_installable(&text)? {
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
    let session = Session::new(ctx)?;
    let texts = if cmd.installables.is_empty() {
        vec![".".to_owned()]
    } else {
        cmd.installables
    };
    let mut bins: Vec<PathBuf> = Vec::new();
    for text in &texts {
        match flakeref::parse_installable(text)? {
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

pub fn develop(_ctx: &Context, _cmd: Develop, _trailing: Option<Vec<OsString>>) -> Result<()> {
    Err(Error::Unsupported("'develop' yet".into()))
}

pub fn print_dev_env(_ctx: &Context, _cmd: PrintDevEnv) -> Result<()> {
    Err(Error::Unsupported("'print-dev-env' yet".into()))
}
