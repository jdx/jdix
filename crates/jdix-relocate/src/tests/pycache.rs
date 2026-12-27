//! Python environments that link to the caches of another object through a
//! folder which is a link itself: pybind11's `share` leads into its own
//! `site-packages`.

use super::{checked_pyc, input, jq, private, private_prefix, relocate};
use crate::{Check, StoreObject, verify_relocated, verify_relocated_with};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::symlink;
use std::path::Path;

const X: &str = "x.cpython-312.pyc";

/// The objects of the environment, of the caches, and a third one.
fn paths(objects: &[StoreObject]) -> [&str; 3] {
    [5, 3, 2].map(|at| objects[at].store_path.as_str())
}

/// An environment with links at `share/x.py` and `share/__pycache__`, or at
/// the one cache in there, and `more` links by object and path. `DEP`, `ENV`
/// and `THIRD` in a target stand for the store paths.
struct Case<'a> {
    one: bool,
    py: Option<&'a str>,
    cache: &'a str,
    more: &'a [(usize, &'a str, &'a str)],
}

const GOOD: Case = Case {
    one: false,
    py: Some("DEP/share/x.py"),
    cache: "DEP/share/__pycache__",
    more: &[(1, "share", "real")],
};

fn build(root: &Path, objects: &[StoreObject], case: &Case) {
    let [env, dep, third] = paths(objects);
    let of = |at: usize| {
        let object = objects
            .iter()
            .find(|o| o.store_path == [env, dep, third][at]);
        input(root, object.unwrap())
    };
    let link = |target: &str, at: &Path| {
        let target = target.replace("DEP", dep).replace("ENV", env);
        let target = target.replace("THIRD", third);
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        symlink(target, at).unwrap();
    };
    for object in objects {
        fs::create_dir(input(root, object)).unwrap();
    }
    let text = format!("PATH = '{dep}'\n");
    for (object, dir) in [(1, "real"), (2, "real"), (0, "own")] {
        let dir = of(object).join(dir);
        fs::create_dir_all(dir.join("__pycache__")).unwrap();
        for stem in ["x", "y"] {
            fs::write(dir.join(format!("{stem}.py")), &text).unwrap();
        }
        fs::write(
            dir.join("__pycache__").join(X),
            checked_pyc(text.as_bytes()),
        )
        .unwrap();
    }
    for (object, at, target) in case.more {
        link(target, &of(*object).join(at));
    }
    let share = of(0).join("share");
    if case.one {
        // One folder deeper.
        let cache = case.cache.replace("../", "../../");
        link(&format!("{cache}/{X}"), &share.join("__pycache__").join(X));
    } else {
        link(case.cache, &share.join("__pycache__"));
    }
    if let Some(py) = case.py {
        link(py, &share.join("x.py"));
    }
}

/// Relocation, a full check and the reuse of a prefix agree on an accepted
/// environment, and Python finds the pair that was relocated together.
#[test]
fn linked_caches_behind_folder_links_are_kept_with_their_source() {
    let many: Vec<_> = (0..20)
        .map(|i| (format!("l{i}"), format!("l{}", i + 1)))
        .collect();
    let mut chain: Vec<_> = many.iter().map(|(at, to)| (1, &**at, &**to)).collect();
    chain.extend([(1, "l20", "real"), (1, "share", "l0")]);
    let cases = [
        GOOD,
        // The source directly, and only the cache through the folder.
        Case {
            py: Some("DEP/real/x.py"),
            ..GOOD
        },
        // Without a source CPython ignores the cache.
        Case { py: None, ..GOOD },
        // On to a third object, as a folder and as a whole.
        Case {
            more: &[(1, "share", "THIRD/real")],
            ..GOOD
        },
        Case {
            more: &[(1, "share", "THIRD/more"), (2, "more", "real")],
            ..GOOD
        },
        Case {
            py: Some("DEP/all/real/x.py"),
            cache: "DEP/all/real/__pycache__",
            more: &[(1, "all", "THIRD")],
            ..GOOD
        },
        // Through a folder link of the environment itself.
        Case {
            py: Some("../via/x.py"),
            cache: "../via/__pycache__",
            more: &[(0, "via", "DEP/share"), (1, "share", "real")],
            ..GOOD
        },
        Case {
            more: &chain,
            ..GOOD
        },
    ];
    let objects = jq();
    for (at, case) in cases.iter().enumerate() {
        for one in [false, true] {
            let case = Case { one, ..*case };
            let source = private();
            build(source.path(), &objects, &case);
            let prefix = private_prefix(25);
            let report = relocate(source.path(), prefix.path(), prefix.path(), &objects)
                .unwrap_or_else(|e| panic!("{at} {one}: {e}"));
            let full = verify_relocated(source.path(), prefix.path(), &objects).unwrap();
            assert_eq!(full, report, "{at} {one}");
            let manifests = private();
            let check = Check::Fingerprint(&manifests.path().join("manifest"));
            for _ in 0..2 {
                let reused =
                    verify_relocated_with(source.path(), prefix.path(), &objects, check).unwrap();
                assert_eq!(reused, report, "{at} {one}");
            }
            let share = report.objects[5].path.join("share");
            let pyc = share.join("__pycache__").join(X).canonicalize().unwrap();
            assert!(pyc.starts_with(prefix.path().canonicalize().unwrap()));
            // Beside the cache is its source, which has its new hash.
            let py = pyc.ancestors().nth(2).unwrap().join("x.py");
            let text = fs::read(&py).unwrap();
            assert!(!text.windows(11).any(|w| w == b"/nix/store/"));
            assert_eq!(fs::read(&pyc).unwrap(), checked_pyc(&text));
            if case.py.is_some() {
                assert_eq!(share.join("x.py").canonicalize().unwrap(), py);
            }
        }
    }
}

#[test]
fn linked_caches_of_another_source_are_refused() {
    let many: Vec<_> = (0..45)
        .map(|i| (format!("l{i}"), format!("l{}", i + 1)))
        .collect();
    let mut chain: Vec<_> = many.iter().map(|(at, to)| (1, &**at, &**to)).collect();
    chain.extend([(1, "l45", "real"), (1, "share", "l0")]);
    let objects = jq();
    // Prefixes with the accepted environment.
    let prefixes = [false, true].map(|one| {
        let source = private();
        build(source.path(), &objects, &Case { one, ..GOOD });
        let prefix = private_prefix(25);
        relocate(source.path(), prefix.path(), prefix.path(), &objects).unwrap();
        prefix
    });
    for (name, case) in [
        (
            "another source",
            Case {
                py: Some("DEP/share/y.py"),
                ..GOOD
            },
        ),
        (
            "a source of a third object",
            Case {
                py: Some("THIRD/real/x.py"),
                ..GOOD
            },
        ),
        (
            "a source of its own",
            Case {
                py: Some("../own/x.py"),
                ..GOOD
            },
        ),
        (
            "a missing source elsewhere",
            Case {
                py: Some("DEP/share/missing.py"),
                ..GOOD
            },
        ),
        (
            "a source as a folder",
            Case {
                py: Some("DEP/share/x.py/"),
                ..GOOD
            },
        ),
        (
            "a circle",
            Case {
                more: &[(1, "share", "other"), (1, "other", "share")],
                ..GOOD
            },
        ),
        (
            "a folder in itself",
            Case {
                more: &[(1, "share", "share/share")],
                ..GOOD
            },
        ),
        (
            "nothing there",
            Case {
                cache: "DEP/share/missing",
                ..GOOD
            },
        ),
        (
            "no folder there",
            Case {
                more: &[(1, "share", "missing")],
                ..GOOD
            },
        ),
        (
            "a target outside",
            Case {
                more: &[(1, "share", "/etc/python")],
                ..GOOD
            },
        ),
        (
            "a relative target outside",
            Case {
                more: &[(1, "share", "../../../../etc")],
                ..GOOD
            },
        ),
        (
            "an object outside the closure",
            Case {
                more: &[(
                    1,
                    "share",
                    "/nix/store/00000000000000000000000000000000-other/real",
                )],
                ..GOOD
            },
        ),
        (
            "too many links",
            Case {
                more: &chain,
                ..GOOD
            },
        ),
        // CPython would not take these files for caches of `real/x.py`.
        (
            "a folder of another name",
            Case {
                cache: "DEP/caches",
                more: &[(1, "share", "real"), (1, "caches", "real")],
                ..GOOD
            },
        ),
    ] {
        for one in [false, true] {
            let source = private();
            build(source.path(), &objects, &Case { one, ..case });
            let new = private_prefix(25);
            let old = prefixes[usize::from(one)].path();
            let error = relocate(source.path(), new.path(), new.path(), &objects).unwrap_err();
            // An unmapped store path is invalid, all else unsupported.
            let expected = match name {
                "an object outside the closure" => ErrorKind::InvalidData,
                _ => ErrorKind::Unsupported,
            };
            assert_eq!(error.kind(), expected, "{name} {one}: {error}");
            // Other links differ from the prefix too, and can come first.
            verify_relocated(source.path(), old, &objects).unwrap_err();
        }
    }
}

/// CPython reads the pair of the other object whatever its source leads to,
/// if the environment links to that very source.
#[test]
fn a_source_that_leads_elsewhere_stays_with_its_cache() {
    let objects = jq();
    for (to, py, accepted) in [
        ("/etc/x.py", "DEP/real/x.py", true),
        ("x.py", "DEP/real/x.py", true),
        ("__pycache__", "DEP/real/x.py", true),
        ("/etc/x.py", "DEP/share/x.py", true),
        ("/etc/x.py", "DEP/real/x.py/", false),
        ("/etc/x.py", "/etc/x.py", false),
        ("/etc/x.py", "THIRD/real/x.py", false),
    ] {
        let caches = ["DEP/real/__pycache__", "DEP/share/__pycache__"];
        for (cache, one) in caches.iter().flat_map(|c| [(*c, false), (*c, true)]) {
            let name = format!("{to} {py} {cache} {one}");
            let source = private();
            build(
                source.path(),
                &objects,
                &Case {
                    one,
                    cache,
                    py: Some(py),
                    ..GOOD
                },
            );
            let real = input(source.path(), &objects[3]).join("real");
            fs::remove_file(real.join("x.py")).unwrap();
            symlink(to, real.join("x.py")).unwrap();
            // A cache with the time of its source, not its hash.
            let pyc = real.join("__pycache__").join(X);
            let mut data = checked_pyc(b"");
            data[4..16].fill(0);
            fs::write(&pyc, data).unwrap();
            let prefix = private_prefix(25);
            let result = relocate(source.path(), prefix.path(), prefix.path(), &objects);
            if !accepted {
                let error = result.unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Unsupported, "{name}: {error}");
                continue;
            }
            let report = result.unwrap_or_else(|e| panic!("{name}: {e}"));
            let full = verify_relocated(source.path(), prefix.path(), &objects).unwrap();
            assert_eq!(full, report, "{name}");
        }
    }
}
