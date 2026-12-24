//! Validate sandbox paths and resolve their sources inside the mounted closure.

use super::{LocalObject, Pool, STORE, check_name};
use crate::BuildError::{self, Invalid};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Sandbox locations that the executor provides itself.
const RESERVED: [&str; 5] = ["/nix", "/build", "/proc", "/dev", "/etc"];

/// Check sandbox paths against the reserved locations and each other.
pub(crate) fn check_sandbox_paths(
    paths: &BTreeMap<String, String>,
    pool: &Pool,
) -> Result<(), BuildError> {
    for (target, source) in paths {
        let path = Path::new(target);
        let mut components = path.components();
        if components.next() != Some(Component::RootDir)
            || !components.all(|c| matches!(c, Component::Normal(_)))
            || target.ends_with('/')
            || path == Path::new("/")
            || RESERVED
                .iter()
                .any(|r| path.starts_with(r) || Path::new(r).starts_with(path))
            || paths
                .keys()
                .any(|other| other != target && Path::new(other).starts_with(path))
        {
            return Err(Invalid(format!("unsupported sandbox path {target}")));
        }
        let (name, _) = split_source(source)?;
        if !pool.contains(name) {
            return Err(Invalid(format!("missing sandbox path source {source}")));
        }
    }
    Ok(())
}

pub(super) fn split_source(source: &str) -> Result<(&str, &str), BuildError> {
    let rest = source.strip_prefix(STORE).unwrap_or_default();
    let (name, suffix) = rest.split_once('/').unwrap_or((rest, ""));
    check_name(name)?;
    // A NUL would end the path early at the system call.
    if suffix.contains('\0')
        || !suffix.is_empty() && suffix.split('/').any(|c| matches!(c, "" | "." | ".."))
    {
        return Err(Invalid(format!("unsupported sandbox path source {source}")));
    }
    Ok((name, suffix))
}

/// The rest of an absolute link target below `/nix/store`, matched by
/// components as the kernel does, so `/nix//store/` and `/./nix/store/` count.
/// The rest keeps its own syntax for the resolver to check.
fn store_relative(target: &str) -> Option<&str> {
    let mut rest = target.strip_prefix('/')?;
    for expected in ["nix", "store"] {
        loop {
            if rest.is_empty() {
                return None;
            }
            let (part, tail) = rest.split_once('/').unwrap_or((rest, ""));
            rest = tail;
            match part {
                "" | "." => {}
                _ if part == expected => break,
                _ => return None,
            }
        }
    }
    Some(rest)
}

/// Follow a store path to its private file or directory as the builder would
/// see it: absolute links through `/nix/store` and relative links between
/// objects stay inside the mounted closure. Anything else is rejected.
pub(in crate::derivation) fn resolve(
    source: &str,
    closure: &BTreeMap<String, LocalObject>,
) -> Result<PathBuf, BuildError> {
    let fail = || Invalid(format!("unresolvable sandbox path source {source}"));
    let host = |logical: &[String]| {
        let mut path = closure[&logical[0]].path.clone();
        path.extend(&logical[1..]);
        path
    };
    let mut pending: Vec<String> = source[STORE.len()..]
        .rsplit('/')
        .map(str::to_owned)
        .collect();
    let mut logical: Vec<String> = Vec::new();
    let mut links = 0;
    while let Some(part) = pending.pop() {
        // As in the kernel, any further component, even `.`, `..` or an
        // empty one, requires the path so far to be a directory. Symlinks
        // never remain in `logical`.
        if !logical.is_empty()
            && !host(&logical)
                .symlink_metadata()
                .map_err(|_| fail())?
                .is_dir()
        {
            return Err(fail());
        }
        match part.as_str() {
            "" | "." => {}
            ".." => {
                logical.pop().ok_or_else(fail)?;
            }
            _ => {
                if logical.is_empty() && !closure.contains_key(&part) {
                    return Err(fail());
                }
                logical.push(part);
                let path = host(&logical);
                if !path.symlink_metadata().map_err(|_| fail())?.is_symlink() {
                    continue;
                }
                links += 1;
                let target = fs::read_link(&path)?;
                let target = target.to_str().filter(|_| links <= 40).ok_or_else(fail)?;
                logical.pop();
                let relative = if let Some(rest) = store_relative(target) {
                    logical.clear();
                    rest
                } else if target.starts_with('/') {
                    return Err(fail());
                } else {
                    target
                };
                pending.extend(relative.rsplit('/').map(str::to_owned));
            }
        }
    }
    if logical.is_empty() {
        return Err(fail());
    }
    let path = host(&logical);
    let meta = path.symlink_metadata()?;
    if !(meta.is_file() || meta.is_dir()) {
        return Err(fail());
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::super::nix32;
    use super::*;
    use std::collections::BTreeSet;

    fn object(store_path: &str, path: PathBuf, references: &[&str]) -> LocalObject {
        LocalObject {
            store_path: store_path.into(),
            nar_hash: nix32(&[0; 32]),
            path,
            references: references.iter().map(|r| (*r).to_owned()).collect(),
        }
    }

    #[test]
    fn sandbox_sources_follow_store_links_inside_the_closure() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let a = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-wrapper";
        let b = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-busybox";
        fs::create_dir_all(root.join("a/bin")).unwrap();
        fs::create_dir_all(root.join("b/bin")).unwrap();
        fs::write(root.join("b/bin/busybox"), "").unwrap();
        symlink(format!("{b}/bin/busybox"), root.join("a/bin/sh")).unwrap();
        // The extracted store's relative form for a dependency link.
        symlink(
            "../bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-busybox/bin",
            root.join("a/tools"),
        )
        .unwrap();
        symlink("/etc/passwd", root.join("a/bin/host")).unwrap();
        symlink(
            "/nix/store/cccccccccccccccccccccccccccccccc-x/y",
            root.join("a/bin/other"),
        )
        .unwrap();
        let pool = Pool::new(&[
            object(a, root.join("a"), &[b]),
            object(b, root.join("b"), &[]),
            // Unused objects are never inspected.
            object(
                "/nix/store/dddddddddddddddddddddddddddddddd-gone",
                root.join("gone"),
                &[],
            ),
        ])
        .unwrap();
        let closure = pool.closure([&a[11..]]).unwrap();
        let busybox = root.join("b/bin/busybox");
        assert_eq!(resolve(&format!("{a}/bin/sh"), &closure).unwrap(), busybox);
        assert_eq!(
            resolve(&format!("{a}/tools/busybox"), &closure).unwrap(),
            busybox
        );
        assert_eq!(resolve(a, &closure).unwrap(), root.join("a"));
        // Symlink-root objects in the closure resolve both directly and with suffixes.
        let root_sub = "/nix/store/ffffffffffffffffffffffffffffffff-sub-link";
        let root_whole = "/nix/store/gggggggggggggggggggggggggggggggg-whole-link";
        symlink(format!("{b}/bin/busybox"), root.join("sub-link")).unwrap();
        symlink(b, root.join("whole-link")).unwrap();
        let link_pool = Pool::new(&[
            object(root_sub, root.join("sub-link"), &[b]),
            object(root_whole, root.join("whole-link"), &[b]),
            object(b, root.join("b"), &[]),
        ])
        .unwrap();
        let link_closure = link_pool
            .closure([&root_sub[11..], &root_whole[11..]])
            .unwrap();
        assert_eq!(resolve(root_sub, &link_closure).unwrap(), busybox);
        assert_eq!(
            resolve(&format!("{root_whole}/bin/busybox"), &link_closure).unwrap(),
            busybox
        );
        assert_eq!(resolve(root_whole, &link_closure).unwrap(), root.join("b"));
        // Absolute links match `/nix/store` by components, as the kernel does.
        let busybox_name = &b[11..];
        for (link, target) in [
            ("double", format!("/nix//store/{busybox_name}/bin/busybox")),
            ("dot", format!("/./nix/./store//{busybox_name}/bin/busybox")),
            ("storex", format!("/nix/storex/{busybox_name}/bin/busybox")),
            (
                "up",
                format!("/nix/../nix/store/{busybox_name}/bin/busybox"),
            ),
        ] {
            symlink(target, root.join("a/bin").join(link)).unwrap();
        }
        for link in ["double", "dot"] {
            assert_eq!(
                resolve(&format!("{a}/bin/{link}"), &closure).unwrap(),
                busybox,
                "{link}"
            );
        }
        fs::write(root.join("a/regular"), "").unwrap();
        symlink("regular/../bin", root.join("a/through-file")).unwrap();
        symlink("regular/.", root.join("a/file-dot")).unwrap();
        for source in [
            "bin/host",
            "bin/other",
            "bin/missing",
            "../..",
            "through-file/sh",
            "file-dot",
            "regular/",
            "regular/../bin/sh",
            "bin/storex",
            // `..` before the store directory is not interpreted: fail closed.
            "bin/up",
        ] {
            assert!(
                resolve(&format!("{a}/{source}"), &closure).is_err(),
                "{source}"
            );
        }
        assert!(
            pool.closure(["dddddddddddddddddddddddddddddddd-gone"])
                .is_err()
        );
        assert!(pool.closure(["eeeeeeee"]).is_err());
    }

    #[test]
    fn sandbox_paths_avoid_reserved_and_nested_locations() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap().join("sh");
        fs::write(&path, "").unwrap();
        let sh = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-sh";
        let pool = Pool::new(&[LocalObject {
            store_path: sh.into(),
            nar_hash: nix32(&[0; 32]),
            path,
            references: BTreeSet::new(),
        }])
        .unwrap();
        let check = |target: &str, source: &str| {
            check_sandbox_paths(&BTreeMap::from([(target.into(), source.into())]), &pool)
        };
        assert!(check("/bin/sh", sh).is_ok());
        assert!(check("/usr/bin/env", &format!("{sh}/bin/env")).is_ok());
        for target in [
            "/",
            "/nix/store/x",
            "/etc/passwd",
            "/etc",
            "/build",
            "bin/sh",
            "/bin/../sh",
            "/bin/",
        ] {
            assert!(check(target, sh).is_err(), "{target}");
        }
        for source in [
            "/bin/sh",
            "/nix/store/cccccccccccccccccccccccccccccccc-sh",
            &format!("{sh}/../x"),
            &format!("{sh}//x"),
        ] {
            assert!(check("/bin/sh", source).is_err(), "{source}");
        }
        let nested = BTreeMap::from([("/opt".into(), sh.into()), ("/opt/sh".into(), sh.into())]);
        assert!(check_sandbox_paths(&nested, &pool).is_err());
    }
}
