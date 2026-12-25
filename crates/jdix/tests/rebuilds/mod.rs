//! A package that no cache has is relocated once. Later builds check that
//! copy and use it. Each relocation keeps a prefix of its own, so counting
//! the prefixes counts the relocations.
use crate::support::{Fixture, Node, assert_success, stderr, stdout};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// A flake whose package `local` has to be built here. Its output names
/// itself, so its relocated bytes depend on the prefix.
fn fixture() -> Option<Fixture> {
    let shell = crate::sandbox_shell()?;
    let fx = Fixture::new();
    edit_flake(
        &fx,
        "      fail = mk",
        r#"      sh = mk "sh-${hello.name}" { };
      stdenv = mk "stdenv-${hello.name}" { shell = "${sh}/bin/sh"; };
      local = derivation {
        name = "local-${hello.name}";
        inherit system stdenv;
        builder = "${sh}/bin/sh";
        args = [ "-c" "printf 'one %s\\n' \"$out\" > \"$out\"" ];
      };
      fail = mk"#,
    );
    edit_flake(
        &fx,
        "inherit hello fail;",
        "inherit hello fail sh stdenv local;",
    );
    let bin = Node::Dir(vec![("sh", Node::File(shell, true))]);
    fx.publish("sh", &Node::Dir(vec![("bin", bin)]), &fx.trusted);
    fx.publish("stdenv", &Node::Dir(vec![]), &fx.trusted);
    Some(fx)
}

fn edit_flake(fx: &Fixture, from: &str, to: &str) {
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains(from), "{text}");
    fs::write(&path, text.replacen(from, to, 1)).unwrap();
}

fn command(fx: &Fixture) -> Command {
    let mut command = fx.shim();
    command.args(["build", ".#local", "--no-link", "--print-out-paths", "-v"]);
    command
}

/// The path a finished build printed. Its contents must be right.
fn built(out: &Output) -> PathBuf {
    assert_success_of(out);
    let path = PathBuf::from(stdout(out).trim());
    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(text, format!("one {}\n", path.display()));
    path
}

fn assert_success_of(out: &Output) {
    assert_eq!(out.status.code(), Some(0), "{}", stderr(out));
}

fn build(fx: &Fixture) -> PathBuf {
    built(&command(fx).output().unwrap())
}

/// `<root>/<id>` of a path in a kept prefix.
fn prefix_of(fx: &Fixture, path: &Path) -> PathBuf {
    let root = fx.canonical_root();
    let id = path.strip_prefix(&root).unwrap().iter().next().unwrap();
    root.join(id)
}

fn edit_json(path: &Path, edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>)) {
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    edit(value.as_object_mut().unwrap());
    fs::write(path, value.to_string()).unwrap();
}

/// The record of the one local build.
fn record(fx: &Fixture) -> PathBuf {
    let mut found = Vec::new();
    for entry in fs::read_dir(fx.root.join("runtime")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "json")
            && let Ok(text) = fs::read_to_string(&path)
            && text.contains("\"pin\"")
        {
            found.push(path);
        }
    }
    assert_eq!(found.len(), 1);
    found.remove(0)
}

fn recorded_prefix(fx: &Fixture) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(&fs::read(record(fx)).unwrap()).unwrap();
    value
        .get("prefix")
        .map(|id| id.as_str().unwrap().to_owned())
}

#[test]
fn a_second_build_does_not_relocate_again() {
    let Some(fx) = fixture() else { return };
    let path = build(&fx);
    let inode = fs::metadata(&path).unwrap().ino();
    for _ in 0..2 {
        assert_eq!(build(&fx), path);
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(fx.prefixes().len(), 1);
    }
}

/// jdix 1.4 and earlier recorded no prefix.
#[test]
fn a_build_recorded_without_its_prefix_is_relocated_once_more() {
    let Some(fx) = fixture() else { return };
    let first = build(&fx);
    edit_json(&record(&fx), |record| {
        assert!(record.remove("prefix").is_some());
    });
    let second = build(&fx);
    assert_ne!(second, first);
    assert_eq!(build(&fx), second);
    assert_eq!(fx.prefixes().len(), 2);
}

/// The new copy is complete, so the build succeeds as it did before there
/// was anything to record.
#[test]
fn a_record_that_cannot_be_written_only_costs_another_relocation() {
    if rustix::process::geteuid().is_root() {
        crate::support::skipped("root can write everywhere");
        return;
    }
    let Some(fx) = fixture() else { return };
    let first = build(&fx);
    edit_json(&record(&fx), |record| {
        record.remove("prefix");
    });
    let runtime = fx.root.join("runtime");
    let mode = |mode| fs::set_permissions(&runtime, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o500);
    let out = command(&fx).output().unwrap();
    mode(0o700);
    let second = built(&out);
    assert_ne!(second, first);
    assert!(stderr(&out).contains("recording "), "{}", stderr(&out));
    assert_eq!(recorded_prefix(&fx), None);
    let third = build(&fx);
    assert_ne!(third, second);
    assert_eq!(build(&fx), third);
}

/// Where the host adds attributes to new files, no copy can pass the check.
/// Then none is recorded, and no build compares one for nothing. A default
/// access control list, which new directories inherit, stands in for SELinux.
#[cfg(target_os = "linux")]
#[test]
fn a_copy_that_can_never_pass_is_not_recorded() {
    let Some(fx) = fixture() else { return };
    let root = fx.canonical_root();
    // Version 2: owner rwx, group and others r-x, as the mode says anyway.
    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, access) in [(1u16, 7u16), (4, 5), (0x20, 5)] {
        acl.extend(tag.to_le_bytes());
        acl.extend(access.to_le_bytes());
        acl.extend(u32::MAX.to_le_bytes());
    }
    let flags = rustix::fs::XattrFlags::empty();
    match rustix::fs::setxattr(&root, "system.posix_acl_default", &acl, flags) {
        Ok(()) => {}
        Err(rustix::io::Errno::NOTSUP) => return,
        Err(err) => panic!("{err}"),
    }
    for relocations in 1..=2 {
        let out = command(&fx).output().unwrap();
        built(&out);
        let log = stderr(&out);
        assert!(log.contains("later builds cannot reuse "), "{log}");
        assert!(!log.contains("again, not using "), "{log}");
        assert_eq!(recorded_prefix(&fx), None);
        assert_eq!(fx.prefixes().len(), relocations);
    }
}

/// Whatever changed in the kept copy, it is never used again and never
/// repaired.
#[test]
fn a_changed_copy_is_relocated_again() {
    type Change = fn(&Path);
    let changes: [(&str, Change); 6] = [
        ("contents of the same size and time", |path| {
            let text = fs::read_to_string(path).unwrap();
            let modified = fs::metadata(path).unwrap().modified().unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
            fs::write(path, text.replacen("one", "two", 1)).unwrap();
            let file = fs::File::options().write(true).open(path).unwrap();
            file.set_modified(modified).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o444)).unwrap();
        }),
        ("mode", |path| {
            fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
        }),
        ("missing file", |path| fs::remove_file(path).unwrap()),
        ("link in place of the file", |path| {
            let copy = path.parent().unwrap().parent().unwrap().join("copy");
            fs::rename(path, &copy).unwrap();
            std::os::unix::fs::symlink(&copy, path).unwrap();
        }),
        ("another file beside it", |path| {
            fs::write(path.with_file_name("extra"), "extra").unwrap();
        }),
        ("missing marker", |path| {
            let prefix = path.parent().unwrap().parent().unwrap();
            fs::remove_file(prefix.join("marker.json")).unwrap();
        }),
    ];
    let Some(fx) = fixture() else { return };
    let mut path = build(&fx);
    for (n, (what, change)) in changes.into_iter().enumerate() {
        change(&path);
        let next = build(&fx);
        assert_ne!(next, path, "{what}");
        assert_eq!(fx.prefixes().len(), n + 2, "{what}");
        assert_eq!(build(&fx), next, "{what}");
        assert_eq!(fx.prefixes().len(), n + 2, "{what}");
        path = next;
    }
}

/// Even if its bytes are the same: that is not known until this version has
/// relocated it.
#[test]
fn a_copy_of_another_transform_version_is_relocated_again() {
    let Some(fx) = fixture() else { return };
    let mut path = build(&fx);
    let current = jdix_relocate::TRANSFORM_VERSION;
    // jdix 1.4 and earlier did not write the version at all.
    for version in [Some(current - 1), Some(current + 1), None] {
        edit_json(&prefix_of(&fx, &path).join("marker.json"), |marker| {
            assert_eq!(marker["transform_version"], current);
            match version {
                Some(version) => marker["transform_version"] = version.into(),
                None => _ = marker.remove("transform_version"),
            }
        });
        let next = build(&fx);
        assert_ne!(next, path, "{version:?}");
        assert_eq!(build(&fx), next, "{version:?}");
        path = next;
    }
    assert_eq!(fx.prefixes().len(), 4);
}

/// A record that names another prefix doesn't make its contents fit.
#[test]
fn a_copy_for_another_prefix_is_not_used() {
    let Some(fx) = fixture() else { return };
    let path = build(&fx);
    let prefix = prefix_of(&fx, &path);
    // The same files, as another prefix, still name the first one.
    let id = "zz";
    let moved = fx.canonical_root().join(id);
    if moved == prefix {
        return;
    }
    let copied = Command::new("cp")
        .args(["-Rp"])
        .arg(&prefix)
        .arg(&moved)
        .status()
        .unwrap();
    assert!(copied.success());
    edit_json(&record(&fx), |record| record["prefix"] = id.into());
    let next = build(&fx);
    assert_ne!(next, path);
    assert!(!next.starts_with(&moved));

    // Nor does another package's prefix.
    fx.publish("hello", &crate::support::hello_tree(), &fx.trusted);
    let hello = crate::build_path(&fx, ".#hello");
    let id = prefix_of(&fx, &hello);
    let id = id.file_name().unwrap().to_str().unwrap();
    edit_json(&record(&fx), |record| record["prefix"] = id.into());
    let last = build(&fx);
    assert!(![path, next, hello].contains(&last));

    // Nor anything outside the root.
    edit_json(&record(&fx), |record| record["prefix"] = "..".into());
    assert_ne!(build(&fx), last);
}

#[test]
fn a_changed_input_is_built_and_relocated_again() {
    let Some(fx) = fixture() else { return };
    let first = build(&fx);
    edit_flake(&fx, "printf 'one %s", "printf 'two %s");
    let out = command(&fx).output().unwrap();
    assert_success_of(&out);
    let second = PathBuf::from(stdout(&out).trim());
    assert_ne!(second, first);
    let text = fs::read_to_string(&second).unwrap();
    assert_eq!(text, format!("two {}\n", second.display()));
    assert_eq!(fx.prefixes().len(), 2);
    // Both are still known.
    edit_flake(&fx, "printf 'two %s", "printf 'one %s");
    assert_eq!(build(&fx), first);
    assert_eq!(fx.prefixes().len(), 2);
}

/// The second waits for the first, then uses its result.
#[test]
fn builds_at_the_same_time_share_one_copy() {
    let Some(fx) = fixture() else { return };
    let start = || {
        command(&fx)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    for _ in 0..2 {
        let running = [start(), start(), start()];
        let paths = running.map(|child| built(&child.wait_with_output().unwrap()));
        assert!(paths.iter().all(|path| *path == paths[0]), "{paths:?}");
        assert_eq!(fx.prefixes().len(), 1);
    }
}

/// Kill the first build, and make the states that a later kill can leave.
/// None of them is taken for a finished copy.
#[test]
fn an_interrupted_build_leaves_nothing_that_is_used() {
    let Some(fx) = fixture() else { return };
    let mut child = command(&fx)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !fx.root.join("local").is_dir()
        && child.try_wait().unwrap().is_none()
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(1));
    }
    let _ = child.kill();
    child.wait().unwrap();
    let path = build(&fx);
    assert_eq!(recorded_prefix(&fx).as_deref(), prefix_id(&fx, &path));

    // Killed after the copy was kept, before the record named it.
    edit_json(&record(&fx), |record| {
        record.remove("prefix");
    });
    let next = build(&fx);
    assert_ne!(next, path);
    // A copy without its marker was never finished.
    fs::remove_file(prefix_of(&fx, &next).join("marker.json")).unwrap();
    let last = build(&fx);
    assert_ne!(last, next);
    assert_eq!(build(&fx), last);
}

fn prefix_id<'a>(fx: &Fixture, path: &'a Path) -> Option<&'a str> {
    path.strip_prefix(fx.canonical_root())
        .unwrap()
        .iter()
        .next()?
        .to_str()
}

#[test]
fn collection_keeps_a_linked_copy_that_is_then_reused() {
    let Some(fx) = fixture() else { return };
    let link = fx.flake.with_file_name("result");
    let linked = |fx: &Fixture| {
        let out = fx
            .shim()
            .args(["build", ".#local", "--out-link"])
            .arg(&link)
            .output()
            .unwrap();
        assert_success(&out);
        fs::read_link(&link).unwrap()
    };
    let collect = || {
        let out = fx.shim().args(["store", "gc"]).output().unwrap();
        assert_success(&out);
    };
    let path = linked(&fx);
    collect();
    assert_eq!(build(&fx), path);
    // The reused copy gets its root from a new link too.
    fs::remove_file(&link).unwrap();
    assert_eq!(linked(&fx), path);
    collect();
    assert_eq!(build(&fx), path);
    assert_eq!(fx.prefixes().len(), 1);

    // Without a link it is collected, and the next build makes another.
    fs::remove_file(&link).unwrap();
    collect();
    assert_eq!(fx.prefixes().len(), 0);
    build(&fx);
    build(&fx);
    assert_eq!(fx.prefixes().len(), 1);
}

/// This needs no sandbox: a fixed output is fetched by its hash.
#[test]
fn a_fetched_package_is_not_relocated_again() {
    use sha2::{Digest, Sha256};
    let fx = Fixture::new();
    let body = b"fetched\n";
    let hash = hex::encode(Sha256::digest(body));
    edit_flake(
        &fx,
        "      fail = mk",
        &format!(
            r#"      src = derivation {{
        name = "src-${{hello.name}}";
        inherit system;
        builder = "/bin/sh";
        __structuredAttrs = true;
        urls = [ "https://src.example/src" ];
        outputHashMode = "flat";
        outputHashAlgo = "sha256";
        outputHash = "{hash}";
      }};
      fail = mk"#
        ),
    );
    edit_flake(&fx, "inherit hello fail;", "inherit hello fail src;");
    let ca = fx.base.join("ca.pem");
    let proxy = crate::inputs::serve(BTreeMap::from([("/src", body.to_vec())]), &ca);
    let fetch = || {
        let out = fx
            .shim()
            .env("SSL_CERT_FILE", &ca)
            .env("https_proxy", &proxy)
            .args(["build", ".#src", "--no-link", "--print-out-paths"])
            .output()
            .unwrap();
        assert_success_of(&out);
        let path = PathBuf::from(stdout(&out).trim());
        assert_eq!(fs::read(&path).unwrap(), body);
        path
    };
    let path = fetch();
    assert_eq!(fetch(), path);
    assert_eq!(fx.prefixes().len(), 1);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&path, b"changed\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    assert_ne!(fetch(), path);
    assert_eq!(fx.prefixes().len(), 2);
}
