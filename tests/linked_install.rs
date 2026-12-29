//! A store that opts in to hard links: unchanged read-only files of a
//! published prefix share the store's inodes, collection keeps the object
//! while a prefix links it, and an edit through a prefix is repaired.
#![cfg(target_os = "linux")]

mod cache;

use cache::{Cache, remove_prefix};
use jdix_lib::nix::{gc::Registry, install};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::Path;

const ROOT: &str = "/nix/store/11111111111111111111111111111111-linked";
const PLAIN: &[u8] = b"no store paths here";

fn nar() -> Vec<u8> {
    let mut bytes = Vec::new();
    for token in [
        "nix-archive-1",
        "(",
        "type",
        "directory",
        "entry",
        "(",
        "name",
        "plain",
        "node",
        "(",
        "type",
        "regular",
        "executable",
        "",
        "contents",
        std::str::from_utf8(PLAIN).unwrap(),
        ")",
        ")",
        "entry",
        "(",
        "name",
        "self",
        "node",
        "(",
        "type",
        "regular",
        "contents",
        ROOT,
        ")",
        ")",
        ")",
    ] {
        bytes.extend((token.len() as u64).to_le_bytes());
        bytes.extend(token.as_bytes());
        bytes.resize(bytes.len().next_multiple_of(8), 0);
    }
    bytes
}

// Filesystems known to lack reflinks, where unchanged files must be linked.
fn links_expected(path: &Path) -> bool {
    const EXT4: u64 = 0xEF53;
    const TMPFS: u64 = 0x0102_1994;
    let kind = rustix::fs::statfs(path).unwrap().f_type as u64;
    matches!(kind, EXT4 | TMPFS)
}

#[test]
fn linked_prefixes_keep_their_object_and_damage_is_repaired()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::Builder::new()
        .prefix("p")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(Path::new("/tmp").canonicalize()?)?;
    let parent = dir.path();
    let store = parent.join("store");
    let registry = Registry::initialize(&store)?;
    registry.enable_links()?;
    let cache = Cache::new(ROOT, nar());
    let gc = |now| {
        registry
            .reclaim(&cache.client, now, 0, 10, || Ok(vec![]))
            .map(|r| r.objects)
    };

    let prefix = parent.join("a");
    let report = cache.install(&registry, &store, &prefix)?;
    let object = store.join(&ROOT["/nix/store/".len()..]);
    let published = &report.objects[0].path;
    let (source, linked) = (
        object.join("plain").metadata()?,
        published.join("plain").metadata()?,
    );
    assert_eq!(fs::read(published.join("plain"))?, PLAIN);
    // Any filesystem without reflinks may link. These two always do.
    let links = (source.dev(), source.ino()) == (linked.dev(), linked.ino());
    assert!(links || !links_expected(parent));
    assert_eq!(linked.nlink(), if links { 2 } else { 1 });
    // The rewritten file is the prefix's own.
    assert_eq!(published.join("self").metadata()?.nlink(), 1);
    assert_ne!(fs::read(published.join("self"))?, ROOT.as_bytes());

    // Nothing but the prefix's links retains the object.
    assert_eq!(gc(1)?, if links { 0 } else { 1 });
    if !links {
        return Ok(());
    }
    // A second prefix reuses and relinks the verified object.
    cache.install(&registry, &store, &parent.join("b"))?;
    assert_eq!(object.join("plain").metadata()?.nlink(), 3);

    // Editing a linked file through a prefix damages the shared object.
    let edited = published.join("plain");
    fs::set_permissions(&edited, fs::Permissions::from_mode(0o755))?;
    fs::write(&edited, b"edited")?;
    let error = cache
        .install(&registry, &store, &parent.join("c"))
        .unwrap_err();
    assert!(error.contains("Registry::repair"), "{error}");
    let objects = registry.objects(&cache.client)?;
    assert!(registry.repair(&objects[0])?);
    // A reinstall fetches a verified copy for new prefixes.
    let report = cache.install(&registry, &store, &parent.join("c"))?;
    assert_eq!(fs::read(report.objects[0].path.join("plain"))?, PLAIN);
    assert!(!registry.repair(&objects[0])?);

    // Removing every prefix that links it lets collection reclaim it.
    for name in ["a", "b", "c"] {
        remove_prefix(&parent.join(name))?;
    }
    assert_eq!(gc(2)?, 1);
    assert!(!object.try_exists()?);
    Ok(())
}

// Linking only saves space. When the registry cannot take the lease or
// the records, the prefix is copied and the install still succeeds.
#[test]
fn an_unusable_registry_falls_back_to_copies() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::Builder::new()
        .prefix("p")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(Path::new("/tmp").canonicalize()?)?;
    let parent = dir.path();
    let store = parent.join("store");
    let registry = Registry::initialize(&store)?;
    registry.enable_links()?;
    let cache = Cache::new(ROOT, nar());
    cache.install(&registry, &store, &parent.join("warm"))?;
    remove_prefix(&parent.join("warm"))?;
    let object = store.join(&ROOT["/nix/store/".len()..]).join("plain");
    let roots = store.join(".mise-pkg-roots-v1");
    let links = roots.join("links-v1");
    let copied = |name: &str| -> Result<(), Box<dyn std::error::Error>> {
        let prefix = parent.join(name);
        fs::DirBuilder::new().mode(0o700).create(&prefix)?;
        let report = install(&cache.client, ROOT, &store, &prefix, |key| cache.fetch(key))?;
        let copy = report.objects[0].path.join("plain");
        assert_eq!(fs::read(&copy)?, PLAIN);
        assert_ne!(copy.metadata()?.ino(), object.metadata()?.ino());
        assert_eq!(object.metadata()?.nlink(), 1);
        Ok(())
    };

    // This holds for root too, which ignores modes. The warm install left
    // an idle lease record for the root. A directory in its place makes
    // the next lease fail, while the store itself reads no lease records.
    let mut squatted = Vec::new();
    for entry in fs::read_dir(&roots)? {
        let path = entry?.path();
        if path
            .file_name()
            .unwrap()
            .as_encoded_bytes()
            .starts_with(b"lease-")
        {
            fs::remove_file(&path)?;
            fs::create_dir(&path)?;
            squatted.push(path);
        }
    }
    assert_eq!(squatted.len(), 1);
    let result = copied("a");
    fs::remove_dir(&squatted[0])?;
    result?;

    // Without root: read-only records, then a read-only registry that
    // cannot take the lease.
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    for (name, directory) in [("b", links), ("c", roots)] {
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o500))?;
        let result = copied(name);
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        result?;
    }
    Ok(())
}
