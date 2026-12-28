//! Development shells refer to the same copies of signed objects as local builds.
use super::{
    Shared, build, check, check_clean, gc, inode, names, prefix, share, text, write_sealed,
};
use crate::support::{
    Fixture, KEY_NAME, Node, UNTRUSTED, assert_success, publish_with, stderr, stdout,
};
use jdix_flake::realise::Runtime;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// `dev` has only signed inputs, and `own` has `one` too.
fn fixture() -> Option<Shared> {
    crate::shells::fixture("")
}

const SIGNED: [&str; 5] = ["bash-1", "bashenv-1", "lib-1", "sh-1", "tool-1"];

fn edit(fx: &Fixture, to: &str) {
    let path = fx.flake.join("flake.nix");
    let nix = text(&path);
    let line = nix.lines().find(|line| line.contains("edit = ")).unwrap();
    let nix = nix.replacen(line, &format!("        edit = \"{to}\";"), 1);
    fs::write(&path, nix).unwrap();
}

fn env_command(fx: &Fixture, shell: &str) -> Command {
    let mut command = fx.jdix();
    command.args(["env", "--json", &format!(".#{shell}")]);
    command
}

struct Env {
    tool: PathBuf,
    one: String,
    edit: String,
}

fn env_of(out: &Output) -> Env {
    assert_success(out);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let value = |name: &str| match &json["variables"][name]["value"] {
        serde_json::Value::String(value) => value.clone(),
        _ => panic!("no {name} in {json}"),
    };
    Env {
        tool: value("TOOL").into(),
        one: value("ONE"),
        edit: value("EDIT"),
    }
}

fn env(fx: &Fixture, shell: &str) -> Env {
    env_of(&env_command(fx, shell).output().unwrap())
}

/// Its tool is the shared one and leads to its library.
fn check_tool(fx: &Fixture, tool: &Path) {
    assert!(tool.starts_with(fx.canonical_root().join("jdixs")));
    let line = text(tool);
    let (own, lib) = line.trim().split_once(' ').unwrap();
    assert_eq!(Path::new(own).join("tool"), tool);
    assert!(text(lib).starts_with(lib.strip_suffix("/lib").unwrap()));
}

fn only_prefix(fx: &Fixture) -> PathBuf {
    let prefixes = fx.prefixes();
    assert_eq!(prefixes.len(), 1, "{prefixes:?}");
    fx.canonical_root().join(prefixes[0].file_name().unwrap())
}

/// The helper that holds an open shell's prefix ends soon after the shell.
fn collect_all(fx: &Fixture) {
    for _ in 0..200 {
        gc(fx, &[]);
        if names(fx).is_empty() && fx.prefixes().is_empty() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("{:?} {:?}", names(fx), fx.prefixes());
}

#[test]
fn a_shell_shares_its_signed_inputs() {
    let Some(fx) = fixture() else { return };
    let first = env(&fx, "dev");
    check_tool(&fx, &first.tool);
    assert_eq!((&*first.edit, &*first.one), ("first", ""));
    assert_eq!(names(&fx), SIGNED);
    let kept = only_prefix(&fx);
    assert_eq!(fs::read_dir(kept.join("r")).unwrap().count(), 0);
    let before = inode(&fx, "lib-1");

    // Opened again, not captured again.
    assert_eq!(env(&fx, "dev").tool, first.tool);
    let mut develop = fx.shim();
    develop.args(["develop", ".#dev", "-c", "/bin/sh", "-c", "cat \"$TOOL\""]);
    let out = develop.output().unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), text(&first.tool));
    assert_eq!(only_prefix(&fx), kept);

    // An edit needs nothing new, and a build finds the same objects.
    edit(&fx, "second");
    let second = env(&fx, "dev");
    assert_eq!((second.edit, &second.tool), ("second".into(), &first.tool));
    assert_eq!(fx.prefixes().len(), 2);
    check(&fx, &build(&fx, "one"));
    assert_eq!(names(&fx), SIGNED);
    assert_eq!(inode(&fx, "lib-1"), before);
    collect_all(&fx);
    check_tool(&fx, &env(&fx, "dev").tool);
    check_clean(&fx);
}

#[test]
fn a_shell_keeps_what_was_built_here_in_its_prefix() {
    let Some(fx) = fixture() else { return };
    let shell = env(&fx, "own");
    check_tool(&fx, &shell.tool);
    let one = Path::new(&shell.one);
    check(&fx, one);
    assert_eq!(prefix(one), only_prefix(&fx));
    assert_eq!(fs::read_dir(one.parent().unwrap()).unwrap().count(), 1);
    assert_eq!(names(&fx), SIGNED);
}

/// `print-dev-env --profile` names the prefix alone.
#[test]
fn a_profile_keeps_the_shared_inputs() {
    let Some(fx) = fixture() else { return };
    let tool = env(&fx, "dev").tool;
    let profile = fx.base.join("profile");
    let mut command = fx.shim();
    command.args(["print-dev-env", ".#dev", "--profile"]);
    assert_success(&command.arg(&profile).output().unwrap());
    edit(&fx, "second");
    env(&fx, "dev");
    gc(&fx, &[]);
    assert_eq!(fx.prefixes().len(), 1);
    assert_eq!(names(&fx), SIGNED);
    check_tool(&fx, &tool);
}

/// Libraries are found below jdix's root, which must not become the store of a
/// Nix that the shell starts. Every way in agrees on that, and also for the
/// kept capture of an earlier jdix, which has the logical directory.
#[test]
fn programs_of_a_shell_get_no_store_directory() {
    let Some(fx) = fixture() else { return };
    let root = fx.canonical_root().display().to_string();
    for _ in 0..2 {
        let out = env_command(&fx, "dev").output().unwrap();
        assert_success(&out);
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let expected = serde_json::json!({ "type": "var", "value": root });
        assert_eq!(json["variables"]["NIX_STORE"], expected);
    }
    let script = |args: &[&str]| {
        let out = fx.jdix().args(args).output().unwrap();
        assert_success(&out);
        stdout(&out)
    };
    let bash = script(&["env", "--bash", ".#dev"]);
    assert!(bash.contains(&format!("NIX_STORE='{root}'\nexport -n NIX_STORE\n")));
    for (shell, line) in [
        ("--zsh", "unset NIX_STORE"),
        ("--fish", "set -gx NIX_STORE"),
    ] {
        let text = script(&["env", shell, ".#dev"]);
        let lines: Vec<_> = text.lines().filter(|l| l.contains("NIX_STORE")).collect();
        assert_eq!(lines, [line]);
    }
    let mut command = fx.shim();
    command.args(["develop", ".#dev", "-c", "/bin/sh", "-c"]);
    command
        .arg("echo \"[$NIX_STORE]\"")
        .env("NIX_STORE", "/nix/store");
    let out = command.output().unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out).trim_end(), "[]");
}

/// An open shell after an edit, a collection and a repair.
#[test]
fn an_open_shell_keeps_its_inputs() {
    let Some(fx) = fixture() else { return };
    let tool = env(&fx, "dev").tool;
    let script = "echo open; while read line; do cat \"$TOOL\"; echo end; done";
    let mut open = fx.shim();
    open.args(["develop", ".#dev", "-c", "/bin/sh", "-c", script]);
    open.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut open = open.spawn().unwrap();
    let mut stdin = open.stdin.take().unwrap();
    let mut lines = BufReader::new(open.stdout.take().unwrap()).lines();
    assert_eq!(lines.next().unwrap().unwrap(), "open");
    let good = text(&tool);
    let mut works = |fx: &Fixture| {
        writeln!(stdin, "go").unwrap();
        assert_eq!(lines.next().unwrap().unwrap(), good.trim());
        assert_eq!(lines.next().unwrap().unwrap(), "end");
        check_tool(fx, &tool);
    };
    works(&fx);
    // Nothing else uses the tool any more.
    let path = fx.flake.join("flake.nix");
    let whole = text(&path);
    fs::write(
        &path,
        whole.replacen("system tool;", "system; tool = more;", 1),
    )
    .unwrap();
    let mut other = env_command(&fx, "dev");
    assert_success(&other.output().unwrap());
    let mut gone = SIGNED.to_vec();
    gone.insert(3, "more-1");
    assert_eq!(names(&fx), gone);
    gc(&fx, &[]);
    assert_eq!(fx.prefixes().len(), 1);
    assert_eq!(names(&fx), SIGNED);
    works(&fx);
    // Another project's build puts a damaged object right.
    write_sealed(&tool, "damaged");
    fs::write(&path, whole).unwrap();
    build(&fx, "one");
    works(&fx);
    gc(&fx, &[]);
    works(&fx);
    drop(works);
    drop(stdin);
    assert!(open.wait().unwrap().success());
    collect_all(&fx);
}

/// Each start looks whether the inputs are in their places.
#[test]
fn a_shell_with_a_missing_input_is_captured_again() {
    let Some(fx) = fixture() else { return };
    let tool = env(&fx, "dev").tool;
    let lib = share(&fx)["lib-1"].clone();
    type Change = fn(&Path);
    let changes: [(&str, Change); 5] = [
        ("all gone", |lib| {
            jdix_relocate::remove_tree(lib.parent().unwrap()).unwrap();
        }),
        ("gone", |lib| jdix_relocate::remove_tree(lib).unwrap()),
        ("a link", |lib| {
            jdix_relocate::remove_tree(lib).unwrap();
            symlink("/", lib).unwrap();
        }),
        ("a copy", |lib| {
            let data = fs::read(lib.join("lib")).unwrap();
            jdix_relocate::remove_tree(lib).unwrap();
            fs::create_dir(lib).unwrap();
            fs::write(lib.join("lib"), data).unwrap();
        }),
        ("one file more", |lib| {
            fs::set_permissions(lib, fs::Permissions::from_mode(0o755)).unwrap();
            fs::write(lib.join("extra"), "").unwrap();
            fs::set_permissions(lib, fs::Permissions::from_mode(0o555)).unwrap();
        }),
    ];
    for (what, change) in changes {
        gc(&fx, &["--dry-run"]);
        let count = fx.prefixes().len();
        change(&lib);
        let again = env(&fx, "dev");
        assert_eq!(again.tool, tool, "{what}");
        check_tool(&fx, &tool);
        assert!(!lib.join("extra").exists());
        assert_eq!(fx.prefixes().len(), count + 1, "{what}");
        env(&fx, "dev");
        assert_eq!(fx.prefixes().len(), count + 1, "{what}");
    }
    // Without its fingerprint, an object that is there will do.
    let count = fx.prefixes().len();
    let state = fx.canonical_root().join("jdixs/.jdix");
    fs::remove_file(state.join(lib.file_name().unwrap())).unwrap();
    env(&fx, "dev");
    assert_eq!(fx.prefixes().len(), count);
    // Without a list nobody knows.
    for dir in fx.prefixes() {
        let _ = fs::write(dir.join("shared.json"), "{");
    }
    env(&fx, "dev");
    assert_eq!(fx.prefixes().len(), count + 1);
}

/// It can't open with an input missing, so it says why.
#[test]
fn a_shell_that_cannot_be_completed_does_not_open() {
    let Some(fx) = fixture() else { return };
    env(&fx, "dev");
    jdix_relocate::remove_tree(&share(&fx)["lib-1"]).unwrap();
    jdix_relocate::remove_tree(&fx.root.join("runtime/store")).unwrap();
    fs::rename(&fx.cache, fx.cache.with_extension("away")).unwrap();
    let out = env_command(&fx, "dev").arg("--offline").output().unwrap();
    assert!(!out.status.success());
    assert!(stdout(&out).is_empty(), "{}", stdout(&out));
    assert!(stderr(&out).contains("error: "), "{}", stderr(&out));
}

/// Make the kept `shell` and what it shares look as an earlier version left them.
fn make_earlier(fx: &Fixture, shell: &str) {
    let current = jdix_relocate::TRANSFORM_VERSION;
    let drv = fx.eval_raw(&format!(".#{shell}.drvPath"));
    let runtime = Runtime::open(&fx.root, &format!("devenv-v2:{drv}")).unwrap();
    let mut kept: serde_json::Value = runtime.read().unwrap().unwrap();
    assert_eq!(kept["transform_version"], current);
    kept["transform_version"] = (current - 1).into();
    // jdix 1.7.0 noted this after a failed check, too, so it says nothing.
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    kept["failed"] = now.into();
    runtime.publish(&kept).unwrap();
    let marker = only_prefix(fx).join("marker.json");
    let mut json: serde_json::Value = serde_json::from_str(&text(&marker)).unwrap();
    json["transform_version"] = (current - 1).into();
    fs::write(&marker, json.to_string()).unwrap();
    let Ok(fingerprints) = fs::read_dir(fx.canonical_root().join("jdixs/.jdix")) else {
        return;
    };
    for entry in fingerprints {
        let path = entry.unwrap().path();
        let mut bytes = fs::read(&path).unwrap();
        // After what starts every fingerprint and the version of its format.
        let version = bytes.iter().position(|&byte| byte == 0).unwrap() + 1 + 4;
        let version = &mut bytes[version..version + 4];
        assert_eq!(*version, current.to_le_bytes());
        version.copy_from_slice(&(current - 1).to_le_bytes());
        fs::write(&path, bytes).unwrap();
    }
}

/// Without the originals and the cache, no version can set it up again.
fn lose_originals(fx: &Fixture) {
    for path in [fx.root.join("runtime/store"), fx.cache.clone()] {
        fs::rename(&path, path.with_extension("away")).unwrap();
    }
}

fn restore_originals(fx: &Fixture) {
    for path in [fx.root.join("runtime/store"), fx.cache.clone()] {
        let _ = jdix_relocate::remove_tree(&path);
        fs::rename(path.with_extension("away"), &path).unwrap();
    }
}

#[test]
fn a_shell_of_an_earlier_version_opens_when_its_inputs_cannot_be_had() {
    let Some(fx) = fixture() else { return };
    let tool = env(&fx, "dev").tool;
    make_earlier(&fx, "dev");
    lose_originals(&fx);
    let open = |options: &[&str], warning: &str| {
        let out = env_command(&fx, "dev").args(options).output().unwrap();
        assert_eq!(env_of(&out).tool, tool);
        check_tool(&fx, &tool);
        assert!(stderr(&out).contains(warning), "{}", stderr(&out));
    };
    let again = "could not relocate this development shell again";
    open(&["--offline"], again);
    open(&["--offline"], again);
    open(&[], again);
    open(&[], "within the last hour");
    let mut develop = fx.shim();
    develop.args(["develop", ".#dev", "-c", "/bin/sh", "-c", "cat \"$TOOL\""]);
    let out = develop.output().unwrap();
    assert_success(&out);
    assert_eq!(stdout(&out), text(&tool));
}

/// Nobody asked a cache then, so the reason must not sound as if it had nothing.
#[test]
fn an_offline_shell_with_a_local_build_says_that_files_are_missing_here() {
    let Some(fx) = fixture() else { return };
    let tool = env(&fx, "own").tool;
    make_earlier(&fx, "own");
    lose_originals(&fx);
    let missing = "is not in the binary cache\nOffline, jdix only looks on this machine";
    for options in [&["--offline"][..], &[]] {
        let out = env_command(&fx, "own").args(options).output().unwrap();
        assert_eq!(env_of(&out).tool, tool);
        let err = stderr(&out);
        assert_eq!(err.contains(missing), !options.is_empty(), "{err}");
    }
}

/// A build by this version has checked them and left its own fingerprints.
#[test]
fn a_shell_of_an_earlier_version_opens_after_a_build_checked_its_inputs() {
    let Some(fx) = fixture() else { return };
    let tool = env(&fx, "dev").tool;
    make_earlier(&fx, "dev");
    build(&fx, "one");
    lose_originals(&fx);
    let out = env_command(&fx, "dev").arg("--offline").output().unwrap();
    assert_eq!(env_of(&out).tool, tool);
    assert!(stderr(&out).contains("could not relocate this development shell again"));
}

/// Nothing but fingerprints vouches for what it shares, so any difference is an error.
#[test]
fn a_changed_shell_of_an_earlier_version_does_not_open() {
    type Change = fn(&Path, &Path);
    let changes: [(&str, Change); 6] = [
        ("altered", |lib, _| {
            let file = lib.join("lib");
            let same_size = text(&file).replacen(" not ", " NOT ", 1);
            write_sealed(&file, &same_size);
        }),
        ("one file more", |lib, _| {
            fs::set_permissions(lib, fs::Permissions::from_mode(0o755)).unwrap();
            fs::write(lib.join("extra"), "").unwrap();
            fs::set_permissions(lib, fs::Permissions::from_mode(0o555)).unwrap();
        }),
        ("gone", |lib, _| jdix_relocate::remove_tree(lib).unwrap()),
        ("no fingerprint", |_, state| fs::remove_file(state).unwrap()),
        ("a cut fingerprint", |_, state| {
            let bytes = fs::read(state).unwrap();
            fs::write(state, &bytes[..bytes.len() - 1]).unwrap();
        }),
        ("a fingerprint of nothing", |_, state| {
            fs::write(state, "").unwrap();
        }),
    ];
    for (what, change) in changes {
        let Some(fx) = fixture() else { return };
        let tool = env(&fx, "dev").tool;
        let lib = share(&fx)["lib-1"].clone();
        make_earlier(&fx, "dev");
        lose_originals(&fx);
        assert_eq!(env(&fx, "dev").tool, tool, "{what}");
        let state = fx.canonical_root().join("jdixs/.jdix");
        change(&lib, &state.join(lib.file_name().unwrap()));
        // Also within an hour of the failure above.
        for options in [&["--offline"][..], &[]] {
            let out = env_command(&fx, "dev").args(options).output().unwrap();
            assert!(!out.status.success(), "{what}");
            assert!(stdout(&out).is_empty(), "{what}: {}", stdout(&out));
            let err = stderr(&out);
            assert!(err.contains("error: "), "{what}: {err}");
            assert!(!err.contains("so it stays"), "{what}: {err}");
            // Both why there is no new one and what is wrong with the old one.
            let missing = if options.is_empty() {
                "cache"
            } else {
                "offline"
            };
            assert!(err.contains(missing), "{what}: {err}");
            let reason = format!(
                "The one that an earlier jdix made can't be used instead: {}, which it shares, was changed",
                lib.display()
            );
            assert!(err.contains(&reason), "{what}: {err}");
        }
        // With the originals back, it is set up again.
        restore_originals(&fx);
        assert_eq!(env(&fx, "dev").tool, tool, "{what}");
        check_tool(&fx, &tool);
        assert!(text(lib.join("lib")).contains(" not "), "{what}");
    }
}

/// Something that was checked is wrong, so nothing opens, not even what an earlier
/// version made and what still is as it left it.
#[test]
fn a_failed_check_never_opens_a_shell_of_an_earlier_version() {
    /// Of the shell's library.
    type Change = fn(&Fixture, &str);
    let changes: [(&str, bool, Change, &str); 5] = [
        (
            "a wrong signature",
            false,
            |fx, lib| {
                let untrusted = ed25519_dalek::SigningKey::from_bytes(&UNTRUSTED);
                let tree = Node::Dir(vec![("lib", Node::File(b"forged".to_vec(), false))]);
                publish_with(&fx.cache, lib, &[], &tree, &untrusted, KEY_NAME);
            },
            "no valid trusted signature",
        ),
        (
            "a wrong hash",
            false,
            |fx, _| {
                for entry in fs::read_dir(fx.cache.join("nar")).unwrap() {
                    let path = entry.unwrap().path();
                    let mut nar = fs::read(&path).unwrap();
                    let at = nar.windows(5).position(|part| part == b" not ");
                    if let Some(at) = at {
                        nar[at + 1] = b'N';
                        fs::write(path, nar).unwrap();
                    }
                }
            },
            "SHA-256 mismatch",
        ),
        (
            "an archive that can't be unpacked",
            false,
            |fx, lib| {
                // Neither of the two fields is signed.
                let narinfo = &lib["/nix/store/".len()..][..32];
                let narinfo = fx.cache.join(format!("{narinfo}.narinfo"));
                let unknown = format!("nar/{}.nar.xz", "0".repeat(52));
                let changed = text(&narinfo)
                    .lines()
                    .map(|line| match line.split_once(": ").unwrap().0 {
                        "URL" => format!("URL: {unknown}\n"),
                        "Compression" => "Compression: xz\n".into(),
                        _ => format!("{line}\n"),
                    })
                    .collect::<String>();
                fs::write(&narinfo, changed).unwrap();
                // No version of the format defines the flag in the header, whose checksum is right.
                let archive = b"\xfd7zXZ\0\x01\x00\xbe\x23\xc2\x58and more";
                fs::write(fx.cache.join(unknown), archive).unwrap();
            },
            "invalid XZ stream flags",
        ),
        (
            "a cache with something else for a fixed output",
            false,
            |fx, _| {
                let pin = fx.out_path("pin");
                let tree = Node::File(b"other".to_vec(), false);
                publish_with(&fx.cache, &pin, &[], &tree, &fx.trusted, KEY_NAME);
            },
            "hash mismatch, expected",
        ),
        (
            "an altered original",
            true,
            |fx, lib| {
                let store = fx.root.join("runtime/store");
                let name = lib.strip_prefix("/nix/store/").unwrap();
                write_sealed(&store.join(name).join("lib"), "altered");
                fs::rename(&fx.cache, fx.cache.with_extension("away")).unwrap();
            },
            "failed to replay",
        ),
    ];
    for long in [false, true] {
        for (what, replayed, change, cause) in changes {
            let Some(mut fx) = fixture() else { return };
            if long {
                lengthen_root(&mut fx);
            }
            add_pin(&fx);
            let tool = env(&fx, "dev").tool;
            assert_eq!(tool.starts_with(fx.canonical_root().join("jdixs")), !long);
            make_earlier(&fx, "dev");
            let drv = fx.eval_raw(".#dev.drvPath");
            if !replayed {
                let runtime = Runtime::open(&fx.root, &format!("devenv-v2:{drv}")).unwrap();
                assert!(runtime.remove_for(&format!("devshell:{drv}")).unwrap());
                jdix_relocate::remove_tree(&fx.root.join("runtime/store")).unwrap();
            }
            change(&fx, &fx.out_path("lib"));
            // Also if something else stops the builds that would come next.
            for config in ["", "", "max-jobs = 0"] {
                let mut open = env_command(&fx, "dev");
                let given = open.get_envs().find(|(name, _)| *name == "NIX_CONFIG");
                let given = given.unwrap().1.unwrap().to_str().unwrap();
                let config = format!("{given}{config}\n");
                let out = open.env("NIX_CONFIG", config).output().unwrap();
                let err = stderr(&out);
                assert!(!out.status.success(), "{what} {long}: {err}");
                assert!(stdout(&out).is_empty(), "{what} {long}");
                assert!(err.contains(cause), "{what} {long}: {err}");
                assert!(!err.contains("earlier jdix"), "{what} {long}: {err}");
            }
            if replayed {
                continue;
            }
            // A cache that has nothing is no failed check.
            fs::rename(&fx.cache, fx.cache.with_extension("away")).unwrap();
            for options in [&["--offline"][..], &[]] {
                let out = env_command(&fx, "dev").args(options).output().unwrap();
                assert_eq!(env_of(&out).tool, tool, "{what} {long}");
                let warning = "could not relocate this development shell again";
                assert!(stderr(&out).contains(warning), "{}", stderr(&out));
            }
        }
    }
}

/// Several objects are downloaded at the same time. One that is only missing can come
/// first, but it doesn't hide that another one is wrong.
#[test]
fn a_missing_download_does_not_hide_a_wrong_one() {
    for (missing, wrong, no_build) in [("lib", "tool", false), ("bashenv", "lib", true)] {
        let Some(fx) = fixture() else { return };
        let tool = env(&fx, "dev").tool;
        make_earlier(&fx, "dev");
        let drv = fx.eval_raw(".#dev.drvPath");
        let runtime = Runtime::open(&fx.root, &format!("devenv-v2:{drv}")).unwrap();
        assert!(runtime.remove_for(&format!("devshell:{drv}")).unwrap());
        drop(runtime);
        jdix_relocate::remove_tree(&fx.root.join("runtime/store")).unwrap();
        let archive = |name: &str| {
            let hash = &fx.out_path(name)["/nix/store/".len()..][..32];
            let narinfo = fx.cache.join(format!("{hash}.narinfo"));
            let narinfo = text(&narinfo);
            let url = narinfo.lines().find_map(|line| line.strip_prefix("URL: "));
            url.unwrap().to_owned()
        };
        let (missing, wrong) = (archive(missing), archive(wrong));
        let open = |altered: bool| {
            let mut files = std::collections::BTreeMap::new();
            for dir in ["", "nar"] {
                for entry in fs::read_dir(fx.cache.join(dir)).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_file() {
                        let name = path.strip_prefix(&fx.cache).unwrap().display();
                        files.insert(format!("/{name}"), fs::read(&path).unwrap());
                    }
                }
            }
            // Both are asked for before the first answer, which is about the missing one.
            let after = format!("after: /{wrong}").into_bytes();
            files.insert(format!("/{missing}"), after).unwrap();
            if altered {
                let nar = files.get_mut(&format!("/{wrong}")).unwrap();
                *nar.last_mut().unwrap() ^= 1;
                nar.splice(..0, format!("then: /{missing}\n").into_bytes());
            }
            let ca = fx.base.join("ca.pem");
            let (proxy, requests) = crate::inputs::serve_as(&["cache.example"], files, &ca);
            let mut open = env_command(&fx, "dev");
            open.env("SSL_CERT_FILE", &ca).env("https_proxy", proxy);
            let given = open.get_envs().find(|(name, _)| *name == "NIX_CONFIG");
            let given = given.unwrap().1.unwrap().to_str().unwrap();
            let mut config = format!("{given}substituters = https://cache.example\n");
            if no_build {
                config.push_str("max-jobs = 0\n");
            }
            let out = open.env("NIX_CONFIG", config).output().unwrap();
            let requests = requests.lock().unwrap();
            for path in [&missing, &wrong] {
                assert!(requests.contains(&format!("/{path}")), "{path}");
            }
            out
        };
        for _ in 0..2 {
            let out = open(true);
            let err = stderr(&out);
            assert!(!out.status.success(), "{err}");
            assert!(stdout(&out).is_empty());
            assert!(!err.contains("earlier jdix"), "{err}");
            assert!(err.contains("SHA-256 mismatch"), "{err}");
        }
        // Nothing is wrong with one that is only missing.
        let out = open(false);
        assert_eq!(env_of(&out).tool, tool);
        let warning = "could not relocate this development shell again";
        assert!(stderr(&out).contains(warning), "{}", stderr(&out));
    }
}

/// The attempt finds a shared object altered and puts the right one there. If something
/// harmless stops it after that, it still was a failed check.
#[cfg(debug_assertions)]
#[test]
fn a_repaired_object_never_opens_a_shell_of_an_earlier_version() {
    for altered in [false, true] {
        let Some(fx) = fixture() else { return };
        let tool = env(&fx, "dev").tool;
        make_earlier(&fx, "dev");
        let lib = share(&fx)["lib-1"].join("lib");
        if altered {
            write_sealed(&lib, "altered");
        }
        let mut open = env_command(&fx, "dev");
        let out = open.env("JDIX_TEST_NO_SPACE", "1").output().unwrap();
        let err = stderr(&out);
        assert!(text(&lib).contains(" not "));
        if altered {
            assert!(!out.status.success(), "{err}");
            assert!(stdout(&out).is_empty());
            assert!(err.contains("shared /nix/store/"), "{err}");
            assert!(!err.contains("so it stays"), "{err}");
        } else {
            assert_eq!(env_of(&out).tool, tool, "{err}");
            assert!(err.contains("could not relocate this development shell again"));
        }
        // The repair leads to a new shell.
        assert_eq!(env(&fx, "dev").tool, tool);
    }
}

/// Preparing the builds fails just as harmlessly as the builds.
#[cfg(debug_assertions)]
#[test]
fn a_shell_with_a_local_build_opens_when_there_is_no_space_for_it() {
    let Some(fx) = fixture() else { return };
    let tool = env(&fx, "own").tool;
    make_earlier(&fx, "own");
    let mut open = env_command(&fx, "own");
    let out = open.env("JDIX_TEST_NO_SPACE", "1").output().unwrap();
    assert_eq!(env_of(&out).tool, tool);
    let warning = "could not relocate this development shell again";
    assert!(stderr(&out).contains(warning), "{}", stderr(&out));
}

/// What was wrong with the kept shell before the attempt counts, whatever is there after
/// it: a new prefix can get the id of one that was removed.
#[test]
fn what_comes_back_during_the_attempt_opens_no_shell_of_an_earlier_version() {
    for what in ["prefix", "fingerprint", "nothing"] {
        let Some(fx) = fixture() else { return };
        let tool = env(&fx, "dev").tool;
        make_earlier(&fx, "dev");
        let drv = fx.eval_raw(".#dev.drvPath");
        let runtime = Runtime::open(&fx.root, &format!("devenv-v2:{drv}")).unwrap();
        assert!(runtime.remove_for(&format!("devshell:{drv}")).unwrap());
        drop(runtime);
        jdix_relocate::remove_tree(&fx.root.join("runtime/store")).unwrap();
        let (path, reason) = match what {
            "prefix" => (only_prefix(&fx), "it is no longer there"),
            _ => {
                let lib = share(&fx)["lib-1"].clone();
                let state = fx.canonical_root().join("jdixs/.jdix");
                (state.join(lib.file_name().unwrap()), "was changed")
            }
        };
        let away = fx.base.join("kept-away");
        if what != "nothing" {
            fs::rename(&path, &away).unwrap();
        }
        // Every narinfo is missing, but nobody says so before this test lets them.
        let files = fs::read_dir(&fx.cache).unwrap().map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            (format!("/{name}"), b"after: /go".to_vec())
        });
        let ca = fx.base.join("ca.pem");
        let served = files.collect();
        let (proxy, requests) = crate::inputs::serve_as(&["cache.example"], served, &ca);
        let mut open = env_command(&fx, "dev");
        open.env("SSL_CERT_FILE", &ca).env("https_proxy", proxy);
        let given = open.get_envs().find(|(name, _)| *name == "NIX_CONFIG");
        let given = given.unwrap().1.unwrap().to_str().unwrap();
        let config = format!("{given}substituters = https://cache.example\n");
        open.env("NIX_CONFIG", config);
        let open = open.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
        let open = open.unwrap();
        let started = std::time::Instant::now();
        let asked = || (requests.lock().unwrap().iter()).any(|path| path.ends_with(".narinfo"));
        while !asked() && started.elapsed().as_secs() < 20 {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        if what != "nothing" {
            fs::rename(&away, &path).unwrap();
        }
        requests.lock().unwrap().push("/go".into());
        let out = open.wait_with_output().unwrap();
        let err = stderr(&out);
        if what == "nothing" {
            assert_eq!(env_of(&out).tool, tool, "{err}");
            continue;
        }
        assert!(!out.status.success(), "{what}: {err}");
        assert!(stdout(&out).is_empty(), "{what}");
        let refused = "The one that an earlier jdix made can't be used instead: ";
        assert!(
            err.contains(refused) && err.contains(reason),
            "{what}: {err}"
        );
    }
}

/// An attempt that got the id of the prefix that is gone, and failed before it could
/// record its own shell, leaves the old record with a new prefix.
#[test]
fn a_prefix_of_this_version_belongs_to_no_record_of_an_earlier_one() {
    let current = jdix_relocate::TRANSFORM_VERSION;
    for (version, opens) in [(current - 1, true), (current, false)] {
        let Some(fx) = fixture() else { return };
        let tool = env(&fx, "dev").tool;
        make_earlier(&fx, "dev");
        lose_originals(&fx);
        let marker = only_prefix(&fx).join("marker.json");
        let mut json: serde_json::Value = serde_json::from_str(&text(&marker)).unwrap();
        json["transform_version"] = version.into();
        fs::write(&marker, json.to_string()).unwrap();
        let out = env_command(&fx, "dev").arg("--offline").output().unwrap();
        let err = stderr(&out);
        if opens {
            assert_eq!(env_of(&out).tool, tool, "{err}");
        } else {
            assert!(!out.status.success(), "{err}");
            assert!(stdout(&out).is_empty());
            assert!(err.contains("it is no longer there"), "{err}");
        }
    }
}

/// The plan of a shell with something to build doesn't stop at the wrong output itself,
/// but at having no other way to get it.
#[test]
fn a_wrong_output_in_the_cache_never_opens_a_shell_with_a_local_build() {
    let Some(fx) = fixture() else { return };
    add_pin(&fx);
    env(&fx, "own");
    make_earlier(&fx, "own");
    let open = || env_command(&fx, "own").output().unwrap();
    for path in ["runtime/store", "local"] {
        jdix_relocate::remove_tree(&fx.root.join(path)).unwrap();
    }
    let pin = fx.out_path("pin");
    let tree = Node::File(b"other".to_vec(), false);
    publish_with(&fx.cache, &pin, &[], &tree, &fx.trusted, KEY_NAME);
    let out = open();
    let err = stderr(&out);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("hash mismatch, expected"), "{err}");
    assert!(!err.contains("earlier jdix"), "{err}");
    // Without it there is only no way to get it.
    let narinfo = format!("{}.narinfo", &pin["/nix/store/".len()..][..32]);
    fs::remove_file(fx.cache.join(narinfo)).unwrap();
    let out = open();
    assert_success(&out);
    let warning = "could not relocate this development shell again";
    assert!(stderr(&out).contains(warning), "{}", stderr(&out));
}

/// What a server sent instead of the pinned archive can be something that jdix doesn't
/// support. The right one is supported.
#[test]
fn a_wrong_download_never_opens_a_shell_with_a_local_build() {
    use std::collections::BTreeMap;
    let Some(fx) = fixture() else { return };
    let tree = Node::Dir(vec![("a", Node::File(b"a".to_vec(), false))]);
    let hash = crate::inputs::sri(&crate::support::nar(&tree));
    let path = fx.flake.join("flake.nix");
    let source = format!(
        r#"      source = derivation {{
        name = "source";
        inherit system;
        builder = "/bin/sh";
        __structuredAttrs = true;
        urls = [ "https://src.example/a.tar.gz" ];
        downloadToTemp = true;
        postFetch = ''{UNPACK}'';
        outputHashMode = "recursive";
        outputHashAlgo = "sha256";
        outputHash = "{hash}";
      }};
      own = shellOf"#
    );
    let nix = text(&path)
        .replacen("      own = shellOf", &source, 1)
        .replacen("{ inherit one; }", "{ inherit one source; }", 1);
    assert!(nix.contains("{ inherit one source; }"));
    fs::write(&path, nix).unwrap();

    let open = |file: Option<Vec<u8>>| {
        let ca = fx.base.join("ca.pem");
        let files = file.map(|file| ("/a.tar.gz", file)).into_iter();
        let proxy = crate::inputs::serve(files.collect::<BTreeMap<_, _>>(), &ca);
        let mut open = env_command(&fx, "own");
        open.env("SSL_CERT_FILE", &ca).env("https_proxy", proxy);
        open.output().unwrap()
    };
    let good = crate::inputs::archive(&[("a", "a")]);
    let tool = env_of(&open(Some(good.clone()))).tool;
    make_earlier(&fx, "own");
    // The download of the earlier build could be used again, but it isn't as it was.
    jdix_relocate::remove_tree(&fx.root.join("runtime/store")).unwrap();
    let downloads = find(&fx.root.join("local"), "-source");
    assert!(!downloads.is_empty());
    for download in downloads {
        write_sealed(&download.join("a"), "b");
    }
    // Every time, not only once.
    for _ in 0..3 {
        let out = open(None);
        let err = stderr(&out);
        assert!(!out.status.success(), "{err}");
        assert!(err.contains("was altered; then: "), "{err}");
        assert!(!err.contains("earlier jdix"), "{err}");
    }
    for path in ["runtime/store", "local"] {
        jdix_relocate::remove_tree(&fx.root.join(path)).unwrap();
    }
    let out = open(Some(b"something else".to_vec()));
    let err = stderr(&out);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("unsupported source archive format"), "{err}");
    assert!(!err.contains("earlier jdix"), "{err}");
    // A server that doesn't have it is no failed check.
    let out = open(None);
    assert_eq!(env_of(&out).tool, tool);
    let warning = "could not relocate this development shell again";
    assert!(stderr(&out).contains(warning), "{}", stderr(&out));
}

/// What an interrupted download left isn't altered. It is only no use.
#[test]
fn an_interrupted_download_does_not_close_the_shell_of_an_earlier_version() {
    interrupted_download(false);
}

/// The same if evaluation wanted it, right after something else that it built.
#[test]
fn an_interrupted_import_does_not_close_the_shell_of_an_earlier_version() {
    interrupted_download(true);
}

fn interrupted_download(import: bool) {
    use sha2::Digest;
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};
    let Some(fx) = fixture() else { return };
    let body = vec![b'x'; 1 << 20];
    let hash = hex::encode(sha2::Sha256::digest(&body));
    let path = fx.flake.join("flake.nix");
    let big = format!(
        r#"      big = derivation {{
        name = "big";
        inherit system;
        builder = "/bin/sh";
        __structuredAttrs = true;
        urls = [ "https://src.example/big" ];
        outputHashMode = "flat";
        outputHashAlgo = "sha256";
        outputHash = "{hash}";
      }};
      own = shellOf"#
    );
    let nix = text(&path)
        .replacen("      own = shellOf", &big, 1)
        .replacen("{ inherit one; }", "{ inherit one big; }", 1)
        .replacen(
            "      number = 42;",
            "      number = 42;\n      read = map (file: builtins.stringLength (builtins.readFile file)) [ one big ];",
            1,
        );
    assert!(nix.contains("{ inherit one big; }") && nix.contains("[ one big ]"));
    fs::write(&path, nix).unwrap();
    let ca = fx.base.join("ca.pem");
    let serving = |file: Option<Vec<u8>>, mut open: Command| {
        let files = file.map(|file| ("/big", file)).into_iter();
        let proxy = crate::inputs::serve(files.collect::<BTreeMap<_, _>>(), &ca);
        open.env("SSL_CERT_FILE", &ca).env("https_proxy", proxy);
        open
    };
    let command = |file| serving(file, env_command(&fx, "own"));
    let tool = env_of(&command(Some(body.clone())).output().unwrap()).tool;
    make_earlier(&fx, "own");
    for path in ["runtime/store", "local"] {
        jdix_relocate::remove_tree(&fx.root.join(path)).unwrap();
    }
    let first = match import {
        true => {
            let mut eval = fx.jdix();
            eval.args(["eval", "--json", ".#read"]);
            eval
        }
        false => env_command(&fx, "own"),
    };
    let half = serving(Some([&b"half: "[..], &body].concat()), first)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let mut half = half.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let is_there = || {
        let path = find(&fx.root.join("local"), "-big").pop();
        path.is_some_and(|path| fs::metadata(path).is_ok_and(|meta| meta.len() > 0))
    };
    while !is_there() && half.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    let interrupted = is_there();
    let pid = rustix::process::Pid::from_child(&half);
    let sent = rustix::process::kill_process(pid, rustix::process::Signal::INT);
    if sent.is_err() {
        let _ = half.kill();
    }
    half.wait().unwrap();
    assert!(interrupted);
    if import {
        // In the same directory as what was finished.
        let work = |end: &str| {
            let path = find(&fx.root.join("local"), end).pop().unwrap();
            path.ancestors().nth(3).unwrap().to_owned()
        };
        assert_eq!(work("-one-1"), work("-big"));
    }
    for options in [&["--offline"][..], &[], &["--offline"]] {
        let out = command(None).args(options).output().unwrap();
        assert_eq!(env_of(&out).tool, tool);
        let err = stderr(&out);
        assert!(!err.contains("altered"), "{err}");
        assert!(!find(&fx.root.join("local"), "-big").is_empty());
    }
}

/// The files and directories below `dir` whose names end with `end`.
fn find(dir: &Path, end: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    // Another process can delete what is there.
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.to_str().unwrap().ends_with(end) {
            found.push(path);
        } else if path.is_dir() && !path.is_symlink() {
            found.extend(find(&path, end));
        }
    }
    found
}

/// What `fetchzip` of nixpkgs does with a download.
const UNPACK: &str = r#"unpackDir="$TMPDIR/unpack"
mkdir "$unpackDir"
cd "$unpackDir"

renamed="$TMPDIR/download.tar.gz"
mv "$downloadedFile" "$renamed"
unpackFile "$renamed"
chmod -R +w "$unpackDir"
if [ $(ls -A "$unpackDir" | wc -l) != 1 ]; then
  echo "error: zip file must contain a single file or directory."
  echo "hint: Pass stripRoot=false; to fetchzip to assume flat list of files."
  exit 1
fi
fn=$(cd "$unpackDir" && ls -A)
if [ -f "$unpackDir/$fn" ]; then
  mkdir $out
fi
mv "$unpackDir/$fn" "$out"


chmod 755 "$out"
"#;

/// The cache no longer has what vouches for the original, but the kept signature does.
#[test]
fn an_altered_original_never_opens_a_shell_with_a_local_build() {
    let Some(fx) = fixture() else { return };
    let tool = env(&fx, "own").tool;
    make_earlier(&fx, "own");
    let lib = fx.out_path("lib");
    let original = (fx.root.join("runtime/store"))
        .join(lib.strip_prefix("/nix/store/").unwrap())
        .join("lib");
    let right = text(&original);
    write_sealed(&original, &right.replacen(" not ", " NOT ", 1));
    fs::rename(&fx.cache, fx.cache.with_extension("away")).unwrap();
    fs::create_dir(&fx.cache).unwrap();
    for options in [&["--offline"][..], &[], &[]] {
        let out = env_command(&fx, "own").args(options).output().unwrap();
        let err = stderr(&out);
        assert!(!out.status.success(), "{options:?}: {err}");
        assert!(stdout(&out).is_empty(), "{options:?}");
        assert!(err.contains(&lib), "{options:?}: {err}");
        assert!(err.contains("damaged"), "{options:?}: {err}");
        assert!(!err.contains("so it stays"), "{options:?}: {err}");
    }
    // Nothing is wrong with one that is there as it was.
    write_sealed(&original, &right);
    let out = env_command(&fx, "own").output().unwrap();
    assert_eq!(env_of(&out).tool, tool);
    let warning = "could not relocate this development shell again";
    assert!(stderr(&out).contains(warning), "{}", stderr(&out));
}

/// A fixed output, which only a cache can have, for the shells `dev` and `own`.
fn add_pin(fx: &Fixture) {
    use sha2::Digest;
    let tree = Node::File(b"pinned".to_vec(), false);
    let hash = hex::encode(sha2::Sha256::digest(crate::support::nar(&tree)));
    let path = fx.flake.join("flake.nix");
    let pin = format!(
        r#"      pin = derivation {{
        name = "pin-1";
        inherit system;
        builder = "/never";
        outputHashMode = "recursive";
        outputHashAlgo = "sha256";
        outputHash = "{hash}";
      }};
      dev = shellOf "dev-1" {{ inherit pin; }};"#
    );
    let nix = text(&path)
        .replacen(r#"      dev = shellOf "dev-1" { };"#, &pin, 1)
        .replacen("{ inherit one; }", "{ inherit one pin; }", 1)
        .replacen("inherit hello fail ", "inherit hello fail pin ", 1);
    fs::write(&path, nix).unwrap();
    fx.publish("pin", &tree, &fx.trusted);
}

#[cfg(debug_assertions)]
#[test]
fn a_killed_capture_leaves_nothing_wrong() {
    for step in ["listed", "staged", "published one", "published", "recorded"] {
        let Some(fx) = fixture() else { return };
        let mut killed = env_command(&fx, "dev");
        killed.env("JDIX_TEST_SHARE_KILL", step);
        assert_eq!(killed.output().unwrap().status.code(), None, "{step}");
        check_tool(&fx, &env(&fx, "dev").tool);
        assert_eq!(names(&fx), SIGNED);
        gc(&fx, &[]);
        assert!(names(&fx).is_empty(), "{step}");
        check_clean(&fx);
    }
}

/// A build finds a shared object damaged and ends before it is repaired.
#[cfg(debug_assertions)]
#[test]
fn a_killed_repair_leaves_no_damaged_input_to_a_kept_shell() {
    for step in ["staged", "published one", "published", "recorded"] {
        for lost in [false, true] {
            let Some(fx) = fixture() else { return };
            let tool = env(&fx, "dev").tool;
            let lib = share(&fx)["lib-1"].clone();
            fs::set_permissions(&lib, fs::Permissions::from_mode(0o755)).unwrap();
            fs::write(lib.join("extra"), "").unwrap();
            fs::set_permissions(&lib, fs::Permissions::from_mode(0o555)).unwrap();
            if lost {
                let state = fx.canonical_root().join("jdixs/.jdix");
                fs::remove_file(state.join(lib.file_name().unwrap())).unwrap();
            }
            let mut killed = super::command(&fx, "one", &[]);
            killed.env("JDIX_TEST_SHARE_KILL", step);
            assert_eq!(killed.output().unwrap().status.code(), None, "{step}");
            assert_eq!(env(&fx, "dev").tool, tool, "{step} {lost}");
            check_tool(&fx, &tool);
            assert!(!lib.join("extra").exists(), "{step} {lost}");
            // Set up again no more than once.
            let count = fx.prefixes().len();
            env(&fx, "dev");
            assert_eq!(fx.prefixes().len(), count, "{step} {lost}");
        }
    }
}

#[test]
fn shells_and_builds_and_collections_at_the_same_time() {
    let Some(fx) = fixture() else { return };
    let profile = fx.base.join("profile");
    let result = fx.base.join("result");
    for round in 0..4 {
        edit(&fx, &round.to_string());
        let mut shell = fx.shim();
        shell.args(["print-dev-env", "--json", ".#dev", "--profile"]);
        shell.arg(&profile);
        let build = super::command(&fx, "one", &["-o", result.to_str().unwrap()]);
        let mut collect = fx.shim();
        collect.args(["store", "gc"]);
        let running = [shell, build, collect].map(|mut command| {
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            command.spawn().unwrap()
        });
        for child in running {
            assert_success(&child.wait_with_output().unwrap());
        }
        let shell = env(&fx, "dev");
        assert_eq!(shell.edit, round.to_string());
        check_tool(&fx, &shell.tool);
        check(&fx, &fs::read_link(&result).unwrap());
    }
}

/// Both find no shared file yet, and one of them opens the same shell twice.
#[test]
fn shells_opened_at_the_same_moment_share_their_inputs() {
    let Some(fx) = fixture() else { return };
    for round in 0..3 {
        if round > 0 {
            collect_all(&fx);
        }
        edit(&fx, &round.to_string());
        let running = ["dev", "own", "dev"].map(|shell| {
            let mut command = env_command(&fx, shell);
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            command.spawn().unwrap()
        });
        let opened = running.map(|child| env_of(&child.wait_with_output().unwrap()));
        for shell in &opened {
            assert_eq!(shell.edit, round.to_string());
            assert_eq!(shell.tool, opened[0].tool);
            check_tool(&fx, &shell.tool);
        }
        assert_eq!(names(&fx), SIGNED);
        assert_eq!(fx.prefixes().len(), 2, "round {round}");
        check_clean(&fx);
    }
}

/// Too long to share anything.
fn lengthen_root(fx: &mut Fixture) {
    let parent = fx.root.parent().unwrap().canonicalize().unwrap();
    // A temporary directory can be that long already.
    let root = "r".repeat(28usize.saturating_sub(parent.as_os_str().len()).max(1));
    fx.root = fx.root.with_file_name(root);
}

#[test]
fn a_shell_in_a_long_root_has_its_own_copy() {
    let Some(mut fx) = fixture() else { return };
    lengthen_root(&mut fx);
    let shell = env(&fx, "dev");
    let kept = only_prefix(&fx);
    assert!(shell.tool.starts_with(kept.join("r")));
    assert!(!kept.join("shared.json").exists());
    assert_eq!(fs::read_dir(kept.join("r")).unwrap().count(), SIGNED.len());
    assert_eq!(env(&fx, "dev").tool, shell.tool);
    assert_eq!(only_prefix(&fx), kept);
}

/// A universal variable outlives the session. Neither the line nor leaving the
/// shell again may change it.
#[test]
fn env_leaves_a_universal_variable_of_fish_alone() {
    let Some(fx) = fixture() else { return };
    let run = |script: &str, inherited: Option<&str>| {
        let mut command = fx.command("fish");
        command.args(["-c", script]).env_remove("NIX_STORE");
        for name in ["CONFIG", "DATA", "CACHE"] {
            command.env(format!("XDG_{name}_HOME"), fx.base.join("fish"));
        }
        command.envs(inherited.map(|value| ("NIX_STORE", value)));
        command.output()
    };
    if run("true", None).is_err() {
        // The Mac that runs CI has none.
        if !cfg!(target_os = "macos") {
            crate::support::skipped("no fish");
        }
        return;
    }
    let shown = |script: &str, inherited: Option<&str>| {
        let out = run(script, inherited).unwrap();
        assert_success(&out);
        stdout(&out)
    };
    let jdix = env!("CARGO_BIN_EXE_jdix");
    let load = format!("{jdix} env --fish .#dev 2>/dev/null | source");
    let load = format!("{load}; or exit 1; env | grep '^NIX_STORE='");
    for scope in ["-U", "-Ux"] {
        shown(&format!("set {scope} NIX_STORE /mine"), None);
        for inherited in [None, Some("/outer")] {
            assert_eq!(shown(&load, inherited), "NIX_STORE=\n", "{scope}");
            assert_eq!(shown("echo $NIX_STORE", None), "/mine\n", "{scope}");
            let left = format!("{load} >/dev/null; set -e -g NIX_STORE; echo $NIX_STORE");
            assert_eq!(shown(&left, inherited), "/mine\n", "{scope}");
        }
    }
}
