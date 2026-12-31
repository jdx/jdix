//! Links into a dependency that lead to links there.
use super::*;
use crate::gc::Registry;
use std::collections::BTreeSet;

const A: &str = "11111111111111111111111111111111-a";
const B: &str = "22222222222222222222222222222222-b";
const C: &str = "33333333333333333333333333333333-c";

/// Files and links, and links that are a whole object, in a store.
fn store_of(entries: &[(String, &str)]) -> crate::temp::TempDir {
    let store = crate::temp::tempdir().unwrap();
    for (path, target) in entries {
        let path = store.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        match *target {
            "" => fs::write(path, "data").unwrap(),
            target => symlink(target, path).unwrap(),
        }
    }
    store
}

/// Check a link to `path` from an object that only refers to [A], which refers
/// to [B] and itself. [B] has no references.
fn check(entries: &[(String, &str)], path: &str) -> io::Result<()> {
    check_in(store_of(entries).path(), path)
}

fn check_in(store: &Path, path: &str) -> io::Result<()> {
    let references = |name: &str, path: &str| match name {
        A => Ok([A, B].contains(&&path[PREFIX.len()..])),
        B => Ok(false),
        _ => Err(super::super::unrecorded(name)),
    };
    nar::Links {
        store,
        dependencies: HashSet::from([A]),
        own: None,
        references: &references,
        max_nodes: crate::nar::MAX_NODES,
        verbatim: false,
        check_root_reference: true,
        fingerprinted: false,
        deferred: None,
        tree_check: None,
    }
    .check_deferred(&BTreeSet::from([path.to_owned()]), store)
}

#[test]
fn a_link_leads_on_only_within_the_references_of_each_dependency() {
    let file = |path: &str| (path.to_owned(), "");
    let up = format!("../../{B}");
    let accepted = [
        // As an absolute link is written, and as a relative one is.
        format!("{up}/bin/x"),
        format!("./{up}/bin/x"),
        format!("{up}/./bin/./x"),
        // A folder, and all of an object.
        format!("{up}/bin"),
        up.clone(),
        format!("../../{A}"),
        // Its own references name it.
        format!("../../{A}/lib/y"),
        "../lib/y".into(),
        "./../lib/y".into(),
        "y".into(),
        "./y".into(),
        "sub/z".into(),
        // Through a folder that is a link itself.
        "folder/z".into(),
        format!("{up}/folder/x"),
        // The folder of the link, but no other way to write it.
        ".".into(),
    ];
    let refused = [
        // Not among the references of the dependency.
        format!("../../{C}/x"),
        format!("../../{C}"),
        format!("./../../{C}/x"),
        // Out of the object or the store, or not in the form of a store link.
        "../..".into(),
        "..".into(),
        "./.".into(),
        "./".into(),
        "../.".into(),
        "sub/.".into(),
        "folder/.".into(),
        "y/.".into(),
        "missing/.".into(),
        "../lib/..".into(),
        "../lib/.".into(),
        "../../../x".into(),
        "../../x".into(),
        format!("../../../store/{B}/bin/x"),
        format!("/nix/store/{B}/bin/x"),
        "/etc/passwd".into(),
        "/dev/null".into(),
        "/etc/environment".into(),
        "../../../../etc/environment".into(),
        // `..` after a name, which could be a link.
        "sub/../y".into(),
        format!("{up}/bin/../bin/x"),
        format!("{up}/../{B}/bin/x"),
        // Odd spellings.
        "y/".into(),
        "sub//z".into(),
        format!("{up}/"),
        format!("{up}/."),
        format!("./{up}"),
        format!("{up}/bin/."),
        // Nothing there, and a file as a folder.
        "missing".into(),
        format!("{up}/bin/missing"),
        "y/z".into(),
        "folder/missing".into(),
        "folder/z/z".into(),
        // `..` would leave the folder that the link leads to.
        "folder/../y".into(),
    ];
    let targets = accepted.iter().map(|t| (t, true));
    for (target, expected) in targets.chain(refused.iter().map(|t| (t, false))) {
        let entries = [
            (format!("{A}/bin/link"), target.as_str()),
            file(&format!("{A}/bin/y")),
            file(&format!("{A}/bin/sub/z")),
            (format!("{A}/bin/folder"), "sub"),
            file(&format!("{A}/lib/y")),
            file(&format!("{B}/bin/x")),
            (format!("{B}/folder"), "bin"),
            file(&format!("{C}/x")),
            file("x"),
        ];
        let result = check(&entries, &format!("{A}/bin/link"));
        assert_eq!(result.is_ok(), expected, "{target}: {result:?}");
    }

    // A link as a folder on the way of the first path.
    let entries = [(format!("{A}/folder"), "bin"), file(&format!("{A}/bin/y"))];
    for (path, expected) in [
        ("folder/y", true),
        ("folder", true),
        ("folder/missing", false),
        ("folder/y/z", false),
    ] {
        let result = check(&entries, &format!("{A}/{path}"));
        assert_eq!(result.is_ok(), expected, "{path}: {result:?}");
    }

    // A file beside the link can have a name in any bytes.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        for (name, expected) in [
            (&b"y\xff"[..], true),
            (b"missing\xff", false),
            (b"./y\xff", false),
        ] {
            let store = store_of(&[file(&format!("{A}/bin/y"))]);
            let bin = store.path().join(A).join("bin");
            fs::write(bin.join(std::ffi::OsStr::from_bytes(b"y\xff")), "data").unwrap();
            symlink(std::ffi::OsStr::from_bytes(name), bin.join("link")).unwrap();
            assert_eq!(
                check_in(store.path(), &format!("{A}/bin/link")).is_ok(),
                expected
            );
        }
    }

    // From the second object, only its own references count, not those of the
    // first.
    for (target, expected) in [("y", true), (&*format!("../../{A}/bin/y"), false)] {
        let to_b = format!("../../{B}/bin/link");
        let entries = [
            (format!("{A}/bin/link"), to_b.as_str()),
            file(&format!("{A}/bin/y")),
            (format!("{B}/bin/link"), target),
            file(&format!("{B}/bin/y")),
        ];
        let result = check(&entries, &format!("{A}/bin/link"));
        assert_eq!(result.is_ok(), expected, "{target}: {result:?}");
    }
}

/// jupyter's kernels and Python environments link to files below a folder that
/// is a link in the dependency. That link has to pass the same checks.
#[test]
fn a_folder_on_the_way_can_be_a_link_within_the_references() {
    for (target, path, expected) in [
        ("real", "folder/sub/x", Ok(())),
        ("./real", "folder/sub/x", Ok(())),
        // On through another folder link, and to a link at the end.
        ("second", "folder/sub/x", Ok(())),
        ("real", "folder/link", Ok(())),
        ("real", "folder/up/x", Ok(())),
        // Into another object, and all of one.
        (&format!("../{B}/lib"), "folder/x", Ok(())),
        (&format!("./../{B}/lib"), "folder/x", Ok(())),
        (&format!("../{B}"), "folder/lib/x", Ok(())),
        (&format!("../{B}"), "folder/missing", Err("No such file")),
        (&format!("../{C}/lib"), "folder/x", Err("unverified object")),
        (&format!("../{C}"), "folder/lib/x", Err("unverified object")),
        ("missing", "folder/x", Err("No such file")),
        (
            "real/sub/x",
            "folder/x",
            Err("invalid dependency directory"),
        ),
        ("folder", "folder/x", Err("in a circle")),
        ("folder/y", "folder/x", Err("more than 17")),
        ("real/../real", "folder/sub/x", Err("unsupported")),
        ("..", "folder/x", Err("unsupported")),
        (
            &format!("../../store/{B}/lib"),
            "folder/x",
            Err("unverified object"),
        ),
        (
            &format!("/nix/store/{B}/lib"),
            "folder/x",
            Err("unsupported"),
        ),
        ("/etc", "folder/passwd", Err("unsupported")),
        ("/dev/null", "folder/x", Err("unsupported")),
    ] {
        let entries = [
            (format!("{A}/folder"), target),
            (format!("{A}/second"), "real"),
            (format!("{A}/real/sub/x"), ""),
            (format!("{A}/real/link"), "sub/x"),
            // From where the link really is, not from the path to it.
            (format!("{A}/real/up"), "../other"),
            (format!("{A}/other/x"), ""),
            (format!("{B}/lib/x"), ""),
            (format!("{C}/lib/x"), ""),
        ];
        let result = check(&entries, &format!("{A}/{path}"));
        match (result, expected) {
            (Ok(()), Ok(())) => {}
            (Err(error), Err(part)) if error.to_string().contains(part) => {}
            (result, _) => panic!("{target}, {path}: {result:?}, not {expected:?}"),
        }
    }
}

/// Apple's SDK links to `include/ncurses` of ncurses, which is a link to `.`.
#[test]
fn a_followed_link_can_be_the_folder_that_it_is_in() {
    let up = format!("../../{B}");
    let deep = |count: usize, end: &str| format!("include/{}{end}", "nc/".repeat(count));
    let cases = [
        ("include/nc".to_owned(), Ok(())),
        ("include/nc/x.h".to_owned(), Ok(())),
        ("include/nc/sub/y.h".to_owned(), Ok(())),
        // At the top it is all of the object.
        ("top".to_owned(), Ok(())),
        ("top/include/nc/x.h".to_owned(), Ok(())),
        // Through other links, also into an object that is referred to.
        ("chain".to_owned(), Ok(())),
        ("chain/x.h".to_owned(), Ok(())),
        ("include/other".to_owned(), Ok(())),
        ("include/other/z.h".to_owned(), Ok(())),
        // What follows still has to exist, below a real folder.
        ("include/nc/missing".to_owned(), Err("No such file")),
        (
            "include/nc/x.h/y".to_owned(),
            Err("invalid dependency directory"),
        ),
        // It doesn't hide a link that is refused on its own.
        ("include/nc/bad/x".to_owned(), Err("unverified object")),
        ("include/nc/parent".to_owned(), Err("unsupported")),
        ("include/nc/self".to_owned(), Err("in a circle")),
        ("include/nc/slash".to_owned(), Err("unsupported")),
        // Each time counts.
        (deep(17, "x.h"), Ok(())),
        (deep(18, "x.h"), Err("more than 17")),
    ];
    let entries = [
        (format!("{A}/include/x.h"), ""),
        (format!("{A}/include/sub/y.h"), ""),
        (format!("{A}/include/nc"), "."),
        (format!("{A}/include/other"), &*format!("{up}/include/nc")),
        (format!("{A}/include/bad"), &*format!("../../{C}/nc")),
        (format!("{A}/include/parent"), ".."),
        (format!("{A}/include/self"), "self"),
        (format!("{A}/include/slash"), "nc/."),
        (format!("{A}/top"), "."),
        (format!("{A}/chain"), "include/nc"),
        (format!("{B}/include/z.h"), ""),
        (format!("{B}/include/nc"), "."),
        (format!("{C}/nc"), "."),
        (format!("{C}/x"), ""),
    ];
    let store = store_of(&entries);
    for (path, expected) in cases {
        match (check_in(store.path(), &format!("{A}/{path}")), expected) {
            (Ok(()), Ok(())) => {}
            (Err(error), Err(part)) if error.to_string().contains(part) => {}
            (result, _) => panic!("{path}: {result:?}, not {expected:?}"),
        }
    }

    // An object can't be such a link itself.
    assert!(check(&[(A.to_owned(), ".")], A).is_err());
    assert!(check(&[(A.to_owned(), ".")], &format!("{A}/x")).is_err());
}

/// The same with signed archives: install, check again and repair.
#[test]
fn a_link_to_a_folder_link_installs_and_repairs_as_signed() {
    let dep = tree("file", ".");
    let install = |target: &str, dep: &[u8], concurrent: bool, store: &Path| {
        let root = tree("bin", target);
        let caches = [
            Cache::signed(ROOT, DEP, &root, &root),
            Cache::signed(DEP, "", dep, dep),
        ];
        let registry = Registry::initialize(store).unwrap();
        registry.enable_links().unwrap();
        let fetch = |key: &str| {
            let mut all = caches.iter();
            let found = all.find(|cache| {
                let name = cache.info.lines().next().unwrap();
                name.contains(&format!("/{}", key.trim_end_matches(".narinfo")))
                    || cache.info.contains(&format!("URL: {key}\n"))
            });
            Ok(found.unwrap().fetch(key))
        };
        let client = &caches[0].client;
        match concurrent {
            false => registry.install(client, ROOT, fetch),
            true => registry.install_concurrent(client, ROOT, 4, fetch),
        }
        .map(|installed| {
            let objects = installed.objects().iter();
            objects.map(|o| o.object.clone()).collect::<Vec<_>>()
        })
    };
    let dep_name = &DEP[PREFIX.len()..];
    for concurrent in [false, true] {
        for (target, stored) in [
            (format!("{DEP}/link"), format!("../{dep_name}/link")),
            (
                format!("../{dep_name}/link"),
                format!("./../{dep_name}/link"),
            ),
            (
                format!("{DEP}/link/file"),
                format!("../{dep_name}/link/file"),
            ),
            // The spelling stays, as in any link.
            (
                format!("{DEP}/link/./file"),
                format!("../{dep_name}/link/./file"),
            ),
        ] {
            let temp = crate::temp::tempdir().unwrap();
            let store = temp.path().canonicalize().unwrap().join("store");
            let objects = install(&target, &dep, concurrent, &store).unwrap();
            let link = store.join(NAME).join("link");
            assert_eq!(fs::read_link(&link).unwrap(), Path::new(&stored));
            assert!(
                link.canonicalize()
                    .unwrap()
                    .starts_with(store.join(dep_name))
            );
            let kept = fs::read_link(store.join(dep_name).join("link")).unwrap();
            assert_eq!(kept, Path::new("."));
            // Again, from the store.
            assert_eq!(install(&target, &dep, concurrent, &store).unwrap(), objects);
            let registry = Registry::initialize(&store).unwrap();
            for object in &objects {
                crate::store::verify_inventory_object(&store, object).unwrap();
                registry.repair(object).unwrap();
                assert!(link.exists());
            }
        }
        for (target, dep) in [
            (format!("{DEP}/link/missing"), &dep),
            (format!("{DEP}/link/file/x"), &dep),
            (format!("{DEP}/link/."), &dep),
            (format!("{DEP}/link"), &tree("file", "./.")),
            (format!("{DEP}/link"), &tree("file", "..")),
            (format!("{DEP}/link/file"), &tree("file", "..")),
            (format!("{DEP}/link"), &tree("file", "file/.")),
        ] {
            let temp = crate::temp::tempdir().unwrap();
            let store = temp.path().canonicalize().unwrap().join("store");
            let result = install(&target, dep, concurrent, &store);
            assert!(result.is_err(), "{target}");
            assert!(!store.join(NAME).exists(), "{target}");
        }
    }
}

#[test]
fn a_chain_of_links_ends_after_seventeen_and_names_the_one_at_fault() {
    let chain = |links: usize| {
        let names: Vec<_> = (0..=links).map(|i| format!("l{i}")).collect();
        let entries: Vec<_> = (0..=links)
            .map(|i| {
                let target = names.get(i + 1).map_or("", String::as_str);
                (format!("{A}/{}", names[i]), target)
            })
            .collect();
        check(&entries, &format!("{A}/l0"))
    };
    for links in [0, 1, 2, 17] {
        chain(links).unwrap();
    }
    let error = chain(18).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("more than 17 symlinks in a row, the next at {PREFIX}{A}/l17")
    );

    // Links that are a whole object count as well.
    let whole = |links: usize| {
        let names: Vec<_> = (0..=links).map(|i| format!("{i:0>32}-o")).collect();
        let mut entries = vec![(A.to_owned(), names[0].as_str())];
        for i in 0..links {
            entries.push((names[i].clone(), names[i + 1].as_str()));
        }
        entries.push((names[links].clone(), ""));
        check(&entries, A)
    };
    whole(16).unwrap();
    assert!(
        whole(17)
            .unwrap_err()
            .to_string()
            .starts_with("more than 17")
    );

    let to_b = format!("../{B}/y");
    let to_a = format!("../{A}/x");
    for (case, entries, at) in [
        ("itself", vec![(format!("{A}/x"), "x")], format!("{A}/x")),
        (
            "two in an object",
            vec![(format!("{A}/x"), "y"), (format!("{A}/y"), "x")],
            format!("{A}/x"),
        ),
        (
            "whole objects",
            vec![(A.to_owned(), B), (B.to_owned(), A)],
            format!("{A}/x"),
        ),
    ] {
        let error = check(&entries, &format!("{A}/x")).unwrap_err().to_string();
        let expected = format!("symlinks go in a circle at {PREFIX}{at}");
        assert_eq!(error, expected, "{case}");
    }
    // Two objects can't refer to each other.
    let entries = [(format!("{A}/x"), &*to_b), (format!("{B}/y"), &*to_a)];
    let error = check(&entries, &format!("{A}/x")).unwrap_err();
    assert!(error.to_string().contains("unverified object"), "{error}");
}

#[test]
fn a_record_of_a_replaced_local_output_gives_no_references() {
    let temp = crate::temp::tempdir().unwrap();
    let store = temp.path().join("store");
    Registry::initialize(&store).unwrap();
    let entry = store.join(A);
    fs::write(&entry, B).unwrap();
    fs::write(store.join(B), "").unwrap();
    let hash = format!("sha256:{}", "0".repeat(52));
    crate::gc::record_local(&store, &format!("{PREFIX}{A}"), (1, &hash), &[]).unwrap();
    let references = || crate::gc::references(&store, A).unwrap();
    assert_eq!(references(), Some(vec![format!("{PREFIX}{B}")]));

    let new = temp.path().join("new");
    fs::write(&new, C).unwrap();
    fs::rename(new, &entry).unwrap();
    assert_eq!(references(), None);
}

const THIRD: &str = "/nix/store/22222222222222222222222222222222-third";

/// [ROOT] links into [DEP], and that link leads on into [THIRD], which only
/// [DEP] refers to.
fn chained(registry: &Registry, concurrent: bool) -> Vec<Object> {
    let third = tree("file", ".");
    let dep = tree("file", &format!("{THIRD}/file"));
    let root = tree("bin", &format!("{DEP}/link"));
    let caches = [
        Cache::signed(ROOT, DEP, &root, &root),
        Cache::signed(DEP, THIRD, &dep, &dep),
        Cache::signed(THIRD, "", &third, &third),
    ];
    let fetch = |key: &str| {
        let mut all = caches.iter();
        let found = all.find(|cache| {
            let name = cache.info.lines().next().unwrap();
            name.contains(&format!("/{}", key.trim_end_matches(".narinfo")))
                || cache.info.contains(&format!("URL: {key}\n"))
        });
        Ok(found.unwrap().fetch(key))
    };
    let client = &caches[0].client;
    let installed = match concurrent {
        false => registry.install(client, ROOT, fetch),
        true => registry.install_concurrent(client, ROOT, 4, fetch),
    };
    let installed = installed.unwrap();
    let objects = installed.objects().iter();
    objects.map(|installed| installed.object.clone()).collect()
}

#[test]
fn a_link_through_a_dependency_installs_and_later_changes_are_noticed() {
    for concurrent in [false, true] {
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().join("store");
        let registry = Registry::initialize(&store).unwrap();
        registry.enable_links().unwrap();
        let objects = chained(&registry, concurrent);
        assert_eq!(fs::read(store.join(NAME).join("link")).unwrap(), b"data");
        // Again, from the store.
        assert_eq!(chained(&registry, concurrent), objects);
        let find = |path: &str| objects.iter().find(|o| o.store_path == path).unwrap();
        let (root, dep) = (find(ROOT), find(DEP));
        let verify = |object| crate::store::verify_inventory_object(&store, object);
        for object in &objects {
            verify(object).unwrap();
        }

        // Without a record, which references the dependency has isn't known.
        // The object that needs them isn't damaged, so repair keeps it.
        let record = store
            .join(".mise-pkg-roots-v1/narinfo-v1")
            .join(format!("{}.narinfo", &DEP[PREFIX.len()..][..32]));
        let kept = temp.path().join("kept");
        fs::rename(&record, &kept).unwrap();
        let text = fs::read_to_string(&kept).unwrap();
        for damaged in [
            None,
            Some("damaged"),
            Some(""),
            Some(&text[..text.len() / 2]),
        ] {
            if let Some(damaged) = damaged {
                fs::write(&record, damaged).unwrap();
                fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();
            }
            for error in [
                verify(root).unwrap_err(),
                registry.repair(root).unwrap_err(),
            ] {
                assert_eq!(error.kind(), io::ErrorKind::Other, "{error}");
                assert!(error.to_string().contains(DEP), "{error}");
            }
            assert!(store.join(NAME).join("bin").exists());
        }
        fs::rename(&kept, &record).unwrap();
        verify(root).unwrap();

        // The link in the middle now leads to another file that is there.
        let folder = store.join(&DEP[PREFIX.len()..]);
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_file(folder.join("link")).unwrap();
        symlink("file", folder.join("link")).unwrap();
        nar::normalize_mtime(&folder.join("link")).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
        nar::normalize_mtime(&folder).unwrap();
        let error = verify(dep).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        for object in &objects {
            let path = store.join(&object.store_path[PREFIX.len()..]);
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
}

/// lvm2 and the .NET SDK have links that name their own package. `a` comes
/// before what it leads to in the archive.
fn own(target: &str) -> Vec<u8> {
    let link = |name, target| {
        ["entry", "(", "name", name, "node", "(", "type", "symlink"]
            .into_iter()
            .chain(["target", target, ")", ")"])
    };
    let file = ["entry", "(", "name", "x", "node", "(", "type", "regular"];
    let file = file.into_iter().chain(["contents", "data", ")", ")"]);
    let folder = ["entry", "(", "name", "lib", "node", "(", "type"];
    let folder = folder.into_iter().chain(["directory"]);
    let tokens = ["(", "type", "directory"]
        .into_iter()
        .chain(link("a", target))
        .chain(folder)
        .chain(link("l", "x"))
        .chain(file)
        .chain([")", ")"])
        .chain([")"]);
    nar(&tokens.collect::<Vec<_>>())
}

#[test]
fn a_link_can_name_its_own_object() {
    let name = &ROOT[PREFIX.len()..];
    let accepted = [
        (format!("{ROOT}/lib/x"), format!("../{name}/lib/x")),
        (format!("{ROOT}/lib"), format!("../{name}/lib")),
        // All of it.
        (ROOT.to_owned(), format!("../{name}")),
        // On through another link.
        (format!("{ROOT}/lib/l"), format!("../{name}/lib/l")),
        // As lvm2 has it.
        (format!("../{name}/lib/x"), format!("./../{name}/lib/x")),
    ];
    for concurrent in [false, true] {
        for (signed, stored) in &accepted {
            let temp = crate::temp::tempdir().unwrap();
            let store = temp.path().canonicalize().unwrap().join("store");
            let registry = Registry::initialize(&store).unwrap();
            let bytes = own(signed);
            let install = |reference| {
                let cache = Cache::signed(ROOT, reference, &bytes, &bytes);
                let fetch = |key: &str| Ok(cache.fetch(key).to_vec());
                let fetch = |key: &str| fetch(key).map(io::Cursor::new);
                match concurrent {
                    false => registry.install(&cache.client, ROOT, fetch),
                    true => registry.install_concurrent(&cache.client, ROOT, 4, fetch),
                }
                .map(|installed| installed.root().clone())
            };
            // Only if the signed references name it.
            let error = format!("{:?}", install("").unwrap_err());
            assert!(error.contains("unverified symlink dependency"), "{error}");
            assert!(!store.join(name).exists());
            let object = install(ROOT).unwrap();
            let link = store.join(name).join("a");
            assert_eq!(fs::read_link(&link).unwrap(), Path::new(stored));
            assert!(link.exists());
            // Again, from the store.
            assert_eq!(install(ROOT).unwrap(), object);
            crate::store::verify_inventory_object(&store, &object).unwrap();
        }
    }

    let refused = [
        format!("{ROOT}/missing"),
        format!("{ROOT}/lib/x/y"),
        format!("{ROOT}/lib/"),
        format!("{ROOT}/lib/."),
        format!("{ROOT}//lib/x"),
        format!("{ROOT}/lib/../lib/x"),
        format!("{ROOT}/../{name}/lib/x"),
        format!("../{name}/missing"),
        format!("../../{name}/lib/x"),
        // Itself.
        format!("{ROOT}/a"),
    ];
    for target in &refused {
        let bytes = own(target);
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().canonicalize().unwrap().join("store");
        let cache = Cache::signed(ROOT, ROOT, &bytes, &bytes);
        assert!(cache.install(&store).is_err(), "{target}");
        assert!(!store.join(name).exists());
    }

    // An object that is only a link to itself.
    for target in [ROOT.to_owned(), format!("{ROOT}/x")] {
        let bytes = nar(&["(", "type", "symlink", "target", &target, ")"]);
        let temp = crate::temp::tempdir().unwrap();
        let store = temp.path().canonicalize().unwrap().join("store");
        let cache = Cache::signed(ROOT, ROOT, &bytes, &bytes);
        assert!(cache.install(&store).is_err(), "{target}");
        assert!(!store.join(name).exists());
    }
}

/// While [A] is staged, its own links are followed in the staged tree and into
/// its references, but nothing else is.
#[test]
fn links_of_a_staged_object_lead_through_itself() {
    let stage = |entries: &[(&str, String)]| {
        let store = store_of(&[(format!("{B}/y"), ""), (format!("{C}/z"), "")]);
        let tree = store.path().join("stage");
        fs::create_dir_all(tree.join("bin")).unwrap();
        fs::write(tree.join("bin/x"), "data").unwrap();
        for (path, target) in entries {
            symlink(target, tree.join(path)).unwrap();
        }
        let links = nar::Links {
            store: store.path(),
            dependencies: HashSet::from([A, B]),
            own: Some(A),
            references: &|name, _| Err(super::super::unrecorded(name)),
            max_nodes: crate::nar::MAX_NODES,
            verbatim: false,
            check_root_reference: true,
            fingerprinted: false,
            deferred: None,
            tree_check: None,
        };
        links.check_deferred(&BTreeSet::from([format!("{A}/bin/l")]), &tree)
    };
    for good in [
        "x".into(),
        format!("../../{A}/bin/x"),
        format!("../../{B}/y"),
    ] {
        stage(&[("bin/l", good)]).unwrap();
    }
    stage(&[
        ("bin/l", format!("../../{A}/bin/m")),
        ("bin/m", format!("../../{B}/y")),
    ])
    .unwrap();
    let own = format!("../../{A}/bin/m/x");
    stage(&[("bin/l", own.clone()), ("bin/m", ".".into())]).unwrap();
    assert!(stage(&[("bin/l", own), ("bin/m", "..".into())]).is_err());
    for bad in [
        format!("../../{C}/z"),
        format!("../../{B}/x"),
        format!("../../{A}/x"),
    ] {
        assert!(stage(&[("bin/l", bad.clone())]).is_err(), "{bad}");
    }
    let circle = [
        ("bin/l", format!("../../{A}/bin/m")),
        ("bin/m", format!("../../{A}/bin/l")),
    ];
    let error = stage(&circle).unwrap_err().to_string();
    assert!(error.contains("circle"), "{error}");
}
