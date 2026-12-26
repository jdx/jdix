//! One unpacked copy of each large locked input for all that evaluations build, in
//! `<root>/inputs/store`, see [PlanOptions::with_shared_inputs]. Without it each
//! `<root>/local/import-*` would have its own, and an edit of the project makes a new one.
//!
//! Such a directory lists the inputs that its builds used. What none lists goes with the
//! next collection of old builds. Everything here happens under the runtime lock.
//!
//! [PlanOptions::with_shared_inputs]: jdix_nix_build::PlanOptions::with_shared_inputs
use crate::{Error, Result, imports, old_builds, store};
use jdix_core::FileLock;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const STORE: &str = "/nix/store/";
/// The list, in the directory of a build: one store path per line.
const LIST: &str = "inputs";

/// Where they are, if builds can share there. Only Linux builders get each input at its store
/// path from anywhere.
///
/// Nothing is unpacked, repaired or deleted behind a link in `root`: it can lead to the
/// directory of another root, whose locks and builds nobody has looked at. A link
/// further up changes nothing.
pub(crate) fn directory(root: &Path) -> Option<PathBuf> {
    let inputs = root.join("inputs");
    let store = inputs.join("store");
    let linked = inputs.is_symlink() || store.is_symlink();
    (cfg!(target_os = "linux") && !linked).then_some(store)
}

/// Where inputs in `store` go to be deleted: the first one that is on their file system.
pub(crate) fn places<'a>(root: &'a Path, store: &'a Path) -> [&'a Path; 3] {
    [root, store.parent().unwrap_or(root), store]
}

/// Note that the builds in `work` use `inputs`, besides those noted there before.
pub(crate) fn note<'a>(work: &Path, inputs: impl Iterator<Item = &'a str>) -> Result<()> {
    let inputs: Vec<_> = inputs.map(str::to_owned).collect();
    if inputs.is_empty() {
        return Ok(());
    }
    let mut all = noted(work)?;
    let before = all.len();
    all.extend(inputs);
    if all.len() > before {
        let mut text = Vec::from_iter(all).join("\n");
        text.push('\n');
        let mut file = tempfile::NamedTempFile::new_in(work)?;
        io::Write::write_all(&mut file, text.as_bytes())?;
        file.persist(work.join(LIST)).map_err(|err| err.error)?;
    }
    Ok(())
}

/// Whether the builds in `work` use any. An unreadable list says so, too.
pub(crate) fn are_noted(work: &Path) -> bool {
    work.join(LIST).symlink_metadata().is_ok()
}

fn noted(work: &Path) -> io::Result<BTreeSet<String>> {
    match fs::read_to_string(work.join(LIST)) {
        Ok(text) => Ok(text.lines().map(str::to_owned).collect()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(err) => Err(err),
    }
}

/// Move the inputs that no build in `root` lists out of the way, and return where they
/// are now, each with a lock of its own, to delete without the lock on the root. An error
/// if a list can't be read: then all stay. One that can't be moved stays too, and `errors`
/// says why. A killed collection leaves some, which the next one removes. Versions before
/// 1.7.0 don't look for those on a file system of their own, where they only take space.
pub(crate) fn detach_unused(
    root: &Path,
    errors: &mut Vec<Error>,
) -> Result<Vec<(PathBuf, Option<FileLock>)>> {
    let Some(inputs) = directory(root) else {
        return Ok(Vec::new());
    };
    let entries = match fs::read_dir(&inputs) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut used = BTreeSet::new();
    for work in old_builds::evaluation_builds(root)? {
        // The listing of the builds has said so already. One of a newer version can
        // use inputs in a way that this one doesn't know.
        if imports::check_records(root, &work).is_err() {
            return Ok(Vec::new());
        }
        let noted = noted(&work).map_err(|err| {
            Error::msg(format!("cannot read what {} uses: {err}", work.display()))
        })?;
        used.extend(noted);
    }
    let mut detached = Vec::new();
    for entry in entries {
        let name = entry?.file_name();
        let Some(name) = name.to_str().filter(|name| !name.starts_with('.')) else {
            continue;
        };
        let path = format!("{STORE}{name}");
        if used.contains(&path) {
            continue;
        }
        // A longer name would be too long. The hash is enough.
        let hash = name.split('-').next().unwrap_or(name);
        let moved = store::detach_to(&places(root, &inputs), &format!("input-{hash}"), |to| {
            jdix_store::detach_object(&inputs, &path, to)
        });
        match moved {
            Ok((to, true)) => {
                crate::share::step("detached an input");
                // So that a sweep leaves it alone. One that comes before this deletes it, too,
                // which does no harm.
                let lock = fs::File::open(&to).and_then(FileLock::try_exclusive);
                detached.push((to, lock.ok()));
            }
            Ok((_, false)) => {}
            Err(err) => errors.push(Error::msg(format!(
                "cannot delete {}: {err}",
                inputs.join(name).display()
            ))),
        }
    }
    Ok(detached)
}
