//! `jdix store gc`: collection is jdix-flake's, the output upstream's.
use super::args::{StoreForgetReceipt, StoreGc};
use super::{Context, Error, Result, dirs, store};
use jdix_flake::{Reporter, old_builds, share};
use jdix_ui::progress::Status;

pub fn forget_receipt(ctx: &Context, cmd: StoreForgetReceipt) -> Result<()> {
    let root = dirs::root_from(ctx.config.root.as_deref())?;
    let removed = jdix_flake::realise::forget_receipt(&root, &cmd.selection)?;
    if removed {
        println!("forgot receipt for {}", cmd.selection);
    } else {
        println!("no receipt recorded for {}", cmd.selection);
    }
    Ok(())
}

pub fn gc(ctx: &Context, cmd: StoreGc) -> Result<()> {
    let max = match &cmd.max {
        Some(text) => Some(
            text.parse::<u64>()
                .map_err(|_| Error::Usage(format!("invalid integer '{text}'")))?,
        ),
        None => None,
    };
    let root = dirs::root_from(ctx.config.root.as_deref())?;
    // Plain output keeps upstream's lines; a terminal gets spinners.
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
        let report = ctx.report();
        let old = old_builds::garbage(&root, &dead).unwrap_or_else(|err| {
            report.warn(&format!("not looking for old local builds: {err}"));
            Some(Vec::new())
        });
        let old = old.unwrap_or_else(|| {
            report.progress("not looking for old local builds while another jdix uses them");
            Vec::new()
        });
        let mut freed = old_builds::Freed::default();
        for path in dead.iter().map(|dead| &dead.dir).chain(&shared).chain(&old) {
            freed.add(path);
        }
        for path in &old {
            report.debug(&format!("old local build: {}", path.display()));
        }
        match old.len() {
            0 => {}
            1 => report.progress("1 old local build would be deleted too"),
            count => report.progress(&format!("{count} old local builds would be deleted too")),
        }
        report.progress(&format!("{} would be freed", store::human(freed.bytes())));
        return Ok(());
    }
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
    if max != Some(0) {
        let deleting = Status::start("deleting unused shared files...");
        match share::collect(&root, max) {
            Ok(shared) => {
                freed += shared.freed_bytes;
                count += shared.deleted;
            }
            Err(err) => keep_shared(&err),
        }
        deleting.done();
    }
    let links = Status::start("deleting unused links...");
    store::forget_stale_roots(&root)?;
    links.done();
    jdix_ui::progress::stop();
    println!("{count} store paths deleted, {} freed", store::human(freed));
    Ok(())
}

fn keep_shared(err: &jdix_flake::Error) {
    super::warn(&format!("not deleting shared files: {err}"));
}
