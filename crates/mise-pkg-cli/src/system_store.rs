use mise_pkg_store::system::{self, Plan, SystemStore};
use std::error::Error;
use std::io::{self, BufRead, Write};
use usage_rs::{Args, Run, Subcommands};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Set up, check or remove an opt-in /nix/store owned by the current user
///
/// mise-pkg relocates packages into a private store by default and needs no
/// root. A /nix/store owned by you lets packages run at their original
/// paths instead, with no relocation or re-signing. Setting it up runs
/// commands as root through sudo, after you confirm them.
#[derive(Args)]
#[usage(run)]
pub(super) struct SystemStoreCommand {
    #[usage(subcommand)]
    command: Action,
}

#[derive(Subcommands)]
#[usage(run)]
pub(super) enum Action {
    Status(Status),
    Setup(Setup),
    Teardown(Teardown),
}

/// Report whether /nix/store is a mise-pkg system store for this user
#[derive(Args)]
#[usage(effect = "read")]
pub(super) struct Status {}

impl Run for Status {
    type Output = Result<()>;

    fn run(self) -> Self::Output {
        match SystemStore::open() {
            Ok(store) => {
                println!(
                    "{} is a mise-pkg system store for this user",
                    store.path().display()
                );
                Ok(())
            }
            Err(refusal) => Err(refusal.into()),
        }
    }
}

/// Create /nix/store for this user, with root commands run through sudo
#[derive(Args)]
#[usage(effect = "write")]
pub(super) struct Setup {
    /// Print the root commands without running them
    #[usage(long)]
    dry_run: bool,
    /// Run the commands without asking
    #[usage(long, effect = "destructive")]
    yes: bool,
}

impl Run for Setup {
    type Output = Result<()>;

    fn run(self) -> Self::Output {
        let plan = system::setup()?;
        if plan.is_empty() {
            println!("{} is already set up", system::STORE);
            return Ok(());
        }
        apply(&plan, "set up /nix/store", self.dry_run, self.yes)?;
        if !self.dry_run {
            SystemStore::open()?;
            println!("{} is ready", system::STORE);
        }
        Ok(())
    }
}

/// Delete the system store and undo its setup, with root commands run through sudo
#[derive(Args)]
#[usage(effect = "destructive")]
pub(super) struct Teardown {
    /// Print the root commands without running them
    #[usage(long)]
    dry_run: bool,
    /// Run the commands without asking
    #[usage(long, effect = "destructive")]
    yes: bool,
}

impl Run for Teardown {
    type Output = Result<()>;

    fn run(self) -> Self::Output {
        let plan = system::teardown()?;
        if plan.is_empty() {
            println!("nothing to remove");
            return Ok(());
        }
        apply(
            &plan,
            "delete /nix/store and every package in it",
            self.dry_run,
            self.yes,
        )
    }
}

fn apply(plan: &Plan, what: &str, dry_run: bool, yes: bool) -> Result<()> {
    println!("To {what}, mise-pkg will run as root:");
    for step in &plan.steps {
        println!("  # {}", step.summary);
        println!("  sudo {step}");
    }
    for note in &plan.notes {
        println!("{note}");
    }
    if dry_run {
        return Ok(());
    }
    if !yes {
        print!("Continue? [y/N] ");
        io::stdout().flush()?;
        let mut answer = String::new();
        io::stdin().lock().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            return Err("cancelled".into());
        }
    }
    plan.run(&["sudo"])?;
    Ok(())
}
