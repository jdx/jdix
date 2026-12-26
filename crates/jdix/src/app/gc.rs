//! `jdix store gc`: collection is jdix-flake's, the output upstream's.
use super::args::{StoreForgetReceipt, StoreGc};
use super::{Context, Error, Result, dirs, store};
use jdix_flake::old_builds::{self, Plan, Turn};
use jdix_flake::store::Garbage;
use jdix_flake::{Reporter, share};
use jdix_ui::progress::Status;
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use std::path::Path;
use std::time::Duration;

/// How long `store gc` waits for builds, before it looks and again before it deletes
/// old ones.
fn waits() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(millis) = std::env::var_os("JDIX_TEST_GC_WAITS") {
        let millis = millis.to_str().and_then(|millis| millis.parse().ok());
        return Duration::from_millis(millis.expect("a number"));
    }
    Duration::from_secs(60)
}

pub fn forget_receipt(ctx: &Context, cmd: StoreForgetReceipt) -> Result<()> {
    let root = dirs::root_from(ctx.config.root.as_deref())?;
    let removed =
        jdix_flake::realise::forget_receipt_reporting(&root, &cmd.selection, &ctx.report())?;
    if removed {
        println!("forgot receipt for {}", cmd.selection);
    } else {
        println!("no receipt recorded for {}", cmd.selection);
    }
    Ok(())
}

/// Lets this process open more files until it is dropped.
struct MoreFiles(Rlimit);

impl MoreFiles {
    /// macOS allows no more, and starts most programs with 256.
    const MOST: u64 = 10_240;

    fn allow() -> Option<Self> {
        let old = getrlimit(Resource::Nofile);
        let most = old.maximum.map_or(Self::MOST, |hard| hard.min(Self::MOST));
        let more = old.current.is_some_and(|soft| soft < most);
        let new = Rlimit {
            current: Some(most),
            maximum: old.maximum,
        };
        // Without it, a few hundred unused prefixes are still no problem.
        (more && setrlimit(Resource::Nofile, new).is_ok()).then_some(Self(old))
    }
}

impl Drop for MoreFiles {
    fn drop(&mut self) {
        let _ = setrlimit(Resource::Nofile, self.0.clone());
    }
}

pub fn gc(ctx: &Context, cmd: StoreGc) -> Result<()> {
    // Each unused prefix stays locked, which needs an open file, until all are listed. No
    // builder and no program of a user starts here, which would get this limit too.
    let _files = MoreFiles::allow();
    let max = match &cmd.max {
        Some(text) => Some(
            text.parse::<u64>()
                .map_err(|_| Error::Usage(format!("invalid integer '{text}'")))?,
        ),
        None => None,
    };
    let root = dirs::root_from(ctx.config.root.as_deref())?;
    // Plain output keeps upstream's lines; a terminal gets spinners.
    // Before anything is locked that a build can be waiting for.
    let turn = match cmd.dry_run {
        true => Ok(None),
        false => Turn::wait(&root, waits(), &ctx.report()),
    };
    let scan = Status::start("finding garbage collector roots...");
    let dead = store::garbage(&root)?;
    scan.done();
    if cmd.dry_run {
        for garbage in &dead {
            if let Some(logical) = &garbage.logical {
                println!("{logical}");
            }
        }
        let shared = share::garbage(&root, &dead).unwrap_or_else(|err| {
            keep_shared(&err);
            Vec::new()
        });
        for path in &shared {
            println!("{}", path.display());
        }
        let count = dead.len() + shared.len();
        println!("{count} store paths would be deleted");
        let mut freed = old_builds::Freed::default();
        for path in dead.iter().map(|dead| &dead.dir).chain(&shared) {
            freed.add(path);
        }
        // Only what the builds add. They can share files with the others.
        let before = freed.bytes();
        let mut old = 0;
        let plan = old_builds(ctx, &root, &dead);
        for path in plan.iter().flat_map(Plan::paths) {
            (ctx.report()).debug(&format!("old local build: {}", path.display()));
            freed.add(path);
            old += 1;
        }
        if old > 0 {
            let size = store::human(freed.bytes() - before);
            let builds = old_builds::count(old);
            (ctx.report()).progress(&format!("{builds} would be deleted too, {size} freed"));
        }
        if let Some(plan) = &plan {
            say_unrecorded(ctx, plan);
            say_unidentified(ctx, &root, plan);
        }
        return Ok(());
    }
    // The prefixes that go first say when a build was used, too.
    let old = match turn {
        Ok(Some(turn)) => known(ctx, turn.garbage(&root, &dead).map(Some)),
        // For the message, or in case it is free just now.
        Ok(None) => old_builds(ctx, &root, &dead),
        Err(err) => known(ctx, Err(err)),
    };
    let deleting = Status::counted("deleting garbage...", dead.len());
    let mut freed = 0u64;
    let mut count = 0usize;
    for garbage in dead {
        if let Some(max) = max
            && freed >= max
        {
            deleting.println(&format!("deleted more than {max} bytes; stopping"));
            break;
        }
        // A root registered since the scan keeps its prefix.
        let deleted = store::delete(&garbage)?;
        deleting.advance();
        let Some(size) = deleted else {
            for err in garbage.errors() {
                ctx.warn(&err.to_string());
            }
            continue;
        };
        let name = garbage
            .logical
            .clone()
            .unwrap_or_else(|| garbage.dir.display().to_string());
        deleting.println(&format!("deleting '{name}'"));
        freed += size;
        count += 1;
    }
    deleting.done();
    let max = max.map(|max| max.saturating_sub(freed));
    let mut shared_bytes = 0;
    if max != Some(0) {
        let deleting = Status::start("deleting unused shared files...");
        match share::collect(&root, max) {
            Ok(shared) => {
                shared_bytes = shared.freed_bytes;
                freed += shared_bytes;
                count += shared.deleted;
            }
            Err(err) => keep_shared(&err),
        }
        deleting.done();
    }
    let max = max.map(|max| max.saturating_sub(shared_bytes));
    if let Some(old) = old {
        if max != Some(0) {
            delete_old_builds(ctx, &root, &old, max);
        }
        say_unrecorded(ctx, &old);
        say_unidentified(ctx, &root, &old);
    }
    let links = Status::start("deleting unused links...");
    store::forget_stale_roots(&root)?;
    links.done();
    jdix_ui::progress::stop();
    println!("{count} store paths deleted, {} freed", store::human(freed));
    Ok(())
}

/// The local builds that nobody needs once `dead` is gone, or None if nobody can tell now.
fn old_builds(ctx: &Context, root: &Path, dead: &[Garbage]) -> Option<Plan> {
    known(ctx, old_builds::garbage(root, dead))
}

fn known(ctx: &Context, plan: jdix_flake::Result<Option<Plan>>) -> Option<Plan> {
    match plan {
        Ok(Some(plan)) => Some(plan),
        Ok(None) => {
            keep_busy(ctx);
            None
        }
        Err(err) => {
            keep_builds(ctx, &err);
            None
        }
    }
}

fn delete_old_builds(ctx: &Context, root: &Path, old: &Plan, max: Option<u64>) {
    // Without any, this only notes what is in use.
    let some = old.paths().next().is_some();
    let deleting = some.then(|| Status::start("deleting old local builds..."));
    let collected = old_builds::collect_within(root, old, max, waits(), &ctx.report());
    if let Some(deleting) = deleting {
        deleting.done();
    }
    match collected {
        Ok(Some(collected)) => {
            for err in &collected.errors {
                ctx.warn(&err.to_string());
            }
            if collected.deleted > 0 {
                let builds = old_builds::count(collected.deleted);
                let size = store::human(collected.freed_bytes);
                (ctx.report()).progress(&format!("{builds} deleted, {size} freed"));
            }
        }
        Ok(None) => keep_busy(ctx),
        Err(err) => keep_builds(ctx, &err),
    }
}

/// Say which builds stay although nothing may need them, and what becomes of them.
fn say_unrecorded(ctx: &Context, plan: &Plan) {
    let mut size = old_builds::Freed::default();
    let mut count = 0;
    for path in plan.unrecorded() {
        size.add(path);
        count += 1;
    }
    if count == 0 {
        return;
    }
    let (s, them, they) = match count {
        1 => ("", "it", "it stays"),
        _ => ("s", "them", "they stay"),
    };
    let then = if ctx.config.auto_gc {
        let days = old_builds::UNKNOWN_STAYS.as_secs() / 86_400;
        let days = days.max(ctx.config.gc_grace_days);
        format!("the automatic collection deletes {them} after {days} unused days")
    } else {
        format!("{they} while auto-gc is off")
    };
    (ctx.report()).progress(&format!(
        "keeping {count} local build{s} of jdix 1.5 or earlier, {}: {then}",
        store::human(size.bytes())
    ));
}

fn say_unidentified(ctx: &Context, root: &Path, plan: &Plan) {
    let mut size = old_builds::Freed::default();
    let mut count = 0;
    for path in plan.unidentified() {
        size.add(path);
        count += 1;
    }
    if count > 0 {
        let directories = if count == 1 {
            "directory"
        } else {
            "directories"
        };
        (ctx.report()).progress(&format!(
            "keeping {count} {directories} in {} that jdix can't identify, {}",
            root.join("local").display(),
            store::human(size.bytes())
        ));
    }
}

fn keep_busy(ctx: &Context) {
    (ctx.report()).progress("not looking for old local builds while another jdix uses them");
}

fn keep_builds(ctx: &Context, err: &jdix_flake::Error) {
    ctx.warn(&format!("not deleting old local builds: {err}"));
}

fn keep_shared(err: &jdix_flake::Error) {
    super::warn(&format!("not deleting shared files: {err}"));
}
