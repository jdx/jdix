//! The native CLI: flat verbs shared with `mise nix`, jdix's own
//! configuration and output, and no `result` links unless asked for. Each verb
//! runs the same library code as its shim counterpart.
use super::args::{self, Globals};
use super::settings::{self, ProjectCaches};
use super::shell::{self, DevShell, Enter, Hook};
use super::{Context, Error, Result, eval, flake, gc, path_info, settings_cli};
use std::ffi::OsString;
use std::path::PathBuf;
use usage_rs::{Args, Cli, Subcommands};

/// Build and run flakes without Nix
#[derive(Cli)]
#[usage(
    name = "jdix",
    bin = "jdix",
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
    Eval(Eval),
    Info(Info),
    Ls(Ls),
    Lock(Lock),
    Update(Update),
    Prefetch(Prefetch),
    Store(Store),
    Trust(Trust),
    #[usage(alias = "settings")]
    Config(settings_cli::ConfigCmd),
    Doctor(Doctor),
    Nix(Nix),
    /// Print the CLI specification
    #[usage(hide)]
    Usage,
}

/// Sandboxing for the command jdix starts, as in mise
#[derive(Args, Default)]
pub struct Deny {
    /// Block all network access
    #[usage(long)]
    pub deny_net: bool,
    /// Block writes except temporary and device paths
    #[usage(long)]
    pub deny_write: bool,
    /// Block reads, writes, network and inherited environment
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

/// Enter a flake's development shell
#[derive(Args)]
#[usage(alias = "develop")]
pub struct Dev {
    /// Start Bash with stdenv's functions instead of $SHELL
    #[usage(long)]
    pub bash: bool,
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
    /// Flake reference with an optional attribute path
    #[usage(arg)]
    pub flake: Option<String>,
}

/// Build outputs and print their paths
#[derive(Args)]
pub struct Build {
    /// Link the output here
    #[usage(short = 'o', long)]
    pub out_link: Option<PathBuf>,
    /// Print JSON
    #[usage(long)]
    pub json: bool,
    /// Show what would be built
    #[usage(long)]
    pub dry_run: bool,
    /// Continue after a failed build
    #[usage(short = 'k', long)]
    pub keep_going: bool,
    /// Flake references with optional attribute paths and ^outputs
    #[usage(arg)]
    pub refs: Vec<String>,
}

/// Evaluate a flake attribute or an expression
#[derive(Args)]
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
    /// Flake reference with an attribute path, or an attribute with --expr/--file
    #[usage(arg)]
    pub target: Option<String>,
}

/// Show a flake's description, locked source and inputs
#[derive(Args)]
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
pub struct Ls {
    /// Print JSON
    #[usage(long)]
    pub json: bool,
    /// Every system, not only this one
    #[usage(long)]
    pub all_systems: bool,
    /// Flake reference
    #[usage(arg)]
    pub flake: Option<String>,
}

/// Create or complete flake.lock
#[derive(Args)]
pub struct Lock {
    /// Flake reference
    #[usage(arg)]
    pub flake: Option<String>,
}

/// Update inputs in flake.lock
#[derive(Args)]
pub struct Update {
    /// The flake (default: the one here)
    #[usage(long)]
    pub flake: Option<String>,
    /// Inputs to update; all when none
    #[usage(arg)]
    pub inputs: Vec<String>,
}

/// Fetch a source and print its locked reference and hash
#[derive(Args)]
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
pub struct StoreForgetReceipt {
    /// Receipt selection (store path, `devshell:<drv>`, or `output:<path>`)
    pub selection: String,
}

/// Set up the opt-in single-user /nix/store (runs root commands with sudo)
#[derive(Args)]
pub struct StoreSetup {
    /// Run the root commands without asking
    #[usage(long)]
    pub yes: bool,
}

/// Show which store jdix uses and its health
#[derive(Args)]
pub struct StoreStatus {}

/// Remove the opt-in /nix/store (runs root commands with sudo)
#[derive(Args)]
pub struct StoreTeardown {
    /// Run the root commands without asking
    #[usage(long)]
    pub yes: bool,
}

/// Remove objects no root reaches
#[derive(Args)]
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
pub struct StoreInfo {
    /// Include the closure
    #[usage(short = 'r', long)]
    pub recursive: bool,
    /// Print JSON
    #[usage(long)]
    pub json: bool,
    /// Flake references or store paths
    #[usage(arg)]
    pub refs: Vec<String>,
}

/// Show, grant or revoke trust for a project
#[derive(Args)]
pub struct Trust {
    /// List the grants; with hook, nix-config or go-proxy, also that artifact now and its pin
    #[usage(long, value_name = "KIND")]
    pub show: Option<Option<String>>,
    /// Grant: project, hook[:<flake>#<attr>=sha256:<hex>], nix-config[=sha256:<hex>], env:<VAR>, ...
    #[usage(long, var)]
    pub allow: Vec<String>,
    /// Remove matching grants
    #[usage(long, var)]
    pub revoke: Vec<String>,
    /// Remove every grant for the project
    #[usage(long)]
    pub untrust: bool,
    /// The project (default: the one here)
    #[usage(arg)]
    pub path: Option<PathBuf>,
}

/// Check the sandbox, store, caches and the nix symlink
#[derive(Args)]
pub struct Doctor {}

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

pub fn run(argv: &[OsString]) -> Result<()> {
    // With no arguments, show help rather than an error.
    let help = [OsString::from("--help")];
    let argv = if argv.is_empty() { &help[..] } else { argv };
    let refs = words(argv);
    let (cli, cli_layer) = match Native::parse_from_with_settings(&refs) {
        Ok(parsed) => parsed,
        Err(usage_rs::Error::Help { cmd, long }) => {
            if let Some(text) = usage_rs::help::render(Native::spec(), cmd, long) {
                print!("{text}");
            }
            return Ok(());
        }
        Err(err) => {
            let rendered = usage_rs::render_failure_plain(Native::spec(), &refs, &err);
            let first = rendered.lines().next().unwrap_or_default();
            return Err(Error::Usage(first.trim_start_matches("error: ").to_owned()));
        }
    };
    let settings::NativeResolution {
        config,
        mut resolved,
        project_caches: requested_project_caches,
        active_files,
    } = settings::load_native(&cli_layer)?;
    let globals = Globals {
        offline: config.offline,
        system: config.system.clone(),
        verbosity: i32::from(cli.verbose),
        no_warn_dirty: !config.warn_dirty,
        ..Globals::default()
    };
    let mut ctx = Context { globals, config };
    // Untrusting reads no grants, so an unreadable project file can go.
    // `jdix config` inspects grants passively without prompting to modify them.
    if !matches!(&cli.command, Verb::Trust(trust) if trust.untrust) {
        let prompt = !matches!(&cli.command, Verb::Config(_));
        let granted = project_caches(&mut ctx, &requested_project_caches, prompt)?;
        settings::record_granted_caches(
            &mut resolved,
            &ctx.config.substituters,
            &ctx.config.trusted_public_keys,
            &granted,
        );
    }
    match cli.command {
        Verb::Dev(cmd) => {
            cmd.deny.check()?;
            let enter = Enter {
                installable: cmd.flake,
                hook: Hook::Check,
                shell: if cmd.bash {
                    DevShell::Bash
                } else {
                    DevShell::User
                },
                ignore_environment: false,
                keep: Vec::new(),
                profile: None,
            };
            shell::enter(&ctx, enter, command(cmd.command))
        }
        Verb::X(cmd) => {
            cmd.deny.check()?;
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
                };
                return shell::enter(&ctx, enter, command(cmd.command));
            }
            let packages = args::Shell {
                installables: cmd.refs,
            };
            shell::shell(&ctx, packages, command(cmd.command))
        }
        Verb::Run(cmd) => {
            cmd.deny.check()?;
            let run = args::Run {
                installable: cmd.flake,
                args: cmd.args,
            };
            shell::run(&ctx, run, None)
        }
        Verb::Env(cmd) => shell::env(&ctx, cmd),
        Verb::Build(cmd) => {
            ctx.globals.keep_going = cmd.keep_going;
            let build = args::Build {
                no_link: cmd.out_link.is_none(),
                out_link: cmd.out_link,
                print_out_paths: !cmd.json && !cmd.dry_run,
                json: cmd.json,
                dry_run: cmd.dry_run,
                installables: cmd.refs,
            };
            super::build::build(&ctx, build)
        }
        Verb::Eval(cmd) => {
            ctx.globals.impure = cmd.impure;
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
        Verb::Ls(cmd) => flake::show(
            &ctx,
            args::FlakeShow {
                json: cmd.json,
                all_systems: cmd.all_systems,
                legacy: false,
                flake: cmd.flake,
            },
        ),
        Verb::Lock(cmd) => flake::lock(&ctx, args::FlakeLock { flake: cmd.flake }),
        Verb::Update(cmd) => flake::update(
            &ctx,
            args::FlakeUpdate {
                flake: cmd.flake,
                inputs: cmd.inputs,
            },
        ),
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
            StoreVerb::Info(cmd) => path_info::path_info(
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
            ),
            StoreVerb::Setup(cmd) => super::system::setup(&ctx, cmd.yes),
            StoreVerb::Status(_) => super::system::status(&ctx),
            StoreVerb::Teardown(cmd) => super::system::teardown(&ctx, cmd.yes),
            StoreVerb::ForgetReceipt(cmd) => gc::forget_receipt(
                &ctx,
                args::StoreForgetReceipt {
                    selection: cmd.selection,
                },
            ),
        },
        Verb::Trust(cmd) => super::trust::trust(&ctx, cmd),
        Verb::Config(cmd) => settings_cli::run(cmd, &resolved, &active_files),
        Verb::Doctor(_) => super::doctor::doctor(&ctx),
        // Dispatch hands `jdix [flags] nix ...` to the shim before parsing,
        // so only an unusual spelling reaches here.
        Verb::Nix(_) => Err(Error::Usage(
            "put only --offline, --system, -v or --no-warn-dirty before 'nix'".into(),
        )),
        Verb::Usage => {
            print!("{}", Native::to_kdl());
            Ok(())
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
    for project in projects {
        let Some(requested) = super::trust::requested_caches(
            project.substituters.clone(),
            project.trusted_public_keys.clone(),
        )?
        else {
            continue;
        };
        let root = jdix_flake::source::project_root(&project.dir)?;
        let allowed = if allow_prompt {
            super::trust::caches_allowed(&root, &format!("{}", project.file.display()), &requested)?
        } else {
            super::trust::caches_granted(&root, &requested)?
        };
        if allowed {
            granted_files.push(project.file.clone());
            for (list, add) in [
                (&mut ctx.config.substituters, &project.substituters),
                (
                    &mut ctx.config.trusted_public_keys,
                    &project.trusted_public_keys,
                ),
            ] {
                for item in add {
                    if !list.contains(item) {
                        list.push(item.clone());
                    }
                }
            }
        } else if allow_prompt {
            let grants = super::trust::grants(&root)?;
            super::warn(&format!(
                "ignoring the caches and keys in {}: they need a nix-config grant. Allow them with:\n  {}",
                project.file.display(),
                // The command looks for project config files at or above its path.
                super::trust::allow_command(
                    &project.dir,
                    &jdix_trust::Grant::NixConfig(requested),
                    grants.project().is_some()
                )
            ));
        }
    }
    Ok(granted_files)
}

fn command(words: Vec<String>) -> Option<Vec<OsString>> {
    (!words.is_empty()).then(|| words.into_iter().map(OsString::from).collect())
}
