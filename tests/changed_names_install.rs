//! Relocation adds, renames or leaves out files in some packages. Their copies still pass
//! every check that compares them with the original.
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod cache;

use cache::{Cache, remove_prefix};
use jdix_lib::nix::{Report, gc::Registry};
use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const ROOT: &str = "/nix/store/11111111111111111111111111111111-package";
/// Files that every package here has: one that relocation changes and one that it doesn't.
const CHANGED: &str = "share/changed";
const SAME: &str = "share/same";

enum Node {
    File(Vec<u8>),
    Directory(BTreeMap<String, Node>),
}

fn write(node: &Node, nar: &mut Vec<u8>) {
    fn tokens(nar: &mut Vec<u8>, tokens: &[&[u8]]) {
        for token in tokens {
            nar.extend((token.len() as u64).to_le_bytes());
            nar.extend(*token);
            nar.resize(nar.len().next_multiple_of(8), 0);
        }
    }
    match node {
        Node::File(bytes) => tokens(nar, &[b"(", b"type", b"regular", b"contents", bytes, b")"]),
        Node::Directory(entries) => {
            tokens(nar, &[b"(", b"type", b"directory"]);
            for (name, node) in entries {
                tokens(nar, &[b"entry", b"(", b"name", name.as_bytes(), b"node"]);
                write(node, nar);
                tokens(nar, &[b")"]);
            }
            tokens(nar, &[b")"]);
        }
    }
}

type Files = Vec<(String, Vec<u8>)>;

fn nar(files: Files) -> Vec<u8> {
    let mut root = Node::Directory(BTreeMap::new());
    for (path, bytes) in files {
        let (dir, name) = path.rsplit_once('/').unwrap();
        let mut at = &mut root;
        for part in dir.split('/') {
            let Node::Directory(entries) = at else {
                panic!("{path}");
            };
            at = (entries.entry(part.into())).or_insert_with(|| Node::Directory(BTreeMap::new()));
        }
        let Node::Directory(entries) = at else {
            panic!("{path}");
        };
        entries.insert(name.into(), Node::File(bytes));
    }
    let mut nar = Vec::new();
    nar.extend(13u64.to_le_bytes());
    nar.extend(b"nix-archive-1\0\0\0");
    write(&root, &mut nar);
    nar
}

/// The layout of nixpkgs' `racket`: the compiled files are below the path of their source.
fn racket() -> Files {
    let file = format!("lib/racket/compiled{ROOT}/share/demo/compiled/main_rkt.zo");
    vec![(file, format!("zo {ROOT}\n").into())]
}

/// Racket finds the compiled file at the new path.
fn check_racket(root: &Path) {
    let compiled = root.join("lib/racket/compiled");
    let below = compiled.join(root.strip_prefix("/").unwrap());
    let text = fs::read_to_string(below.join("share/demo/compiled/main_rkt.zo")).unwrap();
    assert_eq!(text, format!("zo {}\n", root.display()));
}

/// The MD5 of a path in the package names each of these.
const CONTEXT: &str = "share/texmf-var/luatex-cache/context";
const CONFIGURATION: &str = "e0c2129263b952b06fab0578d52e368d";
const TREE: &str = "571d0d10e36d002e6d64a7e85353952a";
const FONTS: &str = "1e51245efb66c04c6ad5a436b8dccd98-x86_64.cache-9";

/// A file database of ConTeXt in a TeX Live environment, as text and compiled.
fn context() -> Files {
    let tree = format!("{ROOT}/share/texmf-var");
    let file = format!("{CONTEXT}/{CONFIGURATION}/trees/{TREE}");
    let text = format!("return {{\n [\"root\"]=\"{tree}\",\n}}");
    let compiled = format!("\x1bLua{tree}\0");
    vec![
        (format!("{file}.lua"), text.into()),
        (format!("{file}.luc"), compiled.into()),
    ]
}

/// The only entry of `dir`.
fn only(dir: &Path) -> String {
    let names: Vec<_> = (dir.read_dir().unwrap())
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    let [name] = &names[..] else {
        panic!("{names:?}");
    };
    name.clone()
}

/// Both names are new, and the compiled table is gone.
fn check_context(root: &Path) {
    let context = root.join(CONTEXT);
    let configuration = only(&context);
    assert_ne!(configuration, CONFIGURATION);
    let trees = context.join(configuration).join("trees");
    let text = only(&trees);
    assert!(text.ends_with(".lua") && !text.starts_with(TREE), "{text}");
    let text = fs::read_to_string(trees.join(text)).unwrap();
    assert!(text.contains(root.to_str().unwrap()), "{text}");
}

/// A Fontconfig cache of a directory without fonts.
fn fontconfig() -> Files {
    let dir = format!("{ROOT}/share/fonts\0");
    let len = dir.len().next_multiple_of(8);
    let mut bytes = vec![0; 64];
    bytes.extend(dir.as_bytes());
    bytes.resize(64 + len, 0);
    let set = bytes.len() as u64;
    bytes.extend([0; 16]);
    let numbers = [
        (0, 0xfc02_fc04 | 9 << 32),
        (8, bytes.len() as u64),
        (16, 64),
        (24, set),
        (40, set),
    ];
    for (at, number) in numbers {
        bytes[at..at + 8].copy_from_slice(&u64::to_le_bytes(number));
    }
    vec![(format!("cache/{FONTS}"), bytes)]
}

fn check_fontconfig(root: &Path) {
    let name = only(&root.join("cache"));
    assert!(name.ends_with("-x86_64.cache-9") && name != FONTS, "{name}");
}

fn private() -> Result<(tempfile::TempDir, PathBuf), Box<dyn Error>> {
    let dir = tempfile::Builder::new()
        .prefix("p")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(Path::new("/tmp").canonicalize()?)?;
    let path = dir.path().canonicalize()?;
    Ok((dir, path))
}

fn install_use_and_remove(
    linked: bool,
    mut files: Files,
    check: fn(&Path),
) -> Result<(), Box<dyn Error>> {
    files.push((CHANGED.into(), ROOT.into()));
    files.push((SAME.into(), b"same".into()));
    let (_dir, parent) = private()?;
    let store = parent.join("store");
    let registry = Registry::initialize(&store)?;
    if linked {
        registry.enable_links()?;
    }
    let cache = Cache::new(ROOT, nar(files));
    let install = |name: &str| -> Result<Report, String> {
        let prefix = parent.join(name);
        let report = cache.install(&registry, &store, &prefix)?;
        check(&report.objects[0].path);
        report.verify_at(&prefix).map_err(|e| e.to_string())?;
        Ok(report)
    };
    let gc = |now| {
        registry
            .reclaim(&cache.client, now, 0, 10, || Ok(vec![]))
            .map(|r| r.objects)
    };

    // A first install, another one beside it, and the first one again.
    let first = install("a")?;
    install("b")?;
    remove_prefix(&parent.join("a"))?;
    assert_eq!(install("a")?, first);

    // A changed file of the copy is a difference, and another install makes it again.
    let changed = first.objects[0].path.join(CHANGED);
    fs::set_permissions(&changed, fs::Permissions::from_mode(0o644))?;
    fs::write(&changed, "damaged")?;
    assert!(first.verify_at(&parent.join("a")).is_err());
    remove_prefix(&parent.join("a"))?;
    assert_eq!(install("a")?, first);

    // So is one of the store, which only a store with links can repair.
    let object = store.join(&ROOT["/nix/store/".len()..]);
    if linked {
        let damaged = object.join(SAME);
        fs::set_permissions(&damaged, fs::Permissions::from_mode(0o644))?;
        fs::write(&damaged, "damaged")?;
        let objects = registry.objects(&cache.client)?;
        assert_eq!(objects.len(), 1);
        assert!(registry.repair(&objects[0])?);
    }
    let report = install("c")?;
    let text = fs::read_to_string(report.objects[0].path.join(SAME))?;
    assert_eq!(text, "same");
    #[cfg(target_os = "linux")]
    if linked {
        use std::os::unix::fs::MetadataExt;
        let [original, copy] = [&object, &report.objects[0].path].map(|root| root.join(SAME));
        let (original, copy) = (original.metadata()?, copy.metadata()?);
        let links = (original.dev(), original.ino()) == (copy.dev(), copy.ino());
        assert!(links || !cache::links_expected(&parent));
    }

    for name in ["a", "b", "c"] {
        remove_prefix(&parent.join(name))?;
    }
    assert_eq!(gc(1)?, 1);
    assert!(!object.try_exists()?);
    // Nothing is left that stops a new install.
    install("a")?;
    // The folder can't be removed with read-only folders in it.
    remove_prefix(&parent.join("a"))?;
    remove_prefix(&store)?;
    Ok(())
}

fn on_every_store(files: fn() -> Files, check: fn(&Path)) -> Result<(), Box<dyn Error>> {
    if cfg!(target_os = "linux") {
        install_use_and_remove(true, files(), check)?;
    }
    install_use_and_remove(false, files(), check)
}

#[test]
fn racket_with_an_added_link_installs() -> Result<(), Box<dyn Error>> {
    on_every_store(racket, check_racket)
}

#[test]
fn context_with_renamed_databases_installs() -> Result<(), Box<dyn Error>> {
    on_every_store(context, check_context)
}

#[test]
fn renamed_fontconfig_caches_install() -> Result<(), Box<dyn Error>> {
    on_every_store(fontconfig, check_fontconfig)
}
