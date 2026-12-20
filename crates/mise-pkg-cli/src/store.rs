use crate::prompt;
use mise_pkg_store::system::{self, Action, Plan, Status, Sudo};
use std::error::Error;
use usage_rs::{Args, Run, Subcommands};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Manage package stores
#[derive(Args)]
#[usage(run)]
pub(super) struct Store {
    #[usage(subcommand)]
    command: StoreCommand,
}

#[derive(Subcommands)]
#[usage(run)]
pub(super) enum StoreCommand {
    System(SystemCommand),
}

/// Set up, check or remove an opt-in /nix/store owned by the current user
///
/// mise-pkg relocates packages into a private store by default and needs no
/// root. A /nix/store owned by you lets packages run at their original
/// paths instead, with no relocation or re-signing. Setting it up runs
/// commands as root through sudo, after you confirm them. Each step is
/// skipped when it is already done, so setup and teardown can be run again
/// after an interruption, a reboot or a macOS update.
#[derive(Args)]
#[usage(run)]
pub(super) struct SystemCommand {
    #[usage(subcommand)]
    command: SystemAction,
}

#[derive(Subcommands)]
#[usage(run)]
pub(super) enum SystemAction {
    Status(StatusCommand),
    Setup(Setup),
    Teardown(Teardown),
}

/// Report whether /nix/store is set up for this user, and what is left to do
#[derive(Args)]
#[usage(effect = "read")]
pub(super) struct StatusCommand {}

impl Run for StatusCommand {
    type Output = Result<()>;

    fn run(self) -> Self::Output {
        report(system::status())
    }
}

/// Create /nix/store for this user, with root commands run through sudo
#[derive(Args)]
#[usage(effect = "write")]
pub(super) struct Setup {
    /// Print the plan without running it
    #[usage(long)]
    dry_run: bool,
    /// Run the plan without asking
    #[usage(long, effect = "destructive")]
    yes: bool,
}

impl Run for Setup {
    type Output = Result<()>;

    fn run(self) -> Self::Output {
        apply(Action::Setup, self.dry_run, self.yes)
    }
}

/// Delete /nix/store and every package in it, and undo its setup, with root commands run through sudo
#[derive(Args)]
#[usage(effect = "destructive")]
pub(super) struct Teardown {
    /// Print the plan without running it
    #[usage(long)]
    dry_run: bool,
    /// Run the plan without asking
    #[usage(long, effect = "destructive")]
    yes: bool,
}

impl Run for Teardown {
    type Output = Result<()>;

    fn run(self) -> Self::Output {
        apply(Action::Teardown, self.dry_run, self.yes)
    }
}

fn apply(action: Action, dry_run: bool, yes: bool) -> Result<()> {
    let plan = system::plan(action)?;
    let what = match action {
        Action::Setup => "set up /nix/store",
        Action::Teardown => "delete /nix/store and every package in it",
    };
    if plan.is_done() {
        return match action {
            // As after running steps: only a healthy store is set up.
            Action::Setup => finish(action),
            Action::Teardown => {
                println!("Nothing to remove");
                for note in &plan.notes {
                    println!("Note: {note}");
                }
                Ok(())
            }
        };
    }
    print_plan(&plan, what);
    if dry_run {
        println!("Dry run: nothing was changed.");
        return Ok(());
    }
    if !yes {
        if !prompt::interactive() {
            let verb = match action {
                Action::Setup => "setup",
                Action::Teardown => "teardown",
            };
            return Err(format!(
                "nothing was changed: confirming needs a terminal on stdin and stderr, outside CI. To run the plan, run: mise-pkg store system {verb} --yes"
            )
            .into());
        }
        if !prompt::ask("Run the remaining steps as root?")? {
            return Err("cancelled. Nothing was changed".into());
        }
    }
    plan.run(&mut Sudo)
        .map_err(|e| format!("{e}. Steps before it are done. Run the command again to continue"))?;
    finish(action)
}

fn print_plan(plan: &Plan, what: &str) {
    println!("To {what}, mise-pkg will run these commands as root:");
    for (number, step) in plan.steps.iter().enumerate() {
        let number = number + 1;
        if step.done {
            println!("  {number}. {} (done)", step.summary);
        } else {
            println!("  {number}. {}", step.summary);
            println!("     sudo {}", step.command);
        }
    }
    for note in &plan.notes {
        println!("Note: {note}");
    }
}

fn finish(action: Action) -> Result<()> {
    match action {
        // Setup succeeds only once the store is usable. Anything else,
        // such as an fstab entry removed while it ran, is a failure.
        Action::Setup => match system::status() {
            status @ Status::Healthy => {
                println!("{status}");
                Ok(())
            }
            status => Err(format!("{status}. Run setup again to finish").into()),
        },
        Action::Teardown => {
            // On macOS the empty /nix mount point stays until a reboot.
            if system::plan(Action::Teardown)?.is_done() {
                println!("The mise-pkg system store is removed");
                Ok(())
            } else {
                Err("teardown is incomplete. Run it again to continue".into())
            }
        }
    }
}

fn report(status: Status) -> Result<()> {
    match status {
        Status::Broken(_) | Status::Refused(_) => Err(status.to_string().into()),
        status => {
            println!("{status}");
            Ok(())
        }
    }
}
