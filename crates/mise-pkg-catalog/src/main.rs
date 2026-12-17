#![forbid(unsafe_code)]

use mise_pkg_catalog::{PromoteInstall, Stage, StageInstall, Verify, VerifyInstall};
use std::process::ExitCode;
use usage_rs::{Cli, Run, Subcommands};

/// Stage and verify signed package catalogs
#[derive(Cli)]
#[usage(bin = "mise-pkg-catalog", unknown_flags = "error")]
struct Cli {
    #[usage(subcommand)]
    command: Command,
}

#[derive(Subcommands)]
#[usage(run)]
enum Command {
    Stage(Stage),
    StageInstall(StageInstall),
    Verify(Verify),
    VerifyInstall(VerifyInstall),
    PromoteInstall(PromoteInstall),
}

fn main() -> ExitCode {
    match Cli::parse().command.run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("mise-pkg-catalog: {err}");
            ExitCode::FAILURE
        }
    }
}
