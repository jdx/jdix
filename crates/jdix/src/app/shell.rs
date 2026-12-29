//! `jdix run`, `shell`, `develop` and `print-dev-env`.
use super::args::{Develop, PrintDevEnv, Run, Shell};
use super::decide::{self, Vars};
use super::flakeref::Installable;
use super::realise::Purpose;
use super::realise::select_outputs;
use super::strict::{self, Ask};
use super::{Context, Error, Result, certificates, devenv, gpu, store};
use jdix_nix_build::{AppProgram, Installable as Select};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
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

/// Whether this process may execute the file `path`.
fn executable(path: &PathBuf) -> bool {
    path.is_file() && rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
}

/// The folder of an output that goes into `PATH`. None if it leads to a folder of the
/// user's own `/usr`, as the links of nixpkgs' `buildFHSEnv` do: the programs there aren't
/// the package's. `root` has jdix's store.
fn bin_directory(output: &Path, root: &Path) -> Option<PathBuf> {
    let bin = output.join("bin");
    if jdix_core::is_fhs_directory_link(output, "bin") {
        return None;
    }
    // Also by way of another folder or package.
    let below = |real: &Path, dir: &Path| dir.canonicalize().is_ok_and(|d| real.starts_with(d));
    let foreign = bin.canonicalize().is_ok_and(|real| {
        !below(&real, root)
            && !real.starts_with("/nix/store")
            && ["", "bin", "sbin", "lib", "lib32", "lib64", "libexec"]
                .iter()
                .any(|name| below(&real, &Path::new("/usr").join(name)))
    });
    (!foreign).then_some(bin)
}

/// The program of the first of `bins` that has the command `name`. Refuse it
/// if it leads out of jdix's store, as [run] does. A package may link to a few
/// paths of the system, such as `/var/lib/cups`, and what is there isn't the
/// package's. None for a command that no package has: it is looked up in the
/// user's own `PATH`.
fn package_program(name: &OsStr, bins: &[PathBuf], root: &Path) -> Result<Option<PathBuf>> {
    if name.as_bytes().contains(&b'/') {
        return Ok(None);
    }
    let Some(program) = bins.iter().map(|bin| bin.join(name)).find(executable) else {
        return Ok(None);
    };
    let refuse = |why: String| {
        let name = name.to_string_lossy();
        Err(Error::msg(format!("unable to execute '{name}': {why}")))
    };
    let (target, root) = match (program.canonicalize(), root.canonicalize()) {
        (Ok(target), Ok(root)) => (target, root),
        (Err(error), _) | (_, Err(error)) => return refuse(strerror(&error)),
    };
    if target.starts_with(root) || target.starts_with("/nix/store") {
        return Ok(Some(program));
    }
    refuse(format!(
        "{} leads to {}, which is not in jdix's store",
        program.display(),
        target.display()
    ))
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
        let source = || gpu::source(ctx, &flake, &evaluation.flake);
        supply(
            &mut command,
            &gpu::drivers(ctx, source, |name| std::env::var_os(name))?,
        );
    }
    certificates::inherit(&mut command);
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
                    bins.extend(bin_directory(&r.path, &session.root));
                }
                strict::check(ctx, &evaluation.flake, &evaluation.resolved)?;
                evaluations.push((flake, evaluation));
            }
            Installable::StorePath(path) => {
                let r = store::find_realised(&session.root, &path)?.ok_or_else(|| {
                    Error::msg(format!("path '{path}' is not valid in jdix's store"))
                })?;
                super::build::warn_outdated(&session, &path, &r);
                bins.extend(bin_directory(&r.path, &session.root));
            }
        }
    }
    let mut path =
        std::env::join_paths(&bins).map_err(|_| Error::msg("an output path contains ':'"))?;
    if let Some(old) = std::env::var_os("PATH").filter(|p| !p.is_empty()) {
        // An empty entry would be the current directory.
        if !bins.is_empty() {
            path.push(":");
        }
        path.push(old);
    }
    let argv = match trailing {
        Some(argv) if !argv.is_empty() => argv,
        _ => vec![std::env::var_os("SHELL").unwrap_or_else(|| "bash".into())],
    };
    // Start the file that was checked. A search in `PATH` could go on to
    // another package's if this one doesn't start.
    let program = package_program(&argv[0], &bins, &session.root)?;
    let mut command = Command::new(program.as_deref().map_or(&*argv[0], Path::as_os_str));
    command.arg0(&argv[0]).args(&argv[1..]);
    if path.is_empty() {
        // An empty `PATH` would be the current directory, and without one the system
        // would search folders that nobody named.
        if program.is_none() && !argv[0].as_bytes().contains(&b'/') {
            let name = argv[0].to_string_lossy();
            return Err(Error::msg(format!(
                "unable to execute '{name}': no package has this program, and PATH isn't set"
            )));
        }
        command.env_remove("PATH");
    } else {
        command.env("PATH", path);
    }
    if gpu {
        let source = || gpu::choose(ctx, &evaluations);
        supply(
            &mut command,
            &gpu::drivers(ctx, source, |name| std::env::var_os(name))?,
        );
    }
    certificates::inherit(&mut command);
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
    /// or steer jdix, mise, Nix or Go, and the functions.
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
            Installable::Flake { flake: from, .. } => gpu::source(ctx, &from, &flake),
            Installable::StorePath(_) => Err(gpu::store_path(ctx)),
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
    let gcroot = captured.dir(&session.root).display().to_string();
    let argv = argv.filter(|argv| !argv.is_empty());
    let kept = || -> Vec<(OsString, OsString)> {
        enter
            .keep
            .iter()
            .filter_map(|name| std::env::var_os(name).map(|v| (name.into(), v)))
            .collect()
    };
    // Only a yes keeps the shell's own Bash. Without one, nothing but the
    // command starts.
    if enter.data_only
        && !hook
        && captured.bash().is_none()
        && let Some(argv) = &argv
    {
        let caller = if enter.ignore_environment {
            kept()
        } else {
            std::env::vars_os().collect()
        };
        return exec_data(&captured, &cwd, &gcroot, caller, &drivers, argv);
    }
    let script = match enter.ignore_environment {
        true => captured.script_with(&cwd, hook),
        false => certificates::bash(&captured, &cwd, hook),
    };
    let prompt = prompt(ctx, &session.applied.borrow());
    let user_shell = std::env::var_os("SHELL")
        .filter(|shell| !shell.is_empty())
        .filter(|shell| std::path::Path::new(shell).file_name() != Some(OsStr::new("bash")));
    // A command, or a non-Bash login shell, runs from the file's last line,
    // which nothing the environment or the shell hook sets can change.
    let tail: Option<Vec<OsString>> = match (argv, enter.shell, user_shell) {
        (Some(argv), _, _) => Some(argv),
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
        command.env_clear().envs(kept());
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

/// Run `argv` with the variables of a data-only shell. No Bash loads them, so
/// the only program that starts is the one the user names. Like a shell, exits
/// with 127 when there is no such program and 126 when it cannot start.
fn exec_data(
    captured: &devenv::Captured,
    cwd: &std::path::Path,
    gcroot: &str,
    caller: Vec<(OsString, OsString)>,
    drivers: &gpu::Drivers,
    argv: &[OsString],
) -> Result<()> {
    // Kept for the program, and private, as the script's `mktemp -d` is.
    let private = std::os::unix::fs::PermissionsExt::from_mode(0o700);
    let temporary = tempfile::Builder::new()
        .prefix("nix-shell.")
        .permissions(private)
        .tempdir()?;
    let mut env = captured.environment(cwd, caller, temporary.path());
    env.insert("NIX_GCROOT".into(), gcroot.into());
    for (name, value) in &drivers.variables {
        env.insert(name.into(), value.clone());
    }
    let libraries = OsStr::new(gpu::LIBRARIES);
    if let Some(path) = drivers.library_path(env.get(libraries).map(|path| &**path)) {
        env.insert(libraries.into(), path);
    }
    certificates::complete(&mut env);
    let temporary = temporary.keep();
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]).env_clear().envs(&env);
    super::hold::before_exec();
    let mut err = command.exec();
    if err.raw_os_error() == Some(rustix::io::Errno::NOEXEC.raw_os_error())
        && let Some(mut command) = as_script(argv, &env)
    {
        err = command.exec();
    }
    let _ = std::fs::remove_dir(&temporary);
    super::print_error(&Error::msg(format!(
        "unable to execute '{}': {}",
        argv[0].to_string_lossy(),
        strerror(&err)
    )));
    Err(Error::Exit(if err.kind() == std::io::ErrorKind::NotFound {
        127
    } else {
        126
    }))
}

/// The command that runs `argv` in `/bin/sh`, for a script without a `#!`
/// line. A shell does this, and so does `execvp` in glibc and on macOS, but
/// not in musl. None when the file is no script.
fn as_script(argv: &[OsString], env: &BTreeMap<OsString, OsString>) -> Option<Command> {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    let program = Path::new(&argv[0]);
    let file = if argv[0].as_bytes().contains(&b'/') {
        program.to_owned()
    } else {
        std::env::split_paths(env.get(OsStr::new("PATH"))?)
            .map(|dir| dir.join(program))
            .find(executable)?
    };
    // Like Bash, take a file with a NUL in its first line for a binary.
    let mut head = Vec::new();
    let opened = std::fs::File::open(&file).ok()?;
    opened.take(128).read_to_end(&mut head).ok()?;
    if head.iter().take_while(|b| **b != b'\n').any(|b| *b == 0) {
        return None;
    }
    let mut command = Command::new("/bin/sh");
    // With a directory in front, so that it is never an option. An absolute
    // path replaces the `.`.
    command.arg(Path::new(".").join(&file));
    command.args(&argv[1..]).env_clear().envs(env);
    Some(command)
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
        writeln!(out, "{}", certificates::bash(&captured, &cwd, true))?;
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
/// Only a yes to the project brings in the functions and the variables that
/// carry code or steer jdix, mise, Nix or Go.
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
        if captured.hides_store() {
            let line = match cmd.fish {
                // Erasing it could delete a universal one of the user for good,
                // and fish exports that one past a global one that isn't
                // exported. An empty one counts as none.
                true => "set -gx NIX_STORE",
                false => "unset NIX_STORE",
            };
            writeln!(out, "{line}")?;
        }
        for (name, value) in captured.exported(&cwd) {
            let line = match (cmd.fish, name.as_str()) {
                (false, "PATH" | "XDG_DATA_DIRS") => format!(
                    "[[ ${{(t){name}-}} == integer* || ${{(t){name}-}} == float* ]] || export {name}={}\"${{{name}:+:${name}}}\"",
                    devenv::quote(&value)
                ),
                // zsh evaluates what an integer variable is set to, and that
                // can run a command. The type of zsh's own ones shows only
                // while they are set, but an integer never stays empty.
                (false, _) => format!(
                    "if [[ ${{(t){name}-}} != integer* && ${{(t){name}-}} != float* ]]; then {name}=; [[ -n \"${name}\" ]] || export {name}={}; fi",
                    devenv::quote(&value)
                ),
                (true, "PATH" | "XDG_DATA_DIRS") => {
                    let parts: Vec<String> = value.split(':').map(fish_quote).collect();
                    format!("set -gx {name} {} ${name}", parts.join(" "))
                }
                (true, _) => format!("set -gx {name} {}", fish_quote(&value)),
            };
            writeln!(out, "{line}")?;
        }
        let certificates = match cmd.fish {
            true => certificates::fish(),
            false => certificates::zsh(),
        };
        write!(out, "{certificates}")?;
    } else {
        let script = certificates::bash(&captured, &cwd, hook);
        write!(out, "{script}")?;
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

    // Called directly, since glibc and macOS never get here by themselves.
    #[test]
    fn a_script_without_an_interpreter_runs_in_sh() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, bytes: &[u8], mode: u32| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let script = b"echo \"$1|$2|$NAME\"\n";
        std::fs::create_dir(dir.path().join("first")).unwrap();
        file("first/script", b"exit 3\n", 0o644);
        let absolute = file("script", script, 0o755);
        file("-c", script, 0o755);
        file("binary", b"\x7fELF\0\0\necho wrong\n", 0o755);
        file("empty", b"", 0o755);
        let path = std::env::join_paths([dir.path().join("first"), dir.path().into()]).unwrap();
        let env = BTreeMap::from([("PATH".into(), path), ("NAME".into(), "value".into())]);
        let run = |program: &OsStr| {
            let argv = [program.to_owned(), "it's".into(), "-n".into()];
            let output = as_script(&argv, &env)?.output().unwrap();
            assert!(output.status.success(), "{program:?}: {output:?}");
            Some(String::from_utf8(output.stdout).unwrap())
        };
        for program in ["script".as_ref(), "-c".as_ref(), absolute.as_os_str()] {
            assert_eq!(run(program).unwrap(), "it's|-n|value\n", "{program:?}");
        }
        assert_eq!(run("empty".as_ref()).unwrap(), "");
        assert_eq!(run("binary".as_ref()), None);
        assert_eq!(run("missing".as_ref()), None);
    }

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
