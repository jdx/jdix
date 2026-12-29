//! Command dispatch, program names and error output.
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::rc::Rc;

mod args;
mod build;
mod certificates;
mod check;
mod config;
mod decide;
mod dirs;
mod doctor;
mod eval;
mod files;
mod flake;
mod gc;
mod go_proxy;
mod gpu;
mod hold;
#[cfg(target_os = "macos")]
mod interrupt;
mod mcp;
mod native;
mod nix_config;
mod once;
mod path_info;
mod profile;
mod schema;
mod self_update;
mod settings;
mod settings_cli;
mod shell;
mod shim;
mod sponsors;
mod strict;
mod system;
mod trust;
mod update_check;
#[cfg(test)]
#[path = "../../tests/support/watchdog.rs"]
mod watchdog;

// The orchestration lives in jdix-flake; jdix formats its results.
use jdix_core::printable::printable_lines;
use jdix_flake::http::redact_text;
use jdix_flake::{devenv, flakeref, realise, source, store};

use args::{Command, FlakeCommand, Globals, JdixCli, ProfileCommand, StoreCommand};

/// The upstream release whose behavior the differential suite pins.
pub const NIX_COMPAT_VERSION: &str = "2.36.1";

/// How jdix was invoked. Messages name the program the user typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Program {
    Jdix,
    Nix,
}

impl Program {
    fn from_argv0(argv0: &OsString) -> std::result::Result<Self, String> {
        let name = Path::new(argv0)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("jdix");
        match name {
            "nix" => Ok(Self::Nix),
            "nix-shell"
            | "nix-build"
            | "nix-instantiate"
            | "nix-store"
            | "nix-env"
            | "nix-channel"
            | "nix-collect-garbage"
            | "nix-daemon"
            | "nix-hash"
            | "nix-prefetch-url"
            | "nix-copy-closure" => Err(name.to_owned()),
            _ => Ok(Self::Jdix),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Jdix => "jdix",
            Self::Nix => "nix",
        }
    }
}

/// A failure, printed as `error: ...` with exit status 1, or a child's status.
#[derive(Debug)]
pub enum Error {
    /// A command-line mistake; adds the `Try '... --help'` line.
    Usage(String),
    /// Anything else.
    Msg(String),
    /// Something jdix refuses on purpose.
    Unsupported(String),
    /// Exit with this status without printing anything.
    Exit(u8),
}

impl Error {
    pub fn msg(text: impl Into<String>) -> Self {
        Self::Msg(text.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(m) | Self::Msg(m) => f.write_str(m),
            Self::Unsupported(m) => write!(f, "jdix does not support {m}"),
            Self::Exit(code) => write!(f, "exit status {code}"),
        }
    }
}

macro_rules! from_display {
    ($($t:ty),*) => {$(
        impl From<$t> for Error {
            fn from(err: $t) -> Self {
                Self::Msg(err.to_string())
            }
        }
    )*};
}
impl From<jdix_flake::Error> for Error {
    fn from(err: jdix_flake::Error) -> Self {
        match err {
            jdix_flake::Error::Msg(m) => Self::Msg(m),
            jdix_flake::Error::Unsupported(m) => Self::Unsupported(m),
        }
    }
}

from_display!(
    io::Error,
    jdix_ui::prompt::Error,
    serde_json::Error,
    jdix_nix_build::BuildError,
    jdix_store::Error,
    jdix_nix_eval::Error
);

pub type Result<T> = std::result::Result<T, Error>;

/// Everything a command needs besides its own arguments.
pub struct Context {
    pub globals: Globals,
    pub config: config::Config,
    /// The command of jdix itself that can trust a project when a person types
    /// it. None for the Nix-compatible commands and all others.
    pub typed: Option<&'static str>,
    /// What the command is for, which decides about builders with network access.
    pub builders: decide::Builders,
    /// The warnings of jdix-flake that the command has passed on. It can open one
    /// flake more than once, also in other sessions.
    pub said: Rc<RefCell<BTreeSet<String>>>,
}

impl Context {
    pub fn warn(&self, message: &str) {
        if self.globals.verbosity >= 0 {
            warn(message);
        }
    }

    /// Where jdix-flake's warnings and progress go.
    pub fn report(&self) -> Report {
        Report {
            verbosity: self.globals.verbosity,
            said: Rc::clone(&self.said),
            replaced_known: false,
        }
    }

    /// Where a command without a session keeps a large source. Nothing is made there
    /// for a small one.
    pub fn spool(&self) -> Option<jdix_store::source::Spool> {
        let dir = dirs::cache_from(self.config.cache_dir.as_deref()).ok()?;
        Some(jdix_flake::cache::Cache::spool_in(&dir))
    }

    /// A session over jdix's store, caches and settings.
    pub fn session(&self) -> Result<realise::Session> {
        self.evaluating(self.session_for_lock()?)
    }

    /// Like [Self::session], for a command that opens the same flake for each
    /// of its outputs: it reads the flake once, and asks once whether to
    /// trust it.
    pub fn session_once(&self) -> Result<realise::Session> {
        let (settings, report, trust) = self.parts()?;
        let mut session = self.open(
            settings,
            Box::new(report),
            Box::new(once::Trust::new(trust)),
        )?;
        session.keep_sources();
        self.evaluating(session)
    }

    fn evaluating(&self, mut session: realise::Session) -> Result<realise::Session> {
        // The tools for agents only read, and evaluation can start a build.
        session.no_build |= self.globals.no_build || mcp::mark().is_some();
        #[cfg(target_os = "macos")]
        if !session.no_build {
            interrupt::install();
        }
        session.self_contained = self.globals.self_contained;
        session.overrides = self.globals.overrides.clone();
        if self.globals.impure {
            session.environment = Some(eval::environment(std::env::vars_os()));
        }
        Ok(session)
    }

    /// A session for lock commands, which apply `--override-input`
    /// themselves.
    pub fn session_for_lock(&self) -> Result<realise::Session> {
        let (settings, report, trust) = self.parts()?;
        self.open(settings, Box::new(report), Box::new(trust))
    }

    /// What a session is made of.
    fn parts(&self) -> Result<(jdix_flake::Settings, Report, nix_config::Trust)> {
        let cache_dir = dirs::cache_from(self.config.cache_dir.as_deref())?;
        let settings = jdix_flake::Settings {
            root: dirs::root_from(self.config.root.as_deref())?,
            cache_dir: cache_dir.clone(),
            substituters: self.config.substituters.clone(),
            trusted_public_keys: self.config.trusted_public_keys.clone(),
            offline: self.globals.offline,
            connect_timeout: self.config.connect_timeout,
            system: self
                .globals
                .system
                .clone()
                .or_else(|| self.config.system.clone()),
            warn_dirty: self.config.warn_dirty,
            proxy: proxy(|name| std::env::var(name).ok()),
            home: flake::home(),
            cores: self.config.cores,
            access_tokens: self.config.access_tokens.clone(),
            auto_gc: jdix_flake::store::AutoGcPolicy {
                enabled: self.config.auto_gc,
                interval_secs: self.config.gc_interval_hours.saturating_mul(3600),
                grace_secs: self.config.gc_grace_days.saturating_mul(86_400),
                min_free: self.config.min_free,
                max_free: self.config.max_free,
                ..jdix_flake::store::AutoGcPolicy::default()
            },
        };
        let report = self.report();
        let trust = nix_config::Trust {
            accept: self.config.accept_flake_config,
            refuse: self.config.refuse_flake_config,
            conf_prompts: [
                self.config.bash_prompt_prefix.is_some(),
                self.config.bash_prompt.is_some(),
                self.config.bash_prompt_suffix.is_some(),
            ],
            user: self.config.user_caches.clone(),
            cache_dir,
            go_said: std::cell::Cell::new(false),
            offline: self.globals.offline,
            network: decide::Network::new(self),
        };
        Ok((settings, report, trust))
    }

    fn open(
        &self,
        settings: jdix_flake::Settings,
        report: Box<dyn jdix_flake::Reporter>,
        trust: Box<dyn jdix_flake::TrustPolicy>,
    ) -> Result<realise::Session> {
        let mut session = realise::Session::new(settings, report, trust)?;
        session.no_build = self.config.no_local_builds;
        session.max_jobs = self.config.max_jobs;
        session.import_from_derivation = self.config.import_from_derivation;
        session.collect_old_builds();
        // A NixOS system needs more than the standard limits. Limits are not
        // reservations, so an evaluation that fits the standard ones costs
        // the same, and nothing is evaluated twice to find out.
        session.profile = jdix_nix_build::ClosureProfile::Nixpkgs;
        Ok(session)
    }
}

/// Who answers jdix's questions. A unit test never asks the terminal it
/// runs in, and a process in the background can't.
pub fn prompter() -> jdix_ui::prompt::Prompter {
    if cfg!(test) || in_background() {
        jdix_ui::prompt::Prompter::unattended()
    } else {
        jdix_ui::prompt::Prompter::from_env()
    }
}

/// Whether the terminal belongs to another process group, as for a command that
/// a script starts through `timeout`. Reading from it would stop this process.
fn in_background() -> bool {
    let group = rustix::termios::tcgetpgrp(std::io::stdin());
    group.is_ok_and(|group| group != rustix::process::getpgrp())
}

/// Whether somebody can answer a question about code that would run. Entering a
/// directory asks none, although all three are terminals in an `.envrc`.
pub fn asks_about_code() -> bool {
    prompter().can_ask() && std::env::var_os("DIRENV_IN_ENVRC").is_none()
}

/// JSON for a text that others read. Its keys are sorted, also if a dependency
/// enables serde_json's `preserve_order`.
pub fn sorted(mut value: serde_json::Value) -> serde_json::Value {
    value.sort_all_objects();
    value
}

pub fn warn(message: &str) {
    jdix_ui::progress::eprintln(&printable_lines(&redact_text(&format!(
        "warning: {message}"
    ))));
}

/// Warnings and progress on stderr, detail with `-v`. Each warning once.
pub struct Report {
    verbosity: i32,
    said: Rc<RefCell<BTreeSet<String>>>,
    /// The user has been told about the replaced inputs of the lock in use. This says no
    /// more about it, so a separate pin in it is refused.
    replaced_known: bool,
}

impl jdix_flake::Reporter for Report {
    fn warn(&self, message: &str) {
        if self.verbosity >= 0 && self.said.borrow_mut().insert(message.to_owned()) {
            warn(message);
        }
    }

    // Also with `--quiet`, by which the user chose not to see them.
    fn shows_replaced_inputs(&self) -> bool {
        true
    }

    fn shows_separate_inputs(&self) -> bool {
        !self.replaced_known
    }

    fn replaced_input(&self, message: &str) {
        if self.replaced_known {
            return;
        }
        if let Some(mark) = mcp::mark() {
            if self.said.borrow_mut().insert(message.to_owned()) {
                jdix_ui::progress::eprintln(&format!("{mark}{message}"));
            }
        } else {
            self.warn(message);
        }
    }

    fn progress(&self, message: &str) {
        if self.verbosity >= 0 {
            jdix_ui::progress::eprintln(&redact_text(message));
        }
    }

    fn debug(&self, message: &str) {
        if self.verbosity >= 1 {
            jdix_ui::progress::eprintln(&redact_text(message));
        }
    }
}

pub fn main() -> ExitCode {
    let mut argv: Vec<OsString> = std::env::args_os().collect();
    if argv.is_empty() {
        argv.push("jdix".into());
    }
    if argv.get(1).is_some_and(|arg| arg == hold::ARG) {
        return hold::main(&argv[2..]);
    }
    if argv.get(1).is_some_and(|arg| arg == mcp::CHILD) {
        argv.remove(1);
        mcp::read_mark();
    }
    jdix_ui::progress::init();
    let program = match Program::from_argv0(&argv[0]) {
        Ok(program) => program,
        Err(name) => {
            eprintln!(
                "error: jdix does not implement '{name}'; see https://github.com/jdx/jdix/blob/main/docs/design/jdix-cli.md"
            );
            return ExitCode::FAILURE;
        }
    };
    // One binary, two faces: `nix` (or `jdix nix ...`) is the shim, and
    // `jdix` is the native CLI.
    let shim = match program {
        Program::Nix => Some(argv[1..].to_vec()),
        Program::Jdix => shim_argv(&argv[1..]),
    };
    let (program, result) = match shim {
        Some(shim) => (Program::Nix, run(Program::Nix, &shim)),
        None if argv.len() == 2 && matches!(argv[1].to_str(), Some("--version" | "-V")) => {
            println!("{}", version_line(Program::Jdix));
            (Program::Jdix, Ok(()))
        }
        None => (Program::Jdix, native::run(&argv[1..])),
    };
    #[cfg(target_os = "macos")]
    interrupt::wait_if_ending();
    jdix_ui::progress::stop();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Error::Exit(code)) => ExitCode::from(code),
        Err(err) => {
            let text = err.to_string();
            match go_proxy::explain(&text).or_else(|| files::explain(&err)) {
                Some(why) => print_error(&Error::msg(format!("{err}\n{why}"))),
                None => print_error(&err),
            }
            if matches!(err, Error::Usage(_)) {
                eprintln!("Try '{} --help' for more information.", program.name());
            }
            ExitCode::FAILURE
        }
    }
}

/// For `jdix [flags] nix ARGS`, the shim's argv: jdix's global flags as
/// the shim spells them, then ARGS. None when the first word after those
/// flags is not `nix`.
fn shim_argv(argv: &[OsString]) -> Option<Vec<OsString>> {
    let mut shim = Vec::new();
    let mut words = argv.iter();
    loop {
        let word = words.next()?;
        match word.to_str()? {
            "nix" => break,
            "--offline" | "--no-warn-dirty" | "--verbose" | "--quiet" => shim.push(word.clone()),
            "-q" => shim.push("--quiet".into()),
            "--system" => {
                shim.push(word.clone());
                shim.push(words.next()?.clone());
            }
            flag if flag.starts_with("--system=") => {
                shim.push("--system".into());
                shim.push(flag["--system=".len()..].into());
            }
            // `-vv` counts twice; the shim takes `-v` once per word.
            flag if flag.len() > 1
                && flag.starts_with('-')
                && flag[1..].bytes().all(|b| b == b'v') =>
            {
                shim.extend((1..flag.len()).map(|_| OsString::from("-v")));
            }
            _ => return None,
        }
    }
    shim.extend(words.cloned());
    Some(shim)
}

/// Print `error: ...`, with continuation lines under the message as upstream
/// does.
pub fn print_error(err: &Error) {
    eprintln!("{}", error_text(&err.to_string()));
}

/// `error: <message>`, continuation lines indented under the message and
/// blank lines left empty. A message that starts with a newline leaves
/// `error:` alone on its line. Whatever the message quotes, its URLs lose their
/// secrets here, and it cannot control the terminal.
fn error_text(message: &str) -> String {
    let message = printable_lines(&redact_text(message));
    let mut out = String::from("error:");
    for (i, line) in message.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
            if !line.is_empty() {
                out.push_str("       ");
            }
        } else if !line.is_empty() {
            out.push(' ');
        }
        out.push_str(line);
    }
    out
}

fn run(program: Program, argv: &[OsString]) -> Result<()> {
    let split = args::split(argv)?;
    if split.globals.version && split.words.is_empty() {
        println!("{}", version_line(program));
        return Ok(());
    }
    if split.globals.help {
        let mut words = split.words.clone();
        words.push("--help".into());
        return print_help(&words);
    }
    if split.words.is_empty() {
        return Err(Error::Usage("no subcommand specified".into()));
    }
    let cli = parse(&split.words)?;
    // Only evaluating commands forward the environment. Elsewhere
    // `builtins.getEnv` is never consulted, so refuse `--impure` explicitly.
    if split.globals.impure
        && !matches!(
            cli.command,
            Command::Build(_)
                | Command::Run(_)
                | Command::Shell(_)
                | Command::Develop(_)
                | Command::PrintDevEnv(_)
                | Command::Eval(_)
                | Command::PathInfo(_)
                | Command::Flake(args::Flake {
                    command: FlakeCommand::Show(_),
                    ..
                })
        )
    {
        return Err(Error::Unsupported(
            "'--impure' for this command yet: only evaluating commands read the environment".into(),
        ));
    }
    jdix_ui::events::show_build_logs(split.globals.print_build_logs);
    let config = config::Config::load(&split.globals)?;
    let ctx = Context {
        globals: split.globals,
        config,
        typed: None,
        builders: match cli.command {
            Command::Build(_) | Command::Run(_) | Command::Shell(_) | Command::Develop(_) => {
                decide::Builders::Asked
            }
            Command::PrintDevEnv(_) => decide::Builders::Loaded,
            _ => decide::Builders::Looks,
        },
        said: Default::default(),
    };
    strict::tell(&ctx);
    let trailing = split.trailing;
    match cli.command {
        Command::Build(cmd) => build::build(&ctx, cmd),
        Command::Run(cmd) => shell::run(&ctx, cmd, trailing, false),
        Command::Shell(cmd) => shell::shell(&ctx, cmd, trailing, false),
        Command::Develop(cmd) => shell::develop(&ctx, cmd, trailing),
        Command::PrintDevEnv(cmd) => shell::print_dev_env(&ctx, cmd),
        Command::Eval(cmd) => eval::eval(&ctx, cmd),
        Command::PathInfo(cmd) => path_info::path_info(&ctx, cmd),
        Command::Flake(flake) => match flake.command {
            FlakeCommand::Metadata(cmd) => flake::metadata(&ctx, cmd),
            FlakeCommand::Show(cmd) => flake::show(&ctx, cmd),
            FlakeCommand::Lock(cmd) => flake::lock(&ctx, cmd, flake::Untracked::Add),
            FlakeCommand::Update(cmd) => flake::update(&ctx, cmd, flake::Untracked::Add),
            FlakeCommand::Prefetch(cmd) => flake::prefetch(&ctx, cmd),
        },
        Command::Store(store) => match store.command {
            StoreCommand::Gc(cmd) => gc::gc(&ctx, cmd),
            StoreCommand::ForgetReceipt(cmd) => gc::forget_receipt(&ctx, cmd),
        },
        Command::Profile(profile) => match profile.command {
            ProfileCommand::WipeHistory(cmd) => profile::wipe_history(&ctx, cmd),
        },
    }
}

fn version_line(program: Program) -> String {
    match program {
        Program::Nix => format!("nix (Nix) {NIX_COMPAT_VERSION}"),
        Program::Jdix => {
            // The release series: "2.36" of "2.36.1".
            let series = NIX_COMPAT_VERSION
                .rsplit_once('.')
                .map_or(NIX_COMPAT_VERSION, |(series, _)| series);
            format!(
                "jdix {} (Nix {series} compatible)",
                env!("CARGO_PKG_VERSION")
            )
        }
    }
}

fn parse(words: &[OsString]) -> Result<JdixCli> {
    let refs: Vec<&std::ffi::OsStr> = words.iter().map(OsString::as_os_str).collect();
    JdixCli::parse_from(&refs).map_err(|err| usage_error(&err, &refs))
}

fn print_help(words: &[OsString]) -> Result<()> {
    let refs: Vec<&std::ffi::OsStr> = words.iter().map(OsString::as_os_str).collect();
    match JdixCli::parse_from(&refs) {
        Err(usage_rs::Error::Help { cmd, long }) => {
            if let Some(text) = usage_rs::help::render(JdixCli::spec(), cmd, long) {
                print!("{text}");
            }
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(err) => Err(usage_error(&err, &refs)),
    }
}

/// Say usage-rs errors the way upstream says them.
fn usage_error(err: &usage_rs::Error<'_, '_>, words: &[&std::ffi::OsStr]) -> Error {
    use usage_rs::Error as E;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    match err {
        E::UnknownFlag { token } => Error::Usage(format!("unrecognised flag '{}'", text(token))),
        E::UnexpectedArg { token } => {
            let token = text(token);
            if words
                .first()
                .is_some_and(|w| w.as_encoded_bytes() == token.as_bytes())
            {
                Error::Usage(format!("'{token}' is not a recognised command"))
            } else {
                Error::Usage(format!("unexpected argument '{token}'"))
            }
        }
        E::MissingSubcommand => Error::Usage("no subcommand specified".into()),
        other => {
            let rendered = usage_rs::render_failure_plain(JdixCli::spec(), words, other);
            let first = rendered.lines().next().unwrap_or_default();
            Error::Usage(first.trim_start_matches("error: ").to_owned())
        }
    }
}

/// The proxy that upstream's downloads use for HTTPS: `https_proxy`,
/// `HTTPS_PROXY`, `all_proxy` or `ALL_PROXY`, first set wins, with the hosts
/// in `no_proxy` or `NO_PROXY` reached directly. A bare `host:port` means
/// `http://host:port`.
fn proxy(var: impl Fn(&str) -> Option<String>) -> Option<jdix_flake::http::Proxy> {
    let first = |names: &[&str]| {
        names
            .iter()
            .find_map(|name| var(name).filter(|value| !value.trim().is_empty()))
    };
    let url = first(&["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"])?;
    let url = url.trim();
    let url = if url.contains("://") {
        url.to_owned()
    } else {
        format!("http://{url}")
    };
    let no_proxy = first(&["no_proxy", "NO_PROXY"])
        .map(|hosts| {
            hosts
                .split(',')
                .map(str::trim)
                .filter(|host| !host.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Some(jdix_flake::http::Proxy { url, no_proxy })
}

#[cfg(test)]
mod tests {
    use super::proxy;

    #[test]
    fn jdix_flags_before_nix_go_to_the_shim() {
        let words = |s: &[&str]| s.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
        let shim = |s: &[&str]| super::shim_argv(&words(s));
        assert_eq!(shim(&["nix", "build", "."]), Some(words(&["build", "."])));
        assert_eq!(
            shim(&[
                "--offline",
                "-vv",
                "--system",
                "nix",
                "nix",
                "build",
                "--",
                "x"
            ]),
            Some(words(&[
                "--offline",
                "-v",
                "-v",
                "--system",
                "nix",
                "build",
                "--",
                "x"
            ]))
        );
        assert_eq!(
            shim(&["--system=aarch64-linux", "--verbose", "nix", "eval"]),
            Some(words(&["--system", "aarch64-linux", "--verbose", "eval"]))
        );
        assert_eq!(shim(&["build", "nix"]), None);
        assert_eq!(shim(&["--offline", "build"]), None);
        assert_eq!(shim(&["--bogus", "nix"]), None);
        assert_eq!(shim(&["-vx", "nix"]), None);
        assert_eq!(shim(&["--system"]), None);
    }

    #[test]
    fn proxy_variables_follow_curl() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        assert_eq!(proxy(env(&[])), None);
        assert_eq!(proxy(env(&[("http_proxy", "http://p:1")])), None);
        let p = proxy(env(&[
            ("HTTPS_PROXY", "p:3128"),
            ("all_proxy", "http://other:1"),
            ("NO_PROXY", "localhost, .internal,,10.0.0.1"),
        ]))
        .unwrap();
        assert_eq!(p.url, "http://p:3128");
        assert_eq!(p.no_proxy, ["localhost", ".internal", "10.0.0.1"]);
        let p = proxy(env(&[("https_proxy", " "), ("ALL_PROXY", "http://a:2")])).unwrap();
        assert_eq!(p.url, "http://a:2");
    }

    #[test]
    fn error_layout() {
        assert_eq!(super::error_text("boom"), "error: boom");
        assert_eq!(super::error_text("a\nb"), "error: a\n       b");
        assert_eq!(
            super::error_text("\n… while x\n\nerror: y"),
            "error:\n       … while x\n\n       error: y"
        );
        assert_eq!(
            super::error_text("a\u{1b}[2J\n\tb\u{202e} https://u:SECRET@h.example/x"),
            "error: a\\u{1b}[2J\n       \tb\\u{202e} https://***@h.example/x"
        );
    }
}
