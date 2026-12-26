//! Local builds take the objects that a cache signed from the store that they
//! share with substituted packages. What nobody signed stays with each build.
//!
//! The cache is a directory, so a test sees that nothing is downloaded by
//! taking the archives away.
use crate::support::{Fixture, Node, assert_success, stderr, stdout};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// A flake whose package `local` runs `script` in the sandbox, with a source of
/// its own. `other` is in the cache too, but `local` doesn't use it.
pub(crate) fn fixture(script: &str) -> Option<Fixture> {
    let shell = crate::sandbox_shell()?;
    let fx = Fixture::new();
    let flake = fx.flake.join("flake.nix");
    let text = fs::read_to_string(&flake).unwrap();
    let text = text
        .replacen(
            "      fail = mk",
            r#"      sh = mk "sh-${hello.name}" { };
      other = mk "other-${hello.name}" { };
      stdenv = mk "stdenv-${hello.name}" { shell = "${sh}/bin/sh"; };
      local = derivation {
        name = "local-${hello.name}";
        inherit system stdenv;
        src = ./secret;
        builder = "${sh}/bin/sh";
        args = [ "-c" (builtins.readFile ./script) ];
        tool = "${sh}";
      };
      fail = mk"#,
            1,
        )
        .replacen(
            "inherit hello fail;",
            "inherit hello fail sh other stdenv local;",
            1,
        );
    assert!(text.contains("stdenv local;"), "{text}");
    fs::write(&flake, text).unwrap();
    fs::write(fx.flake.join("secret"), "first\n").unwrap();
    fs::write(fx.flake.join("script"), script).unwrap();
    // By that name, busybox also runs its other programs.
    let busybox = Node::File(shell.clone(), true);
    #[cfg_attr(target_os = "linux", expect(unused_mut))]
    let mut bin = vec![("busybox", busybox), ("sh", Node::File(shell, true))];
    // There it is only a shell.
    #[cfg(target_os = "macos")]
    for name in ["mkdir", "chmod"] {
        let program = crate::signed_copy(&format!("/bin/{name}"));
        bin.insert(1, (name, Node::File(program, true)));
    }
    let bin = Node::Dir(bin);
    let data = Node::File(b"data\n".to_vec(), false);
    fx.publish(
        "sh",
        &Node::Dir(vec![("bin", bin), ("data", data)]),
        &fx.trusted,
    );
    fx.publish("stdenv", &Node::Dir(vec![]), &fx.trusted);
    let other = Node::Dir(vec![("file", Node::File(b"other\n".to_vec(), false))]);
    fx.publish("other", &other, &fx.trusted);
    Some(fx)
}

/// Writes the source if the data of the shell's package is right.
pub(crate) const COPY: &str =
    r#"read line < "$src"; read data < "$tool/data"; [ $data = data ] && echo "$line" > "$out""#;

/// Build `attr` of the fixture's flake, or a whole installable with a `#`.
pub(crate) fn command(fx: &Fixture, attr: &str) -> Command {
    let mut command = fx.shim();
    let own = format!(".#{attr}");
    command
        .args(["build", "-v", "--no-link", "--print-out-paths"])
        .arg(if attr.contains('#') { attr } else { &own });
    command
}

pub(crate) fn build(fx: &Fixture) -> Output {
    command(fx, "local").output().unwrap()
}

/// The text of a finished build.
pub(crate) fn text(out: &Output) -> String {
    assert_success(out);
    fs::read_to_string(stdout(out).trim()).unwrap()
}

pub(crate) fn edit(fx: &Fixture, secret: &str) {
    fs::write(fx.flake.join("secret"), format!("{secret}\n")).unwrap();
}

pub(crate) fn shared(fx: &Fixture) -> PathBuf {
    fx.root.join("runtime/store")
}

pub(crate) fn names(store: &Path) -> BTreeSet<String> {
    let entries = fs::read_dir(store).unwrap();
    entries
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

pub(crate) fn name_of(fx: &Fixture, attr: &str) -> String {
    fx.out_path(attr)["/nix/store/".len()..].to_owned()
}

/// A file of the shell's package in the shared store.
pub(crate) fn data(fx: &Fixture) -> PathBuf {
    shared(fx).join(name_of(fx, "sh")).join("data")
}

/// Take the archives out of the cache, or put them back.
pub(crate) fn archives(fx: &Fixture, there: bool) {
    let (nar, away) = (fx.cache.join("nar"), fx.cache.join("away"));
    let (from, to) = if there { (away, nar) } else { (nar, away) };
    fs::rename(from, to).unwrap();
}

/// Change one byte of [data], and nothing else that shows.
pub(crate) fn damage(fx: &Fixture) {
    let path = data(fx);
    let mode = fs::metadata(&path).unwrap().permissions();
    let time = fs::metadata(&path).unwrap().modified().unwrap();
    let mut bytes = fs::read(&path).unwrap();
    bytes[0] ^= 1;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(&path, bytes).unwrap();
    let file = fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(time).unwrap();
    fs::set_permissions(&path, mode).unwrap();
}

#[test]
fn an_edit_downloads_no_signed_object_again() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    archives(&fx, false);
    for secret in ["second", "third"] {
        edit(&fx, secret);
        assert_eq!(text(&build(&fx)), format!("{secret}\n"));
    }
    // Neither does a build that is there already.
    assert_eq!(text(&build(&fx)), "third\n");
}

/// Sources, derivations and outputs can have secrets. Only what a cache signed
/// is shared.
#[test]
fn only_signed_objects_are_shared() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    let signed = ["sh", "stdenv"].map(|attr| name_of(&fx, attr));
    assert_eq!(names(&shared(&fx)), BTreeSet::from(signed));
    // The source is with the build that has it.
    let builds: Vec<_> = fs::read_dir(fx.root.join("local"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(builds.len(), 1);
    let own = names(&builds[0].join("store"));
    assert!(own.iter().all(|name| name.ends_with("-secret")), "{own:?}");
    assert_eq!(own.len(), 1);
}

/// The builder sees its own inputs in place, and nothing else of the store
/// that they are in. It can change none of it.
#[test]
fn a_builder_reaches_only_its_own_inputs() {
    let Some(fx) = fixture("") else { return };
    // Puts `other` and `sh` in the shared store.
    for attr in ["other", "sh"] {
        assert_success(&command(&fx, attr).output().unwrap());
    }
    let store = shared(&fx).canonicalize().unwrap();
    let (other, sh) = (name_of(&fx, "other"), name_of(&fx, "sh"));
    let sh_path = shared(&fx).join(name_of(&fx, "sh")).join("bin/sh");
    let before = fs::read(&sh_path).unwrap();
    let script = format!(
        r#"{{
  store=${{tool%/*}}
  # In two parts, so that the output refers to none of them.
  cd "$store" && for path in * .[!.]*; do
    rest=${{path#????????????????}}
    echo "sees ${{path%"$rest"}} $rest"
  done
  cd /
  for dir in "{store}" "$store"; do
    if read line < "$dir/{other}/file"; then echo "read $dir/{other}"; fi
    for path in "$dir"/*; do case $path in *other*) echo "listed $path";; esac; done
    if echo changed > "$dir/{other}/file"; then echo "wrote $dir/{other}"; fi
    if echo changed >> "$dir/{sh}/bin/sh"; then echo "wrote $dir/{sh}"; fi
    # Its own store directory, where the outputs go, is a different one.
    echo changed > "$dir/new"
    if echo changed > "$dir/{sh}/bin/new"; then echo "created $dir/{sh}/bin/new"; fi
  done
  read line < "$tool/data" && echo "reads its input"
  busybox=$tool/bin/busybox
  echo mine > /build/mine && $busybox chmod 700 /build/mine && echo "has programs"
  for path in "{store}/{sh}/bin/sh" "$tool/bin/sh"; do
    for change in "chmod 777" "rm" "touch" "mv -f /build/mine" "ln -f /build/mine"; do
      if $busybox $change "$path"; then echo "changed $path: $change"; fi
    done
  done
  for options in remount,rw remount,rw,bind; do
    $busybox mount -o $options "$tool" && echo "mounted: $options"
  done
  echo changed > "$tool/data" && echo "wrote after mount"
  echo done
}} > "$out" 2> /dev/null
"#,
        store = store.display(),
    );
    fs::write(fx.flake.join("script"), script).unwrap();
    let seen = text(&build(&fx));
    let expected: Vec<&str> = seen.lines().collect();
    assert_eq!(expected.last(), Some(&"done"), "{seen}");
    // Not on macOS, where the shell has no other programs.
    let programs = expected.contains(&"has programs");
    assert_eq!(programs, cfg!(target_os = "linux"), "{seen}");
    assert!(expected.contains(&"reads its input"), "{seen}");
    let seen_names: BTreeSet<String> = expected[..expected.len() - 1]
        .iter()
        .filter(|line| !["has programs", "reads its input"].contains(line))
        .map(|line| {
            line.strip_prefix("sees ")
                .unwrap_or_else(|| panic!("{seen}"))
                .replacen(' ', "", 1)
        })
        .collect();
    // Its inputs, and the output, which the shell made already.
    let mut names = BTreeSet::from(["sh", "stdenv", "local"].map(|attr| name_of(&fx, attr)));
    let source = seen_names.iter().find(|name| name.ends_with("-secret"));
    names.insert(source.unwrap_or_else(|| panic!("{seen}")).clone());
    // A pattern that matches nothing stays, and on macOS the directory also
    // has two files of jdix.
    let hidden: &[&str] = if cfg!(target_os = "macos") {
        &[".alive", ".builder"]
    } else {
        &[".[!.]*"]
    };
    names.extend(hidden.iter().map(|name| (*name).to_owned()));
    assert_eq!(seen_names, names);
    assert_eq!(fs::read(&sh_path).unwrap(), before);
    assert_eq!(
        fs::read(store.join(&other).join("file")).unwrap(),
        b"other\n"
    );
    assert!(!store.join("new").exists());
}

#[test]
fn a_damaged_object_is_downloaded_again() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    let good = fs::read(data(&fx)).unwrap();
    damage(&fx);
    edit(&fx, "second");
    let out = build(&fx);
    assert_eq!(text(&out), "second\n");
    assert!(stderr(&out).contains("was damaged"), "{}", stderr(&out));
    assert_eq!(fs::read(data(&fx)).unwrap(), good);

    // A finished build notices it too, and so does a package from the cache.
    damage(&fx);
    assert_eq!(text(&build(&fx)), "second\n");
    assert_eq!(fs::read(data(&fx)).unwrap(), good);
    damage(&fx);
    let out = command(&fx, "sh").output().unwrap();
    assert_success(&out);
    assert_eq!(fs::read(data(&fx)).unwrap(), good);

    // Without the archive there is no build, and none with wrong contents. Once
    // it is back, the next build works again.
    damage(&fx);
    let bad = fs::read(data(&fx)).unwrap();
    archives(&fx, false);
    for text in ["second", "third"] {
        edit(&fx, text);
        for _ in 0..2 {
            let out = build(&fx);
            assert_ne!(out.status.code(), Some(0));
            assert_eq!(stdout(&out), "");
            let err = stderr(&out);
            assert!(err.contains("could not download it again"), "{err}");
            // The old object stays until there is a new one.
            assert_eq!(fs::read(data(&fx)).unwrap(), bad);
        }
    }
    archives(&fx, true);
    assert_eq!(text(&build(&fx)), "third\n");
    assert_eq!(fs::read(data(&fx)).unwrap(), good);
}

#[test]
fn damage_is_named_offline() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    damage(&fx);
    // With the metadata of the objects, and without, as after an update from a
    // release that didn't keep it.
    // The second try with each finds the finished build still there.
    for kept in [true, true, false, false] {
        if !kept && fx.root.join("runtime/narinfos").exists() {
            remove(&fx.root.join("runtime/narinfos"));
        }
        let out = crate::offline::offline_command(&fx, "local", None).output();
        let out = out.unwrap();
        let err = stderr(&out);
        assert_ne!(out.status.code(), Some(0), "{err}");
        let error = &err[err.find("error: ").unwrap()..];
        assert!(error.contains(&name_of(&fx, "sh")), "{err}");
        assert!(
            error.contains("The next build without --offline repairs it"),
            "{err}"
        );
        assert_eq!(error.matches("is damaged").count(), 1, "{err}");
        // It is still there for when there is a network again.
        assert!(data(&fx).exists());
    }
    assert_eq!(text(&build(&fx)), "first\n");
    let out = crate::offline::offline_command(&fx, "local", None).output();
    assert_eq!(text(&out.unwrap()), "first\n");
}

/// Both are trusted, and signed other contents for one path. Each project gets
/// those of its own cache, though the shared store has room for only one.
#[test]
fn two_caches_can_differ_about_a_path() {
    let Some(fx) = fixture(r#"read data < "$tool/data"; echo "$data" > "$out""#) else {
        return;
    };
    let other = fx.base.join("other-cache");
    fs::create_dir(&other).unwrap();
    let shell = crate::sandbox_shell().unwrap();
    let bin = Node::Dir(vec![("sh", Node::File(shell, true))]);
    let file = Node::File(b"other\n".to_vec(), false);
    let tree = Node::Dir(vec![("bin", bin), ("data", file)]);
    let key = crate::support::KEY_NAME;
    fx.publish_to(&other, "sh", &tree, &fx.trusted, key);
    fx.publish_to(&other, "stdenv", &Node::Dir(vec![]), &fx.trusted, key);
    for round in 0..4 {
        edit(&fx, &format!("{round}"));
        let mut command = command(&fx, "local");
        if round % 2 == 1 {
            let config = command
                .get_envs()
                .find(|(name, _)| *name == "NIX_CONFIG")
                .and_then(|(_, value)| value?.to_str())
                .unwrap()
                .replace(fx.cache.to_str().unwrap(), other.to_str().unwrap());
            command.env("NIX_CONFIG", config);
        }
        let out = command.output().unwrap();
        let expected = if round % 2 == 1 { "other\n" } else { "data\n" };
        assert_eq!(text(&out), expected);
    }
}

/// Let the automatic collection run after every command.
pub(crate) fn collecting(command: &mut Command) -> &mut Command {
    command
        .env("JDIX_AUTO_GC", "true")
        .env("JDIX_GC_INTERVAL_HOURS", "0")
}

#[test]
fn collection_keeps_what_a_build_uses() {
    let Some(fx) = fixture(COPY) else { return };
    for attr in ["local", "other"] {
        assert_success(&collecting(&mut command(&fx, attr)).output().unwrap());
    }
    // `other` has no link. Without its prefix nothing uses it any more.
    assert_success(&fx.shim().args(["store", "gc"]).output().unwrap());
    assert_success(&collecting(&mut command(&fx, "stdenv")).output().unwrap());
    let kept = names(&shared(&fx));
    assert!(kept.contains(&name_of(&fx, "sh")), "{kept:?}");
    assert!(!kept.contains(&name_of(&fx, "other")), "{kept:?}");
    archives(&fx, false);
    edit(&fx, "second");
    assert_eq!(text(&build(&fx)), "second\n");
    archives(&fx, true);

    // Once the builds are gone, their objects go too.
    remove(&fx.root.join("local"));
    assert_success(&fx.shim().args(["store", "gc"]).output().unwrap());
    assert_success(&collecting(&mut command(&fx, "stdenv")).output().unwrap());
    assert!(!names(&shared(&fx)).contains(&name_of(&fx, "sh")));
    // Also if a release that doesn't know these records collected them.
    assert_eq!(text(&build(&fx)), "second\n");
}

pub(crate) fn remove(path: &Path) {
    if path.symlink_metadata().unwrap().is_dir() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        for entry in fs::read_dir(path).unwrap() {
            remove(&entry.unwrap().path());
        }
        fs::remove_dir(path).unwrap();
    } else {
        fs::remove_file(path).unwrap();
    }
}

/// jdix 1.5 and earlier kept every object with the build. Their records say
/// nothing about shared ones, so such a build must be whole without them.
#[test]
fn a_record_without_shared_objects_uses_none() {
    let Some(fx) = fixture(COPY) else { return };
    assert_eq!(text(&build(&fx)), "first\n");
    let record = record(&fx);
    let whole = fs::read_to_string(&record).unwrap();
    let mut old: serde_json::Value = serde_json::from_str(&whole).unwrap();
    assert!(old.as_object_mut().unwrap().remove("shared").is_some());
    fs::write(&record, old.to_string()).unwrap();
    let out = build(&fx);
    assert_eq!(text(&out), "first\n");
    assert!(stderr(&out).contains("restoring "), "{}", stderr(&out));
    // It was built again, with a record of today.
    assert!(fs::read_to_string(&record).unwrap().contains("\"shared\""));
    let out = build(&fx);
    assert!(!stderr(&out).contains("restoring "), "{}", stderr(&out));

    // One that names a directory elsewhere stops the collection.
    let bad = whole.replacen("\"build\":\"", "\"build\":\"../", 1);
    assert_ne!(bad, whole);
    fs::write(&record, bad).unwrap();
    let before = names(&shared(&fx));
    let out = collecting(command(&fx, "other").arg("-v"))
        .output()
        .unwrap();
    assert_success(&out);
    assert!(
        stderr(&out).contains("invalid build name"),
        "{}",
        stderr(&out)
    );
    assert!(names(&shared(&fx)).is_superset(&before));
}

/// The record of the one local build.
pub(crate) fn record(fx: &Fixture) -> PathBuf {
    let entries = fs::read_dir(fx.root.join("runtime")).unwrap();
    let mut paths = entries.map(|entry| entry.unwrap().path());
    paths
        .find(|path| fs::read_to_string(path).is_ok_and(|text| text.contains("\"pin\"")))
        .unwrap()
}

/// Nothing removes or repairs an object while another process builds with it.
#[test]
fn a_running_build_keeps_its_objects() {
    use std::io::{BufRead, BufReader, Read};
    let script = r#"echo running; i=0; while [ $i -lt 1000000 ]; do i=$((i + 1)); done
read data < "$tool/data" && echo done > "$out""#;
    let Some(fx) = fixture(script) else { return };
    let mut first = command(&fx, "local")
        .arg("--print-build-logs")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The builder itself says that it runs, so its inputs are all in place.
    let mut log = BufReader::new(first.stderr.take().unwrap());
    let mut line = String::new();
    while !line.trim_end().ends_with("running") {
        line.clear();
        assert_ne!(log.read_line(&mut line).unwrap(), 0, "it did not start");
    }
    assert!(first.try_wait().unwrap().is_none(), "too short to test");
    // This one finds the damage, and has to wait for the first to finish.
    damage(&fx);
    let second = collecting(&mut command(&fx, "sh")).output().unwrap();
    let mut rest = String::new();
    log.read_to_string(&mut rest).unwrap();
    let first = first.wait_with_output().unwrap();
    assert!(first.status.success(), "{rest}");
    assert_success(&second);
    assert_eq!(text(&first), "done\n");
    assert!(
        stderr(&second).contains("was damaged"),
        "{}",
        stderr(&second)
    );
    edit(&fx, "second");
    assert_success(&build(&fx));
}
