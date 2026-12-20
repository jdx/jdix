//! `jdix store gc`: collection is mise-pkg-flake's, the output upstream's.
use super::args::StoreGc;
use super::{Context, Error, Result, dirs, store};

pub fn gc(_ctx: &Context, cmd: StoreGc) -> Result<()> {
    let max = match &cmd.max {
        Some(text) => Some(
            text.parse::<u64>()
                .map_err(|_| Error::Usage(format!("invalid integer '{text}'")))?,
        ),
        None => None,
    };
    let root = dirs::root()?;
    eprintln!("finding garbage collector roots...");
    let dead = store::garbage(&root)?;
    if cmd.dry_run {
        for garbage in &dead {
            if let Some(logical) = &garbage.logical {
                println!("{logical}");
            }
        }
        println!("{} store paths would be deleted", dead.len());
        return Ok(());
    }
    eprintln!("deleting garbage...");
    let mut freed = 0u64;
    let mut count = 0usize;
    for garbage in dead {
        if let Some(max) = max
            && freed >= max
        {
            eprintln!("deleted more than {max} bytes; stopping");
            break;
        }
        // A root registered since the scan keeps its prefix.
        let Some(size) = store::delete(&garbage)? else {
            continue;
        };
        let name = garbage
            .logical
            .clone()
            .unwrap_or_else(|| garbage.dir.display().to_string());
        eprintln!("deleting '{name}'");
        freed += size;
        count += 1;
    }
    eprintln!("deleting unused links...");
    store::forget_stale_roots(&root)?;
    println!("{count} store paths deleted, {} freed", store::human(freed));
    Ok(())
}
