//! The native CLI: flat verbs shared with `mise nix`, jdix's own
//! configuration and output, and no `result` links unless asked for. Each verb
//! runs the same library code as its shim counterpart.
use super::args::{self, Globals};
use super::settings::{self, ProjectCaches};
use super::shell::{self, DevShell, Enter, Hook};
use super::{Context, Error, Result, decide, eval, flake, gc, gpu, path_info, settings_cli};
use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::PathBuf;
use usage_rs::{Args, Cli, Subcommands, complete::Shell};

/// Build and run flakes without Nix
#[derive(Cli)]
#[usage(
    name = "jdix",
    bin = "jdix",
    completion = true,
    unknown_flags = "error",
    config = super::settings::Settings
)]
pub struct Native {
    /// Never use the network
    #[usage(long, global, setting = "offline")]
    pub offline: bool,
    /// Evaluate for this system
    #[usage(long, global, setting = "system")]
    pub system: Option<String>,
    /// More detail on stderr; repeat for more
    #[usage(short = 'v', long, count, global)]
    pub verbose: u8,
    /// Suppress warnings and progress output on stderr
    #[usage(short = 'q', long, global)]
    pub quiet: bool,
    /// Do not warn about a dirty Git tree
    #[usage(
        long = "no-warn-dirty",
        action = usage_rs::ArgAction::SetFalse,
        default = "true",
        global = true,
        setting = "warn-dirty"
    )]
    pub warn_dirty: bool,
    #[usage(subcommand)]
    pub command: Verb,
}

#[derive(Subcommands)]
pub enum Verb {
    Dev(Dev),
    X(X),
    Run(Run),
    Env(Env),
    Build(Build),
    Check(Check),
    Eval(Eval),
    Info(Info),
    Ls(Ls),
    Lock(Lock),
    Update(Update),
    Prefetch(Prefetch),
    Store(Store),
    Shim(Shim),
    Trust(Trust),
    #[usage(alias = "settings")]
    Config(settings_cli::ConfigCmd),
    Schema(Schema),
    Doctor(Doctor),
    Sponsors(Sponsors),
    SelfUpdate(SelfUpdate),
    Mcp(Mcp),
    Completion(Completion),
    Nix(Nix),
    /// Print the CLI specification
    #[usage(hide, effect = "read")]
    Usage,
}

/// Sandboxing for the command jdix starts, as in mise
#[derive(Args, Default)]
pub struct Deny {
    /// Unsupported until network isolation is available. Refuses to run the command
    #[usage(long)]
    pub deny_net: bool,
    /// Unsupported until write isolation is available. Refuses to run the command
    #[usage(long)]
    pub deny_write: bool,
    /// Unsupported until full isolation is available. Refuses to run the command
    #[usage(long)]
    pub deny_all: bool,
}

impl Deny {
    // Without a sandbox for host commands, a --deny-* flag fails rather
    // than running the command unrestricted.
    fn check(&self) -> Result<()> {
        let flag = if self.deny_all {
            "--deny-all"
        } else if self.deny_net {
            "--deny-net"
        } else if self.deny_write {
            "--deny-write"
        } else {
            return Ok(());
        };
        Err(Error::Unsupported(format!(
            "{flag} yet: jdix has no sandbox for the commands it starts, and will not run one unrestricted"
        )))
    }
}

/// Build and evaluation flags shared by `build`, `check`, `x`, and `run`
#[derive(Args, Default)]
pub struct BuildFlags {
    /// Stream builder logs to stderr
    #[usage(short = 'L', long)]
    pub print_build_logs: bool,
    /// Refuse local builds but allow downloads from binary caches and by pinned hash
    #[usage(long)]
    pub no_build: bool,
    /// Let builtins.getEnv read the environment
    #[usage(long)]
    pub impure: bool,
    /// Override a flake input for this command
    #[usage(long, num_args = 2, value_names = ["INPUT", "REF"])]
    pub override_input: Vec<String>,
}

impl BuildFlags {
    fn apply(&self, ctx: &mut Context) -> Result<()> {
        if self.print_build_logs {
            ctx.globals.print_build_logs = true;
            jdix_ui::events::show_build_logs(true);
        }
        if self.no_build {
            ctx.globals.no_build = true;
        }
        ctx.globals.impure = self.impure;
        override_inputs(ctx, &self.override_input)
    }
}

/// Use the values of `--override-input` in every session of this command.
fn override_inputs(ctx: &mut Context, values: &[String]) -> Result<()> {
    ctx.globals.overrides.extend(pair_overrides(values)?);
    Ok(())
}

fn pair_overrides(values: &[String]) -> Result<Vec<(String, String)>> {
    let (pairs, rem) = values.as_chunks::<2>();
    if !rem.is_empty() {
        return Err(Error::Usage(
            "--override-input requires an input name and a flake reference".into(),
        ));
    }
    Ok(pairs
        .iter()
        .map(|[input, reference]| (input.clone(), reference.clone()))
        .collect())
}

/// Enter a flake's development shell
#[derive(Args)]
#[usage(alias = "develop")]
pub struct Dev {
    /// Start Bash with stdenv's functions instead of $SHELL
    #[usage(long)]
    pub bash: bool,
    /// Do not run the dev shell's shellHook
    #[usage(long)]
    pub no_hook: bool,
    /// Let builtins.getEnv read the environment
    #[usage(long)]
    pub impure: bool,
    /// Override a flake input for this command
    #[usage(long, num_args = 2, value_names = ["INPUT", "REF"])]
    pub override_input: Vec<String>,
    /// Supply OpenGL and Vulkan drivers (Mesa) from the program's nixpkgs
    #[usage(long)]
    pub gpu: bool,
    #[usage(flatten)]
    pub deny: Deny,
    /// Flake reference with an optional attribute path
    #[usage(arg)]
    pub flake: Option<String>,
    /// A command to run in the shell instead of an interactive one
    #[usage(arg, double_dash = "required")]
    pub command: Vec<String>,
}

/// Run a command with a dev shell, or packages, on PATH
#[derive(Args)]
#[usage(alias = "exec")]
pub struct X {
    /// Run the dev shell's shellHook first
    #[usage(long)]
    pub hook: bool,
    /// Supply OpenGL and Vulkan drivers (Mesa) from the program's nixpkgs
    #[usage(long)]
    pub gpu: bool,
    #[usage(flatten)]
    pub build: BuildFlags,
    #[usage(flatten)]
    pub deny: Deny,
    /// Packages to put on PATH; with none, the dev shell of the flake here
    #[usage(arg)]
    pub refs: Vec<String>,
    /// The command
    #[usage(arg, double_dash = "required")]
    pub command: Vec<String>,
}

/// Run a flake app or a package's main program
#[derive(Args)]
pub struct Run {
    /// Supply OpenGL and Vulkan drivers (Mesa) from the program's nixpkgs
    #[usage(long)]
    pub gpu: bool,
    #[usage(flatten)]
    pub build: BuildFlags,
    #[usage(flatten)]
    pub deny: Deny,
    /// Flake reference with an optional attribute path
    #[usage(arg)]
    pub flake: Option<String>,
    /// Arguments for the program
    #[usage(arg, double_dash = "required")]
    pub args: Vec<String>,
}

/// Print a dev shell's environment as shell code or JSON
#[derive(Args)]
#[usage(effect = "read")]
pub struct Env {
    /// Bash, with stdenv's functions (the default)
    #[usage(long)]
    pub bash: bool,
    /// zsh exports
    #[usage(long)]
    pub zsh: bool,
    /// fish exports
    #[usage(long)]
    pub fish: bool,
    /// JSON
    #[usage(long)]
    pub json: bool,
    /// Include the shellHook (Bash only)
    #[usage(long)]
    pub hook: bool,
    /// Let builtins.getEnv read the environment
    #[usage(long)]
    pub impure: bool,
    /// Override a flake input for this command
    #[usage(long, num_args = 2, value_names = ["INPUT", "REF"])]
    pub override_input: Vec<String>,
    /// Flake reference with an optional attribute path
    #[usage(arg)]
    pub flake: Option<String>,
}

/// Build outputs and print their paths
#[derive(Args)]
#[usage(effect = "write")]
pub struct Build {
    /// Link the output here
    #[usage(short = 'o', long)]
    pub out_link: Option<PathBuf>,
    /// Keep everything a local build uses in its own directory, so that it can
    /// be copied without the rest of ~/.jdix
    #[usage(long)]
    pub self_contained: bool,
    /// Print JSON
    #[usage(long)]
    pub json: bool,
    /// Show what would be built
    #[usage(long)]
    pub dry_run: bool,
    /// Continue after a failed build
    #[usage(short = 'k', long)]
    pub keep_going: bool,
    /// Build every package of each flake for this system, except those that
    /// nixpkgs marks as broken or unsupported
    #[usage(long)]
    pub all: bool,
    #[usage(flatten)]
    pub build: BuildFlags,
    /// Flake references with optional attribute paths and ^outputs
    #[usage(arg)]
    pub refs: Vec<String>,
}

/// Build a flake's checks and report which ones failed
///
/// Runs every check in checks.<system>, or only the named ones, and continues
/// after a failure. Exits 1 if any check failed. Other outputs, such as packages
/// and NixOS configurations, are not evaluated.
///
/// To evaluate the checks without building them, as `nix flake check --no-build`
/// does, use --dry-run. As in the other commands, --no-build allows downloads
/// from binary caches and fails a check that has to be built here.
#[derive(Args)]
#[usage(effect = "write")]
pub struct Check {
    /// The flake (default: the one here)
    #[usage(long)]
    pub flake: Option<String>,
    /// Stop at the first failed check
    #[usage(long)]
    pub fail_fast: bool,
    /// Print JSON
    #[usage(long)]
    pub json: bool,
    /// Evaluate the checks and show what would be built
    #[usage(long)]
    pub dry_run: bool,
    #[usage(flatten)]
    pub build: BuildFlags,
    /// Names of checks to run; all when none
    #[usage(arg)]
    pub names: Vec<String>,
}

/// Evaluate a flake attribute or an expression
#[derive(Args)]
#[usage(effect = "read")]
pub struct Eval {
    /// Print a string without quotes
    #[usage(long)]
    pub raw: bool,
    /// Print JSON
    #[usage(long)]
    pub json: bool,
    /// Evaluate this expression
    #[usage(long)]
    pub expr: Option<String>,
    /// Evaluate this file
    #[usage(short = 'f', long)]
    pub file: Option<PathBuf>,
    /// Apply this function to the value
    #[usage(long)]
    pub apply: Option<String>,
    /// Let builtins.getEnv read the environment
    #[usage(long)]
    pub impure: bool,
    /// Override a flake input for this command
    #[usage(long, num_args = 2, value_names = ["INPUT", "REF"])]
    pub override_input: Vec<String>,
    /// Flake reference with an attribute path, or an attribute with --expr/--file
    #[usage(arg)]
    pub target: Option<String>,
}

/// Show a flake's description, locked source and inputs
#[derive(Args)]
#[usage(effect = "read")]
pub struct Info {
    /// Print JSON
    #[usage(long)]
    pub json: bool,
    /// Flake reference
    #[usage(arg)]
    pub flake: Option<String>,
}

/// List a flake's outputs
#[derive(Args)]
#[usage(effect = "read")]
pub struct Ls {
    /// Print JSON
    #[usage(long)]
    pub json: bool,
    /// Every system, not only this one
    #[usage(long)]
    pub all_systems: bool,
    /// Let builtins.getEnv read the environment
    #[usage(long)]
    pub impure: bool,
    /// Override a flake input for this command
    #[usage(long, num_args = 2, value_names = ["INPUT", "REF"])]
    pub override_input: Vec<String>,
    /// Flake reference
    #[usage(arg)]
    pub flake: Option<String>,
}

/// Create or complete flake.lock
#[derive(Args)]
#[usage(effect = "write")]
pub struct Lock {
    /// Override a flake input when writing flake.lock
    #[usage(long, num_args = 2, value_names = ["INPUT", "REF"])]
    pub override_input: Vec<String>,
    /// Flake reference (default: the flake here or in the nearest directory above)
    #[usage(arg)]
    pub flake: Option<String>,
}

/// Update inputs in flake.lock
#[derive(Args)]
#[usage(effect = "write")]
pub struct Update {
    /// The flake (default: the one here or in the nearest directory above)
    #[usage(long)]
    pub flake: Option<String>,
    /// Override a flake input when updating flake.lock
    #[usage(long, num_args = 2, value_names = ["INPUT", "REF"])]
    pub override_input: Vec<String>,
    /// Inputs to update; all when none
    #[usage(arg)]
    pub inputs: Vec<String>,
}

/// Fetch a source and print its locked reference and hash
#[derive(Args)]
#[usage(effect = "write")]
pub struct Prefetch {
    /// Print JSON
    #[usage(long)]
    pub json: bool,
    /// Flake reference
    #[usage(arg)]
    pub flake: String,
}

/// Manage jdix's store
#[derive(Args)]
pub struct Store {
    #[usage(subcommand)]
    pub command: StoreVerb,
}

#[derive(Subcommands)]
pub enum StoreVerb {
    Setup(StoreSetup),
    Status(StoreStatus),
    Teardown(StoreTeardown),
    Gc(StoreGc),
    Info(StoreInfo),
    ForgetReceipt(StoreForgetReceipt),
}

/// Discard a recorded signed receipt so the next run re-verifies afresh
#[derive(Args)]
#[usage(effect = "write")]
pub struct StoreForgetReceipt {
    /// Receipt selection (store path, `devshell:<drv>`, or `output:<path>`)
    pub selection: String,
}

/// Set up the opt-in single-user /nix/store (runs root commands with sudo)
#[derive(Args)]
#[usage(effect = "write")]
pub struct StoreSetup {
    /// Print the plan without running it
    #[usage(long)]
    pub dry_run: bool,
    /// Run the root commands without asking
    #[usage(long, effect = "destructive")]
    pub yes: bool,
}

/// Show which store jdix uses and its health
#[derive(Args)]
#[usage(effect = "read")]
pub struct StoreStatus {}

/// Remove the opt-in /nix/store (runs root commands with sudo)
#[derive(Args)]
#[usage(effect = "destructive")]
pub struct StoreTeardown {
    /// Print the plan without running it
    #[usage(long)]
    pub dry_run: bool,
    /// Run the root commands without asking
    #[usage(long, effect = "destructive")]
    pub yes: bool,
}

/// Remove objects no root reaches
#[derive(Args)]
#[usage(effect = "write")]
pub struct StoreGc {
    /// Show what would be removed
    #[usage(long)]
    pub dry_run: bool,
    /// Stop after freeing this many bytes
    #[usage(long)]
    pub max: Option<String>,
}

/// Show verified metadata of realised objects
#[derive(Args)]
#[usage(effect = "read")]
pub struct StoreInfo {
    /// Include the closure
    #[usage(short = 'r', long)]
    pub recursive: bool,
    /// Print JSON
    #[usage(long)]
    pub json: bool,
    /// Let builtins.getEnv read the environment
    #[usage(long)]
    pub impure: bool,
    /// Flake references or store paths
    #[usage(arg)]
    pub refs: Vec<String>,
}

/// Manage the optional `nix` symlink next to `jdix`
#[derive(Args)]
pub struct Shim {
    #[usage(subcommand)]
    pub command: ShimVerb,
}

#[derive(Subcommands)]
pub enum ShimVerb {
    Install(ShimInstall),
    Remove(ShimRemove),
}

/// Symlink `nix` alongside `jdix` for direnv and scripts
#[derive(Args)]
#[usage(effect = "write")]
pub struct ShimInstall {}

/// Remove the `nix` symlink alongside `jdix`
#[derive(Args)]
#[usage(effect = "destructive")]
pub struct ShimRemove {}

/// Trust a project, take trust back, ignore it, or show its answer and grants
#[derive(Args)]
#[usage(effect = "write")]
pub struct Trust {
    /// Show the answer and the grants; with hook, nix-config or go-proxy, also that artifact now and its pin
    #[usage(long, value_name = "KIND")]
    pub show: Option<Option<String>>,
    /// Allow only this: nix-config[=sha256:<hex>] (caches and keys), go-proxy[...] (private Go modules) or project (needed by both)
    #[usage(long, var)]
    pub allow: Vec<String>,
    /// Remove matching grants
    #[usage(long, var)]
    pub revoke: Vec<String>,
    /// Take trust back, with every grant, until a typed command, such as `jdix dev`, or CI trusts it again
    #[usage(long, effect = "destructive")]
    pub untrust: bool,
    /// Take trust back for good: remove every grant, never ask, and let neither a typed command nor CI trust it
    #[usage(long, effect = "destructive")]
    pub ignore: bool,
    /// With strict-trust, trust the current code of this attribute (default: the default dev shell)
    #[usage(long, value_name = "ATTR")]
    pub attribute: Option<String>,
    /// With --attribute, record nothing unless its code has this SHA-256, as in the command that a refusal prints
    #[usage(long, value_name = "SHA256")]
    pub digest: Option<String>,
    /// The project (default: the one here), or a local flake reference, such as `path:<dir>`
    #[usage(arg)]
    pub path: Option<PathBuf>,
}

impl Trust {
    /// Whether this records a yes to the whole project.
    fn is_yes(&self) -> bool {
        !self.takes_back() && self.show.is_none() && self.allow.is_empty() && self.revoke.is_empty()
    }

    /// Whether this only takes back what was recorded.
    fn takes_back(&self) -> bool {
        self.untrust
            || self.ignore
            || (!self.revoke.is_empty() && self.allow.is_empty() && self.show.is_none())
    }

    /// Whether this only shows or takes back what was recorded.
    fn allows_nothing(&self) -> bool {
        // `--show hook` and the like evaluate the project.
        let evaluates =
            matches!(&self.show, Some(Some(word)) if super::trust::shown_kind(word).is_some());
        self.allow.is_empty()
            && (self.untrust || self.ignore || !self.revoke.is_empty() || self.show.is_some())
            && !evaluates
    }
}

/// Emit JSON Schema for jdix.toml and config.toml
#[derive(Args)]
#[usage(effect = "read")]
pub struct Schema {}

/// Check the sandbox, store, caches and the nix symlink
#[derive(Args)]
#[usage(effect = "read")]
pub struct Doctor {
    /// Print JSON
    #[usage(long)]
    pub json: bool,
}

/// Show sponsors supporting jdix and jdx.dev
#[derive(Args)]
#[usage(effect = "read")]
pub struct Sponsors {}

/// Download and install the latest jdix release
#[derive(Args)]
#[usage(effect = "write")]
pub struct SelfUpdate {
    /// Install a specific version (e.g. 0.1.0 or v0.1.0)
    #[usage(long)]
    pub version: Option<String>,
    /// Check for an available update without installing
    #[usage(long)]
    pub check: bool,
    /// Skip the confirmation prompt
    #[usage(short = 'y', long)]
    pub yes: bool,
}

/// Run a read-only MCP server over standard input/output
#[derive(Args)]
#[usage(effect = "read")]
pub struct Mcp {}

/// Generate a self-contained shell completion script
#[derive(Args)]
#[usage(effect = "read")]
pub struct Completion {
    /// Shell to generate completions for
    #[usage(
        arg,
        choices("bash", "elvish", "zsh", "fish", "nu", "nushell", "powershell", "pwsh")
    )]
    pub shell: String,
}

/// Run the Nix-compatible shim: jdix nix build .#hello
#[derive(Args)]
pub struct Nix {
    /// Arguments exactly as for nix
    #[usage(arg, double_dash = "automatic")]
    pub args: Vec<String>,
}

fn words(args: &[OsString]) -> Vec<&std::ffi::OsStr> {
    args.iter().map(OsString::as_os_str).collect()
}

fn use_rich_diagnostics() -> bool {
    std::io::stderr().is_terminal()
        && !jdix_ui::Situation::detect().ci
        && std::env::var_os("NO_COLOR").is_none()
}

pub fn run(argv: &[OsString]) -> Result<()> {
    if let Some(answer) = Native::completion_request(argv) {
        print!("{answer}");
        return Ok(());
    }
    // With no arguments, show help rather than an error.
    let help = [OsString::from("--help")];
    let argv = if argv.is_empty() { &help[..] } else { argv };
    let refs = words(argv);
    if let Some(answer) = Native::spec_request(&refs) {
        print!("{answer}");
        return Ok(());
    }
    let (cli, cli_layer) = match Native::parse_from_with_settings(&refs) {
        Ok(parsed) => parsed,
        Err(usage_rs::Error::Help { cmd, long }) => {
            if let Some(text) = usage_rs::help::render(Native::spec(), cmd, long) {
                print!("{text}");
            }
            return Ok(());
        }
        Err(err) => {
            let rendered = if use_rich_diagnostics() {
                usage_rs::render_failure(Native::spec(), &refs, &err)
            } else {
                usage_rs::render_failure_plain(Native::spec(), &refs, &err)
            };
            eprintln!("{}", jdix_flake::http::redact_text(rendered.trim_end()));
            return Err(Error::Exit(1));
        }
    };
    if cli.quiet {
        jdix_ui::progress::disable();
    }
    // Metadata-only commands need no settings resolution or trust checks.
    match &cli.command {
        Verb::Usage => {
            print!("{}", Native::to_kdl());
            return Ok(());
        }
        Verb::Completion(cmd) => {
            let shell = Shell::from_name(&cmd.shell)
                .ok_or_else(|| Error::Usage(format!("unsupported shell '{}'", cmd.shell)))?;
            print!("{}", Native::completion_script(shell));
            return Ok(());
        }
        Verb::Schema(_) => return super::schema::run(),
        Verb::Sponsors(_) => return super::sponsors::run(),
        Verb::Shim(shim) => {
            return match shim.command {
                ShimVerb::Install(_) => super::shim::install(),
                ShimVerb::Remove(_) => super::shim::remove(),
            };
        }
        _ => {}
    }

    let settings = match settings::load_native(&cli_layer) {
        Ok(settings) => settings,
        Err(err) => {
            return match cli.command {
                // A no needs no settings, and must work when they are broken.
                Verb::Trust(cmd) if cmd.allows_nothing() => {
                    super::warn(&err.to_string());
                    // Nobody can tell, so no message may assume that it is off.
                    super::strict::assume();
                    let ctx = Context {
                        globals: Globals::default(),
                        config: super::config::Config::default(),
                        typed: None,
                        builders: Default::default(),
                        said: Default::default(),
                    };
                    super::trust::trust(&ctx, cmd)
                }
                _ => Err(err),
            };
        }
    };
    let settings::NativeResolution {
        config,
        mut resolved,
        project_caches: requested_project_caches,
        active_files,
    } = settings;
    let verbosity = if cli.quiet {
        -1
    } else {
        i32::from(cli.verbose)
    };
    let globals = Globals {
        offline: config.offline,
        system: config.system.clone(),
        verbosity,
        no_warn_dirty: !config.warn_dirty,
        ..Globals::default()
    };
    let mut ctx = Context {
        globals,
        config,
        typed: None,
        builders: match &cli.command {
            Verb::Build(_) | Verb::Run(_) | Verb::X(_) | Verb::Dev(_) | Verb::Check(_) => {
                decide::Builders::Asked
            }
            // With strict trust, a yes builds what it records.
            Verb::Trust(trust) if trust.is_yes() => decide::Builders::Asked,
            Verb::Trust(_) => decide::Builders::Reviews,
            Verb::Env(_) => decide::Builders::Loaded,
            _ => decide::Builders::Looks,
        },
        said: Default::default(),
    };
    super::strict::tell(&ctx);
    // A no uses no caches, and must not depend on what the project asks for.
    // Passive commands inspect state without prompting to modify grants.
    if !matches!(
        &cli.command,
        Verb::Trust(trust) if trust.takes_back()
    ) && !matches!(
        &cli.command,
        Verb::Doctor(_) | Verb::Mcp(_) | Verb::SelfUpdate(_)
    ) {
        let prompt = !matches!(&cli.command, Verb::Config(_));
        let granted = match project_caches(&mut ctx, &requested_project_caches, prompt) {
            // What is recorded can be shown, and taken back, without them.
            Err(err) if matches!(&cli.command, Verb::Trust(trust) if trust.show.is_some() && trust.allow.is_empty()) =>
            {
                ctx.warn(&format!(
                    "not using the caches that the project asks for: {err}"
                ));
                Vec::new()
            }
            // This is about the very record that the command replaces.
            Err(_)
                if matches!(&cli.command, Verb::Trust(trust) if trust.is_yes())
                    && requested_project_caches.iter().any(|project| {
                        jdix_flake::source::project_root(&project.dir)
                            .is_ok_and(|root| super::trust::is_unreadable(&root))
                    }) =>
            {
                Vec::new()
            }
            granted => granted?,
        };
        settings::record_granted_caches(
            &mut resolved,
            &ctx.config.substituters,
            &ctx.config.trusted_public_keys,
            &granted,
        );
    }
    match cli.command {
        Verb::Dev(cmd) => {
            ctx.typed = Some("jdix dev");
            cmd.deny.check()?;
            ctx.globals.impure = cmd.impure;
            let gpu = gpu::wanted(&ctx, cmd.gpu)?;
            override_inputs(&mut ctx, &cmd.override_input)?;
            let enter = Enter {
                installable: cmd.flake,
                hook: if cmd.no_hook { Hook::Skip } else { Hook::Check },
                shell: if cmd.bash {
                    DevShell::Bash
                } else {
                    DevShell::User
                },
                ignore_environment: false,
                keep: Vec::new(),
                profile: None,
                data_only: false,
                gpu,
            };
            shell::enter(&ctx, enter, command(cmd.command))
        }
        Verb::X(cmd) => {
            ctx.typed = Some("jdix x");
            cmd.deny.check()?;
            let gpu = gpu::wanted(&ctx, cmd.gpu)?;
            cmd.build.apply(&mut ctx)?;
            if cmd.command.is_empty() {
                return Err(Error::Usage("jdix x needs a command after '--'".into()));
            }
            if cmd.hook && !cmd.refs.is_empty() {
                return Err(Error::Usage(
                    "--hook runs the dev shell's shellHook, so it takes no package references"
                        .into(),
                ));
            }
            if cmd.refs.is_empty() {
                let enter = Enter {
                    installable: None,
                    hook: if cmd.hook { Hook::Check } else { Hook::Skip },
                    shell: DevShell::Bash,
                    ignore_environment: false,
                    keep: Vec::new(),
                    profile: None,
                    data_only: true,
                    gpu,
                };
                return shell::enter(&ctx, enter, command(cmd.command));
            }
            let packages = args::Shell {
                installables: cmd.refs,
            };
            shell::shell(&ctx, packages, command(cmd.command), gpu)
        }
        Verb::Run(cmd) => {
            ctx.typed = Some("jdix run");
            cmd.deny.check()?;
            let gpu = gpu::wanted(&ctx, cmd.gpu)?;
            cmd.build.apply(&mut ctx)?;
            let run = args::Run {
                installable: cmd.flake,
                args: cmd.args,
            };
            shell::run(&ctx, run, None, gpu)
        }
        Verb::Env(cmd) => {
            ctx.typed = Some("jdix env");
            ctx.globals.impure = cmd.impure;
            override_inputs(&mut ctx, &cmd.override_input)?;
            shell::env(&ctx, cmd)
        }
        Verb::Build(cmd) => {
            ctx.typed = Some("jdix build");
            ctx.globals.keep_going = cmd.keep_going;
            cmd.build.apply(&mut ctx)?;
            ctx.globals.self_contained = cmd.self_contained;
            if cmd.all && cmd.out_link.is_some() {
                return Err(Error::Usage(
                    "--all does not take --out-link: numbered links would name other packages \
                     when one is added"
                        .into(),
                ));
            }
            let build = args::Build {
                no_link: cmd.out_link.is_none(),
                out_link: cmd.out_link,
                print_out_paths: !cmd.json && !cmd.dry_run,
                json: cmd.json,
                dry_run: cmd.dry_run,
                installables: cmd.refs,
            };
            if cmd.all {
                super::build::build_all(&ctx, build)
            } else {
                super::build::build(&ctx, build)
            }
        }
        Verb::Check(cmd) => {
            cmd.build.apply(&mut ctx)?;
            super::check::check(&ctx, &cmd)
        }
        Verb::Eval(cmd) => {
            ctx.globals.impure = cmd.impure;
            if !cmd.override_input.is_empty() && (cmd.expr.is_some() || cmd.file.is_some()) {
                return Err(Error::Usage(
                    "--override-input replaces an input of a flake, so it cannot be used with \
                     --expr or --file"
                        .into(),
                ));
            }
            override_inputs(&mut ctx, &cmd.override_input)?;
            let eval = args::Eval {
                raw: cmd.raw,
                json: cmd.json,
                expr: cmd.expr,
                file: cmd.file,
                apply: cmd.apply,
                installable: cmd.target,
            };
            eval::eval(&ctx, eval)
        }
        Verb::Info(cmd) => flake::metadata(
            &ctx,
            args::FlakeMetadata {
                json: cmd.json,
                flake: cmd.flake,
            },
        ),
        Verb::Ls(cmd) => {
            ctx.globals.impure = cmd.impure;
            override_inputs(&mut ctx, &cmd.override_input)?;
            flake::show(
                &ctx,
                args::FlakeShow {
                    json: cmd.json,
                    all_systems: cmd.all_systems,
                    legacy: false,
                    flake: cmd.flake,
                },
            )
        }
        Verb::Lock(cmd) => {
            override_inputs(&mut ctx, &cmd.override_input)?;
            flake::lock(
                &ctx,
                args::FlakeLock { flake: cmd.flake },
                flake::Untracked::Warn,
            )
        }
        Verb::Update(cmd) => {
            override_inputs(&mut ctx, &cmd.override_input)?;
            flake::update(
                &ctx,
                args::FlakeUpdate {
                    flake: cmd.flake,
                    inputs: cmd.inputs,
                },
                flake::Untracked::Warn,
            )
        }
        Verb::Prefetch(cmd) => flake::prefetch(
            &ctx,
            args::FlakePrefetch {
                json: cmd.json,
                flake: cmd.flake,
            },
        ),
        Verb::Store(store) => match store.command {
            StoreVerb::Gc(cmd) => gc::gc(
                &ctx,
                args::StoreGc {
                    dry_run: cmd.dry_run,
                    max: cmd.max,
                },
            ),
            StoreVerb::Info(cmd) => {
                ctx.globals.impure = cmd.impure;
                path_info::path_info(
                    &ctx,
                    args::PathInfo {
                        recursive: cmd.recursive,
                        size: false,
                        closure_size: false,
                        human_readable: false,
                        json: cmd.json,
                        json_format: cmd.json.then(|| "2".to_owned()),
                        installables: cmd.refs,
                    },
                )
            }
            StoreVerb::Setup(cmd) => super::system::setup(&ctx, cmd.dry_run, cmd.yes),
            StoreVerb::Status(_) => super::system::status(&ctx),
            StoreVerb::Teardown(cmd) => super::system::teardown(&ctx, cmd.dry_run, cmd.yes),
            StoreVerb::ForgetReceipt(cmd) => gc::forget_receipt(
                &ctx,
                args::StoreForgetReceipt {
                    selection: cmd.selection,
                },
            ),
        },
        Verb::Trust(cmd) => super::trust::trust(&ctx, cmd),
        Verb::Config(cmd) => settings_cli::run(cmd, &resolved, &active_files),
        Verb::Doctor(cmd) => super::doctor::doctor(&ctx, cmd.json),
        Verb::SelfUpdate(cmd) => {
            super::self_update::run(&ctx, cmd.version.as_deref(), cmd.check, cmd.yes)
        }
        Verb::Mcp(_) => super::mcp::run(&ctx),
        // Dispatch hands `jdix [flags] nix ...` to the shim before parsing,
        // so only an unusual spelling reaches here.
        Verb::Nix(_) => Err(Error::Usage(
            "put only --offline, --system, -v, -q or --no-warn-dirty before 'nix'".into(),
        )),
        Verb::Usage | Verb::Completion(_) | Verb::Schema(_) | Verb::Sponsors(_) | Verb::Shim(_) => {
            unreachable!("handled before settings resolution")
        }
    }
}

/// Apply the caches and keys of the project's configuration files when a
/// `nix-config` grant covers them, or (when `allow_prompt` is true) a terminal
/// answer allows them. Returns the files whose caches were granted.
fn project_caches(
    ctx: &mut Context,
    projects: &[ProjectCaches],
    allow_prompt: bool,
) -> Result<Vec<PathBuf>> {
    let mut granted_files = Vec::new();
    // Without what another file is granted in this loop.
    let (substituters, keys) = (
        ctx.config.substituters.clone(),
        ctx.config.trusted_public_keys.clone(),
    );
    for project in projects {
        let Some(requested) = super::trust::requested_caches(
            project.substituters.clone(),
            project.trusted_public_keys.clone(),
        )?
        else {
            continue;
        };
        let root = jdix_flake::source::project_root(&project.dir)?;
        let missing = super::trust::not_in(&requested, &substituters, &keys)?;
        let allowed = if allow_prompt && missing.is_some() {
            super::trust::caches_allowed(
                &root,
                ".",
                // Canonical like the root, so that it is seen to be in it.
                &project.dir.canonicalize()?,
                &format!("{}", project.file.display()),
                &requested,
            )?
        } else {
            super::trust::caches_granted(&root, &requested)?
        };
        if let Some(allowed) = allowed {
            granted_files.push(project.file.clone());
            for (list, add, allowed) in [
                (
                    &mut ctx.config.substituters,
                    &project.substituters,
                    allowed.substituters(),
                ),
                (
                    &mut ctx.config.trusted_public_keys,
                    &project.trusted_public_keys,
                    allowed.trusted_public_keys(),
                ),
            ] {
                for item in add {
                    if allowed.contains(item) && !list.contains(item) {
                        list.push(item.clone());
                    }
                }
            }
        } else if allow_prompt
            && let Some(missing) = missing
            // Without any that can be granted, the warnings said it all.
            && let (Some(requested), _) = super::trust::certain(&requested)?
        {
            ctx.warn(&format!(
                "ignoring the caches and keys in {}: they need a nix-config grant. Allow them with:\n  {}{}",
                project.file.display(),
                // The command looks for project config files at or above its path.
                super::trust::allow_command(
                    &root,
                    &project.dir,
                    &jdix_trust::Grant::NixConfig(requested),
                )?,
                super::trust::variables(&missing)?
            ));
        }
    }
    Ok(granted_files)
}

fn command(words: Vec<String>) -> Option<Vec<OsString>> {
    (!words.is_empty()).then(|| words.into_iter().map(OsString::from).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn parse(args: &[&str]) -> Native {
        let refs: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        Native::parse_from(&refs).expect("valid native CLI args")
    }

    #[test]
    fn parses_new_flags_and_subcommands() {
        let cli = parse(&["-q", "dev", "--no-hook", ".#shell"]);
        assert!(cli.quiet);
        let Verb::Dev(dev) = cli.command else {
            panic!("expected dev");
        };
        assert!(dev.no_hook);
        assert_eq!(dev.flake.as_deref(), Some(".#shell"));

        let cli = parse(&[
            "build",
            "-L",
            "--no-build",
            "--override-input",
            "nixpkgs",
            "github:NixOS/nixpkgs/nixos-unstable",
            ".#hello",
        ]);
        let Verb::Build(build) = cli.command else {
            panic!("expected build");
        };
        assert!(build.build.print_build_logs);
        assert!(build.build.no_build);
        assert_eq!(
            pair_overrides(&build.build.override_input).unwrap(),
            vec![(
                "nixpkgs".to_owned(),
                "github:NixOS/nixpkgs/nixos-unstable".to_owned()
            )]
        );
        assert_eq!(build.refs, [".#hello"]);

        let cli = parse(&["store", "setup", "--dry-run"]);
        let Verb::Store(store) = cli.command else {
            panic!("expected store");
        };
        let StoreVerb::Setup(setup) = store.command else {
            panic!("expected setup");
        };
        assert!(setup.dry_run);

        let cli = parse(&["doctor", "--json"]);
        let Verb::Doctor(doc) = cli.command else {
            panic!("expected doctor");
        };
        assert!(doc.json);
    }

    #[test]
    fn completion_script_and_dynamic_completion_work() {
        let script = Native::completion_script(Shell::Bash);
        assert!(script.contains("__complete_word__"));
        assert!(script.contains("jdix"));

        let argv: Vec<OsString> = ["__complete_word__", "--shell", "bash", "--line", "jdix do"]
            .into_iter()
            .map(OsString::from)
            .collect();
        let answer = Native::completion_request(&argv).expect("completion answer");
        assert!(answer.contains("doctor"), "got: {answer}");
    }

    #[test]
    fn command_effects_leave_code_runners_unclassified() {
        fn find<'a>(
            cmd: &'a usage_rs::spec::CommandMeta<'a>,
            path: &[&str],
        ) -> &'a usage_rs::spec::CommandMeta<'a> {
            let mut cur = cmd;
            for part in path {
                cur = cur
                    .subcommands
                    .iter()
                    .find(|sub| sub.cmd.name == *part)
                    .unwrap_or_else(|| panic!("missing command '{part}'"));
            }
            cur
        }

        let root = Native::spec().root;
        // Arbitrary-code-running commands stay unclassified so agents ask by default.
        for path in [&["dev"][..], &["x"], &["run"], &["nix"]] {
            assert_eq!(
                find(root, path).effect(),
                None,
                "{path:?} must remain unclassified"
            );
        }
        // Spot-check read, write, and destructive classifications.
        for path in [
            &["doctor"][..],
            &["eval"],
            &["info"],
            &["ls"],
            &["env"],
            &["schema"],
            &["sponsors"],
            &["completion"],
            &["mcp"],
            &["usage"],
            &["store", "status"],
            &["store", "info"],
            &["config"],
            &["config", "list"],
            &["config", "get"],
            &["config", "explain"],
            &["config", "files"],
        ] {
            assert_eq!(
                find(root, path).effect(),
                Some(usage_rs::spec::Effect::Read),
                "{path:?} should be read"
            );
        }
        for path in [
            &["build"][..],
            &["check"],
            &["lock"],
            &["update"],
            &["prefetch"],
            &["trust"],
            &["self-update"],
            &["store", "setup"],
            &["store", "gc"],
            &["store", "forget-receipt"],
            &["shim", "install"],
            &["config", "set"],
        ] {
            assert_eq!(
                find(root, path).effect(),
                Some(usage_rs::spec::Effect::Write),
                "{path:?} should be write"
            );
        }
        for path in [
            &["store", "teardown"][..],
            &["shim", "remove"],
            &["config", "unset"],
        ] {
            assert_eq!(
                find(root, path).effect(),
                Some(usage_rs::spec::Effect::Destructive),
                "{path:?} should be destructive"
            );
        }
    }
}
