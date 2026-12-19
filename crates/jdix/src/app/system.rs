//! `jdix store setup|status|teardown`: the opt-in single-user `/nix/store`
//! that mise-pkg's system store module plans and checks. Every step needs
//! root, so jdix shows the exact commands and runs them through `sudo` only
//! after the user agrees.
use super::{Context, Error, Result, dirs};
use mise_pkg_store::system::{self, Action, Status, Sudo};
use std::io::{BufRead, IsTerminal, Write};

pub fn status(_ctx: &Context) -> Result<()> {
    let root = dirs::root()?;
    println!("rootless store: {}", root.display());
    let status = system::status();
    println!("system store: {status}");
    match status {
        Status::Broken(_) | Status::Refused(_) | Status::Locked => Err(Error::Exit(1)),
        _ => Ok(()),
    }
}

pub fn setup(_ctx: &Context, yes: bool) -> Result<()> {
    change(Action::Setup, yes)
}

pub fn teardown(_ctx: &Context, yes: bool) -> Result<()> {
    change(Action::Teardown, yes)
}

fn change(action: Action, yes: bool) -> Result<()> {
    let verb = match action {
        Action::Setup => "set up",
        Action::Teardown => "remove",
    };
    let plan = system::plan(action).map_err(|refusal| Error::msg(refusal.to_string()))?;
    if plan.is_done() {
        println!("nothing to do: {}", system::status());
        notes(&mut std::io::stderr().lock(), &plan.notes)?;
        return Ok(());
    }
    let pending: Vec<_> = plan.pending().collect();
    eprintln!(
        "To {verb} {}, jdix will run {} command(s) as root with sudo:",
        system::STORE,
        pending.len()
    );
    for (n, step) in pending.iter().enumerate() {
        eprintln!("  {}. {}", n + 1, step.summary);
        eprintln!("     {}", step.command);
    }
    notes(&mut std::io::stderr().lock(), &plan.notes)?;
    if !yes && !agree()? {
        return Err(Error::msg(format!(
            "nothing changed; run 'jdix store {}' in a terminal and answer y, or pass --yes",
            match action {
                Action::Setup => "setup",
                Action::Teardown => "teardown",
            }
        )));
    }
    plan.run(&mut Sudo)
        .map_err(|failed| Error::msg(failed.to_string()))?;
    println!("{}", system::status());
    Ok(())
}

/// What the plan says the user should know, such as who can unlock an
/// encrypted volume. Shown with the commands, also with `--yes`, and when
/// nothing is left to run.
fn notes(out: &mut impl Write, notes: &[String]) -> std::io::Result<()> {
    for note in notes {
        writeln!(out, "note: {note}")?;
    }
    Ok(())
}

/// Ask on the terminal. Without one, the answer is no.
fn agree() -> Result<bool> {
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Ok(false);
    }
    eprint!("Run them? [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}
