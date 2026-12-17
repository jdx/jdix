use crate::{Target, invalid};
use std::io;
use std::path::{Path, PathBuf};

// Ask the staging filesystem about aliases (including case folding and
// normalization). Shared directories are fine, overlapping files are not.
// Extraction has already restricted all links to sibling regular files.
pub(super) fn check_disjoint(first: &Path, second: &Path) -> io::Result<()> {
    let mut pending = vec![(first.to_owned(), second.to_owned())];
    while let Some((left, right)) = pending.pop() {
        for entry in std::fs::read_dir(left)? {
            let entry = entry?;
            let other = right.join(entry.file_name());
            if !other.try_exists()? {
                continue;
            }
            if !entry.file_type()?.is_dir() || !other.is_dir() {
                return Err(invalid("overlapping Homebrew search paths"));
            }
            pending.push((entry.path(), other));
        }
    }
    Ok(())
}

// Keep the new group path to the layout the standalone installer relocates.
// Extra search roots could shadow modules or libraries in another keg.
pub(super) fn check_leaves(roots: &[PathBuf], target: Target) -> io::Result<()> {
    for (i, root) in roots.iter().enumerate() {
        for extra in ["lib64", "lib/cmake", "share/cmake", "share/pkgconfig"] {
            if root.join(extra).try_exists()? {
                return Err(invalid("unsupported additional Homebrew discovery root"));
            }
        }
        let lib = root.join("lib");
        if matches!(target, Target::LinuxX86_64 { .. }) {
            super::elf::check_system_names(&lib)?;
        }
        for other in &roots[..i] {
            check_disjoint(&root.join("include"), &other.join("include"))?;
            check_disjoint(&lib, &other.join("lib"))?;
        }
        // A single -l argument can select either the static or shared form.
        for entry in std::fs::read_dir(&lib)? {
            let name = PathBuf::from(entry?.file_name());
            let extensions = ["a", "so", "dylib", "tbd"];
            if !name
                .extension()
                .is_some_and(|ext| extensions.iter().any(|e| ext.eq_ignore_ascii_case(e)))
            {
                continue;
            }
            for other in roots.iter().filter(|other| *other != root) {
                for ext in extensions {
                    if other
                        .join("lib")
                        .join(name.with_extension(ext))
                        .try_exists()?
                    {
                        return Err(invalid("ambiguous Homebrew linker name"));
                    }
                }
            }
        }
    }
    Ok(())
}
