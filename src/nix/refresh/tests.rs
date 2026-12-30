use super::super::install;
use super::super::stage::tests::{NO_EXCHANGE, STOPPED};
use super::*;
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::Command;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const ROOT: &str = "/nix/store/11111111111111111111111111111111-demo-1.0";
const DEPENDENCY: &str = "/nix/store/22222222222222222222222222222222-library-2.0";

fn encoded(bits: usize, digits: usize, alphabet: &[u8], bit: impl Fn(usize) -> bool) -> String {
    (0..digits)
        .map(|digit| {
            let value = (0..bits).fold(0, |n, i| n << 1 | usize::from(bit(digit * bits + i)));
            alphabet[value] as char
        })
        .collect()
}

/// In the base 32 of Nix: from the last bit of the last byte on, most significant first.
fn nix32(bytes: &[u8]) -> String {
    let digits = (bytes.len() * 8).div_ceil(5);
    encoded(5, digits, b"0123456789abcdfghijklmnpqrsvwxyz", |at| {
        let bit = digits * 5 - 1 - at;
        bytes.get(bit / 8).is_some_and(|b| b >> (bit % 8) & 1 == 1)
    })
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = encoded(6, (bytes.len() * 8).div_ceil(6), ALPHABET, |at| {
        bytes
            .get(at / 8)
            .is_some_and(|b| b >> (7 - at % 8) & 1 == 1)
    });
    text.extend(std::iter::repeat_n(
        '=',
        text.len().next_multiple_of(4) - text.len(),
    ));
    text
}

/// The archive of the tree at `path`.
fn nar(path: &Path) -> io::Result<Vec<u8>> {
    fn tokens(nar: &mut Vec<u8>, tokens: &[&[u8]]) {
        for token in tokens {
            nar.extend((token.len() as u64).to_le_bytes());
            nar.extend(*token);
            nar.resize(nar.len().next_multiple_of(8), 0);
        }
    }
    fn node(nar: &mut Vec<u8>, path: &Path) -> io::Result<()> {
        let meta = path.symlink_metadata()?;
        tokens(nar, &[b"(", b"type"]);
        if meta.is_symlink() {
            let target = path.read_link()?;
            tokens(
                nar,
                &[b"symlink", b"target", target.as_os_str().as_encoded_bytes()],
            );
        } else if meta.is_dir() {
            tokens(nar, &[b"directory"]);
            let names = path.read_dir()?.map(|e| Ok(e?.file_name()));
            for name in names.collect::<io::Result<BTreeSet<_>>>()? {
                tokens(
                    nar,
                    &[b"entry", b"(", b"name", name.as_encoded_bytes(), b"node"],
                );
                node(nar, &path.join(&name))?;
                tokens(nar, &[b")"]);
            }
        } else {
            tokens(nar, &[b"regular"]);
            if meta.mode() & 0o100 != 0 {
                tokens(nar, &[b"executable", b""]);
            }
            tokens(nar, &[b"contents", &fs::read(path)?]);
        }
        tokens(nar, &[b")"]);
        Ok(())
    }
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1"]);
    node(&mut nar, path)?;
    Ok(nar)
}

/// A signed closure of two packages, installed at `r`.
struct Package {
    parent: PathBuf,
    client: Client,
    infos: BTreeMap<String, String>,
    archives: BTreeMap<String, Vec<u8>>,
}

impl Package {
    /// With the files that `write` puts into the directories of the two packages.
    fn new(parent: &Path, write: impl FnOnce(&Path, &Path) -> Result) -> Result<Self> {
        let signer = SigningKey::from_bytes(&[5; 32]);
        let key = format!("test:{}", base64(signer.verifying_key().as_bytes()));
        let mut package = Self {
            parent: parent.to_owned(),
            client: Client::new(&key)?,
            infos: BTreeMap::new(),
            archives: BTreeMap::new(),
        };
        let files = tempfile::tempdir()?;
        let (root, dependency) = (files.path().join("root"), files.path().join("dependency"));
        fs::create_dir(&root)?;
        fs::create_dir(&dependency)?;
        write(&root, &dependency)?;
        for (path, tree, references) in [
            (ROOT, &root, &[ROOT, DEPENDENCY][..]),
            (DEPENDENCY, &dependency, &[]),
        ] {
            let nar = nar(tree)?;
            let hash = nix32(&Sha256::digest(&nar));
            let size = nar.len();
            let signed = format!("1;{path};sha256:{hash};{size};{}", references.join(","));
            let signature = base64(&signer.sign(signed.as_bytes()).to_bytes());
            let references = references.join(" ").replace("/nix/store/", "");
            let info = format!(
                "StorePath: {path}\nURL: nar/{hash}.nar\nCompression: none\n\
                 FileHash: sha256:{hash}\nFileSize: {size}\nNarHash: sha256:{hash}\n\
                 NarSize: {size}\nReferences: {references}\nSig: test:{signature}\n"
            );
            (package.infos).insert(crate::narinfo_path(path).unwrap(), info);
            package.archives.insert(format!("nar/{hash}.nar"), nar);
        }
        Ok(package)
    }

    fn installed(parent: &Path) -> Result<Self> {
        let package = Self::new(parent, texts)?;
        package.install("r")?;
        Ok(package)
    }

    fn install(&self, name: &str) -> Result {
        let prefix = self.parent.join(name);
        fs::DirBuilder::new().mode(0o700).create(&prefix)?;
        install(&self.client, ROOT, &self.store(), &prefix, |key| {
            let info = self.infos.get(key).map(String::as_bytes);
            info.or_else(|| self.archives.get(key).map(Vec::as_slice))
                .ok_or(io::ErrorKind::NotFound.into())
        })?;
        Ok(())
    }

    fn store(&self) -> PathBuf {
        self.parent.join("store")
    }

    fn original(&self, path: &str) -> PathBuf {
        self.store().join(path.trim_start_matches("/nix/store/"))
    }

    fn prefix(&self) -> PathBuf {
        self.parent.join("r")
    }

    fn refresh(&self) -> std::result::Result<Refreshed, RefreshError> {
        refresh(
            &self.client,
            ROOT,
            &self.store(),
            &self.prefix(),
            &self.infos,
        )
    }

    /// Where the package that ends in `name` is in the prefix.
    fn copy(&self, name: &str) -> PathBuf {
        let mut found = self.prefix().read_dir().unwrap().map(|e| e.unwrap().path());
        found
            .find(|path| path.to_str().unwrap().ends_with(name))
            .unwrap()
    }

    /// Make the installed package one that another version relocated.
    fn make_old(&self) -> Result {
        change(&self.copy("demo-1.0").join("share"), |share| {
            replace(&share.join("text"), b"old")
        })
    }

    /// Only what was there before the refresh is in the parent directory.
    fn check_no_leftovers(&self) -> Result {
        let names: BTreeSet<_> = names(&self.parent)?
            .into_iter()
            .filter(|name| !name.to_str().unwrap().starts_with(".mise-pkg-state-"))
            .collect();
        assert_eq!(names, ["r", "store"].map(OsString::from).into());
        let mut value = [0u8; 64];
        let tag = rustix::fs::getxattr(self.prefix(), "user.mise-pkg.stage", &mut value[..]);
        assert!(tag.is_err());
        Ok(())
    }
}

fn texts(root: &Path, dependency: &Path) -> Result {
    fs::create_dir(root.join("share"))?;
    fs::create_dir(root.join("bin"))?;
    fs::write(root.join("share/text"), format!("{ROOT} {DEPENDENCY}"))?;
    fs::write(root.join("share/plain"), "plain")?;
    symlink(format!("{DEPENDENCY}/data"), root.join("share/data"))?;
    fs::write(root.join("bin/run"), "#!/bin/sh\n")?;
    fs::set_permissions(root.join("bin/run"), fs::Permissions::from_mode(0o755))?;
    fs::write(dependency.join("data"), "data")?;
    Ok(())
}

/// Removed at the end with the packages in it, which are read-only.
struct Parent(PathBuf);

impl Drop for Parent {
    fn drop(&mut self) {
        let _ = jdix_relocate::remove_tree(&self.0);
    }
}

/// With a short path, as on macOS the usual one is too long for a prefix.
fn private_parent() -> Result<(Parent, PathBuf)> {
    let path = tempfile::Builder::new()
        .prefix("p")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(Path::new("/tmp").canonicalize()?)?
        .keep();
    Ok((Parent(path.clone()), path))
}

fn names(dir: &Path) -> io::Result<BTreeSet<OsString>> {
    dir.read_dir()?.map(|e| Ok(e?.file_name())).collect()
}

/// Run `then` while the sealed `directory` is writable.
fn change(directory: &Path, then: impl FnOnce(&Path) -> io::Result<()>) -> Result {
    let sealed = directory.metadata()?.permissions();
    fs::set_permissions(directory, fs::Permissions::from_mode(0o755))?;
    then(directory)?;
    fs::set_permissions(directory, sealed)?;
    Ok(())
}

/// Put another file with the same mode at `path`.
fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mode = path.metadata()?.permissions();
    fs::remove_file(path)?;
    fs::write(path, bytes)?;
    fs::set_permissions(path, mode)
}

/// Inode, mode, times and contents by path.
type State = BTreeMap<PathBuf, (u64, u32, [i64; 4], Vec<u8>)>;

/// Everything that a refresh must not change, with the times, by path.
fn state(path: &Path) -> io::Result<State> {
    fn add(path: &Path, all: &mut State) -> io::Result<()> {
        let meta = path.symlink_metadata()?;
        let contents = if meta.is_symlink() {
            path.read_link()?.into_os_string().into_encoded_bytes()
        } else if meta.is_dir() {
            Vec::new()
        } else {
            fs::read(path)?
        };
        let times = [
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
        ];
        all.insert(path.to_owned(), (meta.ino(), meta.mode(), times, contents));
        if meta.is_dir() {
            for name in names(path)? {
                add(&path.join(name), all)?;
            }
        }
        Ok(())
    }
    let mut all = BTreeMap::new();
    add(path, &mut all)?;
    Ok(all)
}

#[test]
fn the_same_package_is_left_alone() -> Result {
    let (_dir, parent) = private_parent()?;
    let mut package = Package::installed(&parent)?;
    // A saved set can be that of several packages.
    package.infos.insert("other.narinfo".into(), "other".into());
    let before = state(&package.prefix())?;
    let Refreshed::Same(report) = package.refresh()? else {
        panic!("replaced the same package");
    };
    assert_eq!(state(&package.prefix())?, before);
    assert_eq!(report.transform_version, jdix_relocate::TRANSFORM_VERSION);
    assert_eq!(report.objects[0].path, package.copy("demo-1.0"));
    report.verify_at(&package.prefix())?;
    package.check_no_leftovers()
}

#[test]
fn a_package_with_any_difference_is_replaced() -> Result {
    type Change = fn(&Path) -> io::Result<()>;
    let changes: &[(&str, Change)] = &[
        ("bytes", |share| replace(&share.join("text"), b"old")),
        ("the last byte", |share| {
            let mut bytes = fs::read(share.join("text"))?;
            *bytes.last_mut().unwrap() ^= 1;
            replace(&share.join("text"), &bytes)
        }),
        ("one more file", |share| fs::write(share.join("more"), "")),
        ("a missing file", |share| {
            fs::remove_file(share.join("plain"))
        }),
        ("a name", |share| {
            fs::rename(share.join("plain"), share.join("Plain2"))
        }),
        ("a mode", |share| {
            fs::set_permissions(share.join("plain"), fs::Permissions::from_mode(0o000))
        }),
        ("a link", |share| {
            fs::remove_file(share.join("data"))?;
            symlink("elsewhere", share.join("data"))
        }),
        ("a type", |share| {
            fs::remove_file(share.join("plain"))?;
            fs::create_dir(share.join("plain"))
        }),
    ];
    let (_dir, parent) = private_parent()?;
    let package = Package::installed(&parent)?;
    let right = package.refresh()?;
    let Refreshed::Same(right) = right else {
        panic!("replaced the same package");
    };
    for (what, difference) in changes {
        change(&package.copy("demo-1.0").join("share"), difference)?;
        // The directory above keeps the package in use reachable.
        let old = package.prefix().metadata()?.ino();
        let Refreshed::Replaced(report) = package.refresh()? else {
            panic!("missed {what}");
        };
        assert_eq!(report, right, "{what}");
        assert_ne!(package.prefix().metadata()?.ino(), old, "{what}");
        report.verify_at(&package.prefix())?;
        package.check_no_leftovers()?;
        assert!(matches!(package.refresh()?, Refreshed::Same(_)), "{what}");
    }
    Ok(())
}

impl Package {
    /// The error of a refresh that changes nothing.
    fn refused(&self) -> Result<RefreshError> {
        let before = state(&self.prefix())?;
        let error = self.refresh().expect_err("refreshed");
        assert_eq!(state(&self.prefix())?, before, "{error}");
        self.check_no_leftovers()?;
        Ok(error)
    }
}

#[test]
fn what_is_missing_is_told_from_what_is_wrong() -> Result {
    let (_dir, parent) = private_parent()?;
    let mut package = Package::installed(&parent)?;
    package.make_old()?;

    let infos = package.infos.clone();
    let key = crate::narinfo_path(DEPENDENCY).unwrap();
    package.infos.remove(&key);
    assert!(
        matches!(package.refused()?, RefreshError::MissingNarinfo { key: missing } if missing == key)
    );
    // Another reference than the signed one.
    for (from, to) in [
        ("Sig: test:", "Sig: test:A"),
        ("Sig: test:", "Sig: other:"),
        ("NarSize: ", "NarSize: 1"),
    ] {
        package.infos = infos.clone();
        let info = package.infos.get_mut(&key).unwrap();
        *info = info.replace(from, to);
        assert!(
            matches!(
                package.refused()?,
                RefreshError::Original(Error::Metadata { .. })
            ),
            "{to}"
        );
    }
    package.infos = infos;

    let data = package.original(DEPENDENCY).join("data");
    change(&package.original(DEPENDENCY), |_| replace(&data, b"DATA"))?;
    assert!(matches!(
        package.refused()?,
        RefreshError::Original(Error::Store { path, .. }) if path == DEPENDENCY
    ));
    // Not the whole original is missing, so it is a damaged one.
    change(&package.original(DEPENDENCY), |_| fs::remove_file(&data))?;
    assert!(matches!(package.refused()?, RefreshError::Original(_)));

    jdix_relocate::remove_tree(&package.original(DEPENDENCY))?;
    assert!(matches!(
        package.refused()?,
        RefreshError::MissingOriginal { store_path } if store_path == DEPENDENCY
    ));
    jdix_relocate::remove_tree(&package.store())?;
    fs::DirBuilder::new().mode(0o700).create(package.store())?;
    assert!(matches!(
        package.refused()?,
        RefreshError::MissingOriginal { store_path } if store_path == ROOT
    ));
    Ok(())
}

#[test]
fn a_file_system_without_the_exchange_changes_nothing() -> Result {
    let (_dir, parent) = private_parent()?;
    let package = Package::installed(&parent)?;
    NO_EXCHANGE.set(true);
    // Not needed for this.
    assert!(matches!(package.refresh()?, Refreshed::Same(_)));
    package.make_old()?;
    let error = package.refused()?;
    NO_EXCHANGE.set(false);
    assert!(matches!(error, RefreshError::Unsupported(_)), "{error}");
    assert!(matches!(package.refresh()?, Refreshed::Replaced(_)));
    Ok(())
}

/// As before version 26, or for other contents.
#[test]
fn folders_keep_their_names() -> Result {
    let (_dir, parent) = private_parent()?;
    let package = Package::installed(&parent)?;
    for name in ["demo-1.0", "library-2.0"] {
        let now = package.copy(name);
        let before = now.with_file_name("OLDNAME");
        // It must be writable to be renamed on macOS 15.
        fs::set_permissions(&now, fs::Permissions::from_mode(0o755))?;
        fs::rename(&now, &before)?;
        let error = package.refused()?;
        assert!(matches!(error, RefreshError::Unsupported(_)), "{error}");
        fs::rename(&before, &now)?;
        fs::set_permissions(&now, fs::Permissions::from_mode(0o555))?;
    }
    // Without the package it would be an installation.
    let empty = parent.join("e");
    fs::DirBuilder::new().mode(0o700).create(&empty)?;
    let error = refresh(
        &package.client,
        ROOT,
        &package.store(),
        &empty,
        &package.infos,
    );
    assert!(matches!(error, Err(RefreshError::Local(_))));
    assert!(names(&empty)?.is_empty());
    fs::remove_dir(empty)?;
    jdix_relocate::remove_tree(&package.copy("demo-1.0"))?;
    let error = package.refused()?;
    assert!(matches!(error, RefreshError::Unsupported(_)), "{error}");
    Ok(())
}

const IN: &str = "JDIX_TEST_REFRESH_IN";

/// Refreshes the package of the test that started this process, which ends on the way.
#[test]
fn refresh_in_a_process_that_ends() -> Result {
    let Some(parent) = std::env::var_os(IN) else {
        return Ok(());
    };
    Package::new(Path::new(&parent), texts)?.refresh()?;
    Ok(())
}

impl Package {
    /// Refresh in a process that ends at `point`. False if it did not get there.
    fn stopped_at(&self, point: &str) -> Result<bool> {
        let status = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "nix::refresh::tests::refresh_in_a_process_that_ends",
            ])
            .env(IN, &self.parent)
            .env("JDIX_TEST_STOP_AT", point)
            .stdout(std::process::Stdio::null())
            .status()?;
        assert!(status.success() || status.code() == Some(STOPPED));
        Ok(!status.success())
    }
}

/// In the order in which a refresh that replaces the package gets there.
const POINTS: [&str; 7] = [
    "staged",
    "exchanged",
    "renamed",
    "cleared",
    "parked",
    "unrecorded",
    "removed",
];

#[test]
fn a_kill_leaves_a_whole_package_and_the_next_refresh_cleans_up() -> Result {
    let (_dir, parent) = private_parent()?;
    let package = Package::installed(&parent)?;
    let Refreshed::Same(new) = package.refresh()? else {
        panic!("replaced the same package");
    };
    for first in POINTS {
        // The process that cleans up can be killed too.
        for second in [None].into_iter().chain(POINTS.map(Some)) {
            package.make_old()?;
            let old = state(&package.prefix())?;
            assert!(package.stopped_at(first)?, "{first}");
            let is_old = || state(&package.prefix()).is_ok_and(|now| now == old);
            // Only the first point is before the exchange.
            assert_eq!(is_old(), first == "staged", "{first}");
            if first != "staged" {
                new.verify_at(&package.prefix())?;
            }
            if let Some(second) = second {
                package.stopped_at(second)?;
                // It can stop while it removes what the first one left, before it replaces.
                if first != "staged" || !is_old() {
                    new.verify_at(&package.prefix())?;
                }
            }
            package.refresh()?;
            new.verify_at(&package.prefix())?;
            package.check_no_leftovers()?;
        }
    }
    Ok(())
}

/// Otherwise the old package would stay, and nothing would find it again.
#[test]
fn a_record_that_cannot_be_read_stops_the_cleanup() -> Result {
    let (_dir, parent) = private_parent()?;
    let package = Package::installed(&parent)?;
    package.make_old()?;
    assert!(package.stopped_at("exchanged")?);

    // A failure that says nothing about whose record it is.
    let unreadable = parent.join(".mise-pkg-install-loop");
    symlink(&unreadable, &unreadable)?;
    for _ in 0..2 {
        assert!(matches!(package.refresh(), Err(RefreshError::Local(_))));
        rustix::fs::getxattr(package.prefix(), "user.mise-pkg.stage", &mut [0u8; 64][..])?;
    }
    fs::remove_file(unreadable)?;

    // Other installations that have only begun, and what is no staging record.
    let [masked, empty, file, odd] =
        ["1", "2", "3", "4"].map(|name| parent.join(format!(".mise-pkg-install-{name}")));
    fs::DirBuilder::new().mode(0o000).create(&masked)?;
    fs::create_dir(&empty)?;
    fs::write(&file, "")?;
    fs::create_dir(&odd)?;
    fs::write(odd.join("record"), "")?;
    assert!(matches!(package.refresh()?, Refreshed::Same(_)));
    for directory in [&masked, &empty] {
        fs::remove_dir(directory)?;
    }
    fs::remove_file(file)?;
    fs::remove_dir_all(odd)?;
    package.check_no_leftovers()
}

/// Prefixes with one byte share one name for their stages.
#[test]
fn a_leftover_does_not_take_the_stage_of_another_prefix() -> Result {
    for point in ["parked", "unrecorded", "removed"] {
        let (_dir, parent) = private_parent()?;
        let package = Package::installed(&parent)?;
        package.make_old()?;
        assert!(package.stopped_at(point)?);

        let other = parent.join("m");
        fs::DirBuilder::new().mode(0o700).create(&other)?;
        let reserved = File::open(&other)?;
        let marker = recover_stage(&reserved, &other, &package.store())?;
        let stage = Stage::create(&other, marker)?;
        fs::write(stage.tree.join("keep"), "keep")?;
        assert_eq!(stage.tree, parent.join("@"));
        assert!(matches!(package.refresh(), Err(RefreshError::Local(_))));
        assert_eq!(fs::read(stage.tree.join("keep"))?, b"keep");
        drop(stage);
        fs::remove_dir(other)?;
        assert!(matches!(package.refresh()?, Refreshed::Same(_)));
        package.check_no_leftovers()?;
    }
    Ok(())
}

#[test]
fn only_one_refresh_at_a_time() -> Result {
    let (_dir, parent) = private_parent()?;
    let package = Package::installed(&parent)?;
    let other = File::open(package.prefix())?;
    other.try_lock()?;
    let error = package.refused()?;
    assert!(matches!(error, RefreshError::Local(e) if e.kind() == io::ErrorKind::WouldBlock));
    Ok(())
}

/// The files that are hard links to the originals are neither read nor changed.
#[cfg(target_os = "linux")]
#[test]
fn a_package_with_links_to_the_originals_is_refreshed() -> Result {
    let (_dir, parent) = private_parent()?;
    let package = Package::new(&parent, texts)?;
    let registry = jdix_store::gc::Registry::initialize(&package.store())?;
    registry.enable_links()?;
    package.install("r")?;
    let inode = |path: PathBuf| path.metadata().map(|meta| meta.ino());
    let original = inode(package.original(ROOT).join("share/plain"))?;
    let linked = inode(package.copy("demo-1.0").join("share/plain"))? == original;
    assert!(matches!(package.refresh()?, Refreshed::Same(_)));
    package.make_old()?;
    assert!(matches!(package.refresh()?, Refreshed::Replaced(_)));
    let now = inode(package.copy("demo-1.0").join("share/plain"))?;
    assert_eq!(now == original, linked);
    package.check_no_leftovers()
}

/// A program that runs goes on, and starts and loads what is in the new package.
#[cfg(target_os = "macos")]
#[test]
fn signed_programs_run_through_the_exchange() -> Result {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, Ordering};

    let run = |command: &mut Command| -> Result<String> {
        let output = command.output()?;
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{command:?}: {error}");
        Ok(String::from_utf8(output.stdout)?)
    };
    let (_dir, parent) = private_parent()?;
    let package = Package::new(&parent, |root, dependency| {
        texts(root, dependency)?;
        let source = parent.join("source.c");
        fs::write(
            &source,
            r#"
            #include <dlfcn.h>
            #include <stdio.h>
            #include <unistd.h>
            #ifdef LIBRARY
            const char *late(void) { return "library BUILD-NEW"; }
            #else
            int main(int count, char **arguments) {
                puts("program BUILD-NEW");
                fflush(stdout);
                if (count > 1) return 0;
                getchar();
                void *library = dlopen(DEPENDENCY "/late.dylib", RTLD_NOW);
                if (!library) { fputs(dlerror(), stderr); return 1; }
                puts(((const char *(*)(void))dlsym(library, "late"))());
                FILE *text = fopen(ROOT "/share/text", "r");
                char line[256];
                if (!text || !fgets(line, sizeof line, text)) return 2;
                puts(line);
                fflush(stdout);
                execl(ROOT "/bin/program", "program", "end", (char *)0);
                return 3;
            }
            #endif
            "#,
        )?;
        let cc = |output: &Path, more: &[&str]| {
            let paths = [("ROOT", ROOT), ("DEPENDENCY", DEPENDENCY)]
                .map(|(name, path)| format!("-D{name}=\"{path}\""));
            run(Command::new("/usr/bin/cc")
                .args(paths)
                .args(more)
                .arg("-o")
                .args([output, &source]))
        };
        cc(&root.join("bin/program"), &[])?;
        let name = format!("{DEPENDENCY}/late.dylib");
        cc(
            &dependency.join("late.dylib"),
            &["-DLIBRARY", "-dynamiclib", "-install_name", &name],
        )?;
        fs::remove_file(&source)?;
        Ok(())
    })?;
    package.install("r")?;

    let program = package.copy("demo-1.0").join("bin/program");
    let library = package.copy("library-2.0").join("late.dylib");
    for file in [&program, &library] {
        change(file.parent().unwrap(), |_| {
            let bytes = fs::read(file)?;
            let at = bytes.windows(9).position(|part| part == b"BUILD-NEW");
            let mut old = bytes.clone();
            old[at.unwrap()..][..9].copy_from_slice(b"BUILD-OLD");
            replace(file, &old)?;
            fs::set_permissions(file, fs::Permissions::from_mode(0o755))?;
            let signed = Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-"])
                .arg(file)
                .status()?;
            assert!(signed.success());
            fs::set_permissions(file, fs::Permissions::from_mode(0o555))
        })?;
    }
    let mut running = Command::new(&program)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut lines = BufReader::new(running.stdout.take().unwrap()).lines();
    assert_eq!(lines.next().unwrap()?, "program BUILD-OLD");

    // Started again and again meanwhile.
    let (started, done) = (AtomicBool::new(false), AtomicBool::new(false));
    let (refreshed, seen) = std::thread::scope(|scope| {
        let starts = scope.spawn(|| {
            let mut seen = BTreeMap::<Vec<u8>, usize>::new();
            loop {
                let last = done.load(Ordering::SeqCst);
                let output = Command::new(&program).arg("end").output().unwrap();
                assert!(output.status.success(), "{output:?}");
                *seen.entry(output.stdout).or_default() += 1;
                started.store(true, Ordering::SeqCst);
                if last {
                    return seen;
                }
            }
        });
        while !started.load(Ordering::SeqCst) && !starts.is_finished() {
            std::thread::yield_now();
        }
        let refreshed = package.refresh();
        done.store(true, Ordering::SeqCst);
        (refreshed, starts.join().unwrap())
    });
    assert!(matches!(refreshed?, Refreshed::Replaced(_)));
    let expected =
        ["program BUILD-NEW\n", "program BUILD-OLD\n"].map(|text| text.as_bytes().to_vec());
    assert!(seen.keys().eq(expected.iter()), "{seen:?}");
    eprintln!("{} starts, all good", seen.values().sum::<usize>());

    running.stdin.take().unwrap().write_all(b"\n")?;
    let rest = lines.collect::<io::Result<Vec<_>>>()?;
    assert!(running.wait()?.success());
    let text = fs::read_to_string(package.copy("demo-1.0").join("share/text"))?;
    assert_eq!(rest, ["library BUILD-NEW", &text, "program BUILD-NEW"]);
    for file in [&program, &library] {
        run(Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(file))?;
    }
    package.check_no_leftovers()
}
