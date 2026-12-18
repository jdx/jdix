//! Resolve raw Unix link names against the archive only. Never ask the host
//! kernel to follow a checkout link, even in the private staging directory.
use mise_pkg_store::source::{Entry, LargeSource};
use std::collections::{BTreeMap, VecDeque};
use std::io;

pub(crate) fn check(source: &LargeSource<'_>) -> io::Result<()> {
    let index: BTreeMap<_, _> = source.entries().collect();
    let mut budget = 64usize << 20;
    for (&name, node) in &index {
        if !matches!(node, Entry::Symlink { .. }) {
            continue;
        }
        let mut pending: VecDeque<_> = name.split(|&b| b == b'/').collect();
        let mut path = Vec::new();
        let mut links = 0;
        while let Some(part) = pending.pop_front() {
            match part {
                b"." => continue,
                b".." => {
                    if path.is_empty() {
                        return Err(io::Error::other("snapshot link escapes workspace"));
                    }
                    pop(&mut path);
                    continue;
                }
                _ => {}
            }
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend_from_slice(part);
            charge(&mut budget, path.len())?;
            match index.get(path.as_slice()) {
                Some(Entry::Directory) => {}
                Some(Entry::Regular { .. }) if pending.is_empty() => {}
                Some(Entry::Symlink { target }) => {
                    links += 1;
                    pop(&mut path);
                    charge(&mut budget, target.len() + pending.len())?;
                    let expanded = path.len()
                        + usize::from(!path.is_empty())
                        + target.len()
                        + pending.iter().map(|p| p.len() + 1).sum::<usize>();
                    if links > 40 || expanded > 4096 || target.starts_with(b"/") {
                        return Err(io::Error::other("invalid snapshot link"));
                    }
                    // A final slash requires a directory, just like an appended "/.".
                    let target = if let Some(dir) = target.strip_suffix(b"/") {
                        pending.push_front(b".");
                        dir
                    } else {
                        target
                    };
                    for component in target.rsplit(|&b| b == b'/') {
                        if component.is_empty() || component.len() > 255 {
                            return Err(io::Error::other("invalid snapshot link component"));
                        }
                        pending.push_front(component);
                    }
                }
                _ => {
                    return Err(io::Error::other(
                        "snapshot link does not resolve within source",
                    ));
                }
            }
        }
    }
    Ok(())
}

fn pop(path: &mut Vec<u8>) {
    path.truncate(path.iter().rposition(|&b| b == b'/').unwrap_or(0));
}

fn charge(budget: &mut usize, amount: usize) -> io::Result<()> {
    *budget = budget
        .checked_sub(amount)
        .ok_or_else(|| io::Error::other("snapshot link resolution limit exceeded"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mise_pkg_store::source::DirectorySnapshot;
    #[cfg(target_os = "linux")]
    use std::ffi::OsStr;
    use std::fs;
    #[cfg(target_os = "linux")]
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    fn check_tree(path: &std::path::Path) -> io::Result<()> {
        let captured = DirectorySnapshot::capture(path, |_| true, &Default::default())?;
        check(&captured.index()?)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn raw_names_and_directory_slashes_are_valid() {
        let root = tempfile::tempdir().unwrap();
        let raw = OsStr::from_bytes(b"parent:\\\xff");
        let sub = root.path().join(raw);
        fs::create_dir(&sub).unwrap();
        fs::create_dir(sub.join("dir")).unwrap();
        symlink("dir/", sub.join(OsStr::from_bytes(b"alias\xff"))).unwrap();
        symlink(OsStr::from_bytes(b"alias\xff"), sub.join("forward")).unwrap();
        check_tree(root.path()).unwrap();
    }

    #[test]
    fn reject_escaping_cyclic_and_invalid_directory_links() {
        for target in [
            "/etc/passwd",
            "../../outside",
            "../indirect",
            "loop",
            "file/",
            "dir//file",
        ] {
            let src = tempfile::tempdir().unwrap();
            let sub = src.path().join("a");
            fs::create_dir(&sub).unwrap();
            fs::write(sub.join("file"), "x").unwrap();
            fs::create_dir(sub.join("dir")).unwrap();
            fs::write(sub.join("dir/file"), "x").unwrap();
            symlink(target, sub.join("loop")).unwrap();
            if target == "../indirect" {
                symlink("../outside", src.path().join("indirect")).unwrap();
            }
            assert!(check_tree(src.path()).is_err(), "{target}");
        }
    }
}
