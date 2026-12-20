//! `jdix store setup|status|teardown`: the opt-in single-user `/nix/store`
//! that jdix-store's system module plans and checks. Every step needs
//! root, so jdix shows the exact commands and runs them through `sudo` only
//! after the user agrees.
use super::{Context, Error, Result, dirs};
use jdix_store::system::{self, Action, Status, Sudo};
use std::io::Write;

pub fn status(ctx: &Context) -> Result<()> {
    let root = dirs::root_from(ctx.config.root.as_deref())?;
    println!("rootless store: {}", root.display());
    let status = system::status();
    println!("system store: {status}");
    match status {
        Status::Broken(_) | Status::Refused(_) | Status::Locked => Err(Error::Exit(1)),
        _ => Ok(()),
    }
}

pub fn setup(_ctx: &Context, dry_run: bool, yes: bool) -> Result<()> {
    change(Action::Setup, dry_run, yes)
}

pub fn teardown(_ctx: &Context, dry_run: bool, yes: bool) -> Result<()> {
    change(Action::Teardown, dry_run, yes)
}

fn change(action: Action, dry_run: bool, yes: bool) -> Result<()> {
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
    if dry_run {
        println!("Dry run: nothing was changed.");
        return Ok(());
    }
    let command = match action {
        Action::Setup => "jdix store setup",
        Action::Teardown => "jdix store teardown",
    };
    if !super::prompter().confirm_destructive("Run them?", yes, command)? {
        return Err(Error::msg(format!(
            "cancelled; nothing was changed. To go ahead, run: {command} --yes"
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
