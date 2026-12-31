mod archive;
mod archive_arrays;
mod archive_constants;
mod bazel;
mod beam;
#[cfg(target_os = "linux")]
mod beside;
mod big_endian;
mod bitcode;
mod boot;
mod certificates;
mod clone;
mod compact;
mod context;
mod dangling;
mod dart;
mod deep;
mod elf32;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod elf_segments;
mod existing;
mod fat;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod fhs;
mod fingerprint;
mod fontconfig;
mod fuzz;
mod ghc_hie;
mod ghc_iface;
mod ghc_pkg_db;
mod gnu_archive;
mod go;
mod info;
mod janet;
mod jimage;
mod large;
#[cfg(target_os = "linux")]
mod link;
mod loose_object;
mod macho_archive;
mod macho_gaps;
mod nixpkgs;
mod nul_list;
mod ocaml;
mod ocaml_archive;
mod openssl_shim;
mod phar;
mod pool;
mod purity;
mod pycache;
mod python38;
mod qcow2;
mod racket;
mod rdb;
mod sealed;
mod shared;
mod shared_strings;
mod shared_tables;
mod shell;
#[cfg(target_os = "macos")]
mod sign;
mod snapshot;
mod split;
mod stale;
mod store;
mod support;
mod sync;
mod terminfo;
mod tex;
mod typelib;
mod universal;
mod wasm;
mod wrapbuddy;
mod zipapp;
mod zsh;

use crate::{
    Report, StoreObject, TRANSFORM_VERSION, binary, paths::Paths, relocate, relocate_trees,
};
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use tempfile::{Builder, TempDir};

/// A temporary directory removed with [crate::remove_tree], since
/// relocation leaves read-only trees in it.
struct Temp(Option<TempDir>);

impl Temp {
    fn path(&self) -> &Path {
        self.0.as_ref().unwrap().path()
    }

    fn keep(mut self) -> PathBuf {
        self.0.take().unwrap().keep()
    }
}

impl From<TempDir> for Temp {
    fn from(dir: TempDir) -> Self {
        Self(Some(dir))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        if let Some(dir) = &self.0 {
            let removed = crate::remove_tree(dir.path());
            if !std::thread::panicking() {
                removed.unwrap();
            }
        }
    }
}

/// `prefix` followed by a ZIP entry, its central directory and an end
/// record, with a comment that keeps the length a whole number of words: a
/// prefixed ZIP, as self-extracting archives are, whose leading bytes are
/// another format.
fn then_zip(prefix: Vec<u8>) -> Vec<u8> {
    let mut zip = prefix;
    zip.extend(b"PK\x03\x04");
    zip.extend([0; 26]);
    let central = zip.len();
    zip.extend(b"PK\x01\x02");
    zip.extend([0; 42]);
    let size = u32::try_from(zip.len() - central).unwrap();
    zip.extend(b"PK\x05\x06");
    zip.extend([0; 8]);
    zip.extend(size.to_le_bytes());
    zip.extend(u32::try_from(central).unwrap().to_le_bytes());
    let comment = (4 - (zip.len() + 2) % 4) % 4;
    zip.extend(u16::try_from(comment).unwrap().to_le_bytes());
    zip.extend(std::iter::repeat_n(b'x', comment));
    zip
}

fn private() -> Temp {
    private_prefix(25) // Fits the original 26-byte hash for every jq object.
}

fn private_prefix(len: usize) -> Temp {
    let parent = Path::new("/tmp").canonicalize().unwrap();
    let dir = Builder::new()
        .prefix("r")
        .rand_bytes(len - parent.as_os_str().len() - 2)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
        .unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir.into()
}

fn jq() -> Vec<StoreObject> {
    let mut objects: Vec<_> = fs::read_dir("../../tests/fixtures/jq-1.8.2/cache")
        .unwrap()
        .map(|entry| {
            let info = fs::read_to_string(entry.unwrap().path()).unwrap();
            let field = |name| {
                info.lines()
                    .find_map(|s| s.strip_prefix(name))
                    .unwrap()
                    .to_owned()
            };
            StoreObject {
                store_path: field("StorePath: "),
                nar_hash: field("NarHash: "),
            }
        })
        .collect();
    objects.sort_by_key(|o| o.store_path.clone());
    assert_eq!(objects.len(), 7);
    objects
}

fn input(root: &Path, object: &StoreObject) -> PathBuf {
    root.join(object.store_path.strip_prefix("/nix/store/").unwrap())
}

#[test]
fn jq_closure_relocates_loader_text_and_links_without_mutating_sources() {
    for len in [25, 50] {
        check_jq_relocation(private_prefix(len));
    }
}

fn check_jq_relocation(prefix: Temp) {
    let objects = jq();
    let source = private();
    let output = private();
    for object in &objects {
        fs::create_dir(input(source.path(), object)).unwrap();
    }
    let [libjq, onig, _, libc, _, jq, _] = objects.as_slice() else {
        unreachable!()
    };
    let root = input(source.path(), jq);
    let interp = format!("{}/lib/ld-linux-x86-64.so.2", libc.store_path);
    let runpath = format!("{}/lib:{}/lib", libjq.store_path, onig.store_path);
    let binary = support::elf(&interp, &runpath);
    fs::write(root.join("jq"), &binary).unwrap();
    fs::set_permissions(root.join("jq"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        root.join("wrapper"),
        format!("#!{}/jq\n{}\n", jq.store_path, runpath),
    )
    .unwrap();
    symlink(
        format!("{}/lib/libjq.so", libjq.store_path),
        root.join("absolute"),
    )
    .unwrap();
    fs::create_dir(root.join("bin")).unwrap();
    symlink("../jq", root.join("bin/relative")).unwrap();
    let first = relocate(source.path(), output.path(), prefix.path(), &objects).unwrap();
    assert_eq!(first.transform_version, TRANSFORM_VERSION);
    if prefix.path().as_os_str().len() == 50 {
        assert_eq!(first.objects[0].path, prefix.path().join("A"));
    }
    assert_eq!(
        (
            first.elf_files_changed,
            first.text_files_changed,
            first.links_changed
        ),
        (1, 1, 1)
    );
    for (object, local) in objects.iter().zip(&first.objects) {
        assert_eq!(object, &local.source);
        assert_eq!(local.path.as_os_str().len(), object.store_path.len());
        assert!(local.path.starts_with(prefix.path()));
    }
    let path = |index: usize| first.objects[index].path.display();
    let root_copy = output
        .path()
        .join(first.objects[5].path.file_name().unwrap());
    let local_interp = format!("{}/lib/ld-linux-x86-64.so.2", path(3));
    let local_runpath = format!("{}/lib:{}/lib", path(0), path(1));
    assert_eq!(
        fs::read(root_copy.join("jq")).unwrap(),
        support::elf(&local_interp, &local_runpath)
    );
    assert_ne!(
        fs::metadata(root_copy.join("jq"))
            .unwrap()
            .permissions()
            .mode()
            & 0o100,
        0
    );
    assert_eq!(
        fs::read_to_string(root_copy.join("wrapper")).unwrap(),
        format!("#!{}/jq\n{local_runpath}\n", path(5))
    );
    assert_eq!(
        fs::read_link(root_copy.join("absolute")).unwrap(),
        first.objects[0].path.join("lib/libjq.so")
    );
    assert_eq!(
        fs::read_link(root_copy.join("bin/relative")).unwrap(),
        Path::new("../jq")
    );
    assert_eq!(fs::read(root.join("jq")).unwrap(), binary);

    // Staging paths and enumeration order never affect names or digests.
    let mut reversed = objects.clone();
    reversed.reverse();
    let mut second = relocate(source.path(), private().path(), prefix.path(), &reversed).unwrap();
    second.objects.reverse();
    assert_eq!(first, second);
    fs::write(root.join("wrapper"), "different").unwrap();
    let third = relocate(source.path(), prefix.path(), prefix.path(), &objects).unwrap();
    assert_ne!(first.objects[5].tree_sha256, third.objects[5].tree_sha256);
}

#[test]
fn identity_includes_the_entire_path_and_nar_hash() {
    let mut one = jq().remove(0);
    let mut two = one.clone();
    two.store_path.pop();
    two.store_path.push('3');
    let prefix = Path::new("/home/user/.p");
    let paths = Paths::new(prefix, &[one.clone(), two.clone()]).unwrap();
    assert_ne!(
        paths.by_source[&one.store_path],
        paths.by_source[&two.store_path]
    );
    let mut text = format!("{}:{}", one.store_path, two.store_path).into_bytes();
    paths.rewrite(&mut text).unwrap();
    assert_eq!(
        text,
        format!(
            "{}:{}",
            paths.by_source[&one.store_path].display(),
            paths.by_source[&two.store_path].display()
        )
        .as_bytes()
    );
    one.nar_hash.pop();
    one.nar_hash.push('0');
    let other = Paths::new(prefix, &[one.clone()]).unwrap();
    assert_ne!(
        paths.by_source[&one.store_path],
        other.by_source[&one.store_path]
    );
    assert!(Paths::new(prefix, &[one.clone(), one]).is_err());
    two.store_path.push_str("/../escape");
    assert!(Paths::new(prefix, &[two]).is_err());
}

#[test]
fn unsafe_roots_and_existing_destinations_are_rejected() {
    let objects = jq();
    let source = private();
    let output = private();
    let root = output.path();
    let attempt = |p: &Path| {
        relocate(source.path(), root, p, &objects)
            .unwrap_err()
            .kind()
    };
    assert_eq!(attempt(Path::new("/nix/store")), ErrorKind::InvalidData);
    assert_eq!(
        attempt(Path::new(&format!("/{}", "x".repeat(50)))),
        ErrorKind::Unsupported
    );
    assert_eq!(
        attempt(Path::new("/home/unsafe:path")),
        ErrorKind::Unsupported
    );
    fs::set_permissions(root, fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(attempt(root), ErrorKind::InvalidData);
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    symlink(source.path(), root.join("occupied")).unwrap();
    assert_eq!(attempt(root), ErrorKind::InvalidData);
    assert_eq!(fs::read_link(root.join("occupied")).unwrap(), source.path());
}

/// Links in the `etc` of a NixOS system, by name.
const NIXOS_ETC: [(&str, &str); 4] = [
    ("cups", "/var/lib/cups"),
    ("resolv.conf", "/run/systemd/resolve/stub-resolv.conf"),
    ("dnsmasq-resolv.conf", "/run/systemd/resolve/resolv.conf"),
    (
        "egl_external_platform.d",
        "/run/opengl-driver/share/egl/egl_external_platform.d/",
    ),
];

#[test]
fn reject_external_links_missing_references_and_opaque_binaries() {
    let objects = jq();
    let paths = Paths::new(Path::new("/home/user/.p"), &objects).unwrap();
    for link in [
        "/var/empty",
        "/usr/bin/env",
        "/home/user/secret",
        "/dev/sda",
        "/dev/null/",
        "/proc/mounts/",
        "/proc//mounts",
        "/proc/./mounts",
        "/proc/self/mounts",
        "/var/lib/cups/",
        "/var/lib//cups",
        "/var/lib/./cups",
        "/var/lib/cups/x",
        "/var/lib/cups/../cups",
        "/var/lib",
        "/run/systemd/resolve/../resolve/resolv.conf",
        "/etcetera/config",
        "/runner/socket",
        "/etc/../var/empty",
        "../../outside",
        "dir/../outside",
        "/nix/store/missing",
    ] {
        assert!(paths.link(Path::new(link), 2).is_err(), "{link}");
    }
    assert!(paths.link(Path::new("/dev/null"), 0).is_err());
    assert!(paths.link(Path::new("/proc/mounts"), 0).is_err());
    for (_, target) in NIXOS_ETC {
        assert!(paths.link(Path::new(target), 0).is_err(), "{target}");
        // Paths compare equal with and without the slash.
        let kept = paths.link(Path::new(target), 2).unwrap();
        assert_eq!(kept.as_os_str(), target);
    }
    assert!(paths.link(Path::new("/etc/environment"), 0).is_err());
    // Disallowed relative links that climb out of the store still say so.
    for (link, depth) in [
        ("../../../../../var/empty", 3),
        ("../../../../../etc/../var/empty", 3),
        ("../../../../../dev/sda", 3),
        ("../../../../../proc/mounts", 3),
        ("../../../../../var/lib/cups", 3),
        ("../../..", 2),
        ("../../../..", 2),
    ] {
        let error = paths.link(Path::new(link), depth).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{link}");
        assert!(
            error
                .to_string()
                .contains(&format!("symlink to {link} leaves the Nix store")),
            "{link}: {error}"
        );
    }
    // Allowlisted external targets (/etc, /run, /dev/null), whether absolute
    // or climbing out of /nix/store/<object>/..., become absolute links.
    for (link, depth, expected) in [
        ("../../../../../etc/environment", 3, "/etc/environment"),
        ("./../../../../../etc/./environment", 3, "/etc/environment"),
        (
            "../../../../../run/systemd/notify",
            3,
            "/run/systemd/notify",
        ),
        ("../../../../../dev/null", 3, "/dev/null"),
        ("/etc/environment", 3, "/etc/environment"),
        ("/run/opengl-driver", 2, "/run/opengl-driver"),
        ("/dev/null", 2, "/dev/null"),
        ("/proc/mounts", 2, "/proc/mounts"),
    ] {
        assert_eq!(
            paths.link(Path::new(link), depth).unwrap(),
            Path::new(expected),
            "{link}"
        );
    }
    let path = &objects[0].store_path;
    let unmapped_path = format!("{}-extra", &path[..43]);
    let mut unmapped = format!("{unmapped_path}/lib").into_bytes();
    assert!(paths.rewrite(&mut unmapped).unwrap());
    assert!(paths.dangling().contains(&unmapped_path));
    assert!(unmapped.ends_with(b"/lib"));
    let mut scrubbed = b"/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-bootstrap/lib".to_vec();
    assert!(!paths.rewrite(&mut scrubbed).unwrap());
    let mut report = Report::default();
    for magic in [b"\0bin", b"\xca\xfe\xba\xbe"] {
        let mut data = [magic.as_slice(), path.as_bytes()].concat();
        assert_eq!(
            binary::rewrite(&mut data, &paths, &mut report)
                .unwrap_err()
                .kind(),
            ErrorKind::Unsupported
        );
    }
    let mut data = support::elf(path, path);
    data.truncate(0x355);
    assert_eq!(
        binary::rewrite(&mut data, &paths, &mut report)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );
}

#[test]
fn non_utf8_data_without_nuls_relocates_only_when_references_have_ascii_boundaries() {
    let objects = &jq()[..2];
    let dep = &objects[0].store_path;
    let out = &objects[1].store_path;

    // A synthetic non-UTF-8 derivation fixture: invalid UTF-8 away from store
    // references, no NUL bytes, and ASCII quotes/slashes around every path.
    let mut fixture = Vec::new();
    fixture.extend_from_slice(b"Derive([(\"out\",\"");
    fixture.extend_from_slice(out.as_bytes());
    fixture.extend_from_slice(b"\",\"\",\"\")],[],[],\"x86_64-linux\",\"");
    fixture.extend_from_slice(dep.as_bytes());
    fixture.extend_from_slice(b"/bin/sh\",[\"-c\",\"echo \xff\xfe\"],[(\"out\",\"");
    fixture.extend_from_slice(out.as_bytes());
    fixture.extend_from_slice(b"\")])\n");

    let source = private();
    fs::create_dir(input(source.path(), &objects[0])).unwrap();
    let root = input(source.path(), &objects[1]);
    fs::create_dir_all(root.join("tests/fixtures")).unwrap();
    fs::write(root.join("tests/fixtures/non-utf8-1.drv"), &fixture).unwrap();

    let prefix = private();
    let report = relocate(source.path(), prefix.path(), prefix.path(), objects).unwrap();
    assert_eq!(report.text_files_changed, 1);
    report.verify_at(prefix.path()).unwrap();
    assert_eq!(
        crate::verify_relocated(source.path(), prefix.path(), objects).unwrap(),
        report
    );
    let rewritten = fs::read(report.objects[1].path.join("tests/fixtures/non-utf8-1.drv")).unwrap();
    assert_eq!(rewritten.len(), fixture.len());
    assert!(
        rewritten
            .windows(b"echo \xff\xfe".len())
            .any(|w| w == b"echo \xff\xfe")
    );
    assert!(!rewritten.windows(dep.len()).any(|w| w == dep.as_bytes()));

    // Works with a non-ASCII UTF-8 prefix as well, while still refusing NULs,
    // binary magics, and non-ASCII bytes directly abutting a store reference.
    let unicode = Paths::new(Path::new("/home/é/.p"), objects).unwrap();
    let mut copy = fixture.clone();
    assert!(!binary::rewrite(&mut copy, &unicode, &mut Report::default()).unwrap());
    assert_eq!(copy.len(), fixture.len());

    let paths = Paths::new(Path::new("/home/user/.p"), objects).unwrap();
    for bad in [
        [b"\xff".as_slice(), dep.as_bytes()].concat(),
        [dep.as_bytes(), b"\xff".as_slice()].concat(),
        [b"\xff\0\n".as_slice(), dep.as_bytes()].concat(),
        [b"\xca\xfe\xba\xbe ".as_slice(), dep.as_bytes()].concat(),
    ] {
        let mut data = bad;
        let err = binary::rewrite(&mut data, &paths, &mut Report::default()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported);
    }
}

/// Tells whether anything opens, reads, writes or changes a file, by whatever
/// path it gets there.
#[cfg(target_os = "linux")]
struct Watch(std::os::fd::OwnedFd);

#[cfg(target_os = "linux")]
impl Watch {
    fn new(path: &Path) -> Self {
        use rustix::fs::inotify;
        let watch = inotify::init(inotify::CreateFlags::NONBLOCK).unwrap();
        inotify::add_watch(&watch, path, inotify::WatchFlags::ALL_EVENTS).unwrap();
        Self(watch)
    }

    fn touched(&self) -> bool {
        match rustix::io::read(&self.0, &mut [0; 4096][..]) {
            Ok(_) => true,
            Err(error) => {
                assert_eq!(error, rustix::io::Errno::AGAIN);
                false
            }
        }
    }
}

/// In a private directory, systemd's relative link to `/etc/environment` leads
/// to some other file. Relocation neither follows it nor writes it there.
#[test]
#[cfg(target_os = "linux")]
fn relocation_never_follows_a_climbing_link() {
    let objects = &jq()[..1];
    let base = private();
    let place = |name: &str| {
        let top = base.path().join(name);
        let store = top.join("b/s");
        for path in [&top, &top.join("etc"), &top.join("b"), &store] {
            fs::create_dir(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let decoy = top.join("etc/environment");
        fs::write(&decoy, "decoy").unwrap();
        (store, Watch::new(&decoy))
    };
    let (source, near_source) = place("a");
    let (prefix, near_prefix) = place("c");
    let at = "lib/environment.d/99-environment.conf";
    let link = input(&source, &objects[0]).join(at);
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink("../../../../../etc/environment", &link).unwrap();

    let report = relocate(&source, &prefix, &prefix, objects).unwrap();
    report.verify_at(&prefix).unwrap();
    assert_eq!(
        crate::verify_relocated(&source, &prefix, objects).unwrap(),
        report
    );
    let kept = fs::read_link(report.objects[0].path.join(at)).unwrap();
    assert_eq!(kept.as_os_str(), "/etc/environment");
    assert!(!near_source.touched() && !near_prefix.touched());
    // It does lead there, and the watch would have told.
    assert_eq!(fs::read(&link).unwrap(), b"decoy");
    assert!(near_source.touched());

    // A copy with the relative text is damage.
    let moved = report.objects[0].path.join(at);
    let directory = moved.parent().unwrap();
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(&moved).unwrap();
    symlink("../../../../../etc/environment", &moved).unwrap();
    fs::set_permissions(directory, fs::Permissions::from_mode(0o555)).unwrap();
    assert!(report.verify_at(&prefix).is_err());
    assert!(crate::verify_relocated(&source, &prefix, objects).is_err());
    assert!(!near_prefix.touched());
}

#[test]
fn climbing_and_allowlisted_external_symlinks_relocate_as_absolute_links() {
    let objects = &jq()[..1];
    let source = private();
    let root = input(source.path(), &objects[0]);
    fs::create_dir_all(root.join("lib/environment.d")).unwrap();
    fs::create_dir_all(root.join("lib/systemd/system")).unwrap();
    symlink(
        "../../../../../etc/environment",
        root.join("lib/environment.d/99-environment.conf"),
    )
    .unwrap();
    symlink("/dev/null", root.join("lib/systemd/system/masked.service")).unwrap();
    symlink("../../../../../run/systemd", root.join("lib/systemd/run")).unwrap();
    symlink("/proc/mounts", root.join("lib/mtab")).unwrap();
    for (name, target) in NIXOS_ETC {
        symlink(target, root.join("lib").join(name)).unwrap();
    }

    let deep = private();
    let prefix = deep.path().join("a/b/c");
    std::os::unix::fs::DirBuilderExt::mode(fs::DirBuilder::new().recursive(true), 0o700)
        .create(&prefix)
        .unwrap();

    let report = relocate(source.path(), &prefix, &prefix, objects).unwrap();
    assert_eq!(report.links_changed, 2);
    report.verify_at(&prefix).unwrap();
    assert_eq!(
        crate::verify_relocated(source.path(), &prefix, objects).unwrap(),
        report
    );
    let dest = &report.objects[0].path;
    assert_eq!(
        fs::read_link(dest.join("lib/environment.d/99-environment.conf")).unwrap(),
        Path::new("/etc/environment")
    );
    assert_eq!(
        fs::read_link(dest.join("lib/systemd/system/masked.service")).unwrap(),
        Path::new("/dev/null")
    );
    assert_eq!(
        fs::read_link(dest.join("lib/systemd/run")).unwrap(),
        Path::new("/run/systemd")
    );
    assert_eq!(
        fs::read_link(dest.join("lib/mtab")).unwrap(),
        Path::new("/proc/mounts")
    );
    for (name, target) in NIXOS_ETC {
        let kept = fs::read_link(dest.join("lib").join(name)).unwrap();
        assert_eq!(kept.as_os_str(), target);
    }

    // Disallowed climbing links still name the offending link path on failure.
    symlink(
        "../../../../../var/lib/secret",
        root.join("lib/environment.d/bad.conf"),
    )
    .unwrap();
    let out = private();
    let err = relocate(source.path(), out.path(), out.path(), objects).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Unsupported);
    let msg = err.to_string();
    assert!(msg.contains("bad.conf"), "{msg}");
    assert!(msg.contains("leaves the Nix store"), "{msg}");
}

#[test]
fn cpython_bytecode_rewrites_whole_strings_and_keeps_its_width() {
    let objects = jq();
    let paths = Paths::new(Path::new("/home/user/.p"), &objects).unwrap();
    let path = &objects[0].store_path;
    let local = paths.by_source[path].display().to_string();
    // Short ASCII strings, as CPython writes most text.
    let short = |text: &str| [&[b'z', text.len() as u8], text.as_bytes()].concat();
    // Magic, flags, the source hash, then a 3.11+ code object as `marshal`
    // writes it: five ints, then code, consts, names, localsplusnames,
    // localspluskinds, filename, name and qualname, firstlineno, linetable
    // and exceptiontable. Two constants end at the store root right before
    // the name-byte tags `N` and `r`, and a dict holds another. From 3.14 the
    // `N` is in a slice, and from 3.15 the dict is a frozendict.
    let build = |magic: u16,
                 flags: u32,
                 code: u8,
                 string: &dyn Fn(&str) -> Vec<u8>,
                 slice: bool,
                 dict: u8| {
        let mut data = magic.to_le_bytes().to_vec();
        data.extend_from_slice(b"\r\n");
        data.extend(flags.to_le_bytes());
        data.extend([7; 8]);
        data.push(code);
        data.extend([0; 20]);
        data.extend(b"s\0\0\0\0)\x05");
        data.extend(string(path));
        data.extend(if slice { b":N".as_slice() } else { b"" });
        data.push(b'N');
        data.extend(if slice { b"N".as_slice() } else { b"" });
        data.extend(string(path));
        data.extend(b"r\0\0\0\0");
        data.push(dict);
        data.extend(string(path));
        data.extend(string("v"));
        data.extend(b"0)\0)\0s\0\0\0\0");
        data.extend(string(&format!("{path}/lib/python3.12/x.py")));
        data.extend(string("<module>"));
        data.extend(string("<module>"));
        data.extend([1, 0, 0, 0]);
        data.extend(b"s\0\0\0\0s\0\0\0\0");
        data
    };
    let tags = |magic: u16| (magic >= 3608, if magic >= 3650 { b'}' } else { b'{' });
    let pyc = |magic: u16, flags: u32, code: u8| {
        let (slice, dict) = tags(magic);
        build(magic, flags, code, &short, slice, dict)
    };
    // 3.12, 3.14 and 3.15 with each kind of header, whose flags stay.
    for (magic, flags, code) in [
        (3531, 3, 0xe3),
        (3627, 1, 0xe3),
        (3627, 0, 0xe3),
        (3666, 1, b'c'),
    ] {
        let original = pyc(magic, flags, code);
        let mut data = original.clone();
        let mut report = Report::default();
        assert!(!binary::rewrite(&mut data, &paths, &mut report).unwrap());
        assert_eq!(report.python_bytecode_changed, 1);
        assert_eq!(data.len(), original.len());
        assert_eq!(data[..16], original[..16]);
        let restored = String::from_utf8_lossy(&data[16..]).replace(&*local, path);
        assert_eq!(restored, String::from_utf8_lossy(&original[16..]));
        let text = String::from_utf8_lossy(&data);
        assert_eq!(text.matches(&*local).count(), 4);
        assert!(!text.contains(path.as_str()));
    }
    // A 3.11 code object in a 3.10 file, Python 3.16, Python 2, unknown
    // flags, something other than a code object, a truncated stream, a
    // trailing byte, and a slice or frozendict before the version that added
    // it.
    let mut truncated = pyc(3531, 3, 0xe3);
    truncated.pop();
    let mut trailing = pyc(3531, 3, 0xe3);
    trailing.push(b'N');
    for mut data in [
        pyc(3439, 3, 0xe3),
        pyc(3530, 3, 0xe3),
        pyc(3532, 3, 0xe3),
        pyc(3700, 3, 0xe3),
        pyc(62211, 0, 0xe3),
        pyc(3627, 4, 0xe3),
        pyc(3627, 2, 0xe3),
        pyc(3627, 3, b's'),
        truncated,
        trailing,
        build(3531, 3, 0xe3, &short, true, b'{'),
        build(3627, 3, 0xe3, &short, true, b'}'),
    ] {
        assert!(binary::rewrite(&mut data, &paths, &mut Report::default()).is_err());
    }
    // CPython reads the ASCII string types one byte per character, so a
    // non-ASCII prefix is refused there and kept in UTF-8 strings. An ASCII
    // prefix relocates in every string type.
    let unicode = Paths::new(Path::new("/home/é/.p"), &objects).unwrap();
    for (tag, ascii) in [
        (b'a', true),
        (b'A', true),
        (b'z', true),
        (b'Z', true),
        (b'u', false),
        (b't', false),
    ] {
        let string = |text: &str| {
            let len = text.len();
            let len = if matches!(tag, b'z' | b'Z') {
                vec![u8::try_from(len).unwrap()]
            } else {
                u32::try_from(len).unwrap().to_le_bytes().to_vec()
            };
            [&[tag][..], &len, text.as_bytes()].concat()
        };
        let original = build(3531, 3, 0xe3, &string, false, b'{');
        let mut data = original.clone();
        binary::rewrite(&mut data, &paths, &mut Report::default()).unwrap();
        assert_eq!(String::from_utf8_lossy(&data).matches(&*local).count(), 4);
        let mut data = original;
        let result = binary::rewrite(&mut data, &unicode, &mut Report::default());
        if ascii {
            assert_eq!(result.unwrap_err().kind(), ErrorKind::Unsupported);
        } else {
            result.unwrap();
            let local = unicode.by_source[path].display().to_string();
            assert_eq!(String::from_utf8_lossy(&data).matches(&*local).count(), 4);
        }
    }
    // CPython's limit of 2000 levels: the dict's entries sit in the code
    // object, the consts tuple and the dict, so 1996 more tuples reach it
    // exactly. The walk keeps its own stack, so they relocate on a 64 KiB
    // thread, and one more tuple is refused.
    let nested = |depth: usize| {
        let mut data = pyc(3531, 3, 0xe3);
        // After the header, the code tag, five ints and the empty code.
        data.splice(42..42, b")\x01".repeat(depth));
        data
    };
    let mut data = nested(1996);
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(64 << 10)
            .spawn_scoped(scope, || {
                binary::rewrite(&mut data, &paths, &mut Report::default()).unwrap();
            })
            .unwrap()
            .join()
            .unwrap();
    });
    let mut data = nested(1997);
    let error = binary::rewrite(&mut data, &paths, &mut Report::default()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    // CPython reads a dict's NULL key as one more object, so an empty dict
    // fits at depth 1999 but not 2000, while an empty tuple fits at 2000.
    // A sixth constant sits in the consts tuple at depth 3 and below.
    let deep = |tuples: usize, object: &[u8]| {
        let mut data = pyc(3531, 3, 0xe3);
        data[43] = 6;
        data.splice(44..44, [b")\x01".repeat(tuples), object.to_vec()].concat());
        binary::rewrite(&mut data, &paths, &mut Report::default())
    };
    deep(1996, b"{0").unwrap();
    assert_eq!(
        deep(1997, b"{0").unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    deep(1997, b")\0").unwrap();
}

// A code object of 3.8 to 3.10 as `marshal` writes it: six ints, then code, consts,
// names, varnames, freevars, cellvars, filename and name, firstlineno and
// linetable (lnotab before 3.10). One constant is a nested code object.
#[test]
fn cpython_3_8_to_3_10_bytecode_rewrites_its_older_code_objects() {
    let objects = jq();
    let paths = Paths::new(Path::new("/home/user/.p"), &objects).unwrap();
    let path = &objects[0].store_path;
    let local = paths.by_source[path].display().to_string();
    let short = |text: &str| [&[b'z', text.len() as u8], text.as_bytes()].concat();
    let code = |path: &str, consts: &[Vec<u8>]| {
        let mut data = vec![0xe3];
        data.extend([0; 24]);
        data.extend(b"s\0\0\0\0)");
        data.push(consts.len() as u8);
        data.extend(consts.concat());
        data.extend(b")\0)\0)\0)\0");
        data.extend(short(&format!("{path}/lib/python3.10/x.py")));
        data.extend(short("<module>"));
        data.extend([1, 0, 0, 0]);
        data.extend(b"s\0\0\0\0");
        data
    };
    // Constants that end at the store root right before the tag `N`.
    let pyc = |magic: u16, flags: u8, path: &str| {
        let mut data = magic.to_le_bytes().to_vec();
        data.extend(b"\r\n");
        data.extend([flags, 0, 0, 0]);
        data.extend([7; 8]);
        let none = b"N".to_vec();
        let inner = code(path, &[short(path), none.clone()]);
        data.extend(code(path, &[short(path), none, inner]));
        data
    };
    for magic in [3413, 3425, 3439] {
        for flags in [0, 1, 3] {
            let mut data = pyc(magic, flags, path);
            let mut report = Report::default();
            assert!(!binary::rewrite(&mut data, &paths, &mut report).unwrap());
            assert_eq!(data, pyc(magic, flags, &local));
            assert_eq!(report.python_bytecode_changed, 1);
        }
        // Undefined flags, unknown flags, something other than a code object,
        // a trailing byte, a slice, a length past the end, and a stream cut
        // off anywhere after the first path.
        let whole = pyc(magic, 3, path);
        let with = |at: usize, byte: u8| {
            let mut data = whole.clone();
            data[at] = byte;
            data
        };
        let mut bad = vec![
            pyc(magic, 2, path),
            pyc(magic, 4, path),
            with(16, b's'),
            // The code's length, the tag of the constants and their number.
            with(45, 0x7f),
            with(46, b':'),
            with(47, 0xff),
            [&whole[..], b"N"].concat(),
        ];
        let first = 48 + 2 + path.len();
        bad.extend((first..whole.len()).map(|end| whole[..end].to_vec()));
        for mut data in bad {
            let error = binary::rewrite(&mut data, &paths, &mut Report::default()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Unsupported);
        }
    }
    // The same code object in a 3.7, 3.11 or unreleased 3.9 file.
    for magic in [3394, 3424, 3495] {
        let error =
            binary::rewrite(&mut pyc(magic, 3, path), &paths, &mut Report::default()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported);
    }
}

#[test]
fn checked_cpython_bytecode_records_the_relocated_source_hash() {
    let objects = jq();
    let jq = &objects[5];
    let libjq = &objects[0];
    // A minimal 3.12 checked hash-based file with no store references.
    let pyc = |source: &[u8]| -> Vec<u8> {
        let magic = 3531 | 0x0a0d << 16;
        let mut data = u32::to_le_bytes(magic).to_vec();
        data.extend([3, 0, 0, 0]);
        data.extend(binary::python::source_hash(magic, source));
        data.extend(b"\xe3");
        data.extend([0; 20]);
        data.extend(b"s\0\0\0\0)\0)\0)\0s\0\0\0\0z\x04x.pyz\x01xz\x01x");
        data.extend([1, 0, 0, 0]);
        data.extend(b"s\0\0\0\0s\0\0\0\0");
        data
    };
    let text = format!("PATH = \"{}/lib\"\n", libjq.store_path);
    // APFS refuses names that are not UTF-8.
    let bytes = cfg!(target_os = "linux");
    // Paths under `lib`.
    let names = || {
        let mut names = vec![
            OsStr::new("__pycache__/x.cpython-312.pyc"),
            OsStr::new("__pycache__/a.b.cpython-312.pyc"),
            OsStr::new("__pycache__/y.cpython-312.opt-1.pyc"),
            OsStr::new("dyn/__pycache__/s.cpython-312.opt-2.pyc"),
        ];
        if bytes {
            names.push(OsStr::from_bytes(b"__pycache__/\xff.cpython-312.pyc"));
        }
        names
    };
    let tree = |cache: &[u8]| {
        let source = private();
        for object in &objects {
            fs::create_dir(input(source.path(), object)).unwrap();
        }
        let lib = input(source.path(), jq).join("lib");
        fs::create_dir_all(lib.join("__pycache__")).unwrap();
        fs::create_dir_all(lib.join("dyn/__pycache__")).unwrap();
        fs::write(lib.join("x.py"), &text).unwrap();
        fs::write(lib.join("a.b.py"), &text).unwrap();
        if bytes {
            fs::write(lib.join(OsStr::from_bytes(b"\xff.py")), &text).unwrap();
        }
        // As CPython links its `_sysconfigdata` module into `lib-dynload`.
        symlink("x.py", lib.join("y.py")).unwrap();
        symlink("../x.py", lib.join("dyn/s.py")).unwrap();
        for name in names() {
            fs::write(lib.join(name), pyc(cache)).unwrap();
        }
        // A link at the name of a cache whose source keeps its bytes.
        fs::write(lib.join("n.py"), "N = 1\n").unwrap();
        fs::write(lib.join("__pycache__/t.pyc"), pyc(b"N = 1\n")).unwrap();
        symlink("t.pyc", lib.join("__pycache__/n.cpython-312.pyc")).unwrap();
        (source, lib)
    };
    // A direct source, one whose stem has a dot or a non-UTF-8 byte, and one
    // that is a relative link to a file of its object: each cache records the
    // relocated hash, so CPython neither recompiles nor writes into the tree.
    let (source, _) = tree(text.as_bytes());
    let output = private();
    let report = relocate(source.path(), output.path(), private().path(), &objects).unwrap();
    assert_eq!(report.python_source_hashes_changed, names().len());
    assert_eq!(report.python_bytecode_changed, 0);
    let alias = report.objects[5].path.file_name().unwrap();
    let lib = output.path().join(alias).join("lib");
    let relocated = fs::read(lib.join("x.py")).unwrap();
    assert_ne!(relocated, text.as_bytes());
    for name in names() {
        assert_eq!(fs::read(lib.join(name)).unwrap(), pyc(&relocated));
    }
    // A cache that is already stale (for example, when nixpkgs patches a
    // script's shebang after compiling it) stays stale in prefix mode too:
    // its hash is left alone while the source is relocated.
    let (stale_source, _) = tree(b"#!/nix/store/unpatched/bin/python\nPATH = None\n");
    let stale_output = private();
    let stale_report = relocate(
        stale_source.path(),
        stale_output.path(),
        private().path(),
        &objects,
    )
    .unwrap();
    assert_eq!(stale_report.python_source_hashes_changed, 0);
    let stale_alias = stale_report.objects[5].path.file_name().unwrap();
    let stale_lib = stale_output.path().join(stale_alias).join("lib");
    let stale_relocated = fs::read(stale_lib.join("x.py")).unwrap();
    assert_ne!(stale_relocated, text.as_bytes());
    let stale_pyc = pyc(b"#!/nix/store/unpatched/bin/python\nPATH = None\n");
    for name in names() {
        assert_eq!(fs::read(stale_lib.join(name)).unwrap(), stale_pyc);
    }
    // Every other shape fails closed: a source linked by its store path,
    // through the store directory, into another object, through another
    // link or a linked directory, to a missing file or through a file, a
    // linked cache whose source relocates, and a linked `__pycache__`.
    let own = jq.store_path.strip_prefix("/nix/store/").unwrap();
    let relink = |lib: &Path, target: &str| {
        fs::remove_file(lib.join("y.py")).unwrap();
        symlink(target, lib.join("y.py")).unwrap();
    };
    for shape in [
        "absolute",
        "store-relative",
        "other object",
        "chain",
        "linked directory",
        "missing",
        "through a file",
        "linked cache",
        "linked __pycache__",
    ] {
        let (source, lib) = tree(text.as_bytes());
        match shape {
            "absolute" => relink(&lib, &format!("{}/lib/x.py", jq.store_path)),
            "store-relative" => relink(&lib, &format!("../../{own}/lib/x.py")),
            "other object" => relink(&lib, &format!("{}/lib/x.py", libjq.store_path)),
            "chain" => {
                relink(&lib, "z.py");
                symlink("x.py", lib.join("z.py")).unwrap();
            }
            "linked directory" => {
                relink(&lib, "d/x.py");
                symlink(".", lib.join("d")).unwrap();
            }
            "missing" => relink(&lib, "missing.py"),
            "through a file" => relink(&lib, "x.py/y.py"),
            "linked cache" => {
                let cache = lib.join("__pycache__");
                symlink("x.cpython-312.pyc", cache.join("x.cpython-312.opt-2.pyc")).unwrap();
            }
            "linked __pycache__" => {
                fs::create_dir(lib.join("sub")).unwrap();
                symlink("../__pycache__", lib.join("sub/__pycache__")).unwrap();
            }
            _ => {}
        }
        let error =
            relocate(source.path(), private().path(), private().path(), &objects).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{shape}: {error}");
    }
}

/// A checked CPython 3.12 cache of `source`, whose only constant is `'n'`,
/// folded from an indexed path literal.
fn checked_pyc(source: &[u8]) -> Vec<u8> {
    let magic = 3531 | 0x0a0d << 16;
    let mut data = u32::to_le_bytes(magic).to_vec();
    data.extend([3, 0, 0, 0]);
    data.extend(binary::python::source_hash(magic, source));
    data.extend(b"\xe3");
    data.extend([0; 20]);
    data.extend(b"s\0\0\0\0)\x01z\x01n)\0)\0s\0\0\0\0z\x04x.pyz\x01xz\x01x");
    data.extend([1, 0, 0, 0]);
    data.extend(b"s\0\0\0\0s\0\0\0\0");
    data
}

// Only verbatim references are relocated. CPython folds an indexed path
// literal into a constant without the path, so the cache keeps `'n'` while
// recording the relocated source's hash, as for any compiled artifact.
#[test]
fn checked_cpython_bytecode_keeps_constants_folded_from_a_path() {
    let objects = jq();
    let jq = &objects[5];
    let text = format!("CHAR = \"{}\"[1]\n", objects[0].store_path);
    let pyc = checked_pyc;
    let source = private();
    for object in &objects {
        fs::create_dir(input(source.path(), object)).unwrap();
    }
    let lib = input(source.path(), jq).join("lib");
    fs::create_dir_all(lib.join("__pycache__")).unwrap();
    fs::write(lib.join("x.py"), &text).unwrap();
    fs::write(
        lib.join("__pycache__/x.cpython-312.pyc"),
        pyc(text.as_bytes()),
    )
    .unwrap();
    let output = private();
    let report = relocate(source.path(), output.path(), private().path(), &objects).unwrap();
    assert_eq!(report.python_source_hashes_changed, 1);
    let alias = report.objects[5].path.file_name().unwrap();
    let lib = output.path().join(alias).join("lib");
    let relocated = fs::read(lib.join("x.py")).unwrap();
    assert_ne!(relocated, text.as_bytes());
    let cache = fs::read(lib.join("__pycache__/x.cpython-312.pyc")).unwrap();
    assert_eq!(cache, pyc(&relocated));
    assert_eq!(cache[16..], pyc(text.as_bytes())[16..]);
}

#[test]
fn preserve_store_mentions_and_directory_required_link_suffixes() {
    let objects = jq();
    let paths = Paths::new(Path::new("/home/user/.p"), &objects).unwrap();
    let source = &objects[0].store_path;
    let local = paths.by_source[source].display();
    let mut text = format!("Packages live in /nix/store/. See {source}/bin").into_bytes();
    paths.rewrite(&mut text).unwrap();
    assert_eq!(
        text,
        format!("Packages live in /nix/store/. See {local}/bin").as_bytes()
    );
    let name = source.strip_prefix("/nix/store/").unwrap();
    for prefix in [
        "/nix/store/",
        "/nix/store//",
        "/nix//store/./",
        "/./nix/./store//",
    ] {
        for suffix in ["", "/", "/.", "/bin/tool/", "/bin/tool/.", "//bin/./tool"] {
            let target = paths
                .link(Path::new(&format!("{prefix}{name}{suffix}")), 1)
                .unwrap();
            assert_eq!(
                target.as_os_str(),
                std::ffi::OsStr::new(&format!("{local}{suffix}"))
            );
        }
    }
    assert!(
        paths
            .link(Path::new(&format!("{source}/../outside")), 1)
            .is_err()
    );
}

#[test]
fn output_modes_match_the_receipt_even_with_a_restrictive_umask() {
    let objects = jq();
    let source = private();
    let output = private();
    let root = input(source.path(), &objects[0]);
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    for (name, mode) in [("program", 0o700), ("data", 0o600)] {
        fs::write(root.join(name), b"fixture").unwrap();
        fs::set_permissions(root.join(name), fs::Permissions::from_mode(mode)).unwrap();
    }
    let report = relocate(source.path(), output.path(), output.path(), &objects[..1]).unwrap();
    let dest = &report.objects[0].path;
    for (name, mode) in [(".", 0o555), ("program", 0o555), ("data", 0o444)] {
        assert_eq!(
            fs::metadata(dest.join(name)).unwrap().permissions().mode() & 0o777,
            mode
        );
    }
}

#[test]
fn accept_empty_runpath_and_reject_unterminated_dynamic_string() {
    let objects = jq();
    let paths = Paths::new(Path::new("/home/user/.p"), &objects).unwrap();
    let interp = &objects[0].store_path;
    let mut report = Report::default();
    let mut empty = support::elf(interp, "");
    binary::rewrite(&mut empty, &paths, &mut report).unwrap();
    let mut broken = support::elf(interp, "/lib");
    broken[0x301 + "/lib".len()] = b'x';
    assert_eq!(
        binary::rewrite(&mut broken, &paths, &mut report)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );
}

#[test]
fn macho_load_paths_are_rewritten_and_require_signing() {
    let objects = jq();
    let paths = Paths::new(Path::new("/Users/test/.p"), &objects).unwrap();
    let source = &objects[0].store_path;
    let local = paths.by_source[source].display();
    let mut bytes = support::macho(
        &format!("{source}/lib/libjq.dylib"),
        &format!("{source}/lib"),
    );
    let mut report = Report::default();
    assert!(binary::rewrite(&mut bytes, &paths, &mut report).unwrap());
    assert_eq!(
        bytes,
        support::macho(&format!("{local}/lib/libjq.dylib"), &format!("{local}/lib"))
    );
    let mut invalid = support::macho(source, source);
    invalid[36..40].fill(0);
    assert!(binary::rewrite(&mut invalid, &paths, &mut report).is_err());
    #[cfg(not(target_os = "macos"))]
    assert_eq!(
        binary::sign(
            Path::new("unused"),
            Path::new("unused"),
            Path::new("unused")
        )
        .unwrap_err()
        .kind(),
        ErrorKind::Unsupported
    );
}

#[cfg(target_os = "macos")]
#[test]
fn signs_a_real_macho_with_an_embedded_rpath() {
    check_signed_rpath(&[]);
    check_signed_rpath(&[
        "-arch",
        "arm64",
        "-arch",
        "x86_64",
        "-mmacosx-version-min=11.0",
    ]);
}

#[cfg(target_os = "macos")]
fn check_signed_rpath(arch_flags: &[&str]) {
    use std::process::Command;
    let objects = jq();
    let source = private();
    let output = private_prefix(50);
    let file = source.path().join("main.c");
    fs::write(&file, "int main(void) { return 0; }").unwrap();
    let binary = input(source.path(), &objects[0]);
    assert!(
        Command::new("/usr/bin/cc")
            .args(arch_flags)
            .arg(&file)
            .arg("-o")
            .arg(&binary)
            .arg(format!("-Wl,-rpath,{}/lib", objects[0].store_path))
            .status()
            .unwrap()
            .success()
    );
    let plain = binary::Unsigned::prepare(&binary, &binary)
        .unwrap()
        .unwrap();
    let plist = source.path().join("entitlements.plist");
    fs::write(
        &plist,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>com.apple.security.app-sandbox</key><true/></dict></plist>"#,
    )
    .unwrap();
    assert!(
        Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--entitlements"])
            .arg(&plist)
            .arg(&binary)
            .status()
            .unwrap()
            .success()
    );
    let entitlements = |path: &Path| {
        let result = Command::new("/usr/bin/codesign")
            .args(["--display", "--entitlements", "-"])
            .arg(path)
            .output()
            .unwrap();
        assert!(result.status.success());
        assert!(!result.stdout.is_empty());
        result.stdout
    };
    // Even a valid signature cannot introduce entitlements into a batch.
    assert!(plain.read_signed().is_err());
    assert!(
        binary::Unsigned::prepare(&binary, &binary)
            .unwrap()
            .is_none()
    );
    let original = entitlements(&binary);
    let report = relocate(source.path(), output.path(), output.path(), &objects[..1]).unwrap();
    assert_eq!(report.macho_files_signed, 1);
    let verified = crate::verify_relocated(source.path(), output.path(), &objects[..1]);
    existing::check_reuse(output.path(), verified, &report);
    let scratch = private_prefix(50);
    let trees = [(objects[0].clone(), binary)];
    let temporary = crate::relocate_scratch(&trees, scratch.path()).unwrap();
    for object in [&report.objects[0], &temporary[0]] {
        assert_eq!(original, entitlements(&object.path));
        assert!(
            Command::new("/usr/bin/codesign")
                .args(["--verify", "--strict", "--all-architectures"])
                .arg(&object.path)
                .status()
                .unwrap()
                .success()
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn bundle_executables_are_signed_alone_without_sealing_the_bundle() {
    use std::process::Command;
    // What codesign does with a bundle's executable, which it signs when
    // the image's own signature is not plain ad hoc.
    let _codesign = binary::force_codesign();
    let plist = |name: &str| {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>{name}</string>
<key>CFBundleIdentifier</key><string>org.example.{name}</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#
        )
    };
    let objects = jq();
    let source = private();
    let root = input(source.path(), &objects[0]);
    // A deep bundle, and a shallow one whose executable sorts before its
    // Info.plist. Each resource is copied after the executable, so a bundle
    // seal made then would miss it.
    let deep = root.join("Applications/T.app/Contents");
    fs::create_dir_all(deep.join("MacOS")).unwrap();
    fs::create_dir_all(deep.join("Resources")).unwrap();
    fs::write(deep.join("Info.plist"), plist("T")).unwrap();
    fs::write(deep.join("Resources/text"), "resource").unwrap();
    let shallow = root.join("lib/S.bundle");
    fs::create_dir_all(&shallow).unwrap();
    fs::write(shallow.join("Info.plist"), plist("A")).unwrap();
    fs::write(shallow.join("text"), "resource").unwrap();
    let images = ["Applications/T.app/Contents/MacOS/T", "lib/S.bundle/A"];
    let main = source.path().join("main.c");
    fs::write(&main, "int main(void) { return 0; }").unwrap();
    for image in images {
        assert!(
            Command::new("/usr/bin/cc")
                .arg(&main)
                .arg("-o")
                .arg(root.join(image))
                .arg(format!("-Wl,-rpath,{}/lib", objects[0].store_path))
                .status()
                .unwrap()
                .success()
        );
    }
    let output = private_prefix(50);
    binary::SIGN_DIRS.with(|dirs| dirs.borrow_mut().clear());
    binary::SIGNED_SYNCS.with(|synced| synced.borrow_mut().clear());
    crate::tree::DEVICE_FLUSHES.with(|n| n.set(0));
    crate::tree::SEALED_UNFLUSHED.with(|n| n.set(0));
    let report = relocate(source.path(), output.path(), output.path(), &objects[..1]).unwrap();
    assert_eq!(report.macho_files_signed, 2);
    // codesign rewrote each image after its first sync, so each is synced
    // again, then covered by the one device cache flush before publication.
    // They are synced while staged, before the tree is published.
    let synced = binary::SIGNED_SYNCS.with(|synced| synced.take());
    assert_eq!(synced.len(), images.len());
    for image in images {
        assert!(synced.iter().any(|path| path.ends_with(image)), "{image}");
    }
    assert_eq!(crate::tree::DEVICE_FLUSHES.with(|n| n.get()), 1);
    // Sealing came before that flush.
    assert_eq!(crate::tree::SEALED_UNFLUSHED.with(|n| n.get()), 0);
    // Bundle executables are signed and verified on a copy in the private
    // output, never in the shared temporary directory, and none remain. The
    // deep image is signed and verified that way. The shallow one is signed
    // before its Info.plist is copied, so only its verification needs one.
    let dirs = binary::SIGN_DIRS.with(|dirs| dirs.take());
    assert_eq!(dirs.len(), 3);
    for dir in &dirs {
        assert_eq!(dir.parent(), Some(output.path()));
        assert!(!dir.exists());
    }
    // Reuse signs a private copy of each image and compares the bytes. It
    // writes nothing in the prefix, and keeps no copy.
    let verified = crate::verify_relocated(source.path(), output.path(), &objects[..1]);
    existing::check_reuse(output.path(), verified, &report);
    for dir in binary::SIGN_DIRS.with(|dirs| dirs.take()) {
        assert_eq!(dir.parent(), Some(std::env::temp_dir().as_path()));
        assert!(!dir.exists());
    }
    let scratch = private_prefix(50);
    let trees = [(objects[0].clone(), root)];
    let temporary = crate::relocate_scratch(&trees, scratch.path()).unwrap();
    for object in [&report.objects[0], &temporary[0]] {
        assert!(
            !object
                .path
                .join("Applications/T.app/Contents/_CodeSignature")
                .exists()
        );
        assert!(!object.path.join("lib/S.bundle/_CodeSignature").exists());
        for image in images {
            let path = object.path.join(image);
            // The image is valid on its own, as exec checks it.
            let dir = tempfile::tempdir().unwrap();
            let copy = dir.path().join(path.file_name().unwrap());
            fs::copy(&path, &copy).unwrap();
            assert!(
                Command::new("/usr/bin/codesign")
                    .args(["--verify", "--strict", "--all-architectures"])
                    .arg(&copy)
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(Command::new(&path).status().unwrap().success());
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn signing_copies_are_private_from_creation() {
    // Run alone in a child process with an empty umask, which this test
    // must not impose on others running concurrently. Modes then show what
    // creation requested, with no later chmod to narrow them.
    if std::env::var_os("MISE_TEST_UMASK_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .env("MISE_TEST_UMASK_CHILD", "1")
            .arg("--exact")
            .arg(std::thread::current().name().unwrap())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
        return;
    }
    rustix::process::umask(rustix::fs::Mode::empty());
    let stage = private();
    let scratch = binary::SignScratch::new(stage.path()).unwrap();
    scratch.write(OsStr::new("image"), b"bytes").unwrap();
    let mode = |path: &Path| path.symlink_metadata().unwrap().permissions().mode() & 0o7777;
    assert_eq!(scratch.path().parent(), Some(stage.path()));
    assert_eq!(mode(scratch.path()), 0o700);
    assert_eq!(mode(&scratch.path().join("image")), 0o700);
    assert_eq!(scratch.read(OsStr::new("image")).unwrap(), b"bytes");
    // Never replaces or follows an entry.
    assert!(scratch.write(OsStr::new("image"), b"other").is_err());
    symlink("image", scratch.path().join("link")).unwrap();
    assert!(scratch.read(OsStr::new("link")).is_err());
    fs::hard_link(scratch.path().join("image"), scratch.path().join("alias")).unwrap();
    assert!(scratch.read(OsStr::new("image")).is_err());
    let dir = scratch.path().to_owned();
    drop(scratch);
    assert!(!dir.exists());
}

#[cfg(target_os = "macos")]
#[test]
fn recognizes_bundle_and_framework_executables() {
    for path in [
        "/p/A.app/Contents/MacOS/A",
        "/p/A.app/Contents/PlugIns/B.bundle/Contents/MacOS/helper",
        "/p/F.framework/Versions/A/F",
        "/p/F.framework/F",
    ] {
        assert!(binary::bundle_executable(Path::new(path)), "{path}");
    }
    for path in [
        "/p/bin/A",
        "/p/A.app/Contents/Frameworks/libz.dylib",
        "/p/F.framework/Versions/A/Libraries/libz.dylib",
        "/p/MacOS/A",
    ] {
        assert!(!binary::bundle_executable(Path::new(path)), "{path}");
    }
    // codesign takes any directory with an Info.plist for a shallow bundle.
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("A");
    assert!(!binary::bundle_executable(&image));
    fs::write(dir.path().join("Info.plist"), "").unwrap();
    assert!(binary::bundle_executable(&image));
}

#[test]
fn private_store_links_use_the_dependency_alias() {
    let objects = jq();
    let source = private();
    let prefix = private();
    for object in &objects {
        fs::create_dir(input(source.path(), object)).unwrap();
    }
    let root = input(source.path(), &objects[0]).join("lib");
    fs::create_dir(&root).unwrap();
    let dep = input(source.path(), &objects[1]);
    fs::write(dep.join("file"), b"library").unwrap();
    symlink(
        Path::new("../..")
            .join(dep.file_name().unwrap())
            .join("./file"),
        root.join("link"),
    )
    .unwrap();
    let report = relocate(source.path(), prefix.path(), prefix.path(), &objects).unwrap();
    let link = report.objects[0].path.join("lib/link");
    assert_eq!(
        fs::read_link(&link).unwrap().as_os_str(),
        report.objects[1].path.join("./file").as_os_str()
    );
    assert_eq!(fs::read(link).unwrap(), b"library");
}

#[test]
fn separate_trees_relocate_like_one_extracted_store() {
    let objects = jq();
    let [libjq, _, _, _, _, jq, _] = objects.as_slice() else {
        unreachable!()
    };
    // A directory object and a file object in unrelated private locations.
    let first = private();
    let second = private();
    let tree = first.path().join("built");
    fs::create_dir(&tree).unwrap();
    fs::write(
        tree.join("wrapper"),
        format!("#!{}/lib\n", libjq.store_path),
    )
    .unwrap();
    symlink(format!("{}/lib", libjq.store_path), tree.join("lib")).unwrap();
    let file = second.path().join("file");
    fs::write(&file, format!("{}\n", jq.store_path)).unwrap();
    let output = private();
    let pairs = [(jq.clone(), tree.clone()), (libjq.clone(), file.clone())];
    let report = relocate_trees(&pairs, output.path(), output.path()).unwrap();
    let [built, library] = report.objects.as_slice() else {
        panic!("expected two objects")
    };
    assert_eq!(built.source, *jq);
    assert_eq!(
        fs::read_to_string(built.path.join("wrapper")).unwrap(),
        format!("#!{}/lib\n", library.path.display())
    );
    assert_eq!(
        fs::read_link(built.path.join("lib")).unwrap(),
        library.path.join("lib")
    );
    assert_eq!(
        fs::read_to_string(&library.path).unwrap(),
        format!("{}\n", built.path.display())
    );
    // Sources stay untouched and may not contain the destination.
    assert!(
        fs::read_to_string(tree.join("wrapper"))
            .unwrap()
            .contains("/nix/store/")
    );
    let nested = first.path().join("p");
    fs::create_dir(&nested).unwrap();
    fs::set_permissions(&nested, fs::Permissions::from_mode(0o700)).unwrap();
    let pairs = [(jq.clone(), first.path().to_owned())];
    assert!(relocate_trees(&pairs, &nested, &nested).is_err());
}

#[cfg(target_os = "macos")]
#[test]
fn scratch_signing_matches_individual_images_at_the_same_paths() {
    use std::process::Command;

    let source = private();
    let output = private();
    let object = jq().remove(0);
    let tree = input(source.path(), &object);
    let bin = tree.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let file = source.path().join("main.c");
    fs::write(&file, "int main(void) { return 0; }").unwrap();
    let image = bin.join("00");
    assert!(
        Command::new("/usr/bin/cc")
            .arg(&file)
            .arg("-o")
            .arg(&image)
            .arg(format!("-Wl,-rpath,{}/lib", object.store_path))
            .status()
            .unwrap()
            .success()
    );
    // More than one batch, including other node types in digest order.
    for i in 1..35 {
        fs::copy(&image, bin.join(format!("{i:02}"))).unwrap();
    }
    fs::write(bin.join("03-text"), &object.store_path).unwrap();
    symlink("00", bin.join("05-link")).unwrap();
    fs::create_dir(bin.join("07-dir")).unwrap();
    fs::copy(&image, bin.join("07-dir/inner")).unwrap();
    let prefix = output.path();
    // A single image at a store object root has no sibling directory.
    let single = jq().remove(1);
    let standalone = input(source.path(), &single);
    fs::copy(&image, &standalone).unwrap();
    let trees = [(object, tree), (single, standalone)];
    let serial = relocate_trees(&trees, prefix, prefix).unwrap();
    assert_eq!(serial.macho_files_signed, 37);
    let root = &serial.objects[0].path;
    crate::remove_tree(root).unwrap();
    fs::remove_file(&serial.objects[1].path).unwrap();
    let batch = crate::relocate_scratch(&trees, prefix).unwrap();
    assert_eq!(serial.objects, batch);
    serial.verify_at(prefix).unwrap();
    // An individual signature must still verify on a partial final batch.
    binary::verify(&[root.join("bin/34")], prefix).unwrap();
}

#[test]
fn unicode_prefix_preserves_loader_wrapper_and_link_bytes() {
    let prefix = Builder::new()
        .prefix("Jose\u{301}-東京-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(Path::new("/tmp").canonicalize().unwrap())
        .unwrap();
    check_jq_relocation(prefix.into());
}

#[test]
fn unicode_does_not_allow_unsafe_prefixes() {
    let objects = jq();
    for bad in [
        "/nix/東京",
        "/é:lib",
        "/é$HOME",
        "/é\n",
        "/é\u{a0}",
        "/é\u{202e}",
        "/é\u{2028}",
        "/é`cmd`",
        "/é'",
        "/é\"",
        "/é;",
        "/é\\",
        "/é*",
        "/é ",
    ] {
        assert!(Paths::new(Path::new(bad), &objects).is_err(), "{bad:?}");
    }
    let invalid = Path::new(OsStr::from_bytes(b"/bad\xff"));
    assert!(Paths::new(invalid, &objects).is_err());
    let long = Path::new("/").join("東".repeat(17));
    assert!(Paths::new(&long, &objects).is_err());
}

#[test]
fn fhs_links_relocate_as_text_only_in_their_place() {
    const FHS: [(&str, &str); 9] = [
        ("bin", "/usr/bin"),
        ("sbin", "/usr/sbin"),
        ("lib", "/usr/lib"),
        ("lib32", "/usr/lib32"),
        ("lib64", "/usr/lib64"),
        ("libexec", "/usr/libexec"),
        ("usr/lib", "/usr/lib64"),
        ("usr/lib", "/usr/lib32"),
        ("usr/lib64/ld-linux.so.2", "/usr/lib32/ld-linux.so.2"),
    ];
    const NEAR_MISSES: [(&str, &str); 14] = [
        ("bin", "/usr/sbin"),
        ("bin", "/usr/bin/"),
        ("bin", "/usr//bin"),
        ("bin", "/usr/bin/env"),
        ("bin", "/bin"),
        ("bin", "../../../usr/bin"),
        ("lib", "/usr/lib64"),
        ("lib64", "/usr/lib"),
        ("share", "/usr/share"),
        ("share/bin", "/usr/bin"),
        ("usr/bin", "/usr/bin"),
        ("usr/lib", "/usr/lib"),
        ("usr/lib64", "/usr/lib64"),
        ("usr/lib/ld-linux.so.2", "/usr/lib32/ld-linux.so.2"),
    ];
    let objects = &jq()[..1];
    let run = |place: &str, target: &str| {
        let source = private();
        let link = input(source.path(), &objects[0]).join(place);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(target, &link).unwrap();
        let prefix = private();
        let report = relocate(source.path(), prefix.path(), prefix.path(), objects)?;
        report.verify_at(prefix.path())?;
        let kept = fs::read_link(report.objects[0].path.join(place))?;
        assert_eq!(kept.as_os_str(), target);
        assert_eq!(report.links_changed, 0);
        std::io::Result::Ok(())
    };
    for (place, target) in FHS {
        run(place, target).unwrap();
        // Nothing looks for a file behind it.
        let paths = Paths::new(Path::new("/home/user/.p"), objects).unwrap();
        let source = &objects[0].store_path;
        let resolved = paths.resolve_link(source, Path::new(place), Path::new(target));
        assert!(resolved.is_none(), "{place}");
    }
    for (place, target) in NEAR_MISSES {
        assert!(run(place, target).is_err(), "{place} -> {target}");
    }
}
