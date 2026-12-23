//! Synthetic ConTeXt file databases, in the layout of nixpkgs' environments.
use super::*;
use md5::{Digest as _, Md5};
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::io;

const TREES: [&str; 2] = ["share/texmf-var", "share/texmf-config"];

fn store() -> StoreObject {
    StoreObject {
        store_path: format!("/nix/store/{}-texlive-2024-env", "k".repeat(32)),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    }
}

fn md5(path: &str) -> String {
    data_encoding::HEXLOWER.encode(&Md5::digest(path.to_ascii_lowercase()))
}

fn table(root: &str) -> String {
    format!(
        "return {{\n [\"content\"]={{\n  [\"metadata\"]={{\n   [\"path\"]=\"{root}\",\n  }},\n }},\n [\"root\"]=\"{root}\",\n [\"type\"]=\"files\",\n}}"
    )
}

/// A stripped main function of Lua 5.3 without code, with one constant.
fn compiled(root: &str) -> Vec<u8> {
    let mut bytes = b"\x1bLuaS\0\x19\x93\r\n\x1a\n\x04\x08\x04\x08\x08".to_vec();
    bytes.extend(0x5678_i64.to_le_bytes());
    bytes.extend(370.5_f64.to_le_bytes());
    // Upvalues, no source name, lines, parameters, varargs, stack, code.
    bytes.extend([1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 0, 0, 0, 0]);
    bytes.extend([1, 0, 0, 0, 0x14, u8::try_from(root.len() + 1).unwrap()]);
    bytes.extend(root.as_bytes());
    // Upvalues, functions, lines, variables and names of upvalues.
    bytes.extend([0; 20]);
    bytes
}

/// The files of the cache for the environment at `root`, by path in it.
fn cache(root: &str, engine: &str, extension: &str) -> BTreeMap<String, Vec<u8>> {
    let name = md5(&format!("{root}/share/texmf-var/web2c/texmfcnf.lua"));
    let dir = format!("share/texmf-var/{engine}-cache/context/{name}/trees");
    let mut files = BTreeMap::new();
    for tree in TREES {
        let tree = format!("{root}/{tree}");
        let file = format!("{dir}/{}", md5(&tree));
        files.insert(format!("{file}.lua"), table(&tree).into_bytes());
        if !extension.is_empty() {
            files.insert(format!("{file}{extension}"), compiled(&tree));
        }
    }
    files
}

fn write(root: &Path, files: &BTreeMap<String, Vec<u8>>) {
    fs::create_dir_all(root).unwrap();
    for (name, bytes) in files {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
}

fn read(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let name = path.strip_prefix(root).unwrap().to_str().unwrap();
                files.insert(name.to_owned(), fs::read(&path).unwrap());
            }
        }
    }
    files
}

fn relocated(files: &BTreeMap<String, Vec<u8>>) -> io::Result<(Temp, Report)> {
    let (source, prefix, store) = (private(), private(), store());
    write(&input(source.path(), &store), files);
    let objects = std::slice::from_ref(&store);
    let report = relocate(source.path(), prefix.path(), prefix.path(), objects)?;
    report.verify_at(prefix.path())?;
    let again = crate::verify_relocated(source.path(), prefix.path(), objects)?;
    assert_eq!(again, report);
    Ok((prefix, report))
}

#[test]
fn context_databases_get_the_names_of_the_relocated_paths() {
    let source = store().store_path;
    for (engine, extension) in [("luatex", ".luc"), ("luametatex", ".lud")] {
        let (_prefix, report) = relocated(&cache(&source, engine, extension)).unwrap();
        let root = &report.objects[0].path;
        // Only the text of each table is left.
        assert_eq!(read(root), cache(root.to_str().unwrap(), engine, ""));
    }
    // LuaJIT's tables have another signature.
    let mut files = cache(&source, "luajittex", ".lub");
    for (name, bytes) in &mut files {
        if name.ends_with(".lub") {
            bytes.splice(..4, *b"\x1bLJ\x02");
        }
    }
    let (_prefix, report) = relocated(&files).unwrap();
    let root = &report.objects[0].path;
    assert_eq!(read(root), cache(root.to_str().unwrap(), "luajittex", ""));
}

#[test]
fn context_caches_of_the_older_configuration_are_renamed() {
    let older = |root: &str, extension: &str| -> BTreeMap<_, _> {
        let name = |tree| md5(&format!("{root}/share/{tree}/web2c/texmfcnf.lua"));
        let (new, old) = (name("texmf-var"), name("texmf"));
        let files = cache(root, "luatex", extension).into_iter();
        files.map(|(n, b)| (n.replace(&new, &old), b)).collect()
    };
    let (_prefix, report) = relocated(&older(&store().store_path, ".luc")).unwrap();
    let root = &report.objects[0].path;
    assert_eq!(read(root), older(root.to_str().unwrap(), ""));
}

#[test]
fn context_databases_relocated_before_keep_their_names() {
    // No compiled table has a reference, so 1.2.0 accepted these.
    let source = store().store_path;
    let mut files = cache(&source, "luatex", "");
    let extra = files.keys().next().unwrap().replace(".lua", ".luc");
    files.insert(extra, compiled("/usr/share/texmf"));
    let (_prefix, report) = relocated(&files).unwrap();
    let copy = read(&report.objects[0].path);
    assert!(copy.keys().eq(files.keys()));
}

#[test]
fn renaming_the_store_keeps_context_databases() {
    let (source, output, store) = (private(), private(), store());
    let files = cache(&store.store_path, "luatex", ".luc");
    let tree = input(source.path(), &store);
    write(&tree, &files);
    let target = output.path().join("nix/store");
    let paths = Paths::store(Path::new("/tmp/store"), std::slice::from_ref(&store)).unwrap();
    fs::create_dir_all(&target).unwrap();
    let copy = target.join("copy");
    let state = &mut crate::tree::CopyState::default();
    crate::tree::copy(&tree, &copy, &paths, &store.store_path, state).unwrap();
    let copy = read(&copy);
    assert!(copy.keys().eq(files.keys()));
    let old = memchr::memmem::Finder::new("/nix/store/");
    assert!(copy.values().all(|bytes| old.find(bytes).is_none()));
}

#[test]
fn context_databases_that_do_not_add_up_are_refused() {
    let source = store().store_path;
    let refused = |files: &BTreeMap<String, Vec<u8>>, message: &str| {
        let error = relocated(files).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(error.to_string().contains(message), "{error}");
    };
    let files = cache(&source, "luatex", ".luc");
    let edit = |change: &dyn Fn(String, Vec<u8>) -> Option<(String, Vec<u8>)>| {
        let files = files.clone().into_iter();
        files.filter_map(|(n, b)| change(n, b)).collect()
    };
    let configuration = md5(&format!("{source}/share/texmf-var/web2c/texmfcnf.lua"));
    let other = "0".repeat(32);
    refused(
        &edit(&|name, bytes| Some((name.replace(&configuration, &other), bytes))),
        "ConTeXt cache of another configuration",
    );
    let tree = md5(&format!("{source}/{}", TREES[0]));
    refused(
        &edit(&|name, bytes| Some((name.replace(&tree, &other), bytes))),
        "ConTeXt file database of another tree",
    );
    // Compiled tables without their text, elsewhere or of another kind.
    let binary = "store reference in an unsupported binary format";
    refused(
        &edit(&|name, bytes| name.ends_with(".luc").then_some((name, bytes))),
        binary,
    );
    refused(
        &edit(&|name, bytes| Some((name.replace("/context/", "/other/"), bytes))),
        binary,
    );
    refused(
        &edit(&|name, mut bytes| {
            if name.contains(&tree) && name.ends_with(".luc") {
                bytes[1] = b'M';
            }
            Some((name, bytes))
        }),
        binary,
    );
}

/// The MD5 of the tree's path ignores case, so it still fits then.
#[test]
fn context_databases_of_a_tree_in_another_case_are_refused() {
    let source = store().store_path;
    let files = cache(&source, "luatex", ".luc");
    let tree = format!("{source}/{}", TREES[0]);
    let file = format!("{}.lua", md5(&tree));
    let name = files.keys().find(|name| name.ends_with(&file)).unwrap();
    for (at, letter) in tree.char_indices().filter(|(_, c)| c.is_ascii_lowercase()) {
        let mut other = tree.clone();
        other.replace_range(at..=at, &letter.to_ascii_uppercase().to_string());
        let mut files = files.clone();
        let text = table(&tree).replace(
            &format!("[\"root\"]=\"{tree}\""),
            &format!("[\"root\"]=\"{other}\""),
        );
        files.insert(name.clone(), text.into_bytes());
        let result = relocated(&files);
        if at < source.len() {
            let error = result.err().unwrap_or_else(|| panic!("{other}"));
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            let message = "ConTeXt file database of another tree";
            assert!(error.to_string().contains(message), "{error}");
        } else {
            // The rest of the path stays as it is, so the name fits.
            let (_prefix, report) = result.unwrap();
            let root = &report.objects[0].path;
            let names = cache(root.to_str().unwrap(), "luatex", "");
            assert!(read(root).keys().eq(names.keys()), "{other}");
        }
    }
}

/// Relocates the files with a link, each entry as sealed as in the store so
/// that macOS clones what doesn't change, and a second object that is or has
/// a link to the first.
fn with_link(
    files: &BTreeMap<String, Vec<u8>>,
    at: &str,
    target: &str,
) -> io::Result<(Temp, Temp, Report)> {
    let (source, prefix, store) = (private(), private(), store());
    let other = StoreObject {
        store_path: format!("/nix/store/{}-other", "m".repeat(32)),
        ..store.clone()
    };
    write(&input(source.path(), &store), files);
    let (object, at) = split(at);
    let root = input(source.path(), [&store, &other][object]);
    let link = under(&root, at);
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink(target, link).unwrap();
    let other_root = input(source.path(), &other);
    if other_root.symlink_metadata().is_err() {
        fs::create_dir(&other_root).unwrap();
    }
    for object in [&store, &other] {
        clone::seal_as_store(&input(source.path(), object));
    }
    let objects = [store, other];
    let report = relocate(source.path(), prefix.path(), prefix.path(), &objects)?;
    let again = crate::verify_relocated(source.path(), prefix.path(), &objects).unwrap();
    assert_eq!(again, report);
    Ok((source, prefix, report))
}

/// The object with a link, and the link's place in it.
fn split(at: &str) -> (usize, &str) {
    match at.strip_prefix("other") {
        Some(at) => (1, at.trim_start_matches('/')),
        None => (0, at),
    }
}

/// `join` would add a slash for the root itself.
fn under(root: &Path, at: &str) -> PathBuf {
    match at {
        "" => root.to_owned(),
        at => root.join(at),
    }
}

/// Links to a configuration or a table, by the way they lead there.
fn links(root: &str) -> Vec<(String, String)> {
    let configuration = md5(&format!("{root}/share/texmf-var/web2c/texmfcnf.lua"));
    let table = md5(&format!("{root}/{}", TREES[0]));
    let context = "share/texmf-var/luatex-cache/context";
    let trees = format!("{context}/{configuration}/trees");
    let link = |at: &str, target: &str| (at.to_owned(), target.to_owned());
    vec![
        link(&format!("{context}/latest"), &configuration),
        link(&format!("{trees}/main.lua"), &format!("{table}.lua")),
        link(&format!("{trees}/main.luc"), &format!("./{table}.luc")),
        link("share/links/x", &format!("../../{trees}/{table}.lua")),
        link(
            "share/links/x",
            &format!("{root}/{context}/{configuration}"),
        ),
        link("other/x", &format!("{root}/{trees}/{table}.lua")),
        link("other", &format!("{root}/{trees}")),
    ]
}

#[test]
fn links_to_renamed_names_of_a_context_cache_are_refused() {
    let source = store().store_path;
    let files = cache(&source, "luatex", ".luc");
    for (at, target) in links(&source) {
        let error = with_link(&files, &at, &target).err();
        let error = error.unwrap_or_else(|| panic!("{at} -> {target}"));
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        let message = error.to_string();
        assert!(message.contains("symlink into a ConTeXt cache"), "{error}");
    }
}

#[test]
fn links_to_a_name_through_another_link_are_refused() {
    let source = store().store_path;
    let (source_dir, prefix) = (private(), private());
    let root = input(source_dir.path(), &store());
    write(&root, &cache(&source, "luatex", ".luc"));
    let name = md5(&format!("{source}/share/texmf-var/web2c/texmfcnf.lua"));
    symlink("share/texmf-var/luatex-cache/context", root.join("a")).unwrap();
    symlink(format!("a/{name}/trees"), root.join("b")).unwrap();
    let error = relocate(source_dir.path(), prefix.path(), prefix.path(), &[store()]);
    let error = error.unwrap_err().to_string();
    assert!(
        error.contains("/b: symlink into a ConTeXt cache"),
        "{error}"
    );
}

/// Relocates a cache, an object that is a link to `start`, one that is a link
/// to that, and one with the links `links`, as sealed as in the store. `late`
/// links are only added afterwards, to the source and to the copy, before the
/// relocation is verified.
fn through_link_objects(start: &str, links: &[String], late: &[String]) -> io::Result<()> {
    let (source_dir, prefix, store) = (private(), private(), store());
    let object = |digit: &str, name| StoreObject {
        store_path: format!("/nix/store/{}-{name}", digit.repeat(32)),
        ..store.clone()
    };
    let (one, two, user) = (object("1", "one"), object("2", "two"), object("m", "user"));
    let at = |object: &StoreObject| input(source_dir.path(), object);
    let mut files = cache(&store.store_path, "luatex", ".luc");
    files.insert(format!("share/plain/{}/a", "0".repeat(32)), b"a".to_vec());
    write(&at(&store), &files);
    symlink(format!("{}/{start}", store.store_path), at(&one)).unwrap();
    symlink(&one.store_path, at(&two)).unwrap();
    fs::create_dir(at(&user)).unwrap();
    let add = |dir: &Path, links: &[String]| {
        for (n, target) in links.iter().enumerate() {
            symlink(target, dir.join(format!("link{n}"))).unwrap();
        }
    };
    add(&at(&user), links);
    let objects = [store.clone(), one, two, user.clone()];
    for object in &objects {
        clone::seal_as_store(&at(object));
    }
    let report = relocate(source_dir.path(), prefix.path(), prefix.path(), &objects)?;
    for dir in [&report.objects[3].path, &at(&user)] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
        add(dir, late);
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
    }
    crate::verify_relocated(source_dir.path(), prefix.path(), &objects).map(|_| ())
}

#[test]
fn links_through_objects_that_are_links_are_checked() {
    let source = store().store_path;
    let context = "share/texmf-var/luatex-cache/context";
    let name = md5(&format!("{source}/share/texmf-var/web2c/texmfcnf.lua"));
    let table = md5(&format!("{source}/{}", TREES[0]));
    let [one, two] = [("1", "one"), ("2", "two")]
        .map(|(digit, name)| format!("/nix/store/{}-{name}", digit.repeat(32)));
    let trees = format!("{context}/{name}/trees");
    for (start, target) in [
        (context, format!("{one}/{name}")),
        (context, format!("{two}/{name}")),
        (context, format!("{two}/{name}/trees/cont-en")),
        ("share", format!("{two}/{}", &trees["share/".len()..])),
    ] {
        for late in [false, true] {
            let links = std::slice::from_ref(&target);
            let (links, late) = if late {
                (&[][..], links)
            } else {
                (links, &[][..])
            };
            let error = through_link_objects(start, links, late).err();
            let error = error
                .unwrap_or_else(|| panic!("{start} {target}"))
                .to_string();
            assert!(error.contains("symlink into a ConTeXt cache"), "{error}");
        }
    }
    // The objects that are links are refused if they name the directory.
    let error = through_link_objects(&trees, &[format!("{two}/{table}.lua")], &[]);
    let error = error.unwrap_err().to_string();
    assert!(error.contains("symlink into a ConTeXt cache"), "{error}");
    // Other names of that form are fine, also next to such a cache.
    let other = "0".repeat(32);
    let links = [&one, &two].map(|object| format!("{object}/{other}"));
    through_link_objects("share/plain", &links, &[]).unwrap();
    through_link_objects(context, &[one, two], &[]).unwrap();
}

#[test]
fn verify_relocated_finds_a_link_to_a_former_name() {
    let source = store().store_path;
    let files = cache(&source, "luatex", ".luc");
    let (source_dir, prefix) = (private(), private());
    let root = input(source_dir.path(), &store());
    write(&root, &files);
    let objects = [store()];
    let report = relocate(source_dir.path(), prefix.path(), prefix.path(), &objects).unwrap();
    // As a relocation without the check would have left it.
    let context = "share/texmf-var/luatex-cache/context";
    let name = md5(&format!("{source}/share/texmf-var/web2c/texmfcnf.lua"));
    let copy = report.objects[0].path.join(context);
    fs::set_permissions(&copy, fs::Permissions::from_mode(0o755)).unwrap();
    for dir in [&copy, &root.join(context)] {
        symlink(&name, dir.join("latest")).unwrap();
    }
    fs::set_permissions(&copy, fs::Permissions::from_mode(0o555)).unwrap();
    let error = crate::verify_relocated(source_dir.path(), prefix.path(), &objects).unwrap_err();
    assert!(error.to_string().contains("symlink into a ConTeXt cache"));
}

#[test]
fn links_into_a_context_cache_that_keeps_its_names_are_kept() {
    let source = store().store_path;
    let files = cache(&source, "luatex", "");
    for (at, target) in links(&source) {
        if target.ends_with(".luc") {
            continue;
        }
        let (_source, _prefix, report) = with_link(&files, &at, &target).unwrap();
        let (object, place) = split(&at);
        let link = under(&report.objects[object].path, place);
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert!(link.exists(), "{at} -> {target}");
    }
    // Other packages have files with such names too.
    let name = "0".repeat(32);
    let other = BTreeMap::from([(format!("share/{name}"), b"a".to_vec())]);
    with_link(&other, "share/x", &name).unwrap();
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn fuzz_damaged_context_databases_are_refused_or_named_after_their_tree(
        damage in proptest::collection::vec(
            (any::<prop::sample::Index>(), any::<prop::sample::Index>(), any::<u8>()), 1..4),
        cut in proptest::option::of(any::<prop::sample::Index>()),
    ) {
        let source = store().store_path;
        let mut files = cache(&source, "luatex", ".luc");
        let names: Vec<_> = files.keys().cloned().collect();
        for (file, at, byte) in damage {
            let bytes = files.get_mut(file.get(&names)).unwrap();
            let at = at.index(bytes.len());
            bytes[at] = byte;
        }
        if let Some(cut) = cut {
            let bytes = files.get_mut(&names[0]).unwrap();
            bytes.truncate(cut.index(bytes.len()));
        }
        if let Ok((_prefix, report)) = relocated(&files) {
            let root = &report.objects[0].path;
            let names = cache(root.to_str().unwrap(), "luatex", "");
            let copy = read(root);
            // Damage can leave no compiled table with a reference.
            if !copy.keys().any(|name| name.ends_with(".luc")) {
                prop_assert!(copy.keys().eq(names.keys()));
            }
            let old = memchr::memmem::Finder::new(&source);
            prop_assert!(copy.values().all(|bytes| old.find(bytes).is_none()));
        }
    }
}
