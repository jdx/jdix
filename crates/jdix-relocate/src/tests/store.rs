use super::{fs, support, symlink};
use crate::{Restored, StoreObject, relocate_store, restore_store};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub(super) const TOOL: &str = "/nix/store/0000000000000000000000000000000a-tool";
pub(super) const LIB: &str = "/nix/store/0000000000000000000000000000000b-lib-1.0";
pub(super) const OUT: &str = "/nix/store/0000000000000000000000000000000c-out";

fn object(store_path: &str) -> StoreObject {
    StoreObject {
        store_path: store_path.into(),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    }
}

/// A fresh directory exactly as long as `/nix/store`, like the builder uses.
pub(super) fn store_dir() -> super::Temp {
    tempfile::Builder::new()
        .prefix("")
        .rand_bytes(5)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap()
        .into()
}

pub(super) fn sources(root: &Path) -> Vec<(StoreObject, PathBuf)> {
    let tool = root.join("tool");
    fs::create_dir_all(tool.join("bin")).unwrap();
    fs::write(
        tool.join("bin/run"),
        format!("#!{TOOL}/bin/sh\nexec {LIB}/bin/lib \"$@\" # /nix/store\n"),
    )
    .unwrap();
    fs::set_permissions(tool.join("bin/run"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        tool.join("bin/elf"),
        support::elf(&format!("{LIB}/ld.so"), &format!("{LIB}/lib")),
    )
    .unwrap();
    symlink(format!("{LIB}/lib"), tool.join("lib")).unwrap();
    let lib = root.join("lib");
    fs::create_dir_all(lib.join("lib")).unwrap();
    fs::write(lib.join("lib/data"), "plain\n").unwrap();
    vec![(object(TOOL), tool), (object(LIB), lib)]
}

/// Relocate a closure with this file into `store`, and return its copy.
pub(super) fn relocate_file(
    store: &super::Temp,
    bytes: &[u8],
) -> std::io::Result<(Vec<u8>, crate::Report)> {
    let source = tempfile::tempdir().unwrap();
    let trees = sources(source.path());
    fs::write(trees[1].1.join("file"), bytes).unwrap();
    let report = relocate_store(&trees, store.path())?;
    let copy = store.path().join(&LIB["/nix/store/".len()..]).join("file");
    Ok((fs::read(copy).unwrap(), report))
}

#[test]
fn store_relocation_keeps_names_and_restores_outputs() {
    let source = tempfile::tempdir().unwrap();
    let trees = sources(source.path());
    let store = store_dir();
    let dir = store.path();
    let report = relocate_store(&trees, dir).unwrap();
    let name = |path: &str| path.strip_prefix("/nix/store/").unwrap().to_owned();
    for (object, (expected, _)) in report.objects.iter().zip(&trees) {
        assert_eq!(&object.source, expected);
        assert_eq!(object.path, dir.join(name(&expected.store_path)));
    }
    let local = |path: &str| path.replace("/nix/store", dir.to_str().unwrap());
    let tool = dir.join(name(TOOL));
    assert_eq!(
        fs::read_to_string(tool.join("bin/run")).unwrap(),
        format!(
            "#!{}/bin/sh\nexec {}/bin/lib \"$@\" # /nix/store\n",
            local(TOOL),
            local(LIB)
        )
    );
    assert_eq!(
        fs::read(tool.join("bin/elf")).unwrap(),
        support::elf(
            &format!("{}/ld.so", local(LIB)),
            &format!("{}/lib", local(LIB))
        )
    );
    assert_eq!(
        fs::read_link(tool.join("lib")).unwrap(),
        Path::new(&format!("{}/lib", local(LIB)))
    );
    assert_eq!(report.text_files_changed, 1);
    assert_eq!(report.elf_files_changed, 1);

    // A builder writes an output that mentions inputs, itself and the store.
    let built = dir.join(name(OUT));
    fs::create_dir_all(built.join("bin")).unwrap();
    let script = format!(
        "#!{}/bin/run\n{}/share NIX_STORE={}\n",
        local(TOOL),
        local(OUT),
        dir.display()
    );
    fs::write(built.join("bin/out"), &script).unwrap();
    fs::set_permissions(built.join("bin/out"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        built.join("bin/elf"),
        support::elf(&format!("{}/ld.so", local(LIB)), "$ORIGIN"),
    )
    .unwrap();
    symlink(format!("{}/bin", local(TOOL)), built.join("tools")).unwrap();
    symlink("bin/out", built.join("relative")).unwrap();
    fs::write(built.join("plain"), "no references").unwrap();

    let target = source.path().join("restored");
    #[cfg(target_os = "macos")]
    crate::tree::DEVICE_FLUSHES.with(|n| n.set(0));
    #[cfg(target_os = "linux")]
    crate::tree::sync::SYNCS.with(|n| n.set(0));
    let restored = restore_store(&built, &target, dir, &[]).unwrap();
    // Three files, each only handed to the device, then one cache flush.
    #[cfg(target_os = "macos")]
    assert_eq!(crate::tree::DEVICE_FLUSHES.with(|n| n.get()), 1);
    // One sync for the whole tree, not one per file.
    #[cfg(target_os = "linux")]
    assert_eq!(crate::tree::sync::SYNCS.with(|n| n.get()), 1);
    assert_eq!(
        restored,
        Restored {
            files_changed: 2,
            links_changed: 1,
            macho_files_signed: 0,
        }
    );
    assert_eq!(
        fs::read_to_string(target.join("bin/out")).unwrap(),
        format!("#!{TOOL}/bin/run\n{OUT}/share NIX_STORE=/nix/store\n")
    );
    let mode = fs::metadata(target.join("bin/out")).unwrap().permissions();
    assert_eq!(mode.mode() & 0o777, 0o755);
    assert_eq!(
        fs::read(target.join("bin/elf")).unwrap(),
        support::elf(&format!("{LIB}/ld.so"), "$ORIGIN")
    );
    assert_eq!(
        fs::read_link(target.join("tools")).unwrap(),
        Path::new(&format!("{TOOL}/bin"))
    );
    assert_eq!(
        fs::read_link(target.join("relative")).unwrap(),
        Path::new("bin/out")
    );
    assert_eq!(fs::read(target.join("plain")).unwrap(), b"no references");
    // Never over an existing target.
    assert_eq!(
        restore_store(&built, &target, dir, &[]).unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
}

#[test]
fn store_directories_must_be_private_short_and_empty() {
    let source = tempfile::tempdir().unwrap();
    let trees = sources(source.path());
    let invalid = |dir: &Path| relocate_store(&trees, dir).unwrap_err().kind();

    let long = super::private_prefix(25);
    assert_eq!(invalid(long.path()), ErrorKind::InvalidData);
    let store = store_dir();
    fs::write(store.path().join("x"), "").unwrap();
    assert_eq!(invalid(store.path()), ErrorKind::InvalidData);
    fs::remove_file(store.path().join("x")).unwrap();
    fs::set_permissions(store.path(), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(invalid(store.path()), ErrorKind::InvalidData);

    // Only links that root owns, such as macOS /tmp, may lead elsewhere.
    let target = store_dir();
    let name = store_dir().keep();
    fs::remove_dir(&name).unwrap();
    symlink(target.path(), &name).unwrap();
    // Removed even when an assertion fails.
    struct Link(PathBuf);
    impl Drop for Link {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let link = Link(name);
    // CI may run as root, whose links are trusted.
    if rustix::process::geteuid().is_root() {
        std::os::unix::fs::lchown(&link.0, Some(65534), Some(65534)).unwrap();
    }
    assert_eq!(invalid(&link.0), ErrorKind::InvalidData);
    let short = Path::new("/tmp/x");
    assert_eq!(
        restore_store(short, short, short, &[]).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
}

/// A process the builder left running may swap an output's directory for a
/// link to host files while it is restored. However the walk interleaves
/// with the swaps, it fails or copies what the builder wrote, never the
/// host's files.
#[test]
fn restore_never_follows_entries_swapped_for_links() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let store = store_dir();
    let host = tempfile::tempdir().unwrap();
    fs::write(host.path().join("secret"), "host").unwrap();
    let built = store.path().join(&OUT[11..]);
    fs::create_dir_all(built.join("sub")).unwrap();
    fs::write(built.join("sub/secret"), "build").unwrap();
    symlink(host.path(), built.join("link")).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let swapper = std::thread::spawn({
        let (stop, built) = (stop.clone(), built.clone());
        move || {
            let (sub, parked, link) = (built.join("sub"), built.join("parked"), built.join("link"));
            while !stop.load(Ordering::Relaxed) {
                let _ = fs::rename(&sub, &parked);
                let _ = fs::rename(&link, &sub);
                let _ = fs::rename(&sub, &link);
                let _ = fs::rename(&parked, &sub);
            }
        }
    });
    fn contents(path: &Path, found: &mut Vec<String>) {
        let meta = path.symlink_metadata().unwrap();
        if meta.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                contents(&entry.unwrap().path(), found);
            }
        } else if meta.is_file() {
            found.push(fs::read_to_string(path).unwrap());
        }
    }
    let targets = tempfile::tempdir().unwrap();
    let mut restored = 0;
    for round in 0..500 {
        let target = targets.path().join(round.to_string());
        if restore_store(&built, &target, store.path(), &[]).is_ok() {
            restored += 1;
            let mut found = Vec::new();
            contents(&target, &mut found);
            assert!(!found.iter().any(|text| text == "host"), "{found:?}");
        }
    }
    stop.store(true, Ordering::Relaxed);
    swapper.join().unwrap();
    // The walk raced the swaps rather than only ever failing early.
    assert!(restored > 0);
}

/// As in a NAR, a restored file is executable when its owner may execute
/// it, whatever the other bits say.
#[test]
fn restore_takes_the_owner_execute_bit() {
    let store = store_dir();
    let built = store.path().join(&OUT[11..]);
    fs::create_dir(&built).unwrap();
    for (name, mode) in [("group", 0o641), ("owner", 0o744)] {
        fs::write(built.join(name), "x").unwrap();
        fs::set_permissions(built.join(name), fs::Permissions::from_mode(mode)).unwrap();
    }
    let targets = tempfile::tempdir().unwrap();
    let target = targets.path().join("out");
    restore_store(&built, &target, store.path(), &[]).unwrap();
    let mode = |name: &str| {
        fs::metadata(target.join(name))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!((mode("group"), mode("owner")), (0o644, 0o755));
}

/// Inputs can mention store paths outside their references: nixpkgs'
/// sources name bootstrap tools, and setup files name `.drv` paths. Nix
/// leaves them dangling in its sandbox. The store directory moves them too,
/// so they stay dangling, and restoring an output maps them back.
#[test]
fn store_relocation_moves_mentions_outside_the_closure() {
    const BOOTSTRAP: &str = "/nix/store/6jysbyhc43sjvfiyh1bpvi1n3zbz212r-bootstrap-tools";
    const DRV: &str = "/nix/store/0000000000000000000000000000000d-bash-4.4-p23.drv";
    let source = tempfile::tempdir().unwrap();
    let mut trees = sources(source.path());
    let tool = &trees[0].1;
    fs::write(
        tool.join("notes"),
        format!("{BOOTSTRAP}/bin/cctools {DRV}\n{LIB}/lib\n"),
    )
    .unwrap();
    symlink(format!("{BOOTSTRAP}/bin"), tool.join("bootstrap")).unwrap();
    let store = store_dir();
    let dir = store.path();
    let local = |path: &str| path.replace("/nix/store", dir.to_str().unwrap());
    relocate_store(&trees, dir).unwrap();
    let relocated = dir.join(&TOOL["/nix/store/".len()..]);
    assert_eq!(
        fs::read_to_string(relocated.join("notes")).unwrap(),
        format!(
            "{}/bin/cctools {}\n{}/lib\n",
            local(BOOTSTRAP),
            local(DRV),
            local(LIB)
        )
    );
    assert_eq!(
        fs::read_link(relocated.join("bootstrap")).unwrap(),
        Path::new(&format!("{}/bin", local(BOOTSTRAP)))
    );
    // Nothing outside the closure is created.
    assert!(!dir.join(&BOOTSTRAP["/nix/store/".len()..]).exists());

    // An output that keeps the mention restores to the original path.
    let built = dir.join(&OUT["/nix/store/".len()..]);
    fs::create_dir_all(&built).unwrap();
    fs::write(built.join("log"), format!("{}/bin/sh\n", local(BOOTSTRAP))).unwrap();
    let target = source.path().join("restored");
    restore_store(&built, &target, dir, &[]).unwrap();
    assert_eq!(
        fs::read_to_string(target.join("log")).unwrap(),
        format!("{BOOTSTRAP}/bin/sh\n")
    );

    // A link to something that is not a store object still fails.
    let store = store_dir();
    trees.truncate(1);
    fs::remove_file(trees[0].1.join("bootstrap")).unwrap();
    symlink("/nix/store/not-an-object", trees[0].1.join("bootstrap")).unwrap();
    let error = relocate_store(&trees, store.path()).unwrap_err();
    assert!(error.to_string().contains("not-an-object"), "{error}");
}

/// Renaming the store directory keeps every offset and length, so files
/// that relocation into a prefix cannot rewrite, such as Python 2 bytecode
/// or other binary data, move unchanged apart from those bytes.
#[test]
fn store_relocation_renames_references_in_any_format() {
    let source = tempfile::tempdir().unwrap();
    let trees = sources(source.path());
    let tool = &trees[0].1;
    // A Python 2.7 header, then marshalled data naming an input.
    let mut pyc = b"\x03\xf3\r\n\0\0\0\0c\0\0\0\0s".to_vec();
    pyc.extend_from_slice(format!("{LIB}/lib\0\0").as_bytes());
    fs::write(tool.join("module.pyc"), &pyc).unwrap();
    // A CPython 3.12 hash-based file is still counted as bytecode.
    let mut pyc3 = b"\xcb\x0d\r\n\x01\0\0\0\0\0\0\0\0\0\0\0\xe3".to_vec();
    pyc3.extend_from_slice(format!("{LIB}/lib\0").as_bytes());
    fs::write(tool.join("module3.pyc"), &pyc3).unwrap();
    // Prefix relocation still refuses it.
    let prefix = super::private_prefix(20);
    let error = crate::relocate_trees(&trees, prefix.path(), prefix.path()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");

    let store = store_dir();
    let dir = store.path();
    let report = relocate_store(&trees, dir).unwrap();
    // Counted with the files that changed, though no format check ran.
    assert_eq!(report.text_files_changed, 1);
    assert_eq!(report.elf_files_changed, 1);
    assert_eq!(report.python_bytecode_changed, 1);
    let relocated = fs::read(dir.join(&TOOL["/nix/store/".len()..]).join("module.pyc")).unwrap();
    let expected = String::from_utf8_lossy(&pyc).replace("/nix/store", dir.to_str().unwrap());
    assert_eq!(relocated.len(), pyc.len());
    assert_eq!(String::from_utf8_lossy(&relocated), expected);
}

/// Python environments (`buildEnv`) link `__pycache__` directories and
/// sources of a dependency object. Prefix relocation accepts the linked
/// `__pycache__` when every cached module's sibling `.py` is absent or
/// resolves to the matching dependency `.py`. Renaming the store directory
/// keeps every name.
#[test]
fn store_relocation_keeps_linked_python_caches() {
    let source = tempfile::tempdir().unwrap();
    let trees = sources(source.path());
    let lib = &trees[1].1;
    fs::create_dir_all(lib.join("lib/py/__pycache__")).unwrap();
    let py_src = format!("PATH = '{LIB}'\n");
    fs::write(lib.join("lib/py/x.py"), &py_src).unwrap();
    fs::write(lib.join("lib/py/absent.py"), &py_src).unwrap();
    fs::write(
        lib.join("lib/py/__pycache__/x.cpython-312.pyc"),
        super::checked_pyc(py_src.as_bytes()),
    )
    .unwrap();
    fs::write(
        lib.join("lib/py/__pycache__/absent.cpython-312.pyc"),
        super::checked_pyc(py_src.as_bytes()),
    )
    .unwrap();
    let tool = &trees[0].1;
    fs::create_dir_all(tool.join("env")).unwrap();
    symlink(
        format!("{LIB}/lib/py/__pycache__"),
        tool.join("env/__pycache__"),
    )
    .unwrap();
    symlink(format!("{LIB}/lib/py/x.py"), tool.join("env/x.py")).unwrap();
    let prefix = super::private_prefix(20);
    let report = crate::relocate_trees(&trees, prefix.path(), prefix.path()).unwrap();
    report.verify_at(prefix.path()).unwrap();
    assert_eq!(
        crate::verify_relocated_trees(&trees, prefix.path()).unwrap(),
        report
    );
    assert_eq!(report.python_source_hashes_changed, 2);
    assert_eq!(
        fs::read_link(report.objects[0].path.join("env/__pycache__")).unwrap(),
        report.objects[1].path.join("lib/py/__pycache__")
    );

    let store = store_dir();
    let dir = store.path();
    relocate_store(&trees, dir).unwrap();
    let env = dir.join(&TOOL["/nix/store/".len()..]).join("env");
    let local = LIB.replace("/nix/store", dir.to_str().unwrap());
    assert_eq!(
        fs::read_link(env.join("__pycache__")).unwrap(),
        Path::new(&format!("{local}/lib/py/__pycache__"))
    );
}

#[test]
fn prefix_relocation_refuses_mismatched_linked_python_caches() {
    let setup = || {
        let source = tempfile::tempdir().unwrap();
        let trees = sources(source.path());
        let lib = &trees[1].1;
        fs::create_dir_all(lib.join("lib/py/__pycache__")).unwrap();
        let py_src = format!("PATH = '{LIB}'\n");
        fs::write(lib.join("lib/py/x.py"), &py_src).unwrap();
        fs::write(lib.join("lib/py/other.py"), "PATH = 'other'\n").unwrap();
        fs::write(
            lib.join("lib/py/__pycache__/x.cpython-312.pyc"),
            super::checked_pyc(py_src.as_bytes()),
        )
        .unwrap();
        let tool = &trees[0].1;
        fs::create_dir_all(tool.join("env")).unwrap();
        symlink(
            format!("{LIB}/lib/py/__pycache__"),
            tool.join("env/__pycache__"),
        )
        .unwrap();
        (source, trees)
    };

    // Real sibling `x.py` in `E` with different content must stay refused.
    {
        let (_source, trees) = setup();
        fs::write(trees[0].1.join("env/x.py"), "PATH = 'tampered'\n").unwrap();
        let prefix = super::private_prefix(20);
        let error = crate::relocate_trees(&trees, prefix.path(), prefix.path()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
        assert!(error.to_string().contains("linked __pycache__"), "{error}");
    }

    // Even byte-identical regular sibling `x.py` in `E` is refused (not linked to `D`).
    {
        let (_source, trees) = setup();
        fs::write(trees[0].1.join("env/x.py"), format!("PATH = '{LIB}'\n")).unwrap();
        let prefix = super::private_prefix(20);
        let error = crate::relocate_trees(&trees, prefix.path(), prefix.path()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
        assert!(error.to_string().contains("linked __pycache__"), "{error}");
    }

    // Sibling `x.py` linking to a different module in `D` is refused.
    {
        let (_source, trees) = setup();
        symlink(
            format!("{LIB}/lib/py/other.py"),
            trees[0].1.join("env/x.py"),
        )
        .unwrap();
        let prefix = super::private_prefix(20);
        let error = crate::relocate_trees(&trees, prefix.path(), prefix.path()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
        assert!(error.to_string().contains("linked __pycache__"), "{error}");
    }

    // Private-store relative dependency link form succeeds when matching.
    {
        let (_source, trees) = setup();
        let lib_name = &LIB["/nix/store/".len()..];
        fs::remove_file(trees[0].1.join("env/__pycache__")).unwrap();
        symlink(
            format!("../../{lib_name}/lib/py/__pycache__"),
            trees[0].1.join("env/__pycache__"),
        )
        .unwrap();
        symlink(
            format!("../../{lib_name}/lib/py/x.py"),
            trees[0].1.join("env/x.py"),
        )
        .unwrap();
        let prefix = super::private_prefix(20);
        let report = crate::relocate_trees(&trees, prefix.path(), prefix.path()).unwrap();
        report.verify_at(prefix.path()).unwrap();
    }
}

/// An environment that merges a package directory of several objects has a
/// real `__pycache__` with one link per cache, as nixpkgs' `buildEnv` makes
/// for a module at the top of `site-packages`.
#[test]
fn prefix_relocation_keeps_caches_linked_one_by_one() {
    const X: &str = "x.cpython-312.opt-1.pyc";
    let setup = |cache: &str, sibling: Option<&str>| {
        let source = tempfile::tempdir().unwrap();
        let trees = sources(source.path());
        let py = trees[1].1.join("lib/py");
        let env = trees[0].1.join("env");
        let text = format!("PATH = '{LIB}'\n");
        fs::create_dir_all(py.join("__pycache__")).unwrap();
        fs::create_dir_all(env.join("__pycache__")).unwrap();
        for stem in ["x", "y"] {
            fs::write(py.join(format!("{stem}.py")), &text).unwrap();
            let name = format!("__pycache__/{stem}.cpython-312.opt-1.pyc");
            fs::write(py.join(name), super::checked_pyc(text.as_bytes())).unwrap();
        }
        let next = |target: &str| target.replace("LIB", LIB);
        symlink(next(cache), env.join("__pycache__").join(X)).unwrap();
        if let Some(sibling) = sibling {
            symlink(next(sibling), env.join("x.py")).unwrap();
        }
        (source, trees)
    };
    let cache = format!("LIB/lib/py/__pycache__/{X}");
    for sibling in [Some("LIB/lib/py/x.py"), None] {
        let (_source, trees) = setup(&cache, sibling);
        let prefix = super::private_prefix(20);
        let report = crate::relocate_trees(&trees, prefix.path(), prefix.path()).unwrap();
        report.verify_at(prefix.path()).unwrap();
        assert_eq!(report.python_source_hashes_changed, 2);
        let env = report.objects[0].path.join("env");
        let read = |path: &Path| fs::read(path).unwrap();
        let text = format!("PATH = '{}'\n", report.objects[1].path.display());
        assert_eq!(
            read(&env.join("__pycache__").join(X)),
            super::checked_pyc(text.as_bytes())
        );
        if sibling.is_some() {
            assert_eq!(read(&env.join("x.py")), text.as_bytes());
        }
    }

    // A cache or source of another module, and a source of its own.
    let other = "LIB/lib/py/__pycache__/y.cpython-312.opt-1.pyc";
    for (cache, sibling) in [
        (cache.as_str(), Some("LIB/lib/py/y.py")),
        (other, Some("LIB/lib/py/x.py")),
        ("LIB/lib/py/x.py", Some("LIB/lib/py/x.py")),
        ("LIB/lib/py/missing.pyc", Some("LIB/lib/py/x.py")),
    ] {
        let (_source, trees) = setup(cache, sibling);
        let prefix = super::private_prefix(20);
        let error = crate::relocate_trees(&trees, prefix.path(), prefix.path()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{cache}: {error}");
        assert!(error.to_string().contains("CPython"), "{cache}: {error}");
    }
    let (_source, trees) = setup(&cache, None);
    fs::write(trees[0].1.join("env/x.py"), format!("PATH = '{LIB}'\n")).unwrap();
    let prefix = super::private_prefix(20);
    let error = crate::relocate_trees(&trees, prefix.path(), prefix.path()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
}

/// Hand out a few bytes at a time, as a pipe or a network file might.
struct Trickle<'a>(&'a [u8]);

impl std::io::Read for Trickle<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let len = buf.len().min(self.0.len()).min(4099);
        buf[..len].copy_from_slice(&self.0[..len]);
        self.0 = &self.0[len..];
        Ok(len)
    }
}

fn rename_stream(data: &[u8], paths: &crate::paths::Paths) -> (Vec<u8>, crate::tree::Renamed) {
    use sha2::Digest;
    let mut out = Vec::new();
    let mut hash = sha2::Sha256::new();
    let renamed =
        crate::tree::rename_stream(&mut Trickle(data), &mut out, &mut hash, paths).unwrap();
    assert_eq!(
        <[u8; 32]>::from(hash.finalize()),
        <[u8; 32]>::from(sha2::Sha256::digest(&out))
    );
    assert_eq!(renamed.len, data.len() as u64);
    (out, renamed)
}

#[test]
fn store_renaming_streams_references_across_chunk_boundaries() {
    use crate::tree::CHUNK;
    let paths = crate::paths::Paths::store(Path::new("/tmp/abcde"), &[object(LIB)]).unwrap();
    // The shortest reference the renaming recognizes: a hash part, a dash
    // and one name byte. Name bytes follow it here, so it runs on.
    let reference = &LIB[..LIB.len() - "lib-1.0".len() + 1];
    assert_eq!(reference.len(), crate::paths::SHORTEST_REFERENCE);
    let len = 3 * CHUNK;
    let keep = reference.len() - 1;
    for offset in [
        0,
        CHUNK - keep - 1,
        CHUNK - keep,
        CHUNK - 30,
        CHUNK - 11,
        CHUNK - 1,
        CHUNK,
        2 * CHUNK - keep - 4,
        len - reference.len(),
    ] {
        let mut data = vec![b'x'; len];
        data[offset..offset + reference.len()].copy_from_slice(reference.as_bytes());
        let mut expected = data.clone();
        expected[offset..offset + 10].copy_from_slice(b"/tmp/abcde");
        let (out, renamed) = rename_stream(&data, &paths);
        assert!(renamed.changed && renamed.text, "{offset}");
        assert!(out == expected, "{offset}");
    }
    // Shorter mentions never match, even where a chunk ends.
    let mut data = vec![b'x'; 2 * CHUNK];
    for offset in [CHUNK - keep - 1, CHUNK + 100] {
        data[offset..offset + keep].copy_from_slice(&reference.as_bytes()[..keep]);
        data[offset + keep] = b'/';
    }
    let (out, renamed) = rename_stream(&data, &paths);
    assert!(!renamed.changed && out == data);
}

#[test]
fn store_renaming_streams_utf8_split_by_a_chunk() {
    use crate::tree::CHUNK;
    let paths = crate::paths::Paths::store(Path::new("/tmp/abcde"), &[object(LIB)]).unwrap();
    let keep = crate::paths::SHORTEST_REFERENCE - 1;
    // A four-byte character across the first chunk's emitted bytes.
    for split in 1..4 {
        let mut data = vec![b'a'; 2 * CHUNK];
        let at = CHUNK - keep - split;
        data[at..at + 4].copy_from_slice("𝄞".as_bytes());
        let (out, renamed) = rename_stream(&data, &paths);
        assert!(renamed.text && out == data, "{split}");
    }
    for bad in [&b"\0"[..], b"\xff", b"\xf0\x9d"] {
        let mut data = vec![b'a'; 2 * CHUNK];
        let at = 2 * CHUNK - bad.len();
        data[at..].copy_from_slice(bad);
        assert!(!rename_stream(&data, &paths).1.text, "{bad:?}");
    }
}

/// GHC's static libraries exceed the limit for reading a file whole.
/// Renaming the store directory streams them, but not a Mach-O image,
/// which needs the whole file if it has to be signed again.
#[test]
fn store_relocation_streams_files_above_the_input_limit() {
    // Larger than the 1 MiB streaming chunk so the real multi-chunk path runs
    // without copying 512 MiB per case. The 512 MiB bound itself is checked
    // with sparse files in tree::signature_growth_is_bounded_separately_from_input_size.
    const LIMIT: u64 = 2 << 20;
    crate::tree::with_input_limit(LIMIT, || {
        let size = LIMIT + 1;
        let tail = format!("{LIB}/lib");
        let write = |path: &Path, head: &[u8]| {
            let mut file = fs::File::create(path).unwrap();
            std::io::Write::write_all(&mut file, head).unwrap();
            std::os::unix::fs::FileExt::write_all_at(
                &file,
                tail.as_bytes(),
                size - tail.len() as u64,
            )
            .unwrap();
            file.set_len(size).unwrap();
        };
        let source = tempfile::tempdir().unwrap();
        let trees = sources(source.path());
        let archive = trees[1].1.join("lib/libbig.a");
        write(&archive, format!("!<arch>\n{TOOL}/bin\0").as_bytes());
        let store = store_dir();
        let dir = store.path();
        let report = relocate_store(&trees, dir).unwrap();
        assert_eq!(report.archives_changed, 1);
        let copy = dir.join(&LIB["/nix/store/".len()..]).join("lib/libbig.a");
        let mut file = fs::File::open(&copy).unwrap();
        assert_eq!(file.metadata().unwrap().len(), size);
        let local = |path: &str| path.replace("/nix/store", dir.to_str().unwrap());
        let mut head = vec![0; 8 + TOOL.len()];
        std::io::Read::read_exact(&mut file, &mut head).unwrap();
        assert_eq!(head, format!("!<arch>\n{}", local(TOOL)).as_bytes());
        let mut end = vec![0; tail.len()];
        std::os::unix::fs::FileExt::read_exact_at(&file, &mut end, size - tail.len() as u64)
            .unwrap();
        assert_eq!(end, local(&tail).as_bytes());
        drop((file, store));

        fs::remove_file(&archive).unwrap();
        write(&archive, &[0xcf, 0xfa, 0xed, 0xfe]);
        let error = relocate_store(&trees, store_dir().path()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
        assert!(
            error.to_string().contains("libbig.a: Mach-O image exceeds"),
            "{error}"
        );

        // Only a marshal walk delimits CPython strings, so large bytecode fails.
        fs::remove_file(&archive).unwrap();
        write(&archive, &pyc(1, &[])[..17]);
        let error = relocate_store(&trees, store_dir().path()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
        assert!(
            error
                .to_string()
                .contains("libbig.a: CPython bytecode exceeds"),
            "{error}"
        );

        // A streamed tar archive is refused like a small one.
        fs::remove_file(&archive).unwrap();
        write(&archive, &tar_header(false));
        let error = relocate_store(&trees, store_dir().path()).unwrap_err();
        assert!(error.to_string().contains("tar archive"), "{error}");

        // A checked cache of a source too large to hash keeps its hash.
        fs::remove_file(&archive).unwrap();
        let py = trees[1].1.join("lib/py");
        fs::create_dir_all(py.join("__pycache__")).unwrap();
        write(&py.join("x.py"), b"X = 1\n");
        fs::write(py.join("__pycache__/x.cpython-312.pyc"), pyc(3, &[])).unwrap();
        let report = relocate_store(&trees, store_dir().path()).unwrap();
        assert_eq!(report.python_source_hashes_changed, 0);
    });
}

/// A Java class starts with the magic number of a universal Mach-O file,
/// then its version where a universal file has its slice count. Renaming
/// the store directory moves its constant strings like any other bytes, and
/// restoring an output maps them back, with no Mach-O checks or signing.
#[test]
fn store_relocation_renames_java_classes() {
    // A Java 17 class whose constant pool names an input.
    let class = |path: &str| {
        let mut bytes = b"\xca\xfe\xba\xbe\0\0\0\x3d\0\x02\x01".to_vec();
        bytes.extend_from_slice(&(path.len() as u16).to_be_bytes());
        bytes.extend_from_slice(path.as_bytes());
        bytes
    };
    let source = tempfile::tempdir().unwrap();
    let trees = sources(source.path());
    fs::write(trees[0].1.join("Main.class"), class(&format!("{LIB}/lib"))).unwrap();
    let store = store_dir();
    let dir = store.path();
    relocate_store(&trees, dir).unwrap();
    let local = |path: &str| path.replace("/nix/store", dir.to_str().unwrap());
    let copy = dir.join(&TOOL["/nix/store/".len()..]).join("Main.class");
    assert_eq!(
        fs::read(copy).unwrap(),
        class(&local(&format!("{LIB}/lib")))
    );

    let built = dir.join(&OUT["/nix/store/".len()..]);
    fs::create_dir(&built).unwrap();
    fs::write(built.join("Out.class"), class(&local(&format!("{OUT}/x")))).unwrap();
    let target = source.path().join("restored");
    let restored = restore_store(&built, &target, dir, &[]).unwrap();
    assert_eq!(restored.files_changed, 1);
    assert_eq!(restored.macho_files_signed, 0);
    assert_eq!(
        fs::read(target.join("Out.class")).unwrap(),
        class(&format!("{OUT}/x"))
    );
}

/// macOS volumes usually ignore case, so a mention that differs from a
/// closure object only in case would reach that object in the private
/// store, unlike in Nix's. It stays unmapped; other names of the same hash
/// part move with the directory.
#[test]
fn store_relocation_refuses_case_aliases_of_closure_objects() {
    let alias = LIB.replace("lib-1.0", "LIB-1.0");
    // A name byte after the alias, such as a CPython 2.7 marshal tag, makes
    // the scanned name longer than the closure object's.
    for (link, after) in [(false, "/lib\n"), (true, "/lib"), (false, "N")] {
        let source = tempfile::tempdir().unwrap();
        let trees = sources(source.path());
        let tool = &trees[0].1;
        if link {
            symlink(format!("{alias}{after}"), tool.join("alias")).unwrap();
        } else {
            fs::write(tool.join("alias"), format!("{alias}{after}")).unwrap();
        }
        let error = relocate_store(&trees, store_dir().path()).unwrap_err();
        assert!(error.to_string().contains("LIB-1.0"), "{error}");
    }

    let source = tempfile::tempdir().unwrap();
    let trees = sources(source.path());
    fs::write(trees[0].1.join("backup"), format!("{LIB}.orig\n")).unwrap();
    let store = store_dir();
    let dir = store.path();
    relocate_store(&trees, dir).unwrap();
    assert_eq!(
        fs::read_to_string(dir.join(&TOOL["/nix/store/".len()..]).join("backup")).unwrap(),
        format!(
            "{}.orig\n",
            LIB.replace("/nix/store", dir.to_str().unwrap())
        )
    );
}

/// A name cut by a chunk boundary must not decide whether a reference is a
/// case alias of a closure object.
#[test]
fn store_renaming_streams_case_aliases_whole() {
    use crate::tree::CHUNK;
    let paths = crate::paths::Paths::store(Path::new("/tmp/abcde"), &[object(LIB)]).unwrap();
    let stream = |mention: &str, at: usize| {
        let mut data = vec![b' '; 2 * CHUNK];
        data[at..at + mention.len()].copy_from_slice(mention.as_bytes());
        let mut hash = <sha2::Sha256 as sha2::Digest>::new();
        crate::tree::rename_stream(&mut Trickle(&data), &mut Vec::new(), &mut hash, &paths)
    };
    let alias = LIB.replace("lib-1.0", "LIB-1.0");
    // The first chunk ends inside the alias's name.
    for cut in [1, 3, 7] {
        let error = stream(&alias, CHUNK - alias.len() + cut).err().unwrap();
        assert!(error.to_string().contains("LIB-1.0"), "{error}");
    }
    // A longer name, cut right after the part that matches the alias, is
    // refused as well: the bytes after it may not belong to the path. With
    // the object's exact case it is no alias.
    let error = stream(&format!("{alias}-docs"), CHUNK - alias.len())
        .err()
        .unwrap();
    assert!(error.to_string().contains("LIB-1.0-docs"), "{error}");
    stream(&format!("{LIB}-docs"), CHUNK - LIB.len()).unwrap();
}

/// A CPython 3.12 module whose constants are `strings`, each followed by the
/// marshal tag `N` (None), which is also a store name byte.
pub(super) fn pyc(flags: u32, strings: &[&str]) -> Vec<u8> {
    let short = |text: &str| [&[b'z', text.len() as u8], text.as_bytes()].concat();
    let mut data = 3531u16.to_le_bytes().to_vec();
    data.extend_from_slice(b"\r\n");
    data.extend(flags.to_le_bytes());
    data.extend([7; 8]);
    data.push(0xe3);
    data.extend([0; 20]);
    data.extend(b"s\0\0\0\0)");
    data.push(2 * strings.len() as u8);
    for string in strings {
        data.extend(short(string));
        data.push(b'N');
    }
    data.extend(b")\0)\0s\0\0\0\0");
    for text in ["x.py", "<module>", "<module>"] {
        data.extend(short(text));
    }
    data.extend([1, 0, 0, 0]);
    data.extend(b"s\0\0\0\0s\0\0\0\0");
    data
}

/// Marshal strings carry their lengths, so a tag right after one is not part
/// of the name it ends with. Case aliases inside a string are still refused.
#[test]
fn store_renaming_reads_python_strings_whole() {
    let caps = format!("{LIB}n");
    let objects = [object(LIB), object(&caps)];
    let dir = Path::new("/tmp/abcde");
    let paths = crate::paths::Paths::store(dir, &objects).unwrap();
    let mut report = crate::Report::default();
    let mut data = pyc(1, &[LIB]);
    assert!(!crate::binary::rewrite(&mut data, &paths, &mut report).unwrap());
    assert_eq!(data, pyc(1, &[&LIB.replace("/nix/store", "/tmp/abcde")]));
    assert_eq!(report.python_bytecode_changed, 1);

    let mut data = pyc(1, &[LIB, &format!("{LIB}N")]);
    let error = crate::binary::rewrite(&mut data, &paths, &mut report).unwrap_err();
    assert!(error.to_string().contains("lib-1.0N"), "{error}");
}

/// A macOS build restores a reference spelled through `/private` as slashes
/// and the store directory (`restore_store`). Relocating and renaming read
/// the reference after the slashes like any other, in text, in a Mach-O
/// string table (Zig's STABS) and in a Python marshal string.
#[test]
fn references_restored_from_the_canonical_spelling_relocate_and_rename() {
    let objects = [object(LIB)];
    let alias = |path: &str| format!("////////{path}");
    let image = |dylib: &str, rpath: &str, stab: &str| {
        let mut image = support::macho(dylib, rpath);
        image.extend(format!("\0{stab}/lib\0").as_bytes());
        image
    };
    let prefix = crate::paths::Paths::new(Path::new("/Users/test/.p"), &objects).unwrap();
    let store = crate::paths::Paths::store(Path::new("/tmp/abcde"), &objects).unwrap();
    for paths in [prefix, store] {
        let local = paths.by_source[LIB].to_str().unwrap().to_owned();
        let mut report = crate::Report::default();

        let mut text = format!("home = {}/bin\n", alias(LIB)).into_bytes();
        crate::binary::rewrite(&mut text, &paths, &mut report).unwrap();
        assert_eq!(text, format!("home = {}/bin\n", alias(&local)).into_bytes());

        let mut data = image(LIB, &alias(LIB), &alias(LIB));
        crate::binary::rewrite(&mut data, &paths, &mut report).unwrap();
        assert_eq!(data, image(&local, &alias(&local), &alias(&local)));

        let mut data = pyc(1, &[&alias(LIB)]);
        crate::binary::rewrite(&mut data, &paths, &mut report).unwrap();
        assert_eq!(data, pyc(1, &[&alias(&local)]));
        assert_eq!(report.python_bytecode_changed, 1);
    }
}

/// The archive check finds a ZIP64 whose locator is just outside the
/// longest comment, and a tar header whose checksum sums signed bytes.
#[test]
fn store_renaming_finds_archives_at_their_limits() {
    let zip = prefixed_zip64(&[b' '; 0xffff]);
    assert_eq!(crate::binary::archive_in(&zip).unwrap(), Some("ZIP"));
    let mut tar = tar_header(true);
    tar[..5].copy_from_slice(b"caf\xe9\0");
    tar_checksum(&mut tar, true);
    assert_eq!(crate::binary::archive_in(&tar).unwrap(), Some("tar"));
    // A header summed the other way doesn't match.
    let mut damaged = tar.clone();
    damaged[148..155].copy_from_slice(b"0000001");
    assert_eq!(crate::binary::archive_in(&damaged).unwrap(), None);
}

/// A tar whose first name bytes look like a terminfo record's magic is
/// still refused, in the terminfo directory too.
#[test]
fn store_relocation_refuses_tars_that_look_like_terminfo_records() {
    let source = tempfile::tempdir().unwrap();
    let trees = sources(source.path());
    let entries = trees[0].1.join("share/terminfo/x");
    fs::create_dir_all(&entries).unwrap();
    let mut tar = tar_header(true);
    tar[..2].copy_from_slice(&0x011au16.to_le_bytes());
    let link = format!("{LIB}/lib");
    tar[157..157 + link.len()].copy_from_slice(link.as_bytes());
    tar_checksum(&mut tar, false);
    fs::write(entries.join("x"), &tar).unwrap();
    let error = relocate_store(&trees, store_dir().path()).unwrap_err();
    assert!(error.to_string().contains("tar archive"), "{error}");
}

/// A terminfo record may name another object's tabset files, which prefix
/// relocation refuses. Renaming the store directory moves them in place.
#[test]
fn store_relocation_renames_terminfo_paths_of_other_objects() {
    let source = tempfile::tempdir().unwrap();
    let trees = sources(source.path());
    let entries = trees[0].1.join("share/terminfo/x");
    fs::create_dir_all(&entries).unwrap();
    fs::write(entries.join("x"), super::terminfo::record(LIB, false)).unwrap();
    let store = store_dir();
    let dir = store.path();
    let report = relocate_store(&trees, dir).unwrap();
    assert_eq!(report.terminfo_files_changed, 1);
    let local = LIB.replace("/nix/store", dir.to_str().unwrap());
    let copy = dir
        .join(&TOOL["/nix/store/".len()..])
        .join("share/terminfo/x/x");
    assert_eq!(
        fs::read(copy).unwrap(),
        super::terminfo::record(&local, false)
    );
}

/// A checked cache whose source links to another object keeps its hash
/// when renaming the store directory, which keeps the link valid.
#[test]
fn store_relocation_keeps_caches_of_linked_sources() {
    let source = tempfile::tempdir().unwrap();
    let trees = sources(source.path());
    fs::write(trees[0].1.join("x.py"), "X = 1\n").unwrap();
    let py = trees[1].1.join("lib/py");
    fs::create_dir_all(py.join("__pycache__")).unwrap();
    symlink(format!("{TOOL}/x.py"), py.join("x.py")).unwrap();
    let cache = pyc(3, &[TOOL]);
    fs::write(py.join("__pycache__/x.cpython-312.pyc"), &cache).unwrap();
    let store = store_dir();
    let dir = store.path();
    let report = relocate_store(&trees, dir).unwrap();
    assert_eq!(report.python_source_hashes_changed, 0);
    let copy = dir
        .join(&LIB["/nix/store/".len()..])
        .join("lib/py/__pycache__/x.cpython-312.pyc");
    let local = TOOL.replace("/nix/store", dir.to_str().unwrap());
    assert_eq!(fs::read(copy).unwrap(), pyc(3, &[&local]));
}

/// nixpkgs patches some sources after compiling them, such as their
/// shebangs, so cached objects hold stale caches. CPython ignores them, and
/// a renamed store keeps them stale rather than refusing them.
#[test]
fn store_relocation_keeps_stale_caches_stale() {
    let source = tempfile::tempdir().unwrap();
    let trees = sources(source.path());
    let py = trees[1].1.join("lib/py");
    fs::create_dir_all(py.join("__pycache__")).unwrap();
    fs::write(py.join("x.py"), format!("#!{TOOL}/bin/python3\nX = 1\n")).unwrap();
    // The helper records a hash no source has.
    fs::write(py.join("__pycache__/x.cpython-312.pyc"), pyc(3, &[TOOL])).unwrap();
    let store = store_dir();
    let dir = store.path();
    let report = relocate_store(&trees, dir).unwrap();
    assert_eq!(report.python_source_hashes_changed, 0);
    let copy = dir
        .join(&LIB["/nix/store/".len()..])
        .join("lib/py/__pycache__/x.cpython-312.pyc");
    let local = TOOL.replace("/nix/store", dir.to_str().unwrap());
    assert_eq!(fs::read(copy).unwrap(), pyc(3, &[&local]));
}

/// The directory must be spelled plainly, or the joined replacement would
/// not be as long as the reference it replaces.
#[test]
fn store_relocation_requires_a_plain_directory() {
    for dir in ["/tmp/abcd/", "/tmp/./abc", "/tmp//abcd", "tmp/abcdef"] {
        assert_eq!(dir.len(), "/nix/store".len());
        let error = crate::paths::Paths::store(Path::new(dir), &[object(LIB)])
            .err()
            .unwrap();
        assert!(error.to_string().contains("plain"), "{dir}: {error}");
    }
}

/// A tar header with a valid checksum, with or without `ustar` magic.
fn tar_header(ustar: bool) -> Vec<u8> {
    let mut header = vec![0; 512];
    header[..4].copy_from_slice(b"file");
    if ustar {
        header[257..263].copy_from_slice(b"ustar\0");
    }
    tar_checksum(&mut header, false);
    header
}

/// Write a tar header's checksum, summing its bytes as unsigned or signed.
fn tar_checksum(header: &mut [u8], signed: bool) {
    header[148..156].fill(b' ');
    let sum: i64 = if signed {
        header[..512].iter().map(|&b| i64::from(b as i8)).sum()
    } else {
        header[..512].iter().map(|&b| i64::from(b)).sum()
    };
    header[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
}

/// A ZIP behind a script stub, as self-extracting archives are: an entry,
/// its central directory record, and the end record pointing at it.
///
/// A digital signature record, if given, follows the central directory
/// without being counted in its size, or with it.
fn prefixed_zip(signature: Option<bool>) -> Vec<u8> {
    let mut zip = b"#!/bin/sh\nexit 0\n".to_vec();
    zip.extend(b"PK\x03\x04");
    zip.extend([0; 26]);
    let central = zip.len();
    zip.extend(b"PK\x01\x02");
    zip.extend([0; 42]);
    let mut size = (zip.len() - central) as u32;
    if let Some(counted) = signature {
        zip.extend(b"PK\x05\x05\x03\x00sig");
        if counted {
            size += 9;
        }
    }
    zip.extend(b"PK\x05\x06");
    zip.extend([0; 8]);
    zip.extend(size.to_le_bytes());
    zip.extend((central as u32).to_le_bytes());
    zip.extend([0; 2]);
    zip
}

/// A ZIP64 behind a script stub: the ZIP64 end record and its locator sit
/// between the central directory and the end record, whose sizes are all
/// ones.
fn prefixed_zip64(comment: &[u8]) -> Vec<u8> {
    let mut zip = b"#!/bin/sh\nexit 0\n".to_vec();
    zip.extend(b"PK\x03\x04");
    zip.extend([0; 26]);
    zip.extend(b"PK\x01\x02");
    zip.extend([0; 42]);
    let record = zip.len();
    zip.extend(b"PK\x06\x06");
    zip.extend(44u64.to_le_bytes());
    zip.extend([0; 44]);
    zip.extend(b"PK\x06\x07");
    zip.extend([0; 4]);
    zip.extend((record as u64).to_le_bytes());
    zip.extend(1u32.to_le_bytes());
    zip.extend(b"PK\x05\x06");
    zip.extend([0xff; 16]);
    zip.extend((comment.len() as u16).to_le_bytes());
    zip.extend(comment);
    zip
}

/// ZIP and tar archives check their bytes, which a rename would leave
/// stale, so a store mention in one fails at the copy. Without one, they
/// copy unchanged.
#[test]
fn store_relocation_refuses_archives_whose_checksums_would_go_stale() {
    let mut zip = b"PK\x03\x04".to_vec();
    zip.extend([0; 26]);
    let archives = [
        ("ZIP", zip),
        ("ZIP", prefixed_zip(None)),
        ("ZIP", prefixed_zip(Some(false))),
        ("ZIP", prefixed_zip(Some(true))),
        ("ZIP", prefixed_zip64(b"")),
        ("tar", tar_header(true)),
        ("tar", tar_header(false)),
    ];
    for (kind, header) in archives {
        let mut mentioning = header.clone();
        mentioning.extend(format!("{TOOL}/bin/sh\n").as_bytes());
        let source = tempfile::tempdir().unwrap();
        let trees = sources(source.path());
        fs::write(trees[1].1.join("archive"), &mentioning).unwrap();
        let error = relocate_store(&trees, store_dir().path()).unwrap_err();
        assert!(error.to_string().contains(kind), "{kind}: {error}");

        let source = tempfile::tempdir().unwrap();
        let trees = sources(source.path());
        fs::write(trees[1].1.join("archive"), &header).unwrap();
        let store = store_dir();
        relocate_store(&trees, store.path()).unwrap();
        let copy = store
            .path()
            .join(&LIB["/nix/store/".len()..])
            .join("archive");
        assert_eq!(fs::read(copy).unwrap(), header);
    }
}

/// Only 64-bit little-endian and universal Mach-O images are checked and
/// signed again. Another Mach-O image that mentions the store is refused,
/// whether read whole or streamed; one that doesn't copies unchanged.
#[test]
fn store_relocation_refuses_unchecked_mach_o_images() {
    const LIMIT: u64 = 2 << 20;
    crate::tree::with_input_limit(LIMIT, || {
        let streamed = LIMIT as usize + 1;
        for magic in [
            [0xce, 0xfa, 0xed, 0xfe],
            [0xfe, 0xed, 0xfa, 0xce],
            [0xfe, 0xed, 0xfa, 0xcf],
        ] {
            for size in [256, streamed] {
                let mut image = magic.to_vec();
                image.resize(size, 0);
                let source = tempfile::tempdir().unwrap();
                let trees = sources(source.path());
                let path = trees[1].1.join("image");
                fs::write(&path, &image).unwrap();
                let store = store_dir();
                relocate_store(&trees, store.path()).unwrap();
                let copy = store.path().join(&LIB["/nix/store/".len()..]).join("image");
                assert!(fs::read(copy).unwrap() == image, "{magic:x?} {size}");

                let mention = format!("{TOOL}/bin/sh");
                image[32..32 + mention.len()].copy_from_slice(mention.as_bytes());
                fs::write(&path, &image).unwrap();
                let error = relocate_store(&trees, store_dir().path()).unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
                assert!(error.to_string().contains("big-endian Mach-O"), "{error}");
            }
        }
    });
}

/// A streamed file with zsh wordcode magic is renamed only if it holds no
/// store reference, literal or tokenized: its strings and instructions need
/// the whole-file walk.
#[test]
fn store_relocation_refuses_streamed_zsh_wordcode_with_references() {
    const LIMIT: u64 = 2 << 20;
    crate::tree::with_input_limit(LIMIT, || {
        let mut dump = 0x0405_0607_u32.to_le_bytes().to_vec();
        dump.resize(LIMIT as usize + 1, 0);
        let source = tempfile::tempdir().unwrap();
        let trees = sources(source.path());
        let path = trees[1].1.join("big.zwc");
        fs::write(&path, &dump).unwrap();
        let store = store_dir();
        relocate_store(&trees, store.path()).unwrap();
        let copy = store
            .path()
            .join(&LIB["/nix/store/".len()..])
            .join("big.zwc");
        assert!(fs::read(copy).unwrap() == dump);

        // A literal reference, which the stream renames, and one written with
        // zsh's Dash token, which it cannot see, across a read chunk's end.
        let literal = format!("{TOOL}/bin/sh").into_bytes();
        let tokenized: Vec<u8> = literal
            .iter()
            .map(|&b| if b == b'-' { 0x9b } else { b })
            .collect();
        // The same after a mention of the store directory it overlaps, with
        // the mention in one read chunk and the reference in the next.
        let overlapping = [b"/nix/store".as_slice(), &tokenized].concat();
        for (mention, at) in [
            (literal, 64),
            (tokenized, (1 << 20) - 20),
            (overlapping, (1 << 20) - 25),
        ] {
            let mut dump = dump.clone();
            dump[at..at + mention.len()].copy_from_slice(&mention);
            fs::write(&path, &dump).unwrap();
            let error = relocate_store(&trees, store_dir().path()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
            assert!(error.to_string().contains("zsh wordcode"), "{error}");
        }
    });
}

/// The archive check reads the original bytes. A store directory can write
/// `ustar` where a tar header has its magic, or a damaged header's bytes,
/// and neither makes another file an archive.
#[test]
fn store_renaming_finds_archives_in_the_original_bytes() {
    let paths = crate::paths::Paths::store(Path::new("/tmp/ustar"), &[object(LIB)]).unwrap();
    let mut report = crate::Report::default();
    let mut data = format!("{}{LIB}/lib\n", " ".repeat(252)).into_bytes();
    data.resize(600, b' ');
    crate::binary::rewrite(&mut data, &paths, &mut report).unwrap();
    assert_eq!(&data[257..262], b"ustar");
    assert_eq!(report.text_files_changed, 1);
}

/// Only an ASCII directory keeps ASCII-only strings, such as CPython's short
/// ASCII constants, valid.
#[test]
fn store_relocation_requires_an_ascii_directory() {
    let dir = Path::new("/tmp/abc\u{e9}");
    assert_eq!(dir.as_os_str().len(), "/nix/store".len());
    let error = crate::paths::Paths::store(dir, &[object(LIB)])
        .err()
        .unwrap();
    assert!(error.to_string().contains("ASCII"), "{error}");
}

/// Bytecode whose strings were renamed before its stream failed to parse
/// is renamed and counted like any other.
#[test]
fn store_renaming_counts_bytecode_renamed_before_a_parse_failure() {
    let paths = crate::paths::Paths::store(Path::new("/tmp/abcde"), &[object(LIB)]).unwrap();
    let mut report = crate::Report::default();
    let mut data = pyc(1, &[LIB]);
    data.push(b'?');
    assert!(!crate::binary::rewrite(&mut data, &paths, &mut report).unwrap());
    let mut expected = pyc(1, &[&LIB.replace("/nix/store", "/tmp/abcde")]);
    expected.push(b'?');
    assert_eq!(data, expected);
    assert_eq!(report.python_bytecode_changed, 1);
}

#[test]
fn store_relocation_preserves_allowlisted_climbing_symlinks() {
    let source = tempfile::tempdir().unwrap();
    let tool = source.path().join("tool");
    fs::create_dir_all(tool.join("lib/environment.d")).unwrap();
    symlink(
        "../../../../../etc/environment",
        tool.join("lib/environment.d/99-environment.conf"),
    )
    .unwrap();
    symlink(
        "../../../../../../dev/null",
        tool.join("lib/environment.d/masked.conf"),
    )
    .unwrap();
    let trees = vec![(object(TOOL), tool)];

    let store = store_dir();
    let physical_depth = store
        .path()
        .canonicalize()
        .unwrap()
        .components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .count();
    let report = relocate_store(&trees, store.path()).unwrap();
    let env_d = store
        .path()
        .join(&TOOL["/nix/store/".len()..])
        .join("lib/environment.d");
    // Six parents at depth 3 (`extra == 3`) reaches `/` even when `/tmp` is a
    // symlink to `/private/tmp` on macOS (`physical_depth == 3`).
    assert_eq!(
        fs::read_link(env_d.join("masked.conf")).unwrap(),
        Path::new("../../../../../../dev/null")
    );
    // Five parents at depth 3 (`extra == 2`) stays relative when the canonical
    // store has two components (Linux `/tmp/<5>`) and rewrites to the absolute
    // target when a symlinked parent such as macOS `/private/tmp` makes the
    // physical path deeper.
    if physical_depth <= 2 {
        assert_eq!(report.links_changed, 0);
        assert_eq!(
            fs::read_link(env_d.join("99-environment.conf")).unwrap(),
            Path::new("../../../../../etc/environment")
        );
    } else {
        assert_eq!(report.links_changed, 1);
        assert_eq!(
            fs::read_link(env_d.join("99-environment.conf")).unwrap(),
            Path::new("/etc/environment")
        );
    }

    // Check both physical depths directly via `Paths::store_at`.
    let two_deep = crate::paths::Paths::store_at(
        Path::new("/tmp/abcde"),
        Path::new("/tmp/abcde"),
        &[object(TOOL)],
    )
    .unwrap();
    assert_eq!(
        two_deep
            .link(Path::new("../../../../../etc/environment"), 3)
            .unwrap(),
        Path::new("../../../../../etc/environment")
    );
    let macos_physical = crate::paths::Paths::store_at(
        Path::new("/tmp/abcde"),
        Path::new("/private/tmp/abcde"),
        &[object(TOOL)],
    )
    .unwrap();
    assert_eq!(
        macos_physical
            .link(Path::new("../../../../../dev/null"), 3)
            .unwrap(),
        Path::new("/dev/null")
    );
    assert_eq!(
        macos_physical
            .link(Path::new("../../../../../../dev/null"), 3)
            .unwrap(),
        Path::new("../../../../../../dev/null")
    );
    let deeper = crate::paths::Paths::store_at(
        Path::new("/tmp/a/b/c"),
        Path::new("/tmp/a/b/c"),
        &[object(TOOL)],
    )
    .unwrap();
    assert_eq!(
        deeper
            .link(Path::new("../../../../../etc/environment"), 3)
            .unwrap(),
        Path::new("/etc/environment")
    );

    // Disallowed climbing links are still refused in store-rename mode.
    symlink(
        "../../../../../var/lib/secret",
        trees[0].1.join("lib/environment.d/bad.conf"),
    )
    .unwrap();
    let error = relocate_store(&trees, store_dir().path()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
    assert!(
        error.to_string().contains("leaves the Nix store"),
        "{error}"
    );
}

#[test]
fn store_relocation_and_restore_handle_symlink_root_objects() {
    const WRAPPER: &str = "/nix/store/0000000000000000000000000000000d-wrapper";
    let source = tempfile::tempdir().unwrap();
    let mut trees = sources(source.path());
    let wrapper = source.path().join("wrapper");
    symlink(format!("{TOOL}/bin/run"), &wrapper).unwrap();
    trees.push((object(WRAPPER), wrapper));

    let store = store_dir();
    let dir = store.path();
    let report = relocate_store(&trees, dir).unwrap();
    let name = |path: &str| path.strip_prefix("/nix/store/").unwrap().to_owned();
    let local = |path: &str| path.replace("/nix/store", dir.to_str().unwrap());
    assert_eq!(
        fs::read_link(&report.objects[2].path).unwrap(),
        Path::new(&format!("{}/bin/run", local(TOOL)))
    );

    // Built outputs whose root is a symlink (with suffix and whole-object).
    for (suffix, built_name) in [("/bin/run", "built-sub"), ("", "built-whole")] {
        let built = dir.join(built_name);
        symlink(format!("{}{suffix}", local(TOOL)), &built).unwrap();
        let target = source.path().join(built_name);
        let restored = restore_store(&built, &target, dir, &[&name(TOOL)]).unwrap();
        assert_eq!(
            restored,
            Restored {
                files_changed: 0,
                links_changed: 1,
                macho_files_signed: 0,
            }
        );
        assert_eq!(
            fs::read_link(&target).unwrap(),
            Path::new(&format!("{TOOL}{suffix}"))
        );
    }
}

/// Objects of very different sizes that refer to each other.
fn many(root: &Path) -> Vec<(StoreObject, PathBuf)> {
    let path = |n: usize| format!("/nix/store/{n:032}-p{n}");
    #[cfg(target_os = "macos")]
    let signed = {
        let rpath = format!("-Wl,-rpath,{}/lib", path(1));
        super::sign::build(&root.join("signed"), "image", &[&rpath])
    };
    let one = |n: usize| {
        let tree = root.join(n.to_string());
        let next = path((n + 1) % 12);
        fs::create_dir_all(tree.join("bin")).unwrap();
        fs::create_dir_all(tree.join("share/unchanged")).unwrap();
        for file in 0..n * 3 {
            fs::write(tree.join(format!("share/unchanged/{file}")), [7; 100]).unwrap();
            let text = format!("{next}/{file}\n").repeat(n * 100);
            fs::write(tree.join(format!("share/{file}")), text).unwrap();
        }
        let elf = support::elf(&format!("{next}/ld.so"), &format!("{next}/lib"));
        fs::write(tree.join("bin/elf"), elf).unwrap();
        #[cfg(target_os = "macos")]
        for image in 0..3 {
            fs::copy(&signed, tree.join(format!("bin/image{image}"))).unwrap();
        }
        symlink(format!("{next}/bin"), tree.join("next")).unwrap();
        (object(&path(n)), tree)
    };
    (0..12).map(one).collect()
}

/// The same relocation on one thread and on several, at the same path.
fn on_threads(
    trees: &[(StoreObject, PathBuf)],
) -> [(std::io::Result<crate::Report>, super::Temp); 2] {
    let first = store_dir();
    let path = first.path().to_owned();
    let one = relocate_store(trees, &path);
    let kept = path.with_extension("1");
    fs::rename(&path, &kept).unwrap();
    fs::DirBuilder::new().create(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let several = crate::threads::with(4, || relocate_store(trees, &path));
    let other = store_dir();
    fs::remove_dir(other.path()).unwrap();
    fs::rename(&kept, other.path()).unwrap();
    [(one, other), (several, first)]
}

#[test]
fn store_relocation_on_several_threads_makes_the_same_copies() {
    let source = tempfile::tempdir().unwrap();
    let trees = many(source.path());
    let [(one, first), (several, second)] = on_threads(&trees);
    let (one, several) = (one.unwrap(), several.unwrap());
    assert_eq!(one, several);
    assert_eq!(several.elf_files_changed, 12);
    #[cfg(target_os = "macos")]
    assert_eq!(several.macho_files_signed, 36);
    for (object, (expected, _)) in several.objects.iter().zip(&trees) {
        assert_eq!(&object.source, expected);
        let name = object.path.file_name().unwrap();
        for store in [&first, &second] {
            let copy = store.path().join(name);
            assert_eq!(crate::tree::digest(&copy, 0).unwrap(), object.tree_sha256);
            let modes = ["", "bin", "bin/elf", "share"]
                .map(|path| fs::metadata(copy.join(path)).unwrap().permissions().mode() & 0o777);
            // Sealed, whichever thread wrote them.
            assert_eq!(modes, [0o555, 0o555, 0o444, 0o555]);
        }
    }
}

#[test]
fn store_relocation_on_several_threads_reports_the_same_failure() {
    let source = tempfile::tempdir().unwrap();
    let trees = many(source.path());
    // Refused, in objects of any size. The first is among the smallest.
    let mut tar = tar_header(true);
    let link = format!("{LIB}/lib");
    tar[157..157 + link.len()].copy_from_slice(link.as_bytes());
    tar_checksum(&mut tar, false);
    for at in [11, 7, 2] {
        fs::write(trees[at].1.join("refused.tar"), &tar).unwrap();
        for _ in 0..5 {
            let [(one, _first), (several, _second)] = on_threads(&trees);
            let [one, several] = [one, several].map(|result| result.unwrap_err());
            assert_eq!(one.to_string(), several.to_string());
            assert_eq!(one.kind(), several.kind());
            let named = format!("{}: ", trees[at].1.canonicalize().unwrap().display());
            assert!(one.to_string().starts_with(&named), "{one}");
        }
    }
}

/// Every copy is read again, whichever thread wrote it.
#[test]
fn store_relocation_finds_changed_copies() {
    let source = tempfile::tempdir().unwrap();
    let trees = many(source.path());
    let changed = |at: usize, file: &str, change: fn(&Path)| {
        let file = file.to_owned();
        crate::COPIED.set(Some(Box::new(move |copies| {
            // The last object too: the first of the two is reported.
            for at in [at, 11] {
                let file = copies[at].join(&file);
                let parent = file.parent().unwrap();
                fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).unwrap();
                change(&file);
                fs::set_permissions(parent, fs::Permissions::from_mode(0o555)).unwrap();
            }
        })));
        let (results, noted) = jdix_core::checks::watch_all(|| on_threads(&trees));
        crate::COPIED.set(None);
        // The one that is not returned, each time.
        let last = format!("relocation mismatch for {}", trees[11].0.store_path);
        let texts = noted.iter().map(|report| report.text());
        assert_eq!(texts.filter(|text| text.ends_with(&last)).count(), 2);
        for (result, _store) in results {
            let error = result.unwrap_err().to_string();
            let path = &trees[at].0.store_path;
            assert_eq!(error, format!("relocation mismatch for {path}"));
        }
    };
    changed(3, "share/unchanged/1", |file| {
        fs::set_permissions(file, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(file, [8; 100]).unwrap();
    });
    changed(2, "bin/elf", |file| {
        fs::set_permissions(file, fs::Permissions::from_mode(0o555)).unwrap();
    });
    changed(1, "share/0", |file| fs::remove_file(file).unwrap());
    changed(4, "bin/new", |file| fs::write(file, "").unwrap());
    changed(5, "next", |file| {
        fs::remove_file(file).unwrap();
        symlink("elsewhere", file).unwrap();
    });
}

/// Reading the files on several threads finds what [crate::tree::digest] finds,
/// failures included.
#[test]
fn digests_on_several_threads() {
    let source = tempfile::tempdir().unwrap();
    let mut trees: Vec<_> = (many(source.path()).into_iter())
        .map(|(_, tree)| tree)
        .collect();
    trees.push(trees[3].join("bin/elf"));
    trees.push(trees[3].join("next"));
    trees.push(source.path().join("missing"));
    // Sparse, and longer than the limit.
    let long = trees[5].join("share/long");
    fs::File::create(long).unwrap().set_len(1 << 33).unwrap();
    let limit = 1 << 20;
    let text = |digest: std::io::Result<[u8; 32]>| digest.map_err(|error| error.to_string());
    let expected: Vec<_> = (trees.iter())
        .map(|tree| text(crate::tree::digest_within(tree, 0, limit)))
        .collect();
    assert_eq!(expected.iter().filter(|digest| digest.is_err()).count(), 2);
    for threads in [1, 4] {
        let (digests, noted) = jdix_core::checks::watch_all(|| {
            crate::threads::with(threads, || crate::tree::digests(&trees, limit))
        });
        assert_eq!(noted.iter().count(), 0);
        let digests: Vec<_> = digests.unwrap().into_iter().map(text).collect();
        assert_eq!(digests, expected);
    }
}

/// Only the first failure of a tree is returned.
#[test]
fn a_damaged_file_is_noted_behind_another_failure() {
    let tree = tempfile::tempdir().unwrap();
    // No kind of file that an object can have.
    for name in ["b", "c"] {
        std::os::unix::net::UnixListener::bind(tree.path().join(name)).unwrap();
    }
    let long = fs::File::create(tree.path().join("a")).unwrap();
    long.set_len(1 << 33).unwrap();
    let trees = [tree.path().to_owned()];
    let (digests, noted) =
        jdix_core::checks::watch_all(|| crate::tree::digests(&trees, 1 << 20).unwrap());
    let first = digests[0].as_ref().unwrap_err();
    let alone = crate::tree::digest_within(tree.path(), 0, 1 << 20).unwrap_err();
    assert_eq!(first.to_string(), alone.to_string());
    let texts: Vec<_> = noted.iter().map(|report| report.text()).collect();
    assert_eq!(texts, ["relocation: unexpected file in relocated tree"; 2]);
}

/// The check of a linked Python file or cache reads files of other objects whole.
#[test]
fn an_object_with_linked_python_files_needs_all_memory() {
    let tmp = tempfile::tempdir().unwrap();
    let bytes = |name: &str, link: Option<&str>| {
        let tree = tmp.path().join(name.replace('/', "-"));
        let path = tree.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        match link {
            Some(target) => symlink(target, path).unwrap(),
            None => fs::write(path, "1234567890").unwrap(),
        }
        // Whatever comes later does not hide it.
        fs::write(tree.join("z"), "123").unwrap();
        crate::tree::copying(&tree).bytes
    };
    let missing = "/nix/store/missing";
    assert_eq!(bytes("lib/x.py", None), 30);
    assert_eq!(bytes("lib/x.so", Some(missing)), 3 * missing.len());
    for name in [
        "lib/y.py",
        "lib/__pycache__",
        "a/__pycache__/x.cpython-314.pyc",
    ] {
        assert_eq!(bytes(name, Some(missing)), usize::MAX, "{name}");
    }
}
