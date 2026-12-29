//! Relocation adds a link to a package with the compiled files of Racket. The copy still
//! passes every check that compares it with the original.
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod cache;

use cache::{Cache, remove_prefix};
use jdix_lib::nix::{Report, gc::Registry};
use std::error::Error;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const ROOT: &str = "/nix/store/11111111111111111111111111111111-racket-9.3";
const COMPILED: &str = "share/racket/collects/demo/compiled/main_rkt.zo";
const SAME: &str = "share/racket/collects/demo/same.rkt";

enum Node {
    File(String),
    Directory(Vec<(String, Node)>),
}

/// `node` at `path`.
fn at(path: &str, node: Node) -> (String, Node) {
    let (first, rest) = path.split_once('/').unwrap_or((path, ""));
    let node = match rest {
        "" => node,
        rest => Node::Directory(vec![at(rest, node)]),
    };
    (first.into(), node)
}

fn write(node: &Node, nar: &mut Vec<u8>) {
    fn tokens(nar: &mut Vec<u8>, tokens: &[&str]) {
        for token in tokens {
            nar.extend((token.len() as u64).to_le_bytes());
            nar.extend(token.as_bytes());
            nar.resize(nar.len().next_multiple_of(8), 0);
        }
    }
    match node {
        Node::File(text) => tokens(nar, &["(", "type", "regular", "contents", text, ")"]),
        Node::Directory(entries) => {
            tokens(nar, &["(", "type", "directory"]);
            for (name, node) in entries {
                tokens(nar, &["entry", "(", "name", name, "node"]);
                write(node, nar);
                tokens(nar, &[")"]);
            }
            tokens(nar, &[")"]);
        }
    }
}

/// The layout of nixpkgs' `racket`: the compiled files are below the path of their source.
fn nar() -> Vec<u8> {
    let config = format!("(\"{ROOT}/lib/racket/compiled\")\n");
    let root = Node::Directory(vec![
        at("etc/racket/config.rktd", Node::File(config)),
        at(
            &format!("lib/racket/compiled{ROOT}/{COMPILED}"),
            Node::File(format!("zo {ROOT}\n")),
        ),
        at(SAME, Node::File("(define x 1)\n".into())),
    ]);
    let mut nar = Vec::new();
    nar.extend(13u64.to_le_bytes());
    nar.extend(b"nix-archive-1\0\0\0");
    write(&root, &mut nar);
    nar
}

fn private() -> Result<(tempfile::TempDir, PathBuf), Box<dyn Error>> {
    let dir = tempfile::Builder::new()
        .prefix("p")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(Path::new("/tmp").canonicalize()?)?;
    let path = dir.path().canonicalize()?;
    Ok((dir, path))
}

/// Racket finds the compiled file at the new path.
fn check(report: &Report, prefix: &Path) {
    let root = &report.objects[0].path;
    let compiled = root.join("lib/racket/compiled");
    let file = compiled
        .join(root.strip_prefix("/").unwrap())
        .join(COMPILED);
    let text = format!("zo {}\n", root.display());
    assert_eq!(fs::read_to_string(file).unwrap(), text);
    report.verify_at(prefix).unwrap();
}

fn install_use_and_remove(linked: bool) -> Result<(), Box<dyn Error>> {
    let (_dir, parent) = private()?;
    let store = parent.join("store");
    let registry = Registry::initialize(&store)?;
    if linked {
        registry.enable_links()?;
    }
    let cache = Cache::new(ROOT, nar());
    let install = |name: &str| -> Result<Report, String> {
        let prefix = parent.join(name);
        let report = cache.install(&registry, &store, &prefix)?;
        check(&report, &prefix);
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
    let config = first.objects[0].path.join("etc/racket/config.rktd");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o644))?;
    fs::write(&config, "damaged")?;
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
    assert_eq!(text, "(define x 1)\n");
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

#[test]
fn a_package_with_an_added_link_installs() -> Result<(), Box<dyn Error>> {
    install_use_and_remove(false)
}

#[cfg(target_os = "linux")]
#[test]
fn a_package_with_an_added_link_installs_with_hard_links() -> Result<(), Box<dyn Error>> {
    install_use_and_remove(true)
}
