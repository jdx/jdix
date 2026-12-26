//! Local builds refer to one relocated copy of their signed dependencies, in
//! `<root>/jdixs`, unless `--self-contained` asks for a copy of their own.
use crate::support::{Fixture, KEY_NAME, Node, assert_success, publish_with, stderr, stdout};
use std::collections::BTreeMap;
use std::fs;
use std::ops::{Deref, DerefMut};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

#[cfg(target_os = "linux")]
mod shells;

/// A root as short as a user's, so that there is room for digests in the names.
pub(crate) struct Shared {
    fx: Fixture,
    short: Option<tempfile::TempDir>,
}

impl Deref for Shared {
    type Target = Fixture;
    fn deref(&self) -> &Fixture {
        &self.fx
    }
}

impl DerefMut for Shared {
    fn deref_mut(&mut self) -> &mut Fixture {
        &mut self.fx
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let _ = jdix_relocate::remove_tree(self.short.take().unwrap().path());
    }
}

/// `one` and `two` are built here. Both name `tool`, which names `lib`. Only
/// `two` names `more`.
pub(crate) fn fixture() -> Option<Shared> {
    let shell = crate::sandbox_shell()?;
    let mut fx = Fixture::new();
    // The usual temporary directory has a long name on macOS.
    #[cfg(target_os = "linux")]
    let tmp = crate::support::memory();
    #[cfg(target_os = "macos")]
    let tmp = Path::new("/tmp").canonicalize().unwrap();
    let root = tempfile::Builder::new()
        .prefix("s")
        .rand_bytes(6)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(tmp)
        .unwrap();
    fx.root = root.path().join("r");
    let path = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&path).unwrap();
    let packages = r#"      sh = mk "sh-1" { };
      stdenv = mk "stdenv-1" { shell = "${sh}/bin/sh"; };
      lib = mk "lib-1" { };
      tool = mk "tool-1" { inherit lib; };
      more = mk "more-1" { };
      local = name: text: derivation {
        inherit name system stdenv;
        builder = "${sh}/bin/sh";
        args = [ "-c" "printf '%s\n' \"$out\" ${text} > \"$out\"" ];
      };
      one = local "one-1" "${tool}/tool";
      two = local "two-1" "${tool}/tool ${more}/more";
      shell = local "shell-1" "${sh}/bin/sh";
      fail = mk"#;
    let text = text.replacen("      fail = mk", packages, 1).replacen(
        "inherit hello fail;",
        "inherit hello fail sh stdenv lib tool more one two shell;",
        1,
    );
    fs::write(&path, text).unwrap();

    let bin = Node::Dir(vec![("sh", Node::File(shell, true))]);
    fx.publish("sh", &Node::Dir(vec![("bin", bin)]), &fx.trusted);
    fx.publish("stdenv", &Node::Dir(vec![]), &fx.trusted);
    let (lib, tool, more) = (fx.out_path("lib"), fx.out_path("tool"), fx.out_path("more"));
    let publish = |path: &str, references: &[&str], name: &'static str, text: String| {
        let tree = Node::Dir(vec![(name, Node::File(text.into_bytes(), false))]);
        publish_with(&fx.cache, path, references, &tree, &fx.trusted, KEY_NAME);
    };
    // The library names what it has no reference to.
    publish(&lib, &[], "lib", format!("{lib} not {more}\n"));
    publish(&tool, &[&lib], "tool", format!("{tool} {lib}/lib\n"));
    publish(&more, &[], "more", format!("{more}\n"));
    Some(Shared {
        fx,
        short: Some(root),
    })
}

fn command(fx: &Fixture, package: &str, options: &[&str]) -> Command {
    let mut command = fx.jdix();
    command.args(["build", &format!(".#{package}")]);
    command.args(options);
    command
}

fn path_of(out: &Output) -> PathBuf {
    assert_success(out);
    PathBuf::from(stdout(out).trim())
}

fn build(fx: &Fixture, package: &str) -> PathBuf {
    path_of(&command(fx, package, &[]).output().unwrap())
}

fn self_contained(fx: &Fixture, package: &str) -> PathBuf {
    path_of(
        &command(fx, package, &["--self-contained"])
            .output()
            .unwrap(),
    )
}

pub(crate) fn gc(fx: &Fixture, options: &[&str]) -> Output {
    let out = fx
        .shim()
        .args(["store", "gc"])
        .args(options)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    out
}

/// The shared objects by the end of their names.
fn share(fx: &Fixture) -> BTreeMap<String, PathBuf> {
    let Ok(entries) = fs::read_dir(fx.canonical_root().join("jdixs")) else {
        return BTreeMap::new();
    };
    entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| !path.ends_with(".jdix"))
        .map(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            (name.split_once('-').unwrap().1.to_owned(), path)
        })
        .collect()
}

fn names(fx: &Fixture) -> Vec<String> {
    share(fx).into_keys().collect()
}

fn inode(fx: &Fixture, name: &str) -> u64 {
    fs::metadata(&share(fx)[name]).unwrap().ino()
}

/// `<root>/<id>` of a built path.
fn prefix(path: &Path) -> &Path {
    path.parent().unwrap().parent().unwrap()
}

fn text(path: impl AsRef<Path>) -> String {
    fs::read_to_string(path).unwrap()
}

/// Everything `path` leads to is there and names what it should.
fn check(fx: &Fixture, path: &Path) {
    let built = text(path);
    let mut lines = built.lines();
    assert_eq!(lines.next().unwrap(), path.to_str().unwrap());
    let tool = Path::new(lines.next().unwrap());
    let line = text(tool);
    let (own, lib) = line.trim().split_once(' ').unwrap();
    assert_eq!(Path::new(own).join("tool"), tool);
    assert!(text(lib).starts_with(lib.strip_suffix("/lib").unwrap()));
    // The path that the library has no reference to leads nowhere.
    let line = text(lib);
    let dangling = line.trim().split_once(" not ").unwrap().1;
    assert!(dangling.contains("/_"), "{dangling}");
    assert!(fs::symlink_metadata(dangling).is_err());
    for line in lines {
        assert_eq!(text(line).trim(), line.strip_suffix("/more").unwrap());
    }
    assert!(tool.starts_with(fx.canonical_root()));
}

/// Nothing half-done is left.
fn check_clean(fx: &Fixture) {
    for entry in fs::read_dir(fx.canonical_root()).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        assert!(!name.starts_with(".gc-removing-"), "{name}");
        assert!(!path.join("s").exists(), "{name}");
    }
}

fn write_sealed(path: &Path, contents: &str) {
    let modified = fs::metadata(path).unwrap().modified().unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(path, contents).unwrap();
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(modified).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o444)).unwrap();
}

#[test]
fn builds_share_their_signed_dependencies() {
    let Some(fx) = fixture() else { return };
    let one = build(&fx, "one");
    check(&fx, &one);
    assert_eq!(names(&fx), ["lib-1", "tool-1"]);
    let before = inode(&fx, "lib-1");
    let two = build(&fx, "two");
    check(&fx, &two);
    assert_eq!(names(&fx), ["lib-1", "more-1", "tool-1"]);
    assert_eq!(inode(&fx, "lib-1"), before);
    for path in [&one, &two] {
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }
    // Again: checked, not copied.
    assert_eq!(build(&fx, "one"), one);
    assert_eq!(build(&fx, "two"), two);
    assert_eq!(inode(&fx, "lib-1"), before);
    assert_eq!(fx.prefixes().len(), 2);
    check_clean(&fx);
}

/// On macOS a relocated program needs a new signature.
#[test]
fn a_shared_program_starts() {
    let Some(fx) = fixture() else { return };
    let built = text(build(&fx, "shell"));
    let shell = Path::new(built.lines().nth(1).unwrap());
    assert!(shell.starts_with(fx.canonical_root().join("jdixs")));
    let out = Command::new(shell)
        .args(["-c", "echo started"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), "started\n");
}

/// Links to it must lead to its prefix, for collection as for `store info`.
#[test]
fn a_package_that_is_a_link_shares_nothing() {
    let Some(fx) = fixture() else { return };
    let path = fx.flake.join("flake.nix");
    let link = |name: &str| {
        format!(
            "      {name} = derivation {{\n        name = \"{name}-1\"; inherit system stdenv;\n        builder = \"${{sh}}/bin/sh\";\n        args = [ \"-c\" \"${{sh}}/bin/ln -s ${{tool}} \\\"$out\\\"\" ];\n      }};\n"
        )
    };
    let packages = format!("{}{}      one = local", link("la"), link("lb"));
    let text = text(&path)
        .replacen("      one = local", &packages, 1)
        .replacen("inherit hello fail sh ", "inherit hello fail la lb sh ", 1);
    fs::write(&path, text).unwrap();
    // BusyBox on Linux.
    #[cfg(target_os = "linux")]
    let ln = Node::Link("sh");
    #[cfg(target_os = "macos")]
    let ln = Node::File(crate::signed_copy("/bin/ln"), true);
    let bin = Node::Dir(vec![
        ("ln", ln),
        ("sh", Node::File(crate::sandbox_shell().unwrap(), true)),
    ]);
    fx.publish("sh", &Node::Dir(vec![("bin", bin)]), &fx.trusted);
    let links = ["la", "lb"].map(|name| {
        let link = fx.flake.with_file_name(name);
        let out = command(&fx, name, &["-o"]).arg(&link).output().unwrap();
        assert_success(&out);
        let info = fx.jdix().args(["store", "info"]).arg(&link).output();
        let info = stdout(&info.unwrap());
        assert!(info.contains(&format!("-{name}-1")), "{info}");
        link
    });
    assert!(names(&fx).is_empty());
    gc(&fx, &[]);
    for link in links {
        assert!(link.join("tool").exists());
    }
}

/// What was shared before does not change what a build gives.
#[test]
fn the_order_of_builds_changes_no_byte() {
    let Some(fx) = fixture() else { return };
    let contents = |fx: &Fixture| -> BTreeMap<String, (String, String)> {
        let file = |name: &str| name.split_once('-').unwrap().0.to_owned();
        share(fx)
            .into_iter()
            .map(|(name, path)| {
                let text = text(path.join(file(&name)));
                (name, (path.display().to_string(), text))
            })
            .collect()
    };
    build(&fx, "one");
    build(&fx, "two");
    let first = contents(&fx);
    jdix_relocate::remove_tree(&fx.root).unwrap();
    build(&fx, "two");
    let second = contents(&fx);
    assert_eq!(first, second);
    build(&fx, "one");
    assert_eq!(contents(&fx), first);
}

#[test]
fn a_self_contained_build_needs_nothing_else() {
    let Some(fx) = fixture() else { return };
    let one = self_contained(&fx, "one");
    assert!(names(&fx).is_empty());
    let whole = prefix(&one).to_owned();
    assert_eq!(fs::read_dir(whole.join("r")).unwrap().count(), 3);
    assert!(!text(&one).contains("/jdixs/"));
    assert_eq!(self_contained(&fx, "one"), one);

    // A build that shares is never taken for one, in whichever order.
    let two = build(&fx, "two");
    let own = self_contained(&fx, "two");
    assert_ne!(own, two);
    assert_eq!(self_contained(&fx, "two"), own);
    // One that has everything is as good without the option.
    assert_eq!(build(&fx, "two"), own);
    jdix_relocate::remove_tree(&fx.root.join("jdixs")).unwrap();
    let elsewhere = |path: &Path| fs::read_to_string(text(path).lines().nth(1).unwrap());
    elsewhere(&one).unwrap();
    elsewhere(&own).unwrap();
    assert!(elsewhere(&two).is_err());
}

#[test]
fn a_store_path_can_be_asked_for_self_contained() {
    let Some(fx) = fixture() else { return };
    let logical = fx.out_path("one");
    let by_path = |options: &[&str]| {
        let mut command = fx.jdix();
        command.args(["build", &logical]).args(options);
        command.output().unwrap()
    };
    let one = build(&fx, "one");
    assert_eq!(path_of(&by_path(&[])), one);
    let out = by_path(&["--self-contained"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("--self-contained first"),
        "{}",
        stderr(&out)
    );
    let own = self_contained(&fx, "one");
    assert_eq!(path_of(&by_path(&["--self-contained"])), own);
}

/// The store path of what only `two` names goes with it.
#[test]
fn collection_deletes_what_no_prefix_uses() {
    let Some(fx) = fixture() else { return };
    let link = fx.base.join("result");
    let out = command(&fx, "one", &["-o", link.to_str().unwrap()])
        .output()
        .unwrap();
    assert_success(&out);
    let one = fs::read_link(&link).unwrap();
    build(&fx, "two");
    let more = share(&fx)["more-1"].clone();

    let out = gc(&fx, &["--dry-run"]);
    let expected = format!(
        "{}\n{}\n2 store paths would be deleted\n",
        fx.out_path("two"),
        more.display()
    );
    assert_eq!(stdout(&out), expected);
    assert_eq!(names(&fx).len(), 3);
    let out = gc(&fx, &[]);
    assert!(
        stdout(&out).contains("2 store paths deleted, "),
        "{}",
        stdout(&out)
    );
    assert_eq!(names(&fx), ["lib-1", "tool-1"]);
    check(&fx, &one);
    assert_eq!(build(&fx, "one"), one);
    check(&fx, &build(&fx, "two"));

    fs::remove_file(&link).unwrap();
    gc(&fx, &[]);
    assert!(names(&fx).is_empty());
    assert!(fx.prefixes().is_empty());
    assert_eq!(
        fs::read_dir(fx.root.join("jdixs/.jdix")).unwrap().count(),
        0
    );
    check_clean(&fx);
}

/// A root can be a directory that other programs use too.
#[test]
fn collection_leaves_files_of_others_alone() {
    let Some(fx) = fixture() else { return };
    let collect = |fx: &Fixture| {
        let dry = stdout(&gc(fx, &["--dry-run"]));
        assert!(!dry.contains("jdixs"), "{dry}");
        gc(fx, &[]);
        let out = command(fx, "two", &["--self-contained"])
            .env("JDIX_AUTO_GC", "true")
            .env_remove("CI")
            .output()
            .unwrap();
        path_of(&out);
        assert!(fx.canonical_root().join("gc.last").exists());
        fs::remove_file(fx.canonical_root().join("gc.last")).unwrap();
    };
    // The name of a shared object, in a directory that jdix did not make.
    let object = "ABCDEFGH-lib-1";
    let theirs = |dir: &Path| {
        fs::create_dir_all(dir.join("keyrings")).unwrap();
        fs::write(dir.join("keyrings/login"), "secret").unwrap();
        fs::write(dir.join(object), "theirs").unwrap();
    };
    let kept = |dir: &Path| {
        assert_eq!(text(dir.join("keyrings/login")), "secret");
        assert_eq!(text(dir.join(object)), "theirs");
    };
    gc(&fx, &[]);
    let dir = fx.canonical_root().join("jdixs");
    theirs(&dir);
    for mode in [0o755, 0o700] {
        fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
        collect(&fx);
        kept(&dir);
        let out = command(&fx, "one", &[]).output().unwrap();
        assert!(!text(path_of(&out)).contains("/jdixs/"));
        assert!(stderr(&out).contains("not sharing"), "{}", stderr(&out));
        kept(&dir);
        gc(&fx, &[]);
    }
    let elsewhere = fx.canonical_root().with_file_name("elsewhere");
    fs::rename(&dir, &elsewhere).unwrap();
    fs::create_dir(elsewhere.join(".jdix")).unwrap();
    fs::set_permissions(elsewhere.join(".jdix"), fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &dir).unwrap();
    collect(&fx);
    kept(&elsewhere);
    fs::remove_file(&dir).unwrap();

    // Something else in jdix's own directory.
    build(&fx, "one");
    fs::write(dir.join("notes"), "mine").unwrap();
    fs::write(dir.join(".jdix/notes"), "mine").unwrap();
    gc(&fx, &[]);
    assert_eq!(text(dir.join("notes")), "mine");
    assert_eq!(text(dir.join(".jdix/notes")), "mine");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
}

/// `--max` stops before shared files too.
#[test]
fn collection_stops_at_its_limit() {
    let Some(fx) = fixture() else { return };
    build(&fx, "one");
    gc(&fx, &["--max", "1"]);
    assert!(fx.prefixes().is_empty());
    assert_eq!(names(&fx).len(), 2);
    gc(&fx, &["--max", "1"]);
    assert_eq!(names(&fx).len(), 1);
    gc(&fx, &[]);
    assert!(names(&fx).is_empty());
}

#[test]
fn collection_deletes_nothing_shared_that_it_cannot_account_for() {
    type Change = fn(&Path);
    let changes: [(&str, Change); 5] = [
        ("missing", |list| fs::remove_file(list).unwrap()),
        ("cut", |list| fs::write(list, "{\"version\":1").unwrap()),
        ("newer", |list| {
            let text = text(list).replace("\"version\":1", "\"version\":2");
            fs::write(list, text).unwrap();
        }),
        ("a directory", |list| {
            fs::remove_file(list).unwrap();
            fs::create_dir(list).unwrap();
        }),
        ("no marker either", |list| {
            fs::remove_file(list).unwrap();
            fs::write(list.with_file_name("marker.json"), "").unwrap();
        }),
    ];
    for (what, change) in changes {
        let Some(fx) = fixture() else { return };
        let link = fx.base.join("result");
        let out = command(&fx, "one", &["-o", link.to_str().unwrap()])
            .output()
            .unwrap();
        assert_success(&out);
        build(&fx, "two");
        change(&prefix(&fs::read_link(&link).unwrap()).join("shared.json"));
        for options in [&["--dry-run"][..], &[]] {
            let out = gc(&fx, options);
            let log = stderr(&out);
            assert!(log.contains("not deleting shared files: "), "{what}: {log}");
        }
        assert_eq!(names(&fx).len(), 3, "{what}");
        assert_eq!(fx.prefixes().len(), 1, "{what}");
        // Once that prefix is gone, too, nothing stands in the way.
        fs::remove_file(&link).unwrap();
        gc(&fx, &[]);
        assert!(names(&fx).is_empty(), "{what}");
    }
}

#[test]
fn a_damaged_shared_file_is_replaced() {
    let Some(fx) = fixture() else { return };
    let one = build(&fx, "one");
    let lib = share(&fx)["lib-1"].clone();
    let good = text(lib.join("lib"));
    let damage = || write_sealed(&lib.join("lib"), &good.to_uppercase());
    damage();
    assert_eq!(build(&fx, "one"), one);
    assert_eq!(text(lib.join("lib")), good);
    // Another build finds it without reading every byte.
    damage();
    build(&fx, "two");
    assert_eq!(text(lib.join("lib")), good);
    // So does one that finds a file too many, or another kind of file.
    fs::set_permissions(&lib, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(lib.join("extra"), "").unwrap();
    build(&fx, "one");
    assert!(!lib.join("extra").exists());
    jdix_relocate::remove_tree(&lib).unwrap();
    symlink("/", &lib).unwrap();
    build(&fx, "two");
    assert_eq!(text(lib.join("lib")), good);
    jdix_relocate::remove_tree(&lib).unwrap();
    assert_eq!(build(&fx, "one"), one);
    check(&fx, &one);
    assert_eq!(fx.prefixes().len(), 2);
    check_clean(&fx);
}

/// Names are digests cut to the room there is.
#[test]
fn an_object_that_another_prefix_uses_by_the_same_name_is_not_replaced() {
    let Some(fx) = fixture() else { return };
    let one = build(&fx, "one");
    let list = prefix(&one).join("shared.json");
    let lib = share(&fx)["lib-1"].clone();
    // As if another object had got the name.
    let other = "other\n";
    write_sealed(&lib.join("lib"), other);
    let logical = fx.out_path("lib");
    let changed = text(&list).replace(&logical, &logical.replace("-lib-1", "-bil-1"));
    fs::write(&list, changed).unwrap();
    let two = build(&fx, "two");
    assert_eq!(text(lib.join("lib")), other);
    assert!(!text(&two).contains("/jdixs/"));
    assert!(!prefix(&two).join("shared.json").exists());
}

#[cfg(debug_assertions)]
#[test]
fn a_killed_build_leaves_nothing_wrong() {
    let steps = ["listed", "staged", "published one", "published", "recorded"];
    for step in steps {
        for collected in [false, true] {
            let Some(fx) = fixture() else { return };
            let link = fx.base.join("result");
            let out = command(&fx, "one", &["-o", link.to_str().unwrap()])
                .output()
                .unwrap();
            assert_success(&out);
            let one = fs::read_link(&link).unwrap();
            let damaged = share(&fx)["lib-1"].join("lib");
            write_sealed(&damaged, "damaged");
            let out = command(&fx, "two", &[])
                .env("JDIX_TEST_SHARE_KILL", step)
                .output();
            assert_eq!(out.unwrap().status.code(), None, "{step}");
            // Whole or not there, and never the wrong one under a name.
            for (name, path) in share(&fx) {
                let own = text(path.join(name.split_once('-').unwrap().0));
                assert!(
                    own == "damaged" || own.starts_with(path.to_str().unwrap()),
                    "{step}"
                );
            }
            if collected {
                gc(&fx, &[]);
                assert_eq!(names(&fx), ["lib-1", "tool-1"], "{step}");
                assert_eq!(fx.prefixes().len(), 1);
                check_clean(&fx);
            }
            let two = build(&fx, "two");
            check(&fx, &two);
            assert_eq!(build(&fx, "one"), one, "{step}");
            check(&fx, &one);
            gc(&fx, &[]);
            assert_eq!(names(&fx), ["lib-1", "tool-1"], "{step}");
            check_clean(&fx);
        }
    }
}

#[test]
fn builds_and_collections_at_the_same_time_do_not_disturb_each_other() {
    let Some(fx) = fixture() else { return };
    let links = ["one", "two"].map(|name| fx.base.join(name));
    for _ in 0..5 {
        let mut running = Vec::new();
        for (name, link) in ["one", "two"].iter().zip(&links) {
            running.push(command(&fx, name, &["-o", link.to_str().unwrap()]));
            let mut collect = fx.shim();
            collect.args(["store", "gc"]);
            running.push(collect);
        }
        let running: Vec<_> = running
            .iter_mut()
            .map(|command| {
                command.stdout(Stdio::piped()).stderr(Stdio::piped());
                command.spawn().unwrap()
            })
            .collect();
        for child in running {
            let out = child.wait_with_output().unwrap();
            assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
        }
        for link in &links {
            check(&fx, &fs::read_link(link).unwrap());
            fs::remove_file(link).unwrap();
        }
    }
}

#[test]
fn a_long_root_has_self_contained_prefixes() {
    let Some(mut fx) = fixture() else { return };
    let parent = fx.root.parent().unwrap().canonicalize().unwrap();
    // One byte too many for eight digits, and still enough for the prefix.
    let root = "r".repeat(29 - parent.as_os_str().len() - 1);
    fx.root = fx.root.with_file_name(root);
    let one = build(&fx, "one");
    assert!(names(&fx).is_empty());
    assert!(!prefix(&one).join("shared.json").exists());
    assert_eq!(fs::read_dir(prefix(&one).join("r")).unwrap().count(), 3);
    assert_eq!(build(&fx, "one"), one);
    gc(&fx, &[]);
    assert!(fx.prefixes().is_empty());
}

/// Where the host adds something to every new file, no check could pass.
#[cfg(target_os = "linux")]
#[test]
fn a_host_that_adds_attributes_shares_nothing() {
    let Some(fx) = fixture() else { return };
    build(&fx, "one");
    gc(&fx, &[]);
    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, access) in [(1u16, 7u16), (4, 5), (0x20, 5)] {
        acl.extend(tag.to_le_bytes());
        acl.extend(access.to_le_bytes());
        acl.extend(u32::MAX.to_le_bytes());
    }
    let flags = rustix::fs::XattrFlags::empty();
    for dir in ["", "jdixs"] {
        let dir = fx.canonical_root().join(dir);
        match rustix::fs::setxattr(&dir, "system.posix_acl_default", &acl, flags) {
            Ok(()) => {}
            Err(rustix::io::Errno::NOTSUP) => return,
            Err(err) => panic!("{err}"),
        }
    }
    let out = command(&fx, "one", &[]).output().unwrap();
    let one = path_of(&out);
    assert!(!stderr(&out).contains("not sharing"), "{}", stderr(&out));
    assert!(names(&fx).is_empty());
    assert!(!text(one).contains("/jdixs/"));
}

/// A program that looks for files next to itself finds those of its own
/// package, through the link that a build made to it.
#[cfg(target_os = "linux")]
#[test]
fn a_program_runs_from_a_shared_dependency() {
    let Some(fx) = fixture() else { return };
    let path = fx.flake.join("flake.nix");
    let text = text(&path);
    let text = text
        .replacen("      one = local", "      say = mk \"say-1\" { };\n      app = derivation {\n        name = \"app-1\"; inherit system stdenv;\n        builder = \"${sh}/bin/sh\";\n        args = [ \"-c\" \"${sh}/bin/mkdir \\\"$out\\\"; ${sh}/bin/ln -s ${say}/say \\\"$out/app\\\"\" ];\n      };\n      one = local", 1)
        .replacen("inherit hello fail sh ", "inherit hello fail say app sh ", 1)
        .replacen("\"${hello}/bin/hello\"", "\"${app}/app\"", 1);
    fs::write(&path, text).unwrap();
    let shell = crate::sandbox_shell().unwrap();
    let bin = Node::Dir(vec![
        ("ln", Node::Link("sh")),
        ("mkdir", Node::Link("sh")),
        ("sh", Node::File(shell, true)),
    ]);
    fx.publish("sh", &Node::Dir(vec![("bin", bin)]), &fx.trusted);
    let (say, sh) = (fx.out_path("say"), fx.out_path("sh"));
    let script =
        format!("#!{sh}/bin/sh\nread line < \"$(readlink -f \"$0\")-text\"\necho \"$line $1\"\n");
    let tree = Node::Dir(vec![
        ("say", Node::File(script.into_bytes(), true)),
        ("say-text", Node::File(b"beside\n".to_vec(), false)),
    ]);
    publish_with(&fx.cache, &say, &[&sh], &tree, &fx.trusted, KEY_NAME);
    for _ in 0..2 {
        let out = fx
            .jdix()
            .args(["run", ".#hello", "--", "me"])
            .output()
            .unwrap();
        assert_success(&out);
        assert_eq!(stdout(&out), "beside me\n");
        assert_eq!(names(&fx), ["say-1", "sh-1"]);
    }
}
