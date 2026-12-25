//! Nix's command line accepts global flags anywhere, some flags with two
//! values, and `-c` or `--` before a command's own arguments. Strip those
//! here, then let usage-rs parse the command tree.
use super::Error;
use jdix_nix_build::MaxJobs;
use std::ffi::OsString;
use std::num::NonZeroU32;
use std::path::PathBuf;
use usage_rs::{Args, Cli, Subcommands};

/// Settings that apply to every command.
#[derive(Debug, Default)]
pub struct Globals {
    /// `--option name value`, in order.
    pub options: Vec<(String, String)>,
    pub accept_flake_config: Option<bool>,
    pub verbosity: i32,
    pub print_build_logs: bool,
    pub no_build: bool,
    pub offline: bool,
    pub impure: bool,
    /// `jdix build --self-contained`.
    pub self_contained: bool,
    pub system: Option<String>,
    pub no_warn_dirty: bool,
    /// `--override-input input ref`, in order.
    pub overrides: Vec<(String, String)>,
    pub keep_going: bool,
    /// `--cores`, or `--option cores`. `0` means every available CPU, as in Nix.
    pub cores: Option<u32>,
    /// `--max-jobs`, `-j`, or `--option max-jobs`.
    pub max_jobs: Option<MaxJobs>,
    pub help: bool,
    pub version: bool,
}

/// A command line split into its parts.
#[derive(Debug, Default)]
pub struct Split {
    pub globals: Globals,
    /// Words for usage-rs.
    pub words: Vec<OsString>,
    /// Everything after `-c`/`--command` (shell, develop), or the program's
    /// arguments after `--` (run).
    pub trailing: Option<Vec<OsString>>,
}

// Subcommand flags that take one value. Their values are never globals.
const VALUE_FLAGS: &[&str] = &[
    "-o",
    "--out-link",
    "--profile",
    "--expr",
    "-f",
    "--file",
    "--apply",
    "--json-format",
    "--max",
    "--flake",
    "--keep",
];

// Globals that take one value, also written `--name=value`.
const INLINE: &[&str] = &[
    "--extra-experimental-features",
    "--experimental-features",
    "--system",
    "--max-jobs",
    "--cores",
];

// Refused everywhere, with the reason the error gives.
const REFUSED: &[(&str, &str)] = &[
    (
        "--store",
        "jdix uses only its own local store; remote store URIs are out of scope",
    ),
    ("--eval-store", "jdix evaluates in its own process"),
    ("--builders", "remote builders are out of scope"),
    (
        "--repair",
        "jdix cannot rewrite store objects in place; remove the result and build again",
    ),
    (
        "--check",
        "jdix cannot compare a fresh build with an existing output yet",
    ),
    (
        "--rebuild",
        "jdix cannot compare a fresh build with an existing output yet",
    ),
];

fn text(word: &OsString) -> Option<&str> {
    word.to_str()
}

/// Split argv (without argv\[0\]).
pub fn split(argv: &[OsString]) -> Result<Split, Error> {
    let mut out = Split::default();
    let g = &mut out.globals;
    let mut i = 0;
    // The first word that is not a flag names the command.
    let mut command: Vec<String> = Vec::new();
    let next = |i: &mut usize, flag: &str| -> Result<String, Error> {
        *i += 1;
        argv.get(*i)
            .and_then(|w| w.to_str())
            .map(str::to_owned)
            .ok_or_else(|| Error::Usage(format!("flag '{flag}' requires an argument")))
    };
    while i < argv.len() {
        let word = &argv[i];
        let Some(s) = text(word) else {
            out.words.push(word.clone());
            i += 1;
            continue;
        };
        let takes_command = matches!(
            command.first().map(String::as_str),
            Some("shell" | "develop")
        );
        if s == "--" {
            let mut rest = argv[i + 1..].iter().cloned();
            // Every later word is an argument. For `run`, the first names
            // the installable unless one came before, and the rest go to
            // the program.
            out.words.push(word.clone());
            if command.first().map(String::as_str) == Some("run") {
                if command.len() < 2 {
                    out.words.extend(rest.next());
                }
                out.trailing = Some(rest.collect());
            } else {
                out.words.extend(rest);
            }
            break;
        }
        if takes_command && (s == "-c" || s == "--command") {
            let rest = argv[i + 1..].to_vec();
            if rest.is_empty() {
                return Err(Error::Usage(format!("flag '{s}' requires an argument")));
            }
            out.trailing = Some(rest);
            break;
        }
        if let Some((_, reason)) = REFUSED.iter().find(|(flag, _)| {
            s == *flag || s.strip_prefix(flag).is_some_and(|r| r.starts_with('='))
        }) {
            return Err(Error::Unsupported(format!("'{s}': {reason}")));
        }
        let (s, mut inline) = match s.split_once('=') {
            Some((flag, value)) if INLINE.contains(&flag) => (flag, Some(value.to_owned())),
            _ => (s, None),
        };
        let mut value = |i: &mut usize| match inline.take() {
            Some(value) => Ok(value),
            None => next(i, s),
        };
        match s {
            "--extra-experimental-features" | "--experimental-features" => {
                value(&mut i)?;
            }
            "--option" => {
                let name = next(&mut i, s)?;
                let value = next(&mut i, s)?;
                match name.as_str() {
                    "max-jobs" => g.max_jobs = Some(max_jobs(&value)?),
                    "cores" => g.cores = Some(cores(&value)?),
                    _ => g.options.push((name, value)),
                }
            }
            "--override-input" => {
                let input = next(&mut i, s)?;
                let reference = next(&mut i, s)?;
                g.overrides.push((input, reference));
            }
            "--accept-flake-config" => g.accept_flake_config = Some(true),
            "--no-accept-flake-config" => g.accept_flake_config = Some(false),
            "-v" | "--verbose" => g.verbosity += 1,
            "--quiet" => g.verbosity -= 1,
            "--debug" => g.verbosity = g.verbosity.max(3),
            "-L" | "--print-build-logs" => g.print_build_logs = true,
            "--offline" => g.offline = true,
            // jdix keeps no resolution of an unlocked reference: it resolves
            // one again on every command, and caches only locked sources,
            // verified by their hashes. There is nothing to refresh.
            "--refresh" => {}
            "--impure" => g.impure = true,
            "--no-warn-dirty" => g.no_warn_dirty = true,
            // `develop -k <name>` is `--keep`; everywhere else `-k` is
            // `--keep-going`.
            "-k" if command.first().map(String::as_str) == Some("develop") => {
                out.words.push("--keep".into());
                out.words.push(next(&mut i, s)?.into());
            }
            "-k" | "--keep-going" => g.keep_going = true,
            "--system" => g.system = Some(value(&mut i)?),
            "-j" | "--max-jobs" => g.max_jobs = Some(max_jobs(&value(&mut i)?)?),
            "--cores" => g.cores = Some(cores(&value(&mut i)?)?),
            "--help" => g.help = true,
            "--version" => g.version = true,
            // `-h` is help everywhere except path-info, where it means
            // human-readable sizes.
            "-h" if command.first().map(String::as_str) != Some("path-info") => g.help = true,
            _ if VALUE_FLAGS.contains(&s) => {
                out.words.push(word.clone());
                if let Some(value) = argv.get(i + 1) {
                    out.words.push(value.clone());
                    i += 1;
                }
            }
            _ if command.first().map(String::as_str) == Some("path-info")
                && s.starts_with('-')
                && !s.starts_with("--")
                && s.len() > 1 =>
            {
                // Expand bundles such as -rsSh; -h means --human-readable here.
                for c in s[1..].chars() {
                    out.words.push(match c {
                        'h' => "--human-readable".into(),
                        c => format!("-{c}").into(),
                    });
                }
            }
            _ => {
                if !s.starts_with('-') && command.len() < 2 {
                    command.push(s.to_owned());
                }
                out.words.push(word.clone());
            }
        }
        i += 1;
    }
    Ok(out)
}

/// Read a `max-jobs` flag. 0 would forbid local builds, and jdix has no
/// remote builders to take them.
fn max_jobs(value: &str) -> Result<MaxJobs, Error> {
    match parse_max_jobs(value) {
        Some(Some(max_jobs)) => Ok(max_jobs),
        Some(None) => Err(Error::Unsupported(
            "'max-jobs = 0': it forbids local builds, and jdix has no remote builders".into(),
        )),
        None => Err(Error::Usage(format!(
            "invalid value '{}' for 'max-jobs'",
            jdix_flake::http::redact_url(value)
        ))),
    }
}

/// A `max-jobs` value, `auto` or a number: `Some(None)` for 0, and `None`
/// for anything else.
pub fn parse_max_jobs(value: &str) -> Option<Option<MaxJobs>> {
    if value == "auto" {
        return Some(Some(MaxJobs::Auto));
    }
    let jobs = value.parse::<u32>().ok()?;
    Some(NonZeroU32::new(jobs).map(MaxJobs::Limit))
}

fn cores(value: &str) -> Result<u32, Error> {
    value.parse().map_err(|_| {
        Error::Usage(format!(
            "invalid value '{}' for 'cores'",
            jdix_flake::http::redact_url(value)
        ))
    })
}

/// A Nix-compatible command for flakes
#[derive(Cli)]
#[usage(name = "jdix", bin = "jdix", unknown_flags = "error")]
pub struct JdixCli {
    #[usage(subcommand)]
    pub command: Command,
}

#[derive(Subcommands)]
pub enum Command {
    Build(Build),
    Run(Run),
    Shell(Shell),
    Develop(Develop),
    PrintDevEnv(PrintDevEnv),
    Eval(Eval),
    PathInfo(PathInfo),
    Flake(Flake),
    Store(Store),
    Profile(Profile),
}

/// Build installables and link their outputs
#[derive(Args)]
pub struct Build {
    /// Do not create result links
    #[usage(long)]
    pub no_link: bool,
    /// Name of the result link
    #[usage(short = 'o', long)]
    pub out_link: Option<PathBuf>,
    /// Print the output paths
    #[usage(long)]
    pub print_out_paths: bool,
    /// Print a JSON description of the outputs
    #[usage(long)]
    pub json: bool,
    /// Show what would be built without building
    #[usage(long)]
    pub dry_run: bool,
    /// Flake references with optional attribute paths
    #[usage(arg)]
    pub installables: Vec<String>,
}

/// Run an app or package
#[derive(Args)]
pub struct Run {
    /// Flake reference with an optional attribute path
    #[usage(arg)]
    pub installable: Option<String>,
    /// Arguments for the program (also accepted after `--`)
    #[usage(arg)]
    pub args: Vec<String>,
}

/// Run a command with packages on PATH
#[derive(Args)]
pub struct Shell {
    /// Flake references with optional attribute paths
    #[usage(arg)]
    pub installables: Vec<String>,
}

/// Run a command in a development environment
#[derive(Args)]
pub struct Develop {
    /// Start from an empty environment
    #[usage(short = 'i', long)]
    pub ignore_environment: bool,
    /// Keep this variable with --ignore-environment
    #[usage(long, var)]
    pub keep: Vec<String>,
    /// Record the environment in this profile
    #[usage(long)]
    pub profile: Option<PathBuf>,
    /// Flake reference with an optional attribute path
    #[usage(arg)]
    pub installable: Option<String>,
}

/// Print a development environment as Bash or JSON
#[derive(Args)]
pub struct PrintDevEnv {
    /// Print JSON instead of a Bash script
    #[usage(long)]
    pub json: bool,
    /// Record the environment in this profile
    #[usage(long)]
    pub profile: Option<PathBuf>,
    /// Flake reference with an optional attribute path
    #[usage(arg)]
    pub installable: Option<String>,
}

/// Evaluate an attribute or expression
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
    /// Flake reference with an attribute path, or an attribute with --expr/--file
    #[usage(arg)]
    pub installable: Option<String>,
}

/// Show store path information
#[derive(Args)]
pub struct PathInfo {
    /// Include the closure
    #[usage(short = 'r', long)]
    pub recursive: bool,
    /// Print the NAR size
    #[usage(short = 's', long)]
    pub size: bool,
    /// Print the closure size
    #[usage(short = 'S', long)]
    pub closure_size: bool,
    /// Print sizes with units
    #[usage(long)]
    pub human_readable: bool,
    /// Print JSON
    #[usage(long)]
    pub json: bool,
    /// JSON format version, 1 or 2
    #[usage(long)]
    pub json_format: Option<String>,
    /// Installables or store paths
    #[usage(arg)]
    pub installables: Vec<String>,
}

/// Manage flakes
#[derive(Args)]
pub struct Flake {
    #[usage(subcommand)]
    pub command: FlakeCommand,
}

#[derive(Subcommands)]
pub enum FlakeCommand {
    Metadata(FlakeMetadata),
    Show(FlakeShow),
    Lock(FlakeLock),
    Update(FlakeUpdate),
    Prefetch(FlakePrefetch),
}

/// Show flake metadata
#[derive(Args)]
pub struct FlakeMetadata {
    /// Print JSON
    #[usage(long)]
    pub json: bool,
    /// Flake reference
    #[usage(arg)]
    pub flake: Option<String>,
}

/// Show a flake's outputs
#[derive(Args)]
pub struct FlakeShow {
    /// Print JSON
    #[usage(long)]
    pub json: bool,
    /// Show outputs for every system
    #[usage(long)]
    pub all_systems: bool,
    /// Show legacyPackages
    #[usage(long)]
    pub legacy: bool,
    /// Flake reference
    #[usage(arg)]
    pub flake: Option<String>,
}

/// Create or complete a flake's lock file
#[derive(Args)]
pub struct FlakeLock {
    /// Flake reference
    #[usage(arg)]
    pub flake: Option<String>,
}

/// Update a flake's inputs
#[derive(Args)]
pub struct FlakeUpdate {
    /// Flake to update
    #[usage(long)]
    pub flake: Option<String>,
    /// Inputs to update (all when empty)
    #[usage(arg)]
    pub inputs: Vec<String>,
}

/// Download a flake and print its hash
#[derive(Args)]
pub struct FlakePrefetch {
    /// Print JSON
    #[usage(long)]
    pub json: bool,
    /// Flake reference
    #[usage(arg)]
    pub flake: String,
}

/// Manage the store
#[derive(Args)]
pub struct Store {
    #[usage(subcommand)]
    pub command: StoreCommand,
}

#[derive(Subcommands)]
pub enum StoreCommand {
    Gc(StoreGc),
    ForgetReceipt(StoreForgetReceipt),
}

/// Discard a recorded signed receipt so the next run re-verifies afresh
#[derive(Args)]
pub struct StoreForgetReceipt {
    /// Receipt selection (store path, `devshell:<drv>`, or `output:<path>`)
    pub selection: String,
}

/// Remove unreachable store objects
#[derive(Args)]
pub struct StoreGc {
    /// Show what would be removed
    #[usage(long)]
    pub dry_run: bool,
    /// Stop after freeing this many bytes
    #[usage(long)]
    pub max: Option<String>,
}

/// Manage profiles (only wipe-history)
#[derive(Args)]
pub struct Profile {
    #[usage(subcommand)]
    pub command: ProfileCommand,
}

#[derive(Subcommands)]
pub enum ProfileCommand {
    WipeHistory(WipeHistory),
}

/// Remove old profile generations
#[derive(Args)]
pub struct WipeHistory {
    /// The profile
    #[usage(long)]
    pub profile: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &[&str]) -> Vec<OsString> {
        s.iter().map(OsString::from).collect()
    }

    #[test]
    fn globals_anywhere_and_command_tail() {
        let split = split(&words(&[
            "--extra-experimental-features",
            "nix-command flakes",
            "shell",
            ".#hello",
            "--offline",
            "-c",
            "hello",
            "--offline",
        ]))
        .unwrap();
        assert!(split.globals.offline);
        assert_eq!(split.words, words(&["shell", ".#hello"]));
        assert_eq!(split.trailing, Some(words(&["hello", "--offline"])));
    }

    #[test]
    fn double_dash_ends_the_flags() {
        let parts = split(&words(&["build", "--", ".#hello", "-o"])).unwrap();
        assert_eq!(parts.words, words(&["build", "--", ".#hello", "-o"]));
        assert_eq!(parts.trailing, None);
        let Command::Build(build) = super::super::parse(&parts.words).unwrap().command else {
            panic!("expected build");
        };
        assert_eq!(build.installables, [".#hello", "-o"]);

        let parts = split(&words(&["run", ".#hello", "--", "-v", "x"])).unwrap();
        assert!(parts.globals.verbosity == 0);
        assert_eq!(parts.words, words(&["run", ".#hello", "--"]));
        assert_eq!(parts.trailing, Some(words(&["-v", "x"])));

        let parts = split(&words(&["run", "--", ".#hello", "x"])).unwrap();
        assert_eq!(parts.words, words(&["run", "--", ".#hello"]));
        assert_eq!(parts.trailing, Some(words(&["x"])));
        let Command::Run(run) = super::super::parse(&parts.words).unwrap().command else {
            panic!("expected run");
        };
        assert_eq!(run.installable.as_deref(), Some(".#hello"));
        assert!(run.args.is_empty());
    }

    #[test]
    fn option_takes_two_values() {
        let split = split(&words(&["--option", "substituters", "", "eval", "."])).unwrap();
        assert_eq!(
            split.globals.options,
            [("substituters".to_owned(), String::new())]
        );
        assert_eq!(split.words, words(&["eval", "."]));
    }

    #[test]
    fn path_info_bundles() {
        let split = split(&words(&["path-info", "-rsSh", "."])).unwrap();
        assert_eq!(
            split.words,
            words(&["path-info", "-r", "-s", "-S", "--human-readable", "."])
        );
        assert!(!split.globals.help);
    }

    #[test]
    fn refused_flags() {
        assert!(matches!(
            split(&words(&["build", "--store", "ssh://x"])),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn max_jobs_must_allow_a_local_build() {
        for argv in [
            &["build", "-j", "0", "."][..],
            &["--max-jobs", "0", "build"],
            &["build", "--option", "max-jobs", "0"],
        ] {
            assert!(
                matches!(split(&words(argv)), Err(Error::Unsupported(_))),
                "{argv:?}"
            );
        }
        assert!(matches!(
            split(&words(&["build", "-j", "many"])),
            Err(Error::Usage(_))
        ));
        for value in ["1", "8", "auto"] {
            for argv in [
                &["build", "--max-jobs", value, "."][..],
                &["build", "-j", value, "."],
                &["build", "--option", "max-jobs", value, "."],
            ] {
                let parts = split(&words(argv)).unwrap();
                assert_eq!(parts.words, words(&["build", "."]));
                assert!(parts.globals.options.is_empty());
                let expected = match value.parse() {
                    Ok(jobs) => MaxJobs::Limit(jobs),
                    Err(_) => MaxJobs::Auto,
                };
                assert_eq!(parts.globals.max_jobs, Some(expected), "{argv:?}");
            }
        }
    }

    #[test]
    fn cores_are_numbers() {
        let parts = split(&words(&["build", "--cores", "8"])).unwrap();
        assert_eq!(parts.globals.cores, Some(8));
        let parts = split(&words(&["--option", "cores", "0", "build"])).unwrap();
        assert_eq!(parts.globals.cores, Some(0));
        assert!(parts.globals.options.is_empty());
        assert!(matches!(
            split(&words(&["build", "--cores", "all"])),
            Err(Error::Usage(_))
        ));
    }

    #[test]
    fn k_is_keep_going_except_in_develop() {
        let parts = split(&words(&["build", "-k", "-L", "."])).unwrap();
        assert!(parts.globals.keep_going && parts.globals.print_build_logs);
        assert_eq!(parts.words, words(&["build", "."]));
        let parts = split(&words(&["-k", "build"])).unwrap();
        assert!(parts.globals.keep_going);
        let parts = split(&words(&["develop", "-i", "-k", "HOME", "."])).unwrap();
        assert!(!parts.globals.keep_going);
        assert_eq!(
            parts.words,
            words(&["develop", "-i", "--keep", "HOME", "."])
        );
        let Command::Develop(develop) = super::super::parse(&parts.words).unwrap().command else {
            panic!("expected develop");
        };
        assert_eq!(develop.keep, ["HOME"]);
    }

    #[test]
    fn globals_take_inline_values() {
        let parts = split(&words(&[
            "build",
            "--system=aarch64-linux",
            "--max-jobs=2",
            "--cores=4",
            "--extra-experimental-features=nix-command flakes",
            ".",
        ]))
        .unwrap();
        assert_eq!(parts.globals.system.as_deref(), Some("aarch64-linux"));
        assert_eq!(parts.globals.cores, Some(4));
        assert_eq!(
            parts.globals.max_jobs,
            Some(MaxJobs::Limit(NonZeroU32::new(2).unwrap()))
        );
        assert_eq!(parts.words, words(&["build", "."]));
        assert!(matches!(
            split(&words(&["build", "--max-jobs=0"])),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn value_flags_keep_their_values() {
        let split = split(&words(&["build", "-o", "--offline", "."])).unwrap();
        assert!(!split.globals.offline);
        assert_eq!(split.words, words(&["build", "-o", "--offline", "."]));
    }

    #[test]
    fn store_forget_receipt_parses_selection() {
        let sel = "/nix/store/00000000000000000000000000000000-shell.drv";
        let Command::Store(store) = super::super::parse(&words(&["store", "forget-receipt", sel]))
            .unwrap()
            .command
        else {
            panic!("expected store");
        };
        let StoreCommand::ForgetReceipt(cmd) = store.command else {
            panic!("expected forget-receipt");
        };
        assert_eq!(cmd.selection, sel);
    }
}
