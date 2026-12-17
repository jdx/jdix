use mise_pkg_catalog::{
    BundleRows, PromoteInstall, Stage, StageInstall, Verify, VerifyInstall, VerifyRows,
};
use std::process::ExitCode;
use usage_rs::embedded::Outcome;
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
    BundleRows(BundleRows),
    VerifyRows(VerifyRows),
    Stage(Stage),
    StageInstall(StageInstall),
    Verify(Verify),
    VerifyInstall(VerifyInstall),
    PromoteInstall(PromoteInstall),
}

fn main() -> ExitCode {
    let mut args: Vec<_> = std::env::args_os().skip(1).collect();
    if let [name, operands @ ..] = args.as_slice()
        && !operands.is_empty()
        && Cli::command()
            .subcommands
            .iter()
            .any(|cmd| name == cmd.name)
        && !matches!(operands, [flag] if flag == "-h" || flag == "--help")
    {
        // The standalone commands accept every operand literally. Keep help available
        // as `help <command>` or as the command's sole flag.
        args.insert(1, "--".into());
    }
    let cli = match Cli::embedded_outcome(&args) {
        Outcome::Parsed(cli) => cli,
        Outcome::Exit(response) => {
            if response.stderr {
                eprint!("{}", response.text);
            } else {
                print!("{}", response.text);
            }
            std::process::exit(response.code);
        }
    };
    match cli.command.run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("mise-pkg-catalog: {err}");
            ExitCode::FAILURE
        }
    }
}
