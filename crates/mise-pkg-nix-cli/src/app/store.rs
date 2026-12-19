//! Result links as GC roots, store-path lookups and `jdix store gc`.
//!
//! Each kept prefix `<root>/<id>` holds a marker naming its logical output and
//! realised path. A root record in `<root>/roots` names a link the user owns,
//! such as `result` or a `--profile` generation. Collection keeps every prefix a
//! live link points into and removes the rest.
use super::args::StoreGc;
use super::realise::{self, MARKER, Marker, Realised};
use super::{Context, Error, Result, dirs};
use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

fn roots_dir(root: &Path) -> Result<PathBuf> {
    let dir = root.join("roots");
    dirs::private_dir(&dir)?;
    Ok(dir)
}

/// Point `link` at `target`, replacing an existing symlink, and record it as
/// a root. Anything other than a symlink at `link` is left alone.
pub fn link_root(root: &Path, link: &Path, target: &Path) -> Result<()> {
    match link.symlink_metadata() {
        Ok(meta) if !meta.file_type().is_symlink() => {
            return Err(Error::msg(format!(
                "cannot create symlink '{}': a file is in the way",
                link.display()
            )));
        }
        _ => {}
    }
    let parent = match link.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_owned(),
        _ => PathBuf::from("."),
    };
    // Create beside the link, then rename over it, so the link is never missing.
    let temp = parent.join(format!(
        ".{}.jdix-tmp-{}",
        link.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        std::process::id()
    ));
    let _ = fs::remove_file(&temp);
    symlink(target, &temp)?;
    fs::rename(&temp, link).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })?;
    register(root, link)
}

/// Record `link` as a root. The record is a symlink to the absolute link path.
pub fn register(root: &Path, link: &Path) -> Result<()> {
    let absolute = std::path::absolute(link)?;
    let dir = roots_dir(root)?;
    let name = hex::encode(Sha256::digest(absolute.as_os_str().as_bytes()));
    let record = dir.join(&name);
    if fs::read_link(&record).is_ok_and(|t| t == absolute) {
        return Ok(());
    }
    let temp = dir.join(format!("{name}.tmp-{}", std::process::id()));
    let _ = fs::remove_file(&temp);
    symlink(&absolute, &temp)?;
    fs::rename(&temp, &record)?;
    Ok(())
}

/// Kept prefixes and their markers.
fn prefixes(root: &Path) -> Result<Vec<(PathBuf, Option<Marker>)>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Prefix ids are short; everything else under the root has a longer name.
        if name.len() > 4 || !entry.file_type()?.is_dir() {
            continue;
        }
        let marker = fs::read(entry.path().join(MARKER))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        found.push((entry.path(), marker));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

/// The logical path of a realised output that `text` names, so jdix's own
/// printed paths work as installables. A symlink such as `result` counts.
pub fn logical_for(root: &Path, text: &str) -> Option<String> {
    let path = Path::new(text);
    if !path.is_absolute() && !text.starts_with('.') {
        return None;
    }
    let path = fs::canonicalize(path).ok()?;
    let root = fs::canonicalize(root).ok()?;
    if !path.starts_with(&root) {
        return None;
    }
    prefixes(&root).ok()?.into_iter().find_map(|(_, marker)| {
        let marker = marker?;
        let realised = fs::canonicalize(&marker.path).ok()?;
        (realised == path).then_some(marker.logical)
    })
}

/// Find a realised output by its logical path.
pub fn find_realised(root: &Path, logical: &str) -> Result<Option<Realised>> {
    for (dir, marker) in prefixes(root)? {
        if let Some(marker) = marker
            && marker.logical == logical
            && marker.path.starts_with(&dir)
            && marker.path.symlink_metadata().is_ok()
        {
            return Ok(Some(Realised { path: marker.path }));
        }
    }
    Ok(None)
}

/// Every realised output a live root points into, by prefix directory.
fn live_prefixes(root: &Path) -> Result<Vec<PathBuf>> {
    let dir = roots_dir(root)?;
    let mut live = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let record = entry?.path();
        let Ok(link) = fs::read_link(&record) else {
            continue;
        };
        // A missing link, or one that no longer points here, is no longer a root.
        let target = fs::read_link(&link)
            .ok()
            .and_then(|t| resolve_profile(&link, t))
            .filter(|t| t.starts_with(root));
        match target {
            Some(target) => {
                if let Ok(rel) = target.strip_prefix(root)
                    && let Some(first) = rel.components().next()
                {
                    live.push(root.join(first));
                }
            }
            None => {
                let _ = fs::remove_file(&record);
            }
        }
    }
    Ok(live)
}

// A profile link points at a generation link beside it; follow that hop.
fn resolve_profile(link: &Path, target: PathBuf) -> Option<PathBuf> {
    let target = if target.is_relative() {
        link.parent()?.join(target)
    } else {
        target
    };
    match fs::read_link(&target) {
        Ok(next) if next.is_absolute() => Some(next),
        _ => Some(target),
    }
}

fn tree_size(path: &Path) -> u64 {
    let Ok(meta) = path.symlink_metadata() else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    fs::read_dir(path)
        .map(|entries| entries.flatten().map(|e| tree_size(&e.path())).sum::<u64>())
        .unwrap_or(0)
}

/// Sizes as upstream's `-h` format prints them: `273.0 KiB`.
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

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
    let live = live_prefixes(&root)?;
    let dead: Vec<_> = prefixes(&root)?
        .into_iter()
        .filter(|(dir, _)| !live.contains(dir))
        .collect();
    if cmd.dry_run {
        for (_, marker) in &dead {
            if let Some(m) = marker {
                println!("{}", m.logical);
            }
        }
        println!("{} store paths would be deleted", dead.len());
        return Ok(());
    }
    eprintln!("deleting garbage...");
    let mut freed = 0u64;
    let mut count = 0usize;
    for (dir, marker) in dead {
        if let Some(max) = max
            && freed >= max
        {
            eprintln!("deleted more than {max} bytes; stopping");
            break;
        }
        let name = marker
            .map(|m| m.logical)
            .unwrap_or_else(|| dir.display().to_string());
        eprintln!("deleting '{name}'");
        let size = tree_size(&dir);
        match realise::remove_tree(&dir) {
            Ok(()) => {
                freed += size;
                count += 1;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    eprintln!("deleting unused links...");
    println!("{count} store paths deleted, {} freed", human(freed));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_sizes() {
        assert_eq!(human(279_592), "273.0 KiB");
        assert_eq!(human(2 * 1024 * 1024), "2.0 MiB");
        assert_eq!(human(0), "0.0 KiB");
    }

    #[test]
    fn links_are_roots_until_removed() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        std::fs::set_permissions(&root, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let prefix = root.join("ab");
        fs::create_dir_all(prefix.join("r/x")).unwrap();
        let work = tempfile::tempdir().unwrap();
        let link = work.path().join("result");
        link_root(&root, &link, &prefix.join("r/x")).unwrap();
        assert_eq!(live_prefixes(&root).unwrap(), vec![prefix.clone()]);
        // Replacing the link keeps one record.
        link_root(&root, &link, &prefix.join("r/x")).unwrap();
        assert_eq!(fs::read_dir(root.join("roots")).unwrap().count(), 1);
        fs::remove_file(&link).unwrap();
        assert!(live_prefixes(&root).unwrap().is_empty());
        assert_eq!(fs::read_dir(root.join("roots")).unwrap().count(), 0);
    }
}
