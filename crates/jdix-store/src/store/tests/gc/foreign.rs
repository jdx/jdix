//! Installed objects that are not wholly the current user's, as after a
//! restore by another account, or that hide their contents behind a
//! directory mode. Ownership decides before damage everywhere: GC keeps and
//! reports such an object and finishes its pass, installs and pins refuse
//! it, and repair refuses another user's tree but still moves a damaged one
//! of its own. Root makes another user's node with chown. Other users
//! bind-mount a root-owned file over it in a private mount namespace,
//! which needs bwrap and user namespaces. Root can search any directory,
//! so a hidden node is visible to it.
use super::*;
use std::ffi::OsStr;
use std::os::unix::fs::MetadataExt;
use std::process::Command;

const STORE: &str = "MISE_PKG_TEST_FOREIGN_STORE";
const CASE: &str = "MISE_PKG_TEST_FOREIGN_CASE";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    /// The object's root belongs to another user.
    ForeignRoot,
    /// The root is ours, the file `b` is not.
    ForeignChild,
    /// Our directory `d`, at mode 000, holds another user's file.
    HiddenForeign,
    /// Our directory `d`, at mode 000, holds only our files, one edited.
    HiddenDamage,
    /// Our directory `d`, at mode 0444, opens but cannot be listed or
    /// searched, and holds another user's file.
    ListableForeign,
    /// Our directory `d`, at mode 0444, holds only our files, one edited.
    ListableDamage,
    /// A damaged root mode and an edited `a`, both found before the foreign
    /// file `b` by any walk in name order.
    DamageBeforeForeign,
}

use Case::*;

const CASES: [Case; 7] = [
    ForeignRoot,
    ForeignChild,
    HiddenForeign,
    HiddenDamage,
    ListableForeign,
    ListableDamage,
    DamageBeforeForeign,
];

impl Case {
    fn cache(self) -> Cache {
        if self == ForeignRoot {
            return fixture();
        }
        let file = |name| {
            [
                "entry", "(", "name", name, "node", "(", "type", "regular", "contents", "data",
                ")", ")",
            ]
        };
        let mut tokens = vec!["(", "type", "directory"];
        tokens.extend(file("a"));
        tokens.extend(file("b"));
        tokens.extend(["entry", "(", "name", "d", "node", "(", "type", "directory"]);
        tokens.extend(file("f"));
        tokens.extend([")", ")", ")"]);
        let bytes = nar(&tokens);
        Cache::new(&bytes, &bytes)
    }

    // The node another user owns, relative to the object's root.
    fn foreign(self) -> Option<&'static str> {
        match self {
            ForeignRoot => Some(""),
            ForeignChild | DamageBeforeForeign => Some("b"),
            HiddenForeign | ListableForeign => Some("d/f"),
            HiddenDamage | ListableDamage => None,
        }
    }

    // The mode that hides `d` from a walk by anyone but root.
    fn hidden(self) -> Option<u32> {
        match self {
            HiddenForeign | HiddenDamage => Some(0o000),
            ListableForeign | ListableDamage => Some(0o444),
            _ => None,
        }
    }

    // Damage this user's own nodes, as an edit through a linked prefix would.
    fn damage(self, root: &Path) -> io::Result<()> {
        let edit = |file: &Path| -> io::Result<()> {
            let parent = file.parent().unwrap();
            fs::set_permissions(parent, fs::Permissions::from_mode(0o755))?;
            fs::set_permissions(file, fs::Permissions::from_mode(0o644))?;
            fs::write(file, b"evil")?;
            fs::set_permissions(file, fs::Permissions::from_mode(0o444))
        };
        match self {
            HiddenDamage | ListableDamage => edit(&root.join("d/f")),
            DamageBeforeForeign => edit(&root.join("a")),
            _ => Ok(()),
        }
    }

    // Hide `d` from a walk by anyone but root, or show it again.
    fn hide(self, root: &Path, hidden: bool) -> io::Result<()> {
        let d = root.join("d");
        if let Some(mode) = self.hidden()
            && d.try_exists()?
        {
            let mode = if hidden { mode } else { 0o555 };
            fs::set_permissions(d, fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    }
}

fn as_root() -> bool {
    rustix::process::geteuid().is_root()
}

// Runs where the case's node is replaced by a root-owned file.
#[test]
#[ignore = "run by ownership_decides_before_damage_for_gc_install_and_repair"]
fn foreign_child() -> io::Result<()> {
    let store = PathBuf::from(std::env::var_os(STORE).unwrap());
    let case = std::env::var(CASE).unwrap();
    let case = *CASES.iter().find(|c| format!("{c:?}") == case).unwrap();
    let root = store.join(NAME);
    case.hide(&root, true)?;
    let checked = check(&store, case);
    case.hide(&root, false)?;
    checked
}

// Whether this process can list and search `dir`, regardless of uid:
// root without DAC capabilities cannot.
fn can_examine_hidden(dir: &Path) -> bool {
    let listable = fs::read_dir(dir).is_ok_and(|mut entries| entries.all(|e| e.is_ok()));
    let searchable = match fs::symlink_metadata(dir.join("f")) {
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => false,
        Err(_) => true,
    };
    listable && searchable
}

// Checks a store set up for `case`, with the foreign node in place.
fn check(store: &Path, case: Case) -> io::Result<()> {
    let registry = Registry::open(store)?;
    let cache = case.cache();
    let object = identity(&cache);
    let root = store.join(NAME);
    let hidden_unreadable = case.hidden().is_some() && !can_examine_hidden(&root.join("d"));
    // What the owner walk finds depends on whether this process can list
    // and search a hidden directory (root without DAC capabilities cannot).
    let found = match case {
        _ if hidden_unreadable => Some(RootKind::Unverifiable),
        HiddenDamage | ListableDamage => None,
        _ => Some(RootKind::Foreign),
    };
    // GC keeps and reports the object and finishes the pass. A tree wholly
    // ours that is damaged still fails closed.
    let result = registry.reclaim(&cache.client, 1000, 0, 10, || Ok(vec![]));
    match found {
        Some(kind) => {
            let result = result?;
            let listed = (result.foreign, result.unverifiable);
            let expected = match kind {
                RootKind::Foreign => (vec![ROOT.to_owned()], vec![]),
                _ => (vec![], vec![ROOT.to_owned()]),
            };
            assert_eq!((result.objects, listed), (0, expected), "{case:?}");
            let collected = registry.collect(&cache.client, 1000, 0, 10, || Ok(vec![]))?;
            assert_eq!((collected.objects, collected.kept.len()), (0, 1));
            let kept = &collected.kept[0];
            assert_eq!(kept.store_path, ROOT);
            let why = match kind {
                RootKind::Foreign => "owned by another user",
                _ => "cannot be searched",
            };
            assert!(kept.reason.contains(why), "{case:?}: {}", kept.reason);
            registry.with_candidates(
                &cache.client,
                1000,
                0,
                || Ok(vec![]),
                |plan, _| {
                    assert!(plan.objects[0].reasons.contains(&reason(&object, kind)));
                    Ok(())
                },
            )?;
        }
        None => assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData),
    }
    // Installs and pins refuse it, naming the owner problem first.
    let error = registry
        .install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
        .err()
        .unwrap()
        .to_string();
    match found {
        Some(RootKind::Foreign) => {
            assert!(error.contains("owned by another user"), "{case:?}: {error}");
            assert!(error.contains("chown -R"), "{case:?}: {error}");
        }
        Some(_) => assert!(error.contains("cannot be searched"), "{case:?}: {error}"),
        None => assert!(!error.contains("another user"), "{case:?}: {error}"),
    }
    assert!(registry.pin(&object).is_err());
    // Repair never moves a tree with another user's node, wherever it is.
    // A damaged tree wholly ours is moved, even with a mode that hides it.
    if case.foreign().is_some() {
        let error = registry.repair(&object).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{case:?}");
        assert!(error.to_string().contains("owned by another user"));
        assert!(root.symlink_metadata().is_ok());
    } else {
        assert!(registry.repair(&object)?, "{case:?}");
        assert!(!root.try_exists()?);
    }
    Ok(())
}

#[test]
fn ownership_decides_before_damage_for_gc_install_and_repair() -> io::Result<()> {
    for case in CASES {
        run(case)?;
    }
    Ok(())
}

fn run(case: Case) -> io::Result<()> {
    let tmp = crate::temp::tempdir()?;
    let store = tmp.path().join("store");
    let registry = Registry::initialize(&store)?;
    registry.enable_links()?;
    let cache = case.cache();
    drop(
        registry
            .install(&cache.client, ROOT, |key| Ok(cache.fetch(key)))
            .unwrap(),
    );
    let root = store.join(NAME);
    case.damage(&root)?;
    if case == DamageBeforeForeign {
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
    }
    let Some(foreign) = case.foreign() else {
        case.hide(&root, true)?;
        let checked = check(&store, case);
        case.hide(&root, false)?;
        return checked;
    };
    let node = if foreign.is_empty() {
        root.clone()
    } else {
        root.join(foreign)
    };
    if as_root() {
        // Give the node to nobody, as a restore by that account would.
        std::os::unix::fs::lchown(&node, Some(65534), None)?;
        case.hide(&root, true)?;
        let checked = check(&store, case);
        case.hide(&root, false)?;
        std::os::unix::fs::lchown(&node, Some(0), None)?;
        checked?;
        return given_back(&registry, &cache, case);
    }
    let passwd = Path::new("/etc/passwd");
    if passwd.metadata()?.uid() == rustix::process::geteuid().as_raw() {
        eprintln!("skipped: no file owned by another user");
        return Ok(());
    }
    let bwrap = |args: &[&OsStr]| {
        Command::new("bwrap")
            .args(["--dev-bind", "/", "/"])
            .args(args)
            .env(STORE, &store)
            .env(CASE, format!("{case:?}"))
            .status()
    };
    if !bwrap(&["--".as_ref(), "true".as_ref()]).is_ok_and(|s| s.success()) {
        eprintln!("skipped: bwrap cannot create a mount namespace here");
        return Ok(());
    }
    let test = module_path!().split_once("::").unwrap().1;
    let exe = std::env::current_exe()?;
    let status = bwrap(&[
        "--ro-bind".as_ref(),
        passwd.as_os_str(),
        node.as_os_str(),
        "--".as_ref(),
        exe.as_os_str(),
        "--exact".as_ref(),
        format!("{test}::foreign_child").as_ref(),
        "--ignored".as_ref(),
        "--quiet".as_ref(),
    ])?;
    case.hide(&root, false)?;
    assert!(status.success(), "{case:?}");
    given_back(&registry, &cache, case)
}

// Given back to this user, the object is an ordinary tree again: removed
// as a candidate, or repaired if it was damaged.
fn given_back(registry: &Registry, cache: &Cache, case: Case) -> io::Result<()> {
    if case == DamageBeforeForeign {
        assert!(registry.repair(&identity(cache))?);
        return Ok(());
    }
    let result = registry.reclaim(&cache.client, 2000, 0, 10, || Ok(vec![]))?;
    assert_eq!((result.objects, result.foreign.len()), (1, 0), "{case:?}");
    Ok(())
}
