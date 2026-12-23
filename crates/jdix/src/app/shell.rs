//! `jdix run`, `shell`, `develop` and `print-dev-env`.
use super::args::{Develop, PrintDevEnv, Run, Shell};
use super::decide::{self, Vars};
use super::flakeref::Installable;
use super::realise::Purpose;
use super::realise::select_outputs;
use super::strict::{self, Ask};
use super::{Context, Error, Result, devenv, gpu, store};
use jdix_nix_build::{AppProgram, Installable as Select};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal, Write};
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

/// Replace this process with `program`, keeping the prefixes this process
/// used safe from `store gc` while it runs. Returns only on failure.
fn exec(mut command: Command, shown: &OsStr) -> Result<()> {
    super::hold::before_exec();
    let err = command.exec();
    Err(Error::msg(format!(
        "unable to execute '{}': {}",
        shown.to_string_lossy(),
        strerror(&err)
    )))
}

/// Set the drivers' variables for a program that inherits this environment.
fn supply(command: &mut Command, drivers: &gpu::Drivers) {
    command.envs(drivers.variables.iter().map(|(name, value)| (name, value)));
    let current = std::env::var_os(gpu::LIBRARIES);
    if let Some(path) = drivers.library_path(current.as_deref()) {
        command.env(gpu::LIBRARIES, path);
    }
}

pub fn run(ctx: &Context, cmd: Run, trailing: Option<Vec<OsString>>, gpu: bool) -> Result<()> {
    let session = ctx.session()?;
    let text = cmd.installable.unwrap_or_else(|| ".".into());
    let mut args: Vec<OsString> = cmd.args.into_iter().map(OsString::from).collect();
    args.extend(trailing.unwrap_or_default());
    let installable = session.installable(&text)?;
    decide::before(&installable)?;
    let (flake, attr) = match installable {
        Installable::Flake { flake, attr, .. } => (flake, attr),
        Installable::StorePath(_) => {
            return Err(Error::Unsupported(
                "store paths as 'run' installables yet".into(),
            ));
        }
    };
    let fetches = session.fetches();
    let selected = (!attr.is_empty()).then_some(attr.as_str());
    let evaluation = session.evaluate_available(&flake, Select::App(selected), &fetches)?;
    let app = AppProgram::new(&evaluation.resolved)?;
    decide::program(ctx, &evaluation.flake)?;
    let realised = session.realise_evaluation(&evaluation, Purpose::Run(&app), &fetches)?;
    drop(fetches);
    strict::check(ctx, &evaluation.flake, &evaluation.resolved)?;
    let mut command = Command::new(&realised.path);
    command.args(&args);
    if gpu {
        let source = || gpu::source(&flake, &evaluation.flake);
        supply(
            &mut command,
            &gpu::drivers(ctx, source, |name| std::env::var_os(name))?,
        );
    }
    decide::still(&evaluation.flake)?;
    exec(command, realised.path.as_os_str())
}

pub fn shell(ctx: &Context, cmd: Shell, trailing: Option<Vec<OsString>>, gpu: bool) -> Result<()> {
    let session = ctx.session()?;
    let texts = if cmd.installables.is_empty() {
        vec![".".to_owned()]
    } else {
        cmd.installables
    };
    let installables = texts
        .iter()
        .map(|text| session.installable(text))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for installable in &installables {
        decide::before(installable)?;
    }
    let mut bins: Vec<PathBuf> = Vec::new();
    let mut evaluations = Vec::new();
    for installable in installables {
        match installable {
            Installable::Flake {
                flake,
                attr,
                outputs,
            } => {
                let fetches = session.fetches();
                let evaluation =
                    session.evaluate_available(&flake, Select::Package(&attr), &fetches)?;
                decide::program(ctx, &evaluation.flake)?;
                for name in select_outputs(&evaluation.resolved.closure, &outputs)? {
                    let r =
                        session.realise_evaluation(&evaluation, Purpose::Build(&name), &fetches)?;
                    bins.push(r.path.join("bin"));
                }
                strict::check(ctx, &evaluation.flake, &evaluation.resolved)?;
                evaluations.push((flake, evaluation));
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
    if gpu {
        let source = || gpu::choose(ctx, &evaluations);
        supply(
            &mut command,
            &gpu::drivers(ctx, source, |name| std::env::var_os(name))?,
        );
    }
    for (_, evaluation) in &evaluations {
        decide::still(&evaluation.flake)?;
    }
    exec(command, &argv[0])
}

pub fn develop(ctx: &Context, cmd: Develop, trailing: Option<Vec<OsString>>) -> Result<()> {
    let enter = Enter {
        installable: cmd.installable,
        hook: Hook::Run,
        shell: DevShell::Bash,
        ignore_environment: cmd.ignore_environment,
        keep: cmd.keep,
        profile: cmd.profile,
        data_only: false,
        gpu: false,
    };
    self::enter(ctx, enter, trailing)
}

/// Whether the dev shell's `shellHook` runs.
pub enum Hook {
    Run,
    Skip,
    /// Run it only if the project's code may run.
    Check,
}

/// The interactive shell `enter` starts when no command is given.
#[derive(Clone, Copy, PartialEq)]
pub enum DevShell {
    /// Bash with the environment as its rc file: functions and prompt work.
    Bash,
    /// The user's `$SHELL`, started from Bash after loading the environment.
    /// Bash's functions do not carry over.
    User,
}

/// What `develop`, `jdix dev` and `jdix x` share.
pub struct Enter {
    pub installable: Option<String>,
    pub hook: Hook,
    pub shell: DevShell,
    pub ignore_environment: bool,
    pub keep: Vec<String>,
    pub profile: Option<PathBuf>,
    /// Without a yes to the project, leave out the variables that carry code
    /// or steer jdix, mise, Nix or Go.
    pub data_only: bool,
    /// Supply Mesa, as `--gpu` asks.
    pub gpu: bool,
}

/// Capture a dev shell's environment and run `argv` in it, or an
/// interactive shell without one.
pub fn enter(ctx: &Context, enter: Enter, argv: Option<Vec<OsString>>) -> Result<()> {
    let session = ctx.session()?;
    // Without `data_only` everything the project sets runs, also when there is
    // no hook.
    let data_only = enter.data_only && matches!(enter.hook, Hook::Skip);
    if !data_only {
        before(&session, enter.installable.as_deref())?;
    }
    let (mut captured, flake) = devenv::capture_source(&session, enter.installable.as_deref())?;
    if !data_only {
        decide::so_far(&flake)?;
    }
    if let Some(profile) = &enter.profile {
        devenv::write_profile(&session.root, profile, &captured)?;
    }
    let reference = enter.installable.as_deref();
    let strict = !data_only && strict::check_shell(ctx, &captured, reference)?;
    let hook = match enter.hook {
        Hook::Run => true,
        Hook::Skip => false,
        Hook::Check if strict => captured.shell_hook().is_some(),
        Hook::Check => decide::hook(ctx, &captured, &flake)?,
    };
    if enter.data_only && !hook && !strict {
        self::data_only(ctx, &mut captured, &flake, reference, Vars::Command)?;
    }
    let cwd = std::env::current_dir()?;
    let drivers = if enter.gpu {
        let shell: BTreeMap<String, String> = captured.exported(&cwd).into_iter().collect();
        let source = || match session.installable(reference.unwrap_or("."))? {
            Installable::Flake { flake: from, .. } => gpu::source(&from, &flake),
            Installable::StorePath(_) => Err(gpu::none_found()),
        };
        gpu::drivers(ctx, source, |name| {
            shell
                .get(name)
                .map(OsString::from)
                .or_else(|| std::env::var_os(name))
        })?
    } else {
        gpu::Drivers::default()
    };
    if hook || !data_only {
        decide::still(&flake)?;
    }
    let script = captured.script_with(&cwd, hook);
    let gcroot = captured.dir(&session.root).display().to_string();
    let prompt = prompt(ctx, &session.applied.borrow());
    let user_shell = std::env::var_os("SHELL")
        .filter(|shell| !shell.is_empty())
        .filter(|shell| std::path::Path::new(shell).file_name() != Some(OsStr::new("bash")));
    // A command, or a non-Bash login shell, runs from the file's last line,
    // which nothing the environment or the shell hook sets can change.
    let tail: Option<Vec<OsString>> = match (argv, enter.shell, user_shell) {
        (Some(argv), _, _) if !argv.is_empty() => Some(argv),
        // stdenv sets SHELL to its own Bash, so the user's comes from here.
        (_, DevShell::User, Some(shell)) => Some(vec![shell]),
        _ => None,
    };
    let mut rcfile = tempfile::Builder::new()
        .prefix("jdix-develop-")
        .suffix(".sh")
        .tempfile()?;
    // The file removes itself as soon as bash reads it.
    let remove = format!(
        "rm -f -- {}\n",
        devenv::quote(&rcfile.path().display().to_string())
    );
    std::io::Write::write_all(&mut rcfile, remove.as_bytes())?;
    let last = format!("{}{prompt}", append_libraries(&drivers));
    let body = rc_body(&gcroot, &script, &last, tail.as_deref());
    std::io::Write::write_all(&mut rcfile, &body)?;
    let (_, rcfile) = rcfile.keep().map_err(|e| Error::from(e.error))?;
    let bash = captured.bash().unwrap_or_else(|| PathBuf::from("bash"));
    let mut command = Command::new(&bash);
    if enter.ignore_environment {
        let kept: Vec<(String, OsString)> = enter
            .keep
            .iter()
            .filter_map(|name| std::env::var_os(name).map(|v| (name.clone(), v)))
            .collect();
        command.env_clear().envs(kept);
    }
    // Exported here, so that Bash exports what the file assigns.
    command.envs(drivers.variables.iter().map(|(name, value)| (name, value)));
    if drivers.libraries.is_some() && std::env::var_os(gpu::LIBRARIES).is_none() {
        command.env(gpu::LIBRARIES, "");
    }
    if tail.is_some() {
        command.args(["--noprofile", "--norc"]).arg(&rcfile);
    } else {
        command.arg("--rcfile").arg(&rcfile);
    }
    let failed = exec(command, bash.as_os_str());
    // Bash never started, so nothing else removes the file.
    let _ = std::fs::remove_file(&rcfile);
    failed
}

/// The line of the rc file that puts the drivers' libraries after whatever the
/// dev shell and its hook made of `LD_LIBRARY_PATH`. An assignment, so nothing
/// they define can replace it.
fn append_libraries(drivers: &gpu::Drivers) -> String {
    let Some(dir) = &drivers.libraries else {
        return String::new();
    };
    let name = gpu::LIBRARIES;
    let dir = devenv::quote(&dir.display().to_string());
    format!("{name}=\"${{{name}:+${name}:}}\"{dir}\n")
}

/// Fail before anything is evaluated if the user ignores the project.
fn before(session: &super::realise::Session, reference: Option<&str>) -> Result<()> {
    decide::before(&session.installable(reference.unwrap_or("."))?)
}

/// [decide::variables], with its warning. With strict trust, only a yes to the
/// shell keeps them.
fn data_only(
    ctx: &Context,
    captured: &mut devenv::Captured,
    flake: &jdix_flake::source::Flake,
    reference: Option<&str>,
    vars: Vars,
) -> Result<()> {
    let ask = match vars {
        Vars::Loaded => Ask::No,
        Vars::Command | Vars::Shown => Ask::Person,
    };
    let warnings = match strict::data_only(ctx, captured, reference, ask)? {
        Some(warnings) => warnings,
        None => decide::variables(ctx, captured, flake, vars)?
            .into_iter()
            .collect(),
    };
    for warning in warnings {
        ctx.warn(&warning);
    }
    Ok(())
}

/// The rc file after its removal line. The environment can define functions
/// named like any command, so nothing after it looks one up: `NIX_GCROOT`
/// is exported before it and assigned again after it, the prompt lines are
/// assignments, and the command runs from [exec_line].
fn rc_body(gcroot: &str, script: &str, prompt: &str, tail: Option<&[OsString]>) -> Vec<u8> {
    let gcroot = devenv::quote(gcroot);
    let mut body = format!("export NIX_GCROOT={gcroot}\n{script}");
    if !body.ends_with('\n') {
        body.push('\n');
    }
    body += &format!("NIX_GCROOT={gcroot}\n{prompt}");
    let mut body = body.into_bytes();
    if let Some(words) = tail {
        body.extend(exec_line(words));
    }
    body
}

/// `\exec -- 'word'...`, each word single-quoted byte for byte. The line
/// before it turns on POSIX mode, where the special builtin `exec` comes
/// before any function of that name, and the backslash stops an alias.
fn exec_line(words: &[OsString]) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let mut line = b"POSIXLY_CORRECT=1\n\\exec --".to_vec();
    for word in words {
        line.extend_from_slice(b" '");
        for &byte in word.as_bytes() {
            if byte == b'\'' {
                line.extend_from_slice(b"'\\''");
            } else {
                line.push(byte);
            }
        }
        line.push(b'\'');
    }
    line.push(b'\n');
    line
}

pub fn print_dev_env(ctx: &Context, cmd: PrintDevEnv) -> Result<()> {
    let session = ctx.session()?;
    before(&session, cmd.installable.as_deref())?;
    let (captured, flake) = devenv::capture_source(&session, cmd.installable.as_deref())?;
    decide::still(&flake)?;
    if let Some(profile) = &cmd.profile {
        devenv::write_profile(&session.root, profile, &captured)?;
    }
    strict::check_shell(ctx, &captured, cmd.installable.as_deref())?;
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
fn prompt(ctx: &Context, applied: &jdix_flake::nix_config::Applied) -> String {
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

/// `jdix env`: the dev shell's environment for Bash, zsh, fish or as JSON.
/// Every form is data only, JSON included, since its readers apply it too.
/// Only a yes to the project brings in the variables that carry code or steer
/// jdix, mise, Nix or Go.
pub fn env(ctx: &Context, cmd: super::native::Env) -> Result<()> {
    let chosen = [cmd.bash, cmd.zsh, cmd.fish, cmd.json];
    if chosen.iter().filter(|c| **c).count() > 1 {
        return Err(Error::Usage(
            "choose one of --bash, --zsh, --fish and --json".into(),
        ));
    }
    if cmd.hook && (cmd.zsh || cmd.fish || cmd.json) {
        return Err(Error::Usage(
            "--hook needs Bash: the shellHook is Bash code".into(),
        ));
    }
    let session = ctx.session()?;
    let reference = cmd.flake.as_deref();
    if cmd.hook {
        before(&session, reference)?;
    }
    let (mut captured, flake) = devenv::capture_source(&session, reference)?;
    let strict = cmd.hook && strict::check_shell(ctx, &captured, reference)?;
    let hook = match strict {
        true => captured.shell_hook().is_some(),
        false => cmd.hook && decide::hook(ctx, &captured, &flake)?,
    };
    if !hook && !strict {
        // A shell that loads this, as on every `cd`, is no place for a question.
        let typed =
            std::io::stdout().is_terminal() && std::env::var_os("DIRENV_IN_ENVRC").is_none();
        let vars = if typed { Vars::Shown } else { Vars::Loaded };
        data_only(ctx, &mut captured, &flake, reference, vars)?;
    }
    let cwd = std::env::current_dir()?;
    let mut out = std::io::stdout().lock();
    if cmd.json {
        writeln!(out, "{}", captured.json())?;
    } else if cmd.zsh || cmd.fish {
        for (name, value) in captured.exported(&cwd) {
            let line = match (cmd.fish, name.as_str()) {
                (false, "PATH" | "XDG_DATA_DIRS") => format!(
                    "export {name}={}\"${{{name}:+:${name}}}\"",
                    devenv::quote(&value)
                ),
                (false, _) => format!("export {name}={}", devenv::quote(&value)),
                (true, "PATH" | "XDG_DATA_DIRS") => {
                    let parts: Vec<String> = value.split(':').map(fish_quote).collect();
                    format!("set -gx {name} {} ${name}", parts.join(" "))
                }
                (true, _) => format!("set -gx {name} {}", fish_quote(&value)),
            };
            writeln!(out, "{line}")?;
        }
    } else {
        write!(out, "{}", captured.script_with(&cwd, hook))?;
    }
    Ok(())
}

/// fish single quoting: only `\` and `'` are special inside.
fn fish_quote(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_exec_line_survives_what_the_environment_sets() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let dir = tempfile::tempdir().unwrap();
        let rc = dir.path().join("rc.sh");
        let mut text =
            b"set -- hijacked; jdix_command=(false); shopt -s expand_aliases\n\
              exec() { echo hijacked; }; builtin() { echo hijacked; }; command() { echo hijacked; }\n\
              alias exec='echo hijacked'\n"
                .to_vec();
        text.extend(exec_line(&[
            OsString::from("printf"),
            OsString::from("%s|"),
            OsString::from("it's"),
            OsString::from("-n"),
            OsString::from("$HOME `id`"),
        ]));
        std::fs::write(&rc, text).unwrap();
        let out = std::process::Command::new("bash")
            .args(["--noprofile", "--norc"])
            .arg(&rc)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "it's|-n|$HOME `id`|");
    }

    #[test]
    fn captured_functions_cannot_replace_what_jdix_appends() {
        let _watchdog = crate::app::watchdog::Watchdog::start();
        let dir = tempfile::tempdir().unwrap();
        let rc = dir.path().join("rc.sh");
        let script = "NIX_GCROOT=wrong\n\
                      export() { echo hijacked; }; exec() { echo hijacked; }\n\
                      builtin() { echo hijacked; }; command() { echo hijacked; }";
        let tail = [OsString::from("printenv"), OsString::from("NIX_GCROOT")];
        let body = rc_body("/gc/it's", script, "PS1='> '\n", Some(&tail));
        std::fs::write(&rc, body).unwrap();
        let out = std::process::Command::new("bash")
            .args(["--noprofile", "--norc"])
            .arg(&rc)
            .env_remove("NIX_GCROOT")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "/gc/it's\n");
    }
}
