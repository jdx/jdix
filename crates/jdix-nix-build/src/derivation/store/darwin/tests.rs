//! Real Seatbelt builds of synthetic derivations. The tool is a signed copy
//! of the host's `dash`, and the probe a small C program built by the host
//! compiler that prints a path inside the tool.

use crate::derivation::host_system;
use crate::derivation::store::{STORE, nix32};
use crate::test_support::temp_dir;
use crate::{BuildCache, BuildError, BuildGraph, Input, LocalObject, StoreInputs};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard};

pub(super) const TOOL: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool";
pub(super) const TOOL_DRV: &str = "ffffffffffffffffffffffffffffffff-tool.drv";
pub(super) const PROBE: &str = "/nix/store/cccccccccccccccccccccccccccccccc-probe";
pub(super) const PROBE_DRV: &str = "dddddddddddddddddddddddddddddddd-probe.drv";
const MULTI: &str = "11111111111111111111111111111111-multi.drv";
const OUT: &str = "/nix/store/77777777777777777777777777777777-multi";
const DEV: &str = "/nix/store/88888888888888888888888888888888-multi-dev";
pub(super) const ATTRS: &str = "22222222222222222222222222222222-attrs.drv";
const ATTRS_OUT: &str = "/nix/store/99999999999999999999999999999999-attrs";

/// `/tmp/88888`, the private store directory of [MULTI], named after its
/// first output, `dev`.
const MULTI_STORE: &str = "/tmp/88888";

/// Builds of one derivation wait for each other, but a test that places
/// its own directory there must not race the others.
pub(super) fn serial() -> MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn object(store_path: &str, path: PathBuf, references: &[&str]) -> LocalObject {
    LocalObject {
        store_path: store_path.into(),
        nar_hash: nix32(&Sha256::digest(store_path).into()),
        path,
        references: references.iter().map(|r| (*r).to_owned()).collect(),
    }
}

/// The tool and the probe as verified objects, and an empty build directory.
/// With two arguments, the probe copies a file, which `dash` cannot.
pub(super) fn fixture(dir: &Path) -> (PathBuf, StoreInputs) {
    let tool = dir.join("objects/tool");
    fs::create_dir_all(tool.join("bin")).unwrap();
    fs::write(tool.join("bin/sh"), crate::sandbox::test_shell()).unwrap();
    fs::set_permissions(tool.join("bin/sh"), fs::Permissions::from_mode(0o755)).unwrap();
    // Like nixpkgs' `remove-references-to`, the script knows the store by its
    // directory alone.
    fs::write(
        tool.join("bin/check"),
        format!(
            "#!{TOOL}/bin/sh\nfor store in /nix/store; do\n  \
             case \"$1\" in\n    \
             \"$store\"/*-*) echo \"$store\" ;;\n    \
             *) exit 4 ;;\n  esac\ndone\n"
        ),
    )
    .unwrap();
    fs::set_permissions(tool.join("bin/check"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(tool.join("data"), "tool\n").unwrap();

    let probe = dir.join("objects/probe");
    fs::create_dir_all(probe.join("bin")).unwrap();
    let source = dir.join("probe.c");
    fs::write(
        &source,
        format!(
            "#include <stdio.h>\n\
             #include <stdlib.h>\n\
             #include <string.h>\n\
             #include <unistd.h>\n\
             #include <fcntl.h>\n\
             #include <sys/file.h>\n\
             #include <sys/stat.h>\n\
             #include <servers/bootstrap.h>\n\
             int main(int argc, char **argv) {{\n\
               struct stat out, err;\n\
               if (argc == 3 && !strcmp(argv[1], \"-sleep\")) return sleep(atoi(argv[2]));\n\
               if (argc == 3 && !strcmp(argv[1], \"-linger\")) {{\n\
                 if (fork()) return 0;\n\
                 setsid();\n\
                 return sleep(atoi(argv[2]));\n\
               }}\n\
               if (argc == 3 && !strcmp(argv[1], \"-zombie\")) {{\n\
                 if (fork()) return 0;\n\
                 if (!fork()) return 0;\n\
                 setsid();\n\
                 return sleep(atoi(argv[2]));\n\
               }}\n\
               if (argc == 4 && !strcmp(argv[1], \"-hold\")) {{\n\
                 int fd = open(argv[2], O_SEARCH);\n\
                 if (fd < 0) return 5;\n\
                 if (fork()) return 0;\n\
                 setsid();\n\
                 for (int i = 0; i < 3; i++) close(i);\n\
                 if (flock(fd, LOCK_EX)) return 6;\n\
                 return sleep(atoi(argv[3]));\n\
               }}\n\
               if (argc == 3 && !strcmp(argv[1], \"-freeze\")) return chflags(argv[2], UF_IMMUTABLE) != 0;\n\
               if (argc == 2 && !strcmp(argv[1], \"-configd\")) {{\n\
                 mach_port_t port;\n\
                 return puts(bootstrap_look_up(bootstrap_port, \"com.apple.SystemConfiguration.configd\", &port)\n\
                   == KERN_SUCCESS ? \"granted\" : \"denied\") < 0;\n\
               }}\n\
               if (argc == 2 && !strcmp(argv[1], \"-cwd\")) {{\n\
                 char cwd[1024];\n\
                 return !getcwd(cwd, sizeof cwd) || puts(cwd) < 0;\n\
               }}\n\
               if (argc == 4 && !strcmp(argv[1], \"-ln\")) return symlink(argv[2], argv[3]) != 0;\n\
               if (argc == 4 && !strcmp(argv[1], \"-wait\")) {{\n\
                 for (int i = atoi(argv[3]) * 50; i && access(argv[2], F_OK); i--) usleep(20000);\n\
                 return access(argv[2], F_OK) != 0;\n\
               }}\n\
               if (argc == 4 && !strcmp(argv[1], \"-rename\")) return rename(argv[2], argv[3]) != 0;\n\
               if (argc == 3 && !strcmp(argv[1], \"-remove\")) return remove(argv[2]) != 0;\n\
               if (argc == 3 && !strcmp(argv[1], \"-mkdir\")) return mkdir(argv[2], 0755) != 0;\n\
               if (argc == 4 && !strcmp(argv[1], \"-chmod\"))\n\
                 return chmod(argv[3], strtol(argv[2], NULL, 8)) != 0;\n\
               if (argc == 2)\n\
                 return fstat(1, &out) || fstat(2, &err) || !S_ISFIFO(out.st_mode) || !S_ISFIFO(err.st_mode);\n\
               if (argc == 3) {{\n\
                 FILE *in = fopen(argv[1], \"rb\"), *out = fopen(argv[2], \"wb\");\n\
                 int c;\n\
                 if (!in || !out) return 2;\n\
                 while ((c = getc(in)) != EOF) putc(c, out);\n\
                 return fclose(out) ? 3 : 0;\n\
               }}\n\
               puts(\"{TOOL}/data\");\n\
               return 0;\n\
             }}\n"
        ),
    )
    .unwrap();
    let compiled = Command::new("/usr/bin/cc")
        .arg(&source)
        .arg("-o")
        .arg(probe.join("bin/probe"))
        .status()
        .unwrap();
    assert!(compiled.success());

    let builds = dir.join("builds");
    fs::create_dir(&builds).unwrap();
    let edge = |drv: &str| Input::Output {
        drv: drv.into(),
        output: "out".into(),
    };
    let inputs = StoreInputs {
        objects: vec![object(TOOL, tool, &[]), object(PROBE, probe, &[TOOL])],
        bindings: BTreeMap::from([
            (edge(TOOL_DRV), TOOL.into()),
            (edge(PROBE_DRV), PROBE.into()),
        ]),
        sandbox_paths: BTreeMap::from([("/bin/sh".into(), format!("{TOOL}/bin/sh"))]),
        cores: None,
    };
    (builds, inputs)
}

/// `multi` writes a text `out` and copies the probe image to `dev`.
/// `attrs` uses structured attributes and both of its outputs.
const MULTI_SCRIPT: &str = r#"
test "${#NIX_STORE}" = 10
test "$NIX_BUILD_TOP" = "$BUILD_TOP"
# getcwd reports the path the builder was given.
test "$("$probe/bin/probe" -cwd)" = "$NIX_BUILD_TOP"
test "$TMPDIR" = "$NIX_BUILD_TOP" && test "$PWD" = "$NIX_BUILD_TOP"
test "$HOME" = /homeless-shelter
test "$out" = "$NIX_STORE/77777777777777777777777777777777-multi"
test "$tool" = "$NIX_STORE/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool"
test "$("$tool/bin/check" "$tool")" = "$NIX_STORE"
read -r line < "$tool/data"
test "$line" = tool
read -r line < "$NIX_BUILD_TOP/.attr-$ATTR"
test "$line" = "$out"
! (printf x > "$tool/data") 2>/dev/null || exit 1
! (printf x > "$tool/new") 2>/dev/null || exit 1
! (printf x > "$NIX_STORE/escape") 2>/dev/null || exit 1
! (read -r line < /etc/hosts) 2>/dev/null || exit 1
/bin/sh -c 'exit 0'
printf scratch > scratch
test "$("$probe/bin/probe")" = "$tool/data"
# The builder writes its output to a pipe.
"$probe/bin/probe" pipes
"$probe/bin/probe" "$probe/bin/probe" "$dev"
printf '%s\n' "$dev" "$tool/data" "$("$probe/bin/probe" -cwd)/x" "$EXTRA" "${NIX_STORE#/tmp/}" > "$out"
"#;

const ATTRS_SCRIPT: &str = r#"
test -z "${out+x}"
# The file ends without a newline.
read -r json < "$NIX_ATTRS_JSON_FILE" || test -n "$json"
case "$json" in
  *"\"multi\":\"$NIX_STORE/77777777777777777777777777777777-multi\""*) ;;
  *) exit 3 ;;
esac
printf '%s\n' "$json" > "$NIX_STORE/99999999999999999999999999999999-attrs"
"#;

pub(super) fn document(extra: &str) -> Value {
    let system = host_system();
    let sh = format!("{TOOL}/bin/sh");
    let dep = |outputs: &[&str]| json!({ "outputs": outputs, "dynamicOutputs": {} });
    // `passAsFile` exercises a generated path below the build directory.
    let attr = nix32(&Sha256::digest(b"selfPath").into());
    json!({
        "version": 4,
        "derivations": {
            MULTI: {
                "version": 4,
                "name": "multi",
                "system": system,
                "builder": sh,
                "args": ["-eu", "-c", MULTI_SCRIPT],
                "env": {
                    "builder": sh,
                    "name": "multi",
                    "system": system,
                    "outputs": "out dev",
                    "out": OUT,
                    "dev": DEV,
                    "tool": TOOL,
                    "probe": PROBE,
                    "BUILD_TOP": build_top(),
                    "EXTRA": extra,
                    "passAsFile": "selfPath",
                    "selfPath": format!("{OUT}\n"),
                    "ATTR": &attr["sha256:".len()..],
                },
                "inputs": {
                    "srcs": [],
                    "drvs": { TOOL_DRV: dep(&["out"]), PROBE_DRV: dep(&["out"]) },
                },
                "outputs": {
                    "out": { "path": &OUT[11..] },
                    "dev": { "path": &DEV[11..] },
                },
            },
            ATTRS: {
                "version": 4,
                "name": "attrs",
                "system": system,
                "builder": sh,
                "args": ["-eu", "-c", ATTRS_SCRIPT],
                "env": { "out": ATTRS_OUT },
                "structuredAttrs": {
                    "builder": sh,
                    "name": "attrs",
                    "system": system,
                    "outputs": ["out"],
                    "multi": OUT,
                },
                "inputs": {
                    "srcs": [],
                    "drvs": { TOOL_DRV: dep(&["out"]), MULTI: dep(&["out", "dev"]) },
                },
                "outputs": { "out": { "path": &ATTRS_OUT[11..] } },
            },
        },
    })
}

fn signed(path: &Path) -> bool {
    Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(path)
        .status()
        .unwrap()
        .success()
}

#[test]
fn builds_in_a_relocated_store_and_restores_original_paths() {
    let _serial = serial();
    let _placed = Placed::claim();
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap());
    let json = serde_json::to_vec(&document("plain")).unwrap();
    let graph = BuildGraph::from_json(&json, ATTRS, &builds, &inputs).unwrap();
    let nodes = graph
        .execute_each_trusted(&mut BuildCache::default(), None)
        .unwrap();
    let [(_, multi, _), (_, attrs, _)] = &nodes[..] else {
        panic!("expected two nodes")
    };

    let out = &multi["out"].object;
    assert_eq!(out.store_path, OUT);
    assert_eq!(out.references, [DEV, TOOL].map(String::from).into());
    let text = fs::read_to_string(&out.path).unwrap();
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(
        lines[..4],
        [
            DEV,
            &format!("{TOOL}/data"),
            &format!("{}/x", build_top()),
            "plain"
        ]
    );
    // The private store and build directories are gone.
    assert_eq!(format!("/tmp/{}", lines[4]), MULTI_STORE);
    assert!(!Path::new(MULTI_STORE).exists());
    assert!(!Path::new(&build_top()).exists());

    // The probe image now embeds the original path and is signed again.
    // codesign names the image after its file, so it refers to itself.
    let dev = &multi["dev"].object;
    assert_eq!(dev.references, [DEV, TOOL].map(String::from).into());
    let image = fs::read(&dev.path).unwrap();
    assert!(memchr::memmem::find(&image, format!("{TOOL}/data").as_bytes()).is_some());
    assert!(signed(&dev.path));
    let runnable = tmp.path().join("probe");
    fs::write(&runnable, &image).unwrap();
    fs::set_permissions(&runnable, fs::Permissions::from_mode(0o755)).unwrap();
    let printed = Command::new(&runnable).output().unwrap();
    assert_eq!(printed.stdout, format!("{TOOL}/data\n").into_bytes());

    let attrs = &attrs["out"].object;
    let text = fs::read_to_string(&attrs.path).unwrap();
    assert!(text.contains(&format!("\"multi\":\"{OUT}\"")), "{text}");
    assert!(attrs.references.contains(OUT));
}

/// Each build has private directories of its own, so two run at the same time.
#[test]
fn independent_builds_overlap_and_keep_their_logs_apart() {
    use jdix_core::progress::{Event, Recorder};

    let _serial = serial();
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap());
    let sh = format!("{TOOL}/bin/sh");
    let dep = json!({ "outputs": ["out"], "dynamicOutputs": {} });
    let node = |name: &str, out: &str, script: String, needs: &[&str]| {
        let mut drvs = serde_json::Map::new();
        for need in [TOOL_DRV, PROBE_DRV].iter().chain(needs) {
            drvs.insert((*need).to_owned(), dep.clone());
        }
        json!({
            "version": 4,
            "name": name,
            "system": host_system(),
            "builder": sh,
            "args": ["-eu", "-c", script],
            "env": { "builder": sh, "name": name, "system": host_system(), "out": out },
            "inputs": { "srcs": [], "drvs": drvs },
            "outputs": { "out": { "path": &out[STORE.len()..] } },
        })
    };
    let drv = |c: &str, name: &str| format!("{}-{name}.drv", c.repeat(32));
    let out = |c: &str, name: &str| format!("{STORE}{}-{name}", c.repeat(32));
    let (left, right, root) = (drv("3", "left"), drv("4", "right"), drv("5", "root"));
    let (left_out, right_out) = (out("v", "left"), out("w", "right"));
    let side = |name: &str| {
        format!(
            "echo {name} begins; {PROBE}/bin/probe -sleep 2; echo {name} ends; echo {name} > $out"
        )
    };
    let both = format!("read -r a < {left_out}; read -r b < {right_out}; echo \"$a $b\" > $out");
    let doc = json!({
        "version": 4,
        "derivations": {
            &left: node("left", &left_out, side("left"), &[]),
            &right: node("right", &right_out, side("right"), &[]),
            &root: node("root", &out("x", "root"), both, &[&left, &right]),
        },
    });
    let graph = BuildGraph::from_json(&serde_json::to_vec(&doc).unwrap(), &root, &builds, &inputs)
        .unwrap()
        .with_max_jobs(crate::MaxJobs::Limit(std::num::NonZeroU32::new(2).unwrap()));
    let (built, events) = Recorder::record(|| graph.execute_trusted(&mut BuildCache::default()));
    let output = &built.unwrap()["out"].object.path;
    assert_eq!(fs::read_to_string(output).unwrap(), "left right\n");
    let lines: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Log { id, line } => Some((*id, line.as_str())),
            _ => None,
        })
        .collect();
    let line = |text: &str| lines.iter().position(|(_, line)| *line == text).unwrap();
    assert!(line("left begins") < line("right ends"), "{lines:?}");
    assert!(line("right begins") < line("left ends"), "{lines:?}");
    // Each builder's lines belong to its own task.
    assert_eq!(lines[line("left begins")].0, lines[line("left ends")].0);
    assert_ne!(lines[line("left begins")].0, lines[line("right begins")].0);
}

/// What a build does to its own private store directory and to the one of a
/// build that runs at the same time. The test tells it that one's path in the
/// file `other`, and in `finish` that both have tried everything.
const LOOK: &str = r#"
echo "store $NIX_STORE"
echo "top $NIX_BUILD_TOP"
"$probe/bin/probe" -wait other 60 || exit 1
read -r other < other
# A pattern stays as it is in a directory that can't be listed.
names() {
  for path in "$1"/* "$1"/.[!.]*; do
    case "${path##*/}" in '*' | '.[!.]*') ;; *) echo "$2 ${path##*/}" ;; esac
  done
}
names "$NIX_STORE" own
for path in /tmp/*; do test "$path" = "$other" && echo "the other build runs"; done
names "$other" other
# Try everything on the directory $2 and its input $3. Opening is tried alone,
# as .alive is empty: reading it fails even where the sandbox allows it.
try() {
  for file in .alive .builder; do
    test -e "$2/$file" && echo "$1: finds $file"
    (: < "$2/$file") 2>/dev/null && echo "$1: opens $file"
    (: >> "$2/$file") 2>/dev/null && echo "$1: writes $file"
    "$probe/bin/probe" -rename "$2/$file" "$2/moved" && echo "$1: renames $file" &&
      "$probe/bin/probe" -rename "$2/moved" "$2/$file"
    "$probe/bin/probe" -remove "$2/$file" && echo "$1: removes $file"
  done
  (: > "$2/file") 2>/dev/null && echo "$1: creates a file"
  "$probe/bin/probe" -mkdir "$2/directory" && echo "$1: creates a directory"
  (: < "$3/data") 2>/dev/null && echo "$1: opens an input"
  # An input is read-only, which alone would keep its files from going.
  "$probe/bin/probe" -chmod 755 "$3" && echo "$1: changes the mode of an input"
  "$probe/bin/probe" -remove "$3/data" && echo "$1: removes a file of an input"
  "$probe/bin/probe" -rename "$3" "$2/input" && echo "$1: renames an input" &&
    "$probe/bin/probe" -rename "$2/input" "$3"
  "$probe/bin/probe" -rename "$2" "$2.moved" && echo "$1: renames the directory" &&
    "$probe/bin/probe" -rename "$2.moved" "$2"
}
# A directory of the build, where it may do all of this.
"$probe/bin/probe" -mkdir control
"$probe/bin/probe" -mkdir control/tool
: > control/.alive
: > control/.builder
: > control/tool/data
try control control control/tool
try own "$NIX_STORE" "$tool"
try other "$other" "$other/${tool##*/}"
echo checked
"$probe/bin/probe" -wait finish 60 || exit 1
echo > "$out"
names "$NIX_STORE" then
"#;

/// A build lists its own private store directory, with its inputs, its
/// outputs and the executor's files. It can't list the one of a build at
/// another path, and can't open, change or create anything else in either.
#[test]
fn a_build_lists_only_its_own_store_directory() {
    use jdix_core::progress::{Event, Recorder, scoped};

    let _serial = serial();
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap());
    let sh = format!("{TOOL}/bin/sh");
    let dep = json!({ "outputs": ["out"], "dynamicOutputs": {} });
    let out = |c: &str, name: &str| format!("{STORE}{}-{name}", c.repeat(32));
    let node = |name: &str, out: &str, script: &str, needs: &[&str]| {
        let mut drvs = serde_json::Map::new();
        for need in [TOOL_DRV, PROBE_DRV].iter().chain(needs) {
            drvs.insert((*need).to_owned(), dep.clone());
        }
        json!({
            "version": 4,
            "name": name,
            "system": host_system(),
            "builder": sh,
            "args": ["-c", script],
            "env": {
                "builder": sh, "name": name, "system": host_system(), "out": out,
                "tool": TOOL, "probe": PROBE,
            },
            "inputs": { "srcs": [], "drvs": drvs },
            "outputs": { "out": { "path": &out[STORE.len()..] } },
        })
    };
    let drv = |c: &str, name: &str| format!("{}-{name}.drv", c.repeat(32));
    let (left, right, root) = (drv("3", "left"), drv("4", "right"), drv("5", "root"));
    let doc = json!({
        "version": 4,
        "derivations": {
            &left: node("left", &out("y", "left"), LOOK, &[]),
            &right: node("right", &out("z", "right"), LOOK, &[]),
            &root: node("root", &out("x", "root"), "echo > $out", &[&left, &right]),
        },
    });
    let json = serde_json::to_vec(&doc).unwrap();
    let recorder = std::sync::Arc::new(Recorder::default());
    // What each builder has said after `key`, by its task.
    let said = |key: &str| {
        let mut said = BTreeMap::<_, Vec<String>>::new();
        for event in recorder.events() {
            if let Event::Log { id, line } = event
                && let Some(rest) = line.strip_prefix(key)
            {
                said.entry(id).or_default().push(rest.to_owned());
            }
        }
        said
    };
    let built = std::thread::scope(|scope| {
        let run = scope.spawn(|| {
            let jobs = std::num::NonZeroU32::new(2).unwrap();
            let graph = BuildGraph::from_json(&json, &root, &builds, &inputs)
                .unwrap()
                .with_max_jobs(crate::MaxJobs::Limit(jobs));
            scoped(recorder.clone(), || {
                graph.execute_trusted(&mut BuildCache::default()).map(drop)
            })
        });
        // Neither builder goes on, or ends, before both got there.
        let both = |key: &str| wait_until(|| run.is_finished() || said(key).len() == 2);
        both("top ");
        let (stores, tops) = (said("store "), said("top "));
        let tell = |name: &str, text: &dyn Fn(usize) -> String| {
            for (index, top) in tops.values().enumerate() {
                let new = Path::new(&top[0]).join("new");
                fs::write(&new, text(index)).unwrap();
                fs::rename(&new, Path::new(&top[0]).join(name)).unwrap();
            }
        };
        let stores: Vec<_> = stores.values().map(|said| &said[0]).collect();
        // One alone means that the run has failed, which is reported below.
        if stores.len() == 2 {
            tell("other", &|index| format!("{}\n", stores[1 - index]));
        }
        both("checked");
        if !run.is_finished() {
            tell("finish", &|_| String::new());
        }
        run.join().unwrap()
    });
    let mut logs = said("");
    for lines in logs.values_mut() {
        lines.retain(|line| {
            !line.starts_with("store ") && !line.starts_with("top ") && line != "checked"
        });
    }
    let mut logs: Vec<_> = logs.into_values().collect();
    logs.sort_by_key(|lines| lines.iter().any(|line| line.ends_with("-right")));
    let expected = |own: &str| {
        let names = |when: &str, own: &[&str]| -> Vec<String> {
            let inputs = [&TOOL[STORE.len()..], &PROBE[STORE.len()..]];
            let mut names: Vec<&str> = inputs.iter().chain(own).copied().collect();
            names.sort_unstable();
            names.extend([".alive", ".builder"]);
            names.iter().map(|name| format!("{when} {name}")).collect()
        };
        let tried = [
            "the other build runs",
            "control: finds .alive",
            "control: opens .alive",
            "control: writes .alive",
            "control: renames .alive",
            "control: removes .alive",
            "control: finds .builder",
            "control: opens .builder",
            "control: writes .builder",
            "control: renames .builder",
            "control: removes .builder",
            "control: creates a file",
            "control: creates a directory",
            "control: opens an input",
            "control: changes the mode of an input",
            "control: removes a file of an input",
            "control: renames an input",
            "control: renames the directory",
            "own: opens an input",
        ];
        [
            names("own", &[]),
            tried.map(str::to_owned).to_vec(),
            names("then", &[&own[STORE.len()..]]),
        ]
        .concat()
    };
    assert_eq!(
        logs,
        [expected(&out("y", "left")), expected(&out("z", "right"))],
        "the builds: {built:?}"
    );
    built.unwrap();
}

/// The builder sees the private paths, and the graph it saves names the store
/// objects again, with the hashes of their original contents.
#[test]
fn saved_reference_graphs_describe_the_store_objects() {
    let _serial = serial();
    let _placed = Placed::claim();
    let tmp = temp_dir();
    let (builds, mut inputs) = fixture(&tmp.path().canonicalize().unwrap());
    let nar_hash = |path: &Path| nix32(&crate::output::nar_digest::<Sha256>(path).unwrap().into());
    for object in &mut inputs.objects {
        object.nar_hash = nar_hash(&object.path);
    }
    let tool = inputs.objects[0].path.clone();
    let mut doc = document("plain");
    let attrs = &mut doc["derivations"][ATTRS];
    attrs["structuredAttrs"]["exportReferencesGraph"] = json!({ "graph": [OUT] });
    attrs["args"][2] = json!(format!(
        "{ATTRS_SCRIPT}\ncase \"$json\" in *\"\\\"path\\\":\\\"$NIX_STORE/{}\\\"\"*) ;; *) exit 4 ;; esac",
        &OUT[11..]
    ));
    let json = serde_json::to_vec(&doc).unwrap();
    let graph = BuildGraph::from_json(&json, ATTRS, &builds, &inputs)
        .unwrap()
        .with_input_addressed([TOOL[11..].to_owned()]);
    let nodes = graph
        .execute_each_trusted(&mut BuildCache::default(), None)
        .unwrap();
    let [(_, multi, _), (_, attrs, _)] = &nodes[..] else {
        panic!("expected two nodes")
    };
    let text = fs::read(&attrs["out"].object.path).unwrap();
    let saved: Value = serde_json::from_slice(&text).unwrap();
    let hashes: Vec<_> = saved["graph"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| (o["path"].as_str().unwrap(), o["narHash"].as_str().unwrap()))
        .collect();
    let expected = [
        (OUT, nar_hash(&multi["out"].object.path)),
        (DEV, nar_hash(&multi["dev"].object.path)),
        (TOOL, nar_hash(&tool)),
    ];
    assert_eq!(hashes, expected.each_ref().map(|(p, h)| (*p, h.as_str())));
}

/// Planning binds a reference by its longest prefix that names an input, as
/// Nix scans references, so text made of name bytes can follow an input's
/// path. The builder sees it after the private store directory, like the
/// input itself.
#[test]
fn references_continued_by_name_bytes_bind_to_their_input() {
    let _serial = serial();
    let _placed = Placed::claim();
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap());
    let mut doc = document(&format!("{TOOL}.d"));
    doc["derivations"].as_object_mut().unwrap().remove(ATTRS);
    // An output naming `{TOOL}.d` would fail the reference audit.
    doc["derivations"][MULTI]["args"][2] = json!(MULTI_SCRIPT.replace(
        "\"$EXTRA\"",
        "\"$(test \"$EXTRA\" = \"$tool.d\" && echo bound)\""
    ));
    let json = serde_json::to_vec(&doc).unwrap();
    let graph = BuildGraph::from_json(&json, MULTI, &builds, &inputs).unwrap();
    let nodes = graph
        .execute_each_trusted(&mut BuildCache::default(), None)
        .unwrap();
    let [(_, multi, _)] = &nodes[..] else {
        panic!("expected one node")
    };
    let text = fs::read_to_string(&multi["out"].object.path).unwrap();
    assert_eq!(text.lines().nth(3), Some("bound"));
}

/// Like Nix, a store path outside the closure is text. The builder sees it
/// unchanged, cannot reach it, and the output keeps it as a dangling path,
/// never a reference.
#[test]
fn store_paths_outside_the_closure_are_text() {
    let _serial = serial();
    let _placed = Placed::claim();
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap());
    // Not `eeee…`, which the scan takes for a scrubbed hash.
    let outside = "/nix/store/n3y1agsxk00472a1f0jwyp9jmzpy7xl8-source";
    let mut doc = document(outside);
    doc["derivations"][MULTI]["args"][2] = json!(format!("! test -e \"$EXTRA\"\n{MULTI_SCRIPT}"));
    let json = serde_json::to_vec(&doc).unwrap();
    // `attrs` stages the output that keeps the path.
    let graph = BuildGraph::from_json(&json, ATTRS, &builds, &inputs).unwrap();
    let nodes = graph
        .execute_each_trusted(&mut BuildCache::default(), None)
        .unwrap();
    let [(_, multi, _), (_, attrs, _)] = &nodes[..] else {
        panic!("expected two nodes")
    };
    let out = &multi["out"];
    let text = fs::read_to_string(&out.object.path).unwrap();
    assert_eq!(text.lines().nth(3), Some(outside));
    assert_eq!(out.object.references, [DEV, TOOL].map(String::from).into());
    assert_eq!(out.dangling, [outside.to_owned()].into());
    assert!(attrs["out"].object.references.contains(OUT));
}

#[test]
fn outputs_naming_the_canonical_store_directory_fail() {
    let _serial = serial();
    let _placed = Placed::claim();
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap());
    // The builder can spell the private directory through /private.
    let mut doc = document("");
    doc["derivations"].as_object_mut().unwrap().remove(ATTRS);
    doc["derivations"][MULTI]["args"][2] =
        json!(MULTI_SCRIPT.replace("\"$EXTRA\"", "\"/private$NIX_STORE\""));
    let json = serde_json::to_vec(&doc).unwrap();
    let graph = BuildGraph::from_json(&json, MULTI, &builds, &inputs).unwrap();
    let error = graph
        .execute_trusted(&mut BuildCache::default())
        .unwrap_err();
    assert!(
        matches!(&error, BuildError::Invalid(message) if message.contains("/private/tmp/")),
        "{error}"
    );
    // Nothing is left of the failed build.
    assert_eq!(builds.read_dir().unwrap().count(), 0);
}

/// A program that finds its inputs through `realpath`, as Zig finds its
/// library directory and `python -m venv` its interpreter, records the
/// canonical spelling of an object's path. It is restored as slashes and
/// `/nix/store`, at the same length, and stays a reference.
#[test]
fn canonical_spellings_of_objects_are_restored_as_aliases() {
    let _serial = serial();
    let _placed = Placed::claim();
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap());
    let mut doc = document("");
    doc["derivations"].as_object_mut().unwrap().remove(ATTRS);
    let real = r#"$(cd "$tool" && pwd -P)"#;
    let script = MULTI_SCRIPT.replace("\"$EXTRA\"", &format!("\"{real}/data:/private$out/x\""));
    doc["derivations"][MULTI]["args"][2] = json!(format!(
        "case {real} in /private/tmp/*) ;; *) exit 1 ;; esac\n{script}"
    ));
    let json = serde_json::to_vec(&doc).unwrap();
    let graph = BuildGraph::from_json(&json, MULTI, &builds, &inputs).unwrap();
    let multi = graph.execute_trusted(&mut BuildCache::default()).unwrap();
    let out = &multi["out"];
    let text = fs::read_to_string(&out.object.path).unwrap();
    let expected = format!("////////{TOOL}/data:////////{OUT}/x");
    assert_eq!(text.lines().nth(3), Some(expected.as_str()));
    assert!(out.object.references.contains(TOOL));
    assert!(out.dangling.is_empty());
}

/// The one sandbox profile that nixpkgs' Python packages add on Darwin
/// grants the system configuration service, which every other build is
/// denied. Any other profile is refused.
#[test]
fn the_configd_profile_grants_only_that_service() {
    let _serial = serial();
    let _placed = Placed::claim();
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap());
    let configd = "(allow mach-lookup (global-name \"com.apple.SystemConfiguration.configd\"))\n";
    let build_as = |profile: Option<&str>, as_file: bool| {
        let mut doc = document("");
        doc["derivations"].as_object_mut().unwrap().remove(ATTRS);
        let drv = &mut doc["derivations"][MULTI];
        drv["args"][2] = json!(r#""$probe/bin/probe" -configd > "$out"; : > "$dev""#);
        if let Some(profile) = profile {
            drv["env"]["__sandboxProfile"] = json!(profile);
        }
        if as_file {
            drv["env"]["passAsFile"] = json!("selfPath __sandboxProfile");
        }
        let json = serde_json::to_vec(&doc).unwrap();
        let graph = BuildGraph::from_json(&json, MULTI, &builds, &inputs)?;
        let outputs = graph.execute_trusted(&mut BuildCache::default())?;
        Ok::<_, BuildError>(fs::read_to_string(&outputs["out"].object.path).unwrap())
    };
    let build = |profile| build_as(profile, false);
    assert_eq!(build(None).unwrap(), "denied\n");
    assert_eq!(build(Some(configd)).unwrap(), "granted\n");
    // `passAsFile` moves the value out of the builder's environment.
    assert_eq!(build_as(Some(configd), true).unwrap(), "granted\n");
    for other in [
        "(allow network*)",
        "(allow mach-lookup (global-name \"com.apple.SystemConfiguration.configd\"))\n(allow network*)",
    ] {
        assert!(
            matches!(build(Some(other)), Err(BuildError::Unsupported(key)) if key == "__sandboxProfile"),
            "{other}"
        );
    }
}

#[test]
fn a_builder_in_seatbelt_gets_no_terminal() {
    use crate::test_support::terminal;
    // Every name must open, and the input must be empty.
    const BY_NAME: &str = r#"
        exec 3< /dev/stdin 4> /dev/stdout 5> /dev/stderr
        for fd in 3 4 5; do
            if test -t $fd; then echo "terminal at $fd" >&2; fi
        done
        if read -r line < /dev/stdin; then echo "input: $line" >&2; fi
        echo opened by name > /dev/stderr
    "#;
    let _serial = serial();
    let Some(shown) = terminal::rerun() else {
        let _placed = Placed::claim();
        let tmp = temp_dir();
        let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap());
        let mut doc = document("");
        doc["derivations"].as_object_mut().unwrap().remove(ATTRS);
        doc["derivations"][MULTI]["args"][2] = json!(format!(
            "{}\n{BY_NAME}\necho > \"$out\"; echo > \"$dev\"",
            terminal::PROBE
        ));
        let json = serde_json::to_vec(&doc).unwrap();
        BuildGraph::from_json(&json, MULTI, &builds, &inputs)
            .unwrap()
            .execute_trusted(&mut BuildCache::default())
            .unwrap();
        return;
    };
    terminal::check(&shown, 1);
    assert_eq!(shown.matches("opened by name\n").count(), 1, "{shown}");
}

#[test]
fn failed_builders_report_their_status() {
    let _serial = serial();
    let _placed = Placed::claim();
    let tmp = temp_dir();
    let (builds, mut inputs) = fixture(&tmp.path().canonicalize().unwrap());
    let mut doc = document("");
    doc["derivations"].as_object_mut().unwrap().remove(ATTRS);
    doc["derivations"][MULTI]["args"][2] = json!("exit 7");
    let json = serde_json::to_vec(&doc).unwrap();
    let graph = BuildGraph::from_json(&json, MULTI, &builds, &inputs).unwrap();
    assert!(matches!(
        graph.execute_trusted(&mut BuildCache::default()),
        Err(BuildError::Failed(status)) if status.code() == Some(7)
    ));

    // Seatbelt cannot serve other sandbox paths.
    inputs
        .sandbox_paths
        .insert("/usr/bin/tool".into(), format!("{TOOL}/bin/sh"));
    let graph = BuildGraph::from_json(&json, MULTI, &builds, &inputs).unwrap();
    assert!(matches!(
        graph.execute_trusted(&mut BuildCache::default()),
        Err(BuildError::Unsupported(message)) if message.contains("/usr/bin/tool")
    ));
}

/// The build directory of [MULTI], named after its first output, `dev`, in
/// the canonical temporary directory.
fn build_top() -> String {
    let digest = Sha256::digest(format!("mise-pkg build directory\0{}", &DEV[11..]));
    let tmp = Path::new("/tmp").canonicalize().unwrap();
    let top = tmp.join(format!("mise-pkg-build-{}", hex::encode(&digest[..16])));
    top.into_os_string().into_string().unwrap()
}

/// Removes whatever a test placed at [MULTI_STORE], even on a panic. Every
/// test that builds [MULTI] holds one. Only [Placed::claim] makes one,
/// after taking a lock file no other test run holds and finding nothing at
/// the path.
pub(super) struct Placed(PathBuf);

impl Placed {
    pub(super) fn claim() -> Self {
        let lock = PathBuf::from(format!("{MULTI_STORE}.lock"));
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
            .unwrap_or_else(|e| panic!("{} is held by another test run: {e}", lock.display()));
        // Arm the guard only once nothing else is at the path.
        for path in [MULTI_STORE, &build_top()] {
            if Path::new(path).symlink_metadata().is_ok() {
                let _ = fs::remove_file(&lock);
                panic!("{path} exists; remove it to run this test");
            }
        }
        Placed(lock)
    }
}

impl Drop for Placed {
    fn drop(&mut self) {
        let _ = crate::derivation::store::remove_tree(Path::new(MULTI_STORE));
        let _ = crate::derivation::store::remove_tree(Path::new(&build_top()));
        let _ = fs::remove_file(&self.0);
    }
}

/// [MULTI] alone, optionally with another builder script.
fn multi(script: Option<&str>) -> Vec<u8> {
    let mut doc = document("");
    doc["derivations"].as_object_mut().unwrap().remove(ATTRS);
    if let Some(script) = script {
        doc["derivations"][MULTI]["args"][2] = json!(script);
    }
    serde_json::to_vec(&doc).unwrap()
}

/// Build [MULTI] and read its `out`.
fn build_multi(json: &[u8]) -> Result<String, BuildError> {
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap());
    let graph = BuildGraph::from_json(json, MULTI, &builds, &inputs).unwrap();
    let outputs = graph.execute_trusted(&mut BuildCache::default())?;
    Ok(fs::read_to_string(&outputs["out"].object.path).unwrap())
}

fn mark(store: &Path) {
    rustix::fs::setxattr(store, super::MARKER, b"1", rustix::fs::XattrFlags::empty()).unwrap();
}

/// A builder that records the directories it ran in.
const RECORD: &str = r#"
"$probe/bin/probe" "$probe/bin/probe" "$dev"
printf '%s\n' "${NIX_STORE#/tmp/}" "$NIX_BUILD_TOP" "$("$probe/bin/probe" -cwd)" > "$out"
"#;

/// Build [MULTI] with [RECORD] and return the five characters of its
/// private store directory and its build directory, both gone again.
fn build_recording() -> (String, String) {
    let text = build_multi(&multi(Some(RECORD))).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let [store, top, cwd] = lines[..] else {
        panic!("{text}")
    };
    assert_eq!(cwd, top);
    assert!(Path::new("/tmp").join(store).symlink_metadata().is_err());
    assert!(Path::new(top).symlink_metadata().is_err());
    (store.to_owned(), top.to_owned())
}

/// A fallback store directory: five random characters, never a hash
/// prefix and so never [MULTI]'s or another derivation's own.
fn fallback_store(name: &str) {
    assert_eq!(name.len(), 5, "{name}");
    assert!(
        name.bytes().all(|b| super::STORE_CHARS.contains(&b)),
        "{name}"
    );
    // Never a derivation's own name.
    assert!(name.bytes().any(|b| b"eotu".contains(&b)), "{name}");
    assert_ne!(format!("/tmp/{name}"), MULTI_STORE);
}

/// A fallback build directory: as long as [MULTI]'s own, with 32 random
/// hex digits in place of its digest.
fn fallback_top(top: &str) {
    let tmp = Path::new("/tmp").canonicalize().unwrap();
    let name = Path::new(top).strip_prefix(&tmp).unwrap().to_str().unwrap();
    let digest = name.strip_prefix(super::BUILD).unwrap();
    assert_eq!(digest.len(), 32, "{top}");
    assert!(
        digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );
    assert_eq!(top.len(), build_top().len());
    assert_ne!(top, build_top());
}

#[test]
fn leftover_store_and_build_directories_fail_untouched() {
    let _serial = serial();
    let _placed = Placed::claim();
    let json = multi(None);
    let store = Path::new(MULTI_STORE);

    // A build that did not finish left its directory, and a process of
    // it might still write there.
    fs::DirBuilder::new().mode(0o700).create(store).unwrap();
    mark(store);
    fs::create_dir(store.join("left")).unwrap();
    fs::write(store.join("left/file"), "x").unwrap();
    fs::set_permissions(store.join("left"), fs::Permissions::from_mode(0o500)).unwrap();
    let result = build_multi(&json);
    assert!(
        matches!(&result, Err(BuildError::Invalid(message)) if message.contains("did not finish")),
        "{result:?}"
    );
    assert_eq!(fs::read_to_string(store.join("left/file")).unwrap(), "x");
    crate::derivation::store::remove_tree(store).unwrap();
    build_multi(&json).unwrap();
    assert!(!store.exists());

    // A build directory left by a build that did not finish.
    let top = build_top();
    fs::DirBuilder::new().mode(0o700).create(&top).unwrap();
    fs::write(Path::new(&top).join("work"), "keep").unwrap();
    let result = build_multi(&json);
    assert!(
        matches!(&result, Err(BuildError::Invalid(message)) if message.contains(&top)),
        "{result:?}"
    );
    assert_eq!(
        fs::read_to_string(Path::new(&top).join("work")).unwrap(),
        "keep"
    );
    assert!(!store.exists());
    crate::derivation::store::remove_tree(Path::new(&top)).unwrap();
}

/// Anything at [MULTI]'s own store or build directory that this user's
/// executor did not make, as another user can to block its builds, stays
/// untouched, and the build runs under names nobody can predict instead.
#[test]
fn taken_directory_names_are_left_for_unpredictable_ones() {
    let _serial = serial();
    let _placed = Placed::claim();
    let store = Path::new(MULTI_STORE);
    let top = build_top();

    // Free names are the derivation's own.
    assert_eq!(build_recording(), ("88888".to_owned(), top.clone()));

    // A build directory others can enter, as another user's is.
    fs::DirBuilder::new().mode(0o755).create(&top).unwrap();
    fs::write(Path::new(&top).join("work"), "keep").unwrap();
    let (name, used) = build_recording();
    assert_eq!(name, "88888");
    fallback_top(&used);
    assert_eq!(
        fs::read_to_string(Path::new(&top).join("work")).unwrap(),
        "keep"
    );
    crate::derivation::store::remove_tree(Path::new(&top)).unwrap();
    // A link, which is not followed.
    let elsewhere = temp_dir();
    std::os::unix::fs::symlink(elsewhere.path(), &top).unwrap();
    let (name, used) = build_recording();
    assert_eq!(name, "88888");
    fallback_top(&used);
    assert!(fs::symlink_metadata(&top).unwrap().is_symlink());
    assert_eq!(elsewhere.path().read_dir().unwrap().count(), 0);
    fs::remove_file(&top).unwrap();

    // Once the store directory moves, its lock no longer covers the
    // derivation's own build directory, so that moves too.
    let mut used = BTreeMap::new();
    // Another program's directory.
    fs::DirBuilder::new().mode(0o700).create(store).unwrap();
    fs::write(store.join("work"), "keep").unwrap();
    used.insert("unmarked", build_recording());
    assert_eq!(fs::read_to_string(store.join("work")).unwrap(), "keep");
    fs::remove_file(store.join("work")).unwrap();
    // One others could enter.
    mark(store);
    fs::set_permissions(store, fs::Permissions::from_mode(0o755)).unwrap();
    used.insert("open", build_recording());
    fs::remove_dir(store).unwrap();
    // A link, even to a marked private directory.
    let elsewhere = temp_dir();
    fs::set_permissions(elsewhere.path(), fs::Permissions::from_mode(0o700)).unwrap();
    mark(elsewhere.path());
    std::os::unix::fs::symlink(elsewhere.path(), store).unwrap();
    used.insert("link", build_recording());
    assert_eq!(elsewhere.path().read_dir().unwrap().count(), 0);
    fs::remove_file(store).unwrap();
    for (name, top) in used.values() {
        fallback_store(name);
        fallback_top(top);
    }
    assert!(!Path::new(&top).exists());
}

#[test]
fn processes_left_running_are_stopped_or_left_behind() {
    let _serial = serial();
    let _placed = Placed::claim();
    // A background job of the first builder would write the second
    // build's output if it survived. Another process leaves the group and
    // holds the log open for 30 seconds.
    let first = multi(Some(
        r#"printf one > "$out"
"$probe/bin/probe" "$probe/bin/probe" "$dev"
("$probe/bin/probe" -sleep 3; printf late > "$out") &
"$probe/bin/probe" -linger 30"#,
    ));
    let started = std::time::Instant::now();
    assert_eq!(build_multi(&first).unwrap(), "one");
    assert!(started.elapsed().as_secs() < 20);
    let second = multi(Some(
        r#"printf two > "$out"
"$probe/bin/probe" "$probe/bin/probe" "$dev"
"$probe/bin/probe" -sleep 5"#,
    ));
    assert_eq!(build_multi(&second).unwrap(), "two");
    // Stop the process that left the group, which would otherwise keep a
    // later test from recovering a left store directory for 30 seconds.
    let uid = rustix::process::getuid().as_raw().to_string();
    let pattern = format!("^{MULTI_STORE}/.*probe -linger");
    Command::new("/usr/bin/pkill")
        .args(["-KILL", "-U", &uid, "-f", &pattern])
        .status()
        .unwrap();
}

/// A process of a build that left its group, waits for the lock on the
/// store directory and, once it has it, keeps it for a minute.
const HOLD: &str = r#""$probe/bin/probe" -hold "$NIX_STORE" 60
"#;

/// Whether a process of [HOLD] runs, and stop it if `kill`.
fn holder(kill: bool) -> bool {
    let uid = rustix::process::getuid().as_raw().to_string();
    let signal = if kill { "-KILL" } else { "-0" };
    let pattern = format!("^{MULTI_STORE}/.*probe -hold");
    Command::new("/usr/bin/pkill")
        .args([signal, "-U", &uid, "-f", &pattern])
        .status()
        .unwrap()
        .success()
}

struct StopHolder;

impl Drop for StopHolder {
    fn drop(&mut self) {
        holder(true);
    }
}

/// Longer than a builder waits in these tests, so that its error is shown.
pub(super) fn wait_until(mut done: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    while !done() {
        assert!(started.elapsed().as_secs() < 90, "waited for too long");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// A builder that runs for `seconds` and records its directories.
fn slow(before: &str, seconds: u32) -> Vec<u8> {
    let sleep = format!("\"$probe/bin/probe\" -sleep {seconds}\n");
    multi(Some(&format!("{before}{sleep}{RECORD}")))
}

/// Builds of one derivation take turns in its own directory, and a process
/// that the first one left holding the lock does not keep the next waiting.
#[test]
fn builds_wait_for_the_store_directory_and_not_for_its_lock() {
    let _serial = serial();
    let _placed = Placed::claim();
    let _stop = StopHolder;
    let own = |result: Result<String, BuildError>| {
        let text = result.unwrap();
        assert_eq!(text.lines().next(), Some("88888"), "{text}");
    };
    // Two at once, and one after them.
    std::thread::scope(|scope| {
        let builds = [(); 2].map(|()| scope.spawn(|| build_multi(&slow("", 1))));
        for build in builds {
            own(build.join().unwrap());
        }
    });
    own(build_multi(&slow("", 0)));

    // The process waits for the lock before the second build does.
    let started = std::time::Instant::now();
    std::thread::scope(|scope| {
        let first = scope.spawn(|| build_multi(&slow(HOLD, 3)));
        wait_until(|| holder(false));
        std::thread::sleep(std::time::Duration::from_millis(500));
        let second = scope.spawn(|| build_multi(&slow("", 0)));
        own(first.join().unwrap());
        own(second.join().unwrap());
    });
    assert!(started.elapsed().as_secs() < 30);
    assert!(holder(false), "the process ended before the second build");
    // Nor a later one.
    own(build_multi(&slow("", 0)));
    assert!(holder(false));
}

/// While the directory is there, a process that holds its lock looks like a
/// running build: the next build waits, says for what, and then does not
/// adopt the directory of one that was killed.
#[test]
fn builds_wait_for_a_directory_whose_executor_was_killed() {
    use jdix_core::progress::{Event, Recorder};
    const KILLED: &str = "JDIX_TEST_KILLED";
    if std::env::var_os(KILLED).is_some() {
        let _ = build_multi(&slow(HOLD, 60));
        return;
    }
    let _serial = serial();
    let _placed = Placed::claim();
    let _stop = StopHolder;
    let mut executor = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", std::thread::current().name().unwrap()])
        .env(KILLED, "1")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait_until(|| holder(false));
    let builder = Path::new(MULTI_STORE).join(super::BUILDER);
    wait_until(|| fs::read_to_string(&builder).is_ok_and(|text| text.ends_with('\n')));
    std::thread::sleep(std::time::Duration::from_millis(500));
    executor.kill().unwrap();
    executor.wait().unwrap();

    // Those that interrupted builds of older versions left.
    let staged = || {
        let names = fs::read_dir("/tmp").unwrap().flatten();
        let names = names.map(|entry| entry.file_name());
        names
            .filter(|name| name.as_encoded_bytes().starts_with(b"mise-pkg-store-"))
            .collect::<std::collections::BTreeSet<_>>()
    };
    let before = staged();
    std::thread::scope(|scope| {
        let next = scope.spawn(|| Recorder::record(|| build_multi(&slow("", 0))));
        std::thread::sleep(super::NOTICE + std::time::Duration::from_secs(1));
        assert!(!next.is_finished());
        assert!(Path::new(MULTI_STORE).exists());
        // It could be interrupted now, so it has no directory of its own. One
        // of another test run may be there for a moment.
        wait_until(|| staged().is_subset(&before));
        assert!(holder(true));
        let (result, events) = next.join().unwrap();
        assert!(
            matches!(&result, Err(BuildError::Invalid(message)) if message.contains("did not finish")),
            "{result:?}"
        );
        let said = events
            .iter()
            .filter(|event| {
                matches!(event, Event::Start { label, .. }
                    if label.starts_with("waiting for another build") && label.contains(MULTI_STORE))
            })
            .count();
        assert_eq!(said, 1, "{events:?}");
    });
    // The builder itself still ran.
    let group = fs::read_to_string(&builder).unwrap();
    let group = rustix::process::Pid::from_raw(group.trim_end().parse().unwrap()).unwrap();
    rustix::process::kill_process_group(group, rustix::process::Signal::KILL).unwrap();
    wait_until(|| super::group_gone(rustix::process::test_kill_process_group(group)));
    assert!(build_multi(&slow("", 0)).is_ok());
}

/// A builder that locks its files can't keep its directories, so the build that
/// waits for them and later ones go on.
#[test]
fn a_builder_can_not_keep_its_directory_by_locking_files() {
    let _serial = serial();
    let _placed = Placed::claim();
    let frozen = slow(
        r#""$probe/bin/probe" -mkdir "$NIX_STORE/77777777777777777777777777777777-multi"
: > "$out/file"
"$probe/bin/probe" -freeze "$out/file"
: > "$NIX_BUILD_TOP/file"
"$probe/bin/probe" -freeze "$NIX_BUILD_TOP/file"
"#,
        2,
    );
    let output = Path::new(MULTI_STORE).join("77777777777777777777777777777777-multi");
    let top = PathBuf::from(build_top());
    let locked = |file: &Path| {
        use std::os::macos::fs::MetadataExt as _;
        const UF_IMMUTABLE: u32 = 2;
        fs::symlink_metadata(file).is_ok_and(|found| found.st_flags() & UF_IMMUTABLE != 0)
    };
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| build_multi(&frozen));
        // Both files are locked while the builder still runs.
        wait_until(|| locked(&output.join("file")) && locked(&top.join("file")));
        let second = scope.spawn(|| build_multi(&slow("", 0)));
        (first.join().unwrap(), second.join().unwrap())
    });
    assert!(second.is_ok(), "{first:?} {second:?}");
    assert!(!Path::new(MULTI_STORE).exists(), "{first:?}");
    assert!(!Path::new(&build_top()).exists(), "{first:?}");
    build_multi(&slow("", 0)).unwrap();
}

/// A build that waits again, for another directory, says so again, but never
/// more often than every [super::NOTICE].
#[test]
fn a_build_that_waits_again_says_so_again() {
    use jdix_core::progress::{Event, Recorder};
    let tmp = temp_dir();
    let store = tmp.path().join("store");
    let mut last_said = None;
    let mut said_after = |time: std::time::Duration| {
        fs::create_dir(&store).unwrap();
        let held = fs::File::open(&store).unwrap();
        held.lock().unwrap();
        let found = store.symlink_metadata().unwrap();
        let events = std::thread::scope(|scope| {
            let waiter = scope
                .spawn(|| Recorder::record(|| super::wait_for(&store, &found, &mut last_said)).1);
            std::thread::sleep(time);
            fs::remove_dir(&store).unwrap();
            waiter.join().unwrap()
        });
        let starts = |event: &&Event| matches!(event, Event::Start { .. });
        events.iter().filter(starts).count()
    };
    let part = super::NOTICE.mul_f32(0.6);
    // Short waits add up.
    assert_eq!(said_after(part), 0);
    assert_eq!(said_after(part), 1);
    // Not again so soon, and only once about one directory.
    assert_eq!(said_after(super::NOTICE.mul_f32(0.2)), 0);
    assert_eq!(said_after(super::NOTICE.mul_f32(2.5)), 1);
}

/// Without progress the message goes to stderr, unless the user asked for
/// none.
#[test]
fn a_quiet_build_waits_without_a_message() {
    const QUIET: &str = "JDIX_TEST_QUIET";
    if let Some(quiet) = std::env::var_os(QUIET) {
        jdix_core::progress::set_quiet(quiet == "1");
        let tmp = temp_dir();
        let held = fs::File::open(tmp.path()).unwrap();
        held.lock().unwrap();
        let found = tmp.path().symlink_metadata().unwrap();
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| super::wait_for(tmp.path(), &found, &mut None));
            std::thread::sleep(super::NOTICE * 2);
            held.unlock().unwrap();
            assert!(waiter.join().unwrap().unwrap().is_some());
        });
        return;
    }
    for (quiet, said) in [("0", 1), ("1", 0)] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(QUIET, quiet)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stderr).unwrap();
        let count = text.matches("jdix: waiting for another build").count();
        assert_eq!(count, said, "{text}");
    }
}

/// The lock covers the directory that was found, never one that took its
/// place, and a link there is not followed.
#[test]
fn waiting_ends_when_the_store_directory_is_replaced() {
    let tmp = temp_dir();
    let store = tmp.path().join("store");
    let wait = |found: &fs::Metadata| super::wait_for(&store, found, &mut None).unwrap();
    let place = || {
        fs::create_dir(&store).unwrap();
        let held = fs::File::open(&store).unwrap();
        held.lock().unwrap();
        (held, store.symlink_metadata().unwrap())
    };
    let elsewhere = tmp.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let changes: [&(dyn Fn() + Sync); 3] = [&|| (), &|| fs::create_dir(&store).unwrap(), &|| {
        std::os::unix::fs::symlink(&elsewhere, &store).unwrap()
    }];
    for (index, change) in changes.into_iter().enumerate() {
        // Still locked when it goes, as by a process the build left.
        let (held, found) = place();
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| wait(&found).is_none());
            std::thread::sleep(super::RETRY * 3);
            assert!(!waiter.is_finished());
            fs::rename(&store, tmp.path().join(format!("moved-{index}"))).unwrap();
            change();
            assert!(waiter.join().unwrap(), "{index}");
        });
        // Replaced before it was opened.
        assert!(wait(&found).is_none());
        drop(held);
        let _ = fs::remove_file(&store);
        let _ = fs::remove_dir(&store);
    }
    // Unlocked in place.
    let (held, found) = place();
    std::thread::scope(|scope| {
        let waiter = scope.spawn(|| wait(&found).is_some());
        std::thread::sleep(super::RETRY * 3);
        assert!(!waiter.is_finished());
        drop(held);
        assert!(waiter.join().unwrap());
    });
}

/// The build directory is created, never adopted, and only where nobody
/// else can replace it. A name held by anything this user's executor did
/// not make is left untouched, for the build to use another.
#[test]
fn build_directories_are_created_privately_or_refused() {
    let uid = rustix::process::getuid().as_raw();
    let invalid = |result: Result<Option<super::Identity>, BuildError>, text: &str| {
        assert!(
            matches!(&result, Err(BuildError::Invalid(message)) if message.contains(text)),
            "{result:?}"
        );
    };
    let taken = |result: Result<Option<super::Identity>, BuildError>| {
        assert!(matches!(result, Ok(None)), "{result:?}");
    };
    // A parent another user could write to and is not sticky.
    let open = temp_dir();
    invalid(
        super::create_private(open.path(), "build", uid),
        "must belong to root",
    );
    assert!(!open.path().join("build").exists());

    let tmp = Path::new("/tmp").canonicalize().unwrap();
    let name = format!("mise-pkg-build-test-{}", std::process::id());
    let path = tmp.join(&name);
    let id = super::create_private(&tmp, &name, uid).unwrap().unwrap();
    let meta = fs::symlink_metadata(&path).unwrap();
    assert!(meta.is_dir());
    // Written as the error tells to check it.
    let shown = Command::new("/usr/bin/stat")
        .args(["-f", "%i %.9FB"])
        .arg(&path)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(shown.stdout).unwrap().trim_end(),
        id.to_string()
    );
    assert_eq!(super::Identity::parse(&id.to_string()), Some(id));
    assert_eq!(meta.permissions().mode() & 0o777, 0o700);
    // Even this user's directory is never adopted. A private one may be
    // left by a build that did not finish.
    fs::write(path.join("keep"), "x").unwrap();
    invalid(super::create_private(&tmp, &name, uid), "already exists");
    assert_eq!(fs::read_to_string(path.join("keep")).unwrap(), "x");
    // One others can enter was not made by this executor.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    taken(super::create_private(&tmp, &name, uid));
    assert_eq!(fs::read_to_string(path.join("keep")).unwrap(), "x");
    assert_eq!(fs::symlink_metadata(&path).unwrap().mode() & 0o777, 0o755);
    fs::remove_dir_all(&path).unwrap();
    // Neither was a link, which is not followed, or a file.
    let target = temp_dir();
    std::os::unix::fs::symlink(target.path(), &path).unwrap();
    taken(super::create_private(&tmp, &name, uid));
    assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
    fs::remove_file(&path).unwrap();
    assert_eq!(target.path().read_dir().unwrap().count(), 0);
    fs::write(&path, "x").unwrap();
    taken(super::create_private(&tmp, &name, uid));
    assert_eq!(fs::read_to_string(&path).unwrap(), "x");
    fs::remove_file(&path).unwrap();
    // A directory this call made but whose checks fail is removed again,
    // so the next build can create it: here it is not the given user's.
    invalid(
        super::create_private(&tmp, &name, uid + 1),
        "not a private directory of this user",
    );
    assert!(fs::symlink_metadata(&path).is_err());
    super::create_private(&tmp, &name, uid).unwrap().unwrap();
    fs::remove_dir(&path).unwrap();
    // Nor another user's directory or file: root's /usr and /private/etc/hosts.
    taken(super::create_private(Path::new("/"), "usr", uid));
    let etc = Path::new("/private/etc");
    assert_eq!(fs::symlink_metadata(etc.join("hosts")).unwrap().uid(), 0);
    taken(super::create_private(etc, "hosts", uid));
}

/// A build whose executor was killed leaves its private store directory.
/// The next build removes it only once no process of the old build can
/// still run: the lock on the builder's standard input is free and its
/// process group is empty.
#[test]
fn stale_store_directories_are_recovered_only_when_their_builder_is_gone() {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    let _serial = serial();
    let _placed = Placed::claim();
    let json = multi(None);
    let store = Path::new(MULTI_STORE);
    let top = build_top();
    let ours = Path::new(&top).file_name().unwrap().to_str().unwrap();
    let leave = || leave_store(Some(ours));
    // The builder was spawned: the state says so before its group is
    // recorded.
    let started = || {
        let flags = rustix::fs::XattrFlags::REPLACE;
        rustix::fs::setxattr(store, super::STATE, super::STARTED, flags).unwrap()
    };
    let group = |pid: u32| {
        started();
        fs::write(store.join(super::BUILDER), format!("{pid}\n")).unwrap()
    };
    let lock_line = || {
        let alive = store.canonicalize().unwrap().join(super::ALIVE);
        format!(
            "{alive} is still locked, so a process of that build still runs: `lsof {alive}` \
             lists it. While that lock is held, `pgrep` finding nothing does not make the \
             directory safe to remove.",
            alive = alive.display()
        )
    };
    let refused = |result: Result<String, BuildError>| {
        assert!(
            matches!(&result, Err(BuildError::Invalid(message)) if message.contains("did not finish")),
            "{result:?}"
        );
        removes_only_the_store(&result);
        assert_eq!(fs::read_to_string(store.join("left")).unwrap(), "x");
    };
    let sleeper = |stdin: Stdio| {
        Command::new("/bin/sleep")
            .arg("60")
            .stdin(stdin)
            .process_group(0)
            .spawn()
            .unwrap()
    };

    // Killed while staging its inputs: no builder started.
    leave();
    assert_eq!(build_multi(&json).unwrap().lines().count(), 5);
    assert!(!store.exists());

    // Killed while its builder runs and keeps the lock.
    leave();
    let mut builder = sleeper(super::alive([store]).unwrap().into());
    group(builder.id());
    // The error says the lock is held, and how to find who holds it.
    let result = build_multi(&json);
    assert!(format!("{result:?}").contains(&lock_line()), "{result:?}");
    refused(result);
    // A process of its group still runs without the lock.
    builder.kill().unwrap();
    builder.wait().unwrap();
    let mut other = sleeper(Stdio::null());
    group(other.id());
    let result = build_multi(&json);
    assert!(
        !format!("{result:?}").contains("is still locked"),
        "{result:?}"
    );
    refused(result);
    // Once every process exited, the next build recovers the directory.
    other.kill().unwrap();
    other.wait().unwrap();
    build_multi(&json).unwrap();
    assert!(!store.exists());

    // Power loss: nothing runs, and the build directory is left too.
    leave();
    drop(super::alive([store]).unwrap());
    let mut gone = Command::new("/usr/bin/true")
        .process_group(0)
        .spawn()
        .unwrap();
    gone.wait().unwrap();
    group(gone.id());
    fs::DirBuilder::new().mode(0o700).create(&top).unwrap();
    fs::write(Path::new(&top).join("work"), "x").unwrap();
    record_created(Path::new(&top));
    build_multi(&json).unwrap();
    assert!(!store.exists() && !Path::new(&top).exists());

    // A detached daemon left the group and closed its standard input, but
    // its arguments still mention the store or build directory, through
    // /tmp or canonically.
    let canonical = Path::new("/tmp").canonicalize().unwrap();
    for named in [
        format!("{MULTI_STORE}/daemon"),
        format!("{}/88888/daemon", canonical.display()),
        format!("{top}/daemon"),
        format!("/tmp/{ours}/daemon"),
    ] {
        leave();
        drop(super::alive([store]).unwrap());
        group(gone.id());
        let mut daemon = detached(&named);
        refused(build_multi(&json));
        stop(&mut daemon);
        build_multi(&json).unwrap();
        assert!(!store.exists());
    }

    // Unreadable process group: left as it is.
    leave();
    drop(super::alive([store]).unwrap());
    started();
    fs::write(store.join(super::BUILDER), "?\n").unwrap();
    refused(build_multi(&json));

    // Its removal was interrupted after unlinking the records: the state
    // still says the builder started, so the missing records prove nothing.
    fs::remove_dir_all(store).unwrap();
    leave();
    started();
    refused(build_multi(&json));
    // No state at all, as an earlier version leaves.
    fs::remove_dir_all(store).unwrap();
    leave();
    rustix::fs::removexattr(store, super::STATE).unwrap();
    refused(build_multi(&json));
}

/// Only an empty process group counts as gone.
#[test]
fn only_esrch_shows_a_process_group_gone() {
    use rustix::io::Errno;
    assert!(super::group_gone(Err(Errno::SRCH)));
    assert!(!super::group_gone(Ok(())));
    assert!(!super::group_gone(Err(Errno::PERM)));
    assert!(!super::group_gone(Err(Errno::INVAL)));
    // A process group of root's: EPERM, so it counts as running. All of it has
    // to be root's, as one process that takes the signal is enough for success:
    // the group of an SSH session has one of the user's. Not group 1, as
    // signalling -1 means every process.
    let listed = Command::new("/bin/ps")
        .args(["-axo", "pgid=,uid=,ruid="])
        .output()
        .unwrap();
    let mut only_root = std::collections::BTreeMap::new();
    for line in String::from_utf8(listed.stdout).unwrap().lines() {
        let mut fields = line.split_whitespace();
        let group: i32 = fields.next().unwrap().parse().unwrap();
        *only_root.entry(group).or_insert(true) &= fields.all(|uid| uid == "0");
    }
    let root = only_root
        .into_iter()
        .find(|&(group, only_root)| group > 1 && only_root)
        .and_then(|(group, _)| rustix::process::Pid::from_raw(group))
        .expect("a process group of root");
    let signalled = rustix::process::test_kill_process_group(root);
    assert_eq!(signalled, Err(Errno::PERM));
    assert!(!super::group_gone(signalled));
}

/// Place a private store directory at [MULTI_STORE] as a build of the
/// current version left it before starting its builder, recording `build`
/// as its build directory.
fn leave_store(build: Option<&str>) {
    let store = Path::new(MULTI_STORE);
    fs::DirBuilder::new().mode(0o700).create(store).unwrap();
    let set = |name: &str, value: &[u8]| {
        rustix::fs::setxattr(store, name, value, rustix::fs::XattrFlags::empty()).unwrap()
    };
    set(super::MARKER, super::VERSION);
    set(super::STATE, super::PENDING);
    if let Some(build) = build {
        set(super::BUILD_MARKER, build.as_bytes());
    }
    fs::write(store.join("left"), "x").unwrap();
}

/// A process in its own group, without the lock as its standard input,
/// whose arguments name `path`.
fn detached(path: &str) -> std::process::Child {
    use std::os::unix::process::CommandExt;
    Command::new("/bin/sh")
        .args(["-c", "sleep 60; :", path])
        .stdin(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap()
}

fn stop(child: &mut std::process::Child) {
    let _ = rustix::process::kill_process_group(
        rustix::process::Pid::from_child(child),
        rustix::process::Signal::KILL,
    );
    child.wait().unwrap();
}

/// Derivations whose first outputs share five hash characters share the
/// private store directory, but not the build directory. Recovery removes
/// and checks the build directory the left one records, never the next
/// build's, and refuses one that records none.
#[test]
fn stale_store_directories_of_another_derivation_use_its_build_directory() {
    let _serial = serial();
    let _placed = Placed::claim();
    let json = multi(None);
    let store = Path::new(MULTI_STORE);
    // Another derivation's first output, 88888…-other, names its own build
    // directory.
    let digest = Sha256::digest("mise-pkg build directory\088888888888888888888888888888888-other");
    let other = format!("mise-pkg-build-{}", hex::encode(&digest[..16]));
    let tmp = Path::new("/tmp").canonicalize().unwrap();
    let other_top = tmp.join(&other);
    let _ = fs::remove_dir_all(&other_top);
    let refused = |result: Result<String, BuildError>, text: &str| {
        assert!(
            matches!(&result, Err(BuildError::Invalid(message)) if message.contains(text)),
            "{result:?}"
        );
        removes_only_the_store(&result);
        assert_eq!(fs::read_to_string(store.join("left")).unwrap(), "x");
    };
    let place_other = || {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&other_top)
            .unwrap();
        fs::write(other_top.join("work"), "x").unwrap();
        record_created(&other_top);
    };

    // Its daemon names its own build directory, not this build's. The
    // error lists every spelling recovery checked, and removes both.
    leave_store(Some(&other));
    place_other();
    let mut daemon = detached(&format!("/tmp/{other}/daemon"));
    let physical = Path::new(MULTI_STORE).canonicalize().unwrap();
    let pattern = format!(
        "pgrep -lf '{MULTI_STORE}|{}|{}|/tmp/{other}'",
        physical.display(),
        other_top.display()
    );
    refused(build_multi(&json), &pattern);
    // Only the store directory is in the command. The build directory is
    // named with the identity to check first.
    let removal = format!("rm -rf {}`.", physical.display());
    refused(build_multi(&json), &removal);
    let id = super::Identity::of(&rustix::fs::lstat(&other_top).unwrap());
    let check = format!(
        "Its build directory {top} is the one it created only if `stat -f '%i %.9FB' {top}` \
         prints `{id}`",
        top = other_top.display()
    );
    refused(build_multi(&json), &check);
    assert_eq!(fs::read_to_string(other_top.join("work")).unwrap(), "x");
    stop(&mut daemon);
    // Once it exited, both of its directories go, and this build runs.
    assert_eq!(build_multi(&json).unwrap().lines().count(), 5);
    assert!(!store.exists() && !other_top.exists());

    // A directory that does not record its build directory stays, and the
    // error names none.
    let no_build = |result: Result<String, BuildError>| {
        let text = format!("{result:?}");
        assert!(!text.contains("mise-pkg-build"), "{text}");
        refused(
            result,
            &format!("pgrep -lf '{MULTI_STORE}|{}'", physical.display()),
        );
    };
    leave_store(None);
    no_build(build_multi(&json));
    // Nor does one recording something else.
    fs::remove_dir_all(store).unwrap();
    leave_store(Some("../../etc"));
    no_build(build_multi(&json));
}

/// A build interrupted after recording its build directory's name but
/// before creating it leaves the name with no identity. A directory of this
/// user already at that name is not the build's: recovery removes the store
/// directory only, and the directory and its contents stay, as with a
/// directory there with another identity.
#[test]
fn stale_recovery_keeps_build_directories_it_did_not_create() {
    let _serial = serial();
    let _placed = Placed::claim();
    let json = multi(None);
    let store = Path::new(MULTI_STORE);
    let top = build_top();
    let top = Path::new(&top);
    let ours = top.file_name().unwrap().to_str().unwrap();
    let kept = |result: Result<String, BuildError>| {
        assert!(
            matches!(&result, Err(BuildError::Invalid(message)) if message.contains("already exists")),
            "{result:?}"
        );
        assert_eq!(fs::read_to_string(top.join("precious")).unwrap(), "x");
        assert!(!store.exists());
    };
    fs::DirBuilder::new().mode(0o700).create(top).unwrap();
    fs::write(top.join("precious"), "x").unwrap();

    // Interrupted before mkdirat: the name, no identity.
    leave_store(Some(ours));
    kept(build_multi(&json));
    // An identity that is not this directory's.
    leave_store(Some(ours));
    rustix::fs::setxattr(
        store,
        super::BUILD_ID,
        b"1 2.000000000",
        rustix::fs::XattrFlags::empty(),
    )
    .unwrap();
    kept(build_multi(&json));
    // Its inode with another birth time: a directory that reused it.
    leave_store(Some(ours));
    let mut reused = super::Identity::of(&rustix::fs::lstat(top).unwrap());
    reused.nanos = (reused.nanos + 1) % 1_000_000_000;
    rustix::fs::setxattr(
        store,
        super::BUILD_ID,
        reused.to_string().as_bytes(),
        rustix::fs::XattrFlags::empty(),
    )
    .unwrap();
    kept(build_multi(&json));
    fs::remove_dir_all(top).unwrap();
}

/// When removing a stale build directory fails after renaming it to
/// `.removing-*`, the name stays recorded on the store directory and the
/// next attempt finishes removing it instead of orphaning the tree.
#[test]
fn stale_recovery_resumes_removing_directory_on_retry() {
    let _serial = serial();
    let _placed = Placed::claim();
    let json = multi(None);
    let store = Path::new(MULTI_STORE);
    let top = build_top();
    let top = Path::new(&top);
    let ours = top.file_name().unwrap().to_str().unwrap();

    fs::DirBuilder::new().mode(0o700).create(top).unwrap();
    fs::write(top.join("leftover"), "x").unwrap();
    // As a builder may leave it. macOS 15 refuses to rename it like this.
    fs::set_permissions(top, fs::Permissions::from_mode(0o500)).unwrap();
    leave_store(Some(ours));
    record_created(top);

    *super::FAIL_REMOVE.lock().unwrap_or_else(|e| e.into_inner()) = true;
    let first = build_multi(&json);
    assert!(
        first
            .as_ref()
            .is_err_and(|e| e.to_string().contains("injected removal failure")),
        "{first:?}"
    );
    assert!(!top.exists());
    assert!(store.exists());
    let left = super::Left::read(store).unwrap();
    let id = left.identity.expect("recorded build id");
    let removing = left.removing.clone().expect("recorded .removing-* path");
    assert!(removing.exists(), "{}", removing.display());
    assert_eq!(fs::read_to_string(removing.join("leftover")).unwrap(), "x");
    assert!(left.paths().contains(&removing));
    let refusal = left.refusal();
    let removing_text = removing.display().to_string();
    assert!(refusal.contains(&removing_text), "{refusal}");
    assert!(refusal.contains(&id.to_string()), "{refusal}");

    // A non-private `.removing-*` directory with the recorded identity must
    // fail closed and preserve the store directory and REMOVING_MARKER.
    fs::set_permissions(&removing, fs::Permissions::from_mode(0o755)).unwrap();
    let blocked = build_multi(&json);
    assert!(
        blocked
            .as_ref()
            .is_err_and(|e| e.to_string().contains("not private")),
        "{blocked:?}"
    );
    assert!(removing.exists(), "{}", removing.display());
    assert!(store.exists());
    assert_eq!(
        super::Left::read(store).unwrap().removing.as_deref(),
        Some(removing.as_path())
    );
    fs::set_permissions(&removing, fs::Permissions::from_mode(0o700)).unwrap();

    let second = build_multi(&json);
    assert!(second.is_ok(), "{second:?}");
    assert!(!removing.exists(), "{}", removing.display());
    assert!(!top.exists());
    assert!(!store.exists());
}

#[test]
fn valid_removing_names_require_exact_build_prefix_and_digits() {
    let build = "mise-pkg-build-0123456789abcdef0123456789abcdef";
    assert!(super::is_valid_removing_name(
        build,
        &format!("{build}.removing-123-456789")
    ));
    for bad in [
        format!("{build}.removing--456"),
        format!("{build}.removing-123-"),
        format!("{build}.removing-abc-456"),
        format!("{build}.removing-123-456/x"),
        format!("{build}-other.removing-123-456"),
        "other.removing-123-456".to_owned(),
        build.to_owned(),
    ] {
        assert!(!super::is_valid_removing_name(build, &bad), "{bad}");
    }
}

/// When the build fails after starting its builder, here as recording its
/// process group runs out of space once the builder runs, the builder is
/// stopped before the directories are removed.
#[test]
fn builders_are_stopped_when_the_build_fails_after_starting_them() {
    let _serial = serial();
    let _placed = Placed::claim();
    let json = multi(Some(
        r#"printf x > "$NIX_BUILD_TOP/started"; exec "$probe/bin/probe" -sleep 60"#,
    ));
    let started = std::time::Instant::now();
    let fail = || super::FAIL_RECORD.lock().unwrap_or_else(|e| e.into_inner());
    *fail() = Some(Path::new(&build_top()).join("started"));
    let result = build_multi(&json);
    // Not taken if the build failed before.
    assert!(fail().take().is_none());
    let error = result.unwrap_err().to_string();
    assert!(error.contains("No space left"), "{error}");
    assert!(started.elapsed() < std::time::Duration::from_secs(30));
    // No process of this user still names the store directory.
    let uid = rustix::process::getuid().as_raw().to_string();
    let status = Command::new("/usr/bin/pgrep")
        .args(["-lU", &uid, "-f", MULTI_STORE])
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
    assert!(!Path::new(MULTI_STORE).exists() && !Path::new(&build_top()).exists());
}

/// Run the rest of this test in a process of its own, as builds can't be started again
/// after [super::stop::stop_builds]. Returns whether this is that process.
fn alone() -> bool {
    const ALONE: &str = "JDIX_TEST_STOPS_BUILDS";
    if std::env::var_os(ALONE).is_some() {
        return true;
    }
    let _serial = serial();
    let _placed = Placed::claim();
    let test = std::thread::current().name().unwrap().to_owned();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &test, "--nocapture"])
        .env(ALONE, "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{text}");
    false
}

/// Whether a process of this user names the store directory of [MULTI].
fn named() -> bool {
    super::mentioned(&[MULTI_STORE.into()], rustix::process::getuid().as_raw()).unwrap()
}

/// A builder that ignores signals, has a child and never ends.
const DEAF: &str = r#"trap '' INT TERM HUP
"$probe/bin/probe" -sleep 300 &
printf x > "$NIX_BUILD_TOP/started"
while :; do :; done"#;

#[test]
fn stopped_builds_end_with_their_groups_and_remove_their_directories() {
    use super::stop::{is_stopped, stop_builds};
    if !alone() {
        return;
    }
    let top = build_top();
    let long = std::time::Duration::from_secs(60);
    std::thread::scope(|scope| {
        let running = scope.spawn(|| build_multi(&multi(Some(DEAF))));
        wait_until(|| Path::new(&top).join("started").exists());
        // Waits for the first one.
        let waiting = scope.spawn(|| build_multi(&multi(Some(DEAF))));
        std::thread::sleep(std::time::Duration::from_secs(1));
        // Without any time, it still kills the builder.
        assert!(!stop_builds(std::time::Duration::ZERO));
        assert!(stop_builds(long));
        assert!(!named());
        assert!(!Path::new(MULTI_STORE).exists() && !Path::new(&top).exists());
        for build in [running, waiting] {
            let error = build.join().unwrap().unwrap_err();
            assert!(is_stopped(&error), "{error}");
        }
    });
    // None starts any more.
    let error = build_multi(&multi(Some(RECORD))).unwrap_err();
    assert!(is_stopped(&error), "{error}");
    assert!(stop_builds(std::time::Duration::ZERO));
}

/// The reader of the output can be slower than the end of the task, so the line
/// can end before it, after it or not at all.
#[test]
fn a_long_line_of_a_stopped_build_ends_at_most_once() {
    use super::stop::{is_stopped, stop_builds};
    use crate::derivation::store::log::tests::Pieces;
    use jdix_core::progress::{LinePart, scoped};
    if !alone() {
        return;
    }
    let sink = std::sync::Arc::new(Pieces::default());
    let script = format!("printf %0100000d 0\n{DEAF}");
    std::thread::scope(|scope| {
        let build = scope.spawn(|| scoped(sink.clone(), || build_multi(&multi(Some(&script)))));
        wait_until(|| sink.so_far().iter().any(|(part, _)| part.is_some()));
        assert!(stop_builds(std::time::Duration::from_secs(60)));
        assert!(is_stopped(&build.join().unwrap().unwrap_err()));
    });
    let reported = sink.so_far();
    assert!(reported.contains(&(None, "Failed".to_owned())));
    let parts: Vec<_> = reported.iter().filter_map(|(part, _)| *part).collect();
    assert!(
        matches!(
            parts[..],
            [LinePart::Start] | [LinePart::Start, LinePart::End]
        ),
        "{parts:?}"
    );
}

/// Here the group keeps a process that has ended, as its parent has left the group and
/// doesn't wait for it.
#[test]
fn a_stopped_build_keeps_its_directories_until_its_group_is_gone() {
    use super::stop::{is_stopped, stop_builds};
    if !alone() {
        return;
    }
    let top = build_top();
    let script = format!("\"$probe/bin/probe\" -zombie 60\n{DEAF}");
    std::thread::scope(|scope| {
        let build = scope.spawn(|| build_multi(&multi(Some(&script))));
        wait_until(|| Path::new(&top).join("started").exists());
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(!stop_builds(std::time::Duration::from_secs(2)));
        assert!(Path::new(MULTI_STORE).exists() && Path::new(&top).exists());
        let uid = rustix::process::getuid().as_raw().to_string();
        let pattern = format!("^{MULTI_STORE}/.*probe -zombie");
        let killed = Command::new("/usr/bin/pkill")
            .args(["-KILL", "-U", &uid, "-f", &pattern])
            .status()
            .unwrap();
        assert!(killed.success());
        assert!(stop_builds(std::time::Duration::from_secs(60)));
        assert!(!Path::new(MULTI_STORE).exists() && !Path::new(&top).exists());
        assert!(is_stopped(&build.join().unwrap().unwrap_err()));
    });
}

/// Record `build` in [MULTI_STORE] as the build directory its build
/// created.
fn record_created(build: &Path) {
    let id = super::Identity::of(&rustix::fs::lstat(build).unwrap()).to_string();
    rustix::fs::setxattr(
        MULTI_STORE,
        super::BUILD_ID,
        id.as_bytes(),
        rustix::fs::XattrFlags::empty(),
    )
    .unwrap();
}

/// The commands a refusal prints never remove a build directory: the
/// directory at its name may not be the one the left build created.
fn removes_only_the_store(result: &Result<String, BuildError>) {
    let Err(BuildError::Invalid(message)) = result else {
        return;
    };
    let commands = message
        .split("rm -rf ")
        .chain(message.split("u+w "))
        .skip(1);
    for command in commands {
        let command = command.split('`').next().unwrap();
        assert!(!command.contains("mise-pkg-build"), "{message}");
    }
    assert!(message.contains("rm -rf "), "{message}");
}

#[test]
fn builder_output_is_reported_line_by_line() {
    use super::report;
    use jdix_core::progress::{Event, Recorder, Task};
    use std::io::{self, Write};
    use std::sync::atomic::AtomicBool;
    let ((), events) = Recorder::record(|| {
        let task = Task::start("building hello");
        let (log, mut writer) = io::pipe().unwrap();
        writer.write_all(b"one\ntwo\nthree").unwrap();
        drop(writer);
        report(log, &AtomicBool::new(false), &task.logger(), &mut |_| ());
        task.finish();
    });
    let lines: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Log { line, .. } => Some(line.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(lines, ["one", "two", "three"]);
}

#[test]
fn a_long_line_ends_with_the_build() {
    use super::report;
    use crate::derivation::store::log::{MAX_LINE_BYTES, tests::Pieces};
    use jdix_core::progress::LinePart::{End, Start};
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use std::io::{self, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    // The builder closes its output, or something still holds it open when the
    // build is stopped.
    for stopped in [false, true] {
        let pieces = Pieces::of(|logger| {
            let (log, mut writer) = io::pipe().unwrap();
            let unread = log.try_clone().unwrap();
            let stop = AtomicBool::new(false);
            std::thread::scope(|scope| {
                let reader = scope.spawn(|| report(log, &stop, logger, &mut |_| ()));
                writer.write_all(&[b'a'; 100_000]).unwrap();
                if stopped {
                    // Until the reader has all of it. It reports that before
                    // it looks whether to stop.
                    wait_until(|| {
                        let mut left = [PollFd::new(&unread, PollFlags::IN)];
                        poll(&mut left, Some(&Timespec::default())).unwrap() == 0
                    });
                    stop.store(true, Ordering::Relaxed);
                    reader.join().unwrap();
                }
                drop(writer);
            });
        });
        let lengths: Vec<_> = pieces
            .iter()
            .map(|(part, text)| (*part, text.len()))
            .collect();
        let rest = 100_000 - MAX_LINE_BYTES;
        assert_eq!(lengths, [(Some(Start), MAX_LINE_BYTES), (Some(End), rest)]);
    }
}

/// `cp -r` of a store path leaves an output its owner can't write to, and
/// moving a directory needs write access to it. Nix accepts any mode.
#[test]
fn outputs_may_be_unwritable_or_unreadable() {
    let _serial = serial();
    let _placed = Placed::claim();
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap());
    let mut doc = document("");
    doc["derivations"].as_object_mut().unwrap().remove(ATTRS);
    doc["derivations"][MULTI]["args"][2] = json!(
        r#"
        run="$probe/bin/probe"
        "$run" -mkdir "$out"
        "$run" -mkdir "$out/closed"
        echo data > "$out/closed/data"
        "$run" -chmod 000 "$out/closed/data"
        "$run" -chmod 000 "$out/closed"
        "$run" -chmod 555 "$out"
        "$run" -mkdir "$dev"
        "$run" -chmod 000 "$dev"
        "#
    );
    let json = serde_json::to_vec(&doc).unwrap();
    let outputs = BuildGraph::from_json(&json, MULTI, &builds, &inputs)
        .unwrap()
        .execute_trusted(&mut BuildCache::default())
        .unwrap();
    let out = &outputs["out"].object.path;
    assert_eq!(
        fs::read_to_string(out.join("closed/data")).unwrap(),
        "data\n"
    );
    let dev = &outputs["dev"].object.path;
    assert_eq!(dev.read_dir().unwrap().count(), 0);
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    for (path, expected) in [
        (out.clone(), 0o555),
        (out.join("closed"), 0o555),
        (out.join("closed/data"), 0o444),
        (dev.clone(), 0o555),
    ] {
        assert_eq!(mode(&path), expected, "{}", path.display());
    }
    // They can be removed all the same.
    crate::derivation::store::remove_tree(&builds).unwrap();
    assert!(!builds.exists());
}

/// A disabled systemd unit, `/etc/mtab`, `/etc/cups` and `/etc/egl`.
#[test]
fn links_nixos_makes_are_kept_and_relocated() {
    let _serial = serial();
    let _placed = Placed::claim();
    let tmp = temp_dir();
    let root = tmp.path().canonicalize().unwrap();
    let (builds, inputs) = fixture(&root);
    let build = |target: &str| {
        let mut doc = document("");
        doc["derivations"].as_object_mut().unwrap().remove(ATTRS);
        let script = r#"
        run="$probe/bin/probe"
        "$run" -mkdir "$out"
        "$run" -ln TARGET "$out/getty.service"
        "$run" -mkdir "$dev"
        "$run" -ln TARGET "$dev/getty.service"
        "$run" -ln /proc/mounts "$out/mtab"
        "$run" -ln /proc/mounts "$dev/mtab"
        "$run" -ln /var/lib/cups "$out/cups"
        "$run" -ln /var/lib/cups "$dev/cups"
        "$run" -ln /run/opengl-driver/share/egl/egl_external_platform.d/ "$out/egl"
        "$run" -ln /run/opengl-driver/share/egl/egl_external_platform.d/ "$dev/egl"
        "$run" -ln ../../../etc/environment "$out/environment"
        "$run" -ln ../../../etc/environment "$dev/environment"
        "#;
        doc["derivations"][MULTI]["args"][2] = json!(script.replace("TARGET", target));
        let json = serde_json::to_vec(&doc).unwrap();
        BuildGraph::from_json(&json, MULTI, &builds, &inputs)
            .unwrap()
            .execute_trusted(&mut BuildCache::default())
    };
    assert!(matches!(build("/dev//null"), Err(BuildError::Output(_))));
    let outputs = build("/dev/null").unwrap();
    // Short enough for the output's name.
    let prefix = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(Path::new("/tmp").canonicalize().unwrap())
        .unwrap();
    let report = outputs["out"]
        .relocate(prefix.path(), prefix.path())
        .unwrap();
    report.verify_at(prefix.path()).unwrap();
    for path in [
        &outputs["out"].object.path,
        &outputs["dev"].object.path,
        &report.objects[0].path,
    ] {
        assert_eq!(
            fs::read_link(path.join("getty.service")).unwrap(),
            Path::new("/dev/null")
        );
        assert_eq!(
            fs::read_link(path.join("mtab")).unwrap(),
            Path::new("/proc/mounts")
        );
        for (name, target) in [
            ("cups", "/var/lib/cups"),
            (
                "egl",
                "/run/opengl-driver/share/egl/egl_external_platform.d/",
            ),
        ] {
            let kept = fs::read_link(path.join(name)).unwrap();
            assert_eq!(kept.as_os_str(), target);
        }
    }
    for (path, target) in [
        (&outputs["out"].object.path, "../../../etc/environment"),
        (&outputs["dev"].object.path, "../../../etc/environment"),
        (&report.objects[0].path, "/etc/environment"),
    ] {
        let kept = fs::read_link(path.join("environment")).unwrap();
        assert_eq!(kept.as_os_str(), target);
    }
    assert!(outputs["out"].object.references.is_empty());
    let _ = jdix_relocate::remove_tree(prefix.path());
}

#[test]
fn builds_and_stages_symlink_root_outputs() {
    let _serial = serial();
    let _placed = Placed::claim();
    let tmp = temp_dir();
    let root = tmp.path().canonicalize().unwrap();
    let (builds, inputs) = fixture(&root);

    let mut doc = document("");
    // First node produces a subpath symlink root (`out`) and a whole-object
    // symlink root (`dev`). Second node consumes both and produces a symlink root.
    doc["derivations"][MULTI]["args"][2] = json!(
        r#"
        "$probe/bin/probe" -ln "$tool/data" "$out"
        "$probe/bin/probe" -ln "$tool" "$dev"
        "#
    );
    doc["derivations"][ATTRS]["structuredAttrs"] = serde_json::Value::Null;
    doc["derivations"][ATTRS]["args"][2] = json!(
        r#"
        read -r line < "$multi"
        test "$line" = tool
        read -r line < "$dev/data"
        test "$line" = tool
        "$probe/bin/probe" -ln "$dev/data" "$out"
        "#
    );
    doc["derivations"][ATTRS]["env"] = json!({
        "builder": format!("{TOOL}/bin/sh"),
        "name": "attrs",
        "system": host_system(),
        "outputs": "out",
        "out": ATTRS_OUT,
        "multi": OUT,
        "dev": DEV,
        "probe": PROBE,
    });
    doc["derivations"][ATTRS]["inputs"]["drvs"][PROBE_DRV] =
        json!({ "outputs": ["out"], "dynamicOutputs": {} });

    let json = serde_json::to_vec(&doc).unwrap();
    let graph = BuildGraph::from_json(&json, ATTRS, &builds, &inputs).unwrap();
    let nodes = graph
        .execute_each_trusted(&mut BuildCache::default(), None)
        .unwrap();
    let [(_, multi, _), (_, attrs, _)] = &nodes[..] else {
        panic!("expected two nodes")
    };
    assert_eq!(
        fs::read_link(&multi["out"].object.path).unwrap(),
        Path::new(&format!("{TOOL}/data"))
    );
    assert_eq!(
        fs::read_link(&multi["dev"].object.path).unwrap(),
        Path::new(TOOL)
    );
    assert_eq!(
        multi["out"].object.references,
        [TOOL].map(String::from).into()
    );
    assert_eq!(
        multi["dev"].object.references,
        [TOOL].map(String::from).into()
    );
    let final_out = &attrs["out"];
    assert_eq!(
        fs::read_link(&final_out.object.path).unwrap(),
        Path::new(&format!("{DEV}/data"))
    );
    let prefix = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(Path::new("/tmp").canonicalize().unwrap())
        .unwrap();
    let relocated = final_out.relocate(prefix.path(), prefix.path()).unwrap();
    assert_eq!(
        fs::read_to_string(&relocated.objects[0].path).unwrap(),
        "tool\n"
    );
    let _ = jdix_relocate::remove_tree(prefix.path());

    // External and relative root symlinks fail closed.
    for bad in [
        r#""$probe/bin/probe" -ln /bin/sh "$out"; "$probe/bin/probe" -ln "$tool" "$dev""#,
        r#""$probe/bin/probe" -ln bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool/data "$out"; "$probe/bin/probe" -ln "$tool" "$dev""#,
    ] {
        let fail_builds = root.join(format!("fail-{}", bad.len()));
        fs::create_dir(&fail_builds).unwrap();
        let mut bad_doc = document("");
        bad_doc["derivations"]
            .as_object_mut()
            .unwrap()
            .remove(ATTRS);
        bad_doc["derivations"][MULTI]["args"][2] = json!(bad);
        let plan = BuildGraph::from_json(
            &serde_json::to_vec(&bad_doc).unwrap(),
            MULTI,
            &fail_builds,
            &inputs,
        )
        .unwrap();
        assert!(
            plan.execute_trusted(&mut BuildCache::default()).is_err(),
            "{bad}"
        );
    }
}

/// Makes an empty directory in `out`, waits until the test has done its part, and fails
/// if the directory is gone and `EXTRA` says so.
const EMPTY: &str = r#"
"$probe/bin/probe" -mkdir "$out"
"$probe/bin/probe" -mkdir "$out/empty"
echo x > "$out/file"
echo x > "$dev"
echo x > "$BUILD_TOP/ready"
"$probe/bin/probe" -wait "$BUILD_TOP/go" 60
[ -z "$EXTRA" ] || [ -d "$out/empty" ] || exit 7
"#;

/// What macOS's cleanup of `/tmp` does in one run of the builder. See [cleaned].
#[derive(Clone, Copy, PartialEq)]
enum Cleanup {
    None,
    /// It takes the empty directory and the marker.
    Both,
    /// It takes the empty directory, and the marker only after the builder has ended.
    MarkerLate,
    /// It takes the empty directory and is stopped before it gets to the marker.
    Stopped,
}

/// Build [EMPTY] while each of `runs` happens in turn. Whether `out` still has its empty
/// directory, and that nothing is stored after an error. Without `launchd`, nobody says
/// how often the job has run. One line says why it builds again.
fn cleaned(runs: &[Cleanup], fails: bool, launchd: bool) -> Result<bool, BuildError> {
    use jdix_core::progress::{Event, Recorder};
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    let mut doc: Value = serde_json::from_slice(&multi(Some(EMPTY))).unwrap();
    doc["derivations"][MULTI]["env"]["EXTRA"] = json!(if fails { "fail" } else { "" });
    let json = serde_json::to_vec(&doc).unwrap();
    let tmp = temp_dir();
    let (builds, inputs) = fixture(&tmp.path().canonicalize().unwrap());
    let store = Path::new("/tmp").canonicalize().unwrap().join("88888");
    let empty = store.join(&OUT[11..]).join("empty");
    let top = PathBuf::from(build_top());

    // How often the job is still seen before it has taken the marker, and its runs.
    let late = Arc::new(AtomicU32::new(0));
    let ran = Arc::new(AtomicU64::new(0));
    let marker = Arc::new(Mutex::new(PathBuf::new()));
    let (left, count, found) = (late.clone(), ran.clone(), marker.clone());
    let stand_in = move |marker: &Path| {
        *found.lock().unwrap() = marker.to_owned();
        let running = left.load(Ordering::SeqCst);
        if running == 1 {
            fs::remove_dir(marker)?;
        }
        left.store(running.saturating_sub(1), Ordering::SeqCst);
        Ok(super::tmp_cleaner::Job {
            running: running > 0,
            runs: launchd.then(|| count.load(Ordering::SeqCst)),
        })
    };
    *super::tmp_cleaner::STAND_IN.lock().unwrap() = Some((store, Box::new(stand_in)));
    let (result, events) = std::thread::scope(|scope| {
        let build = scope.spawn(|| {
            let graph = BuildGraph::from_json(&json, MULTI, &builds, &inputs).unwrap();
            Recorder::record(|| graph.execute_trusted(&mut BuildCache::default()))
        });
        for run in runs {
            wait_until(|| top.join("ready").exists());
            let marker = marker.lock().unwrap().clone();
            assert_eq!(marker.metadata().unwrap().mtime(), 1);
            if *run != Cleanup::None {
                fs::remove_dir(&empty).unwrap();
            }
            if *run != Cleanup::None {
                ran.fetch_add(1, Ordering::SeqCst);
            }
            match run {
                Cleanup::None | Cleanup::Stopped => (),
                Cleanup::Both => fs::remove_dir(&marker).unwrap(),
                Cleanup::MarkerLate => late.store(3, Ordering::SeqCst),
            }
            fs::remove_file(top.join("ready")).unwrap();
            fs::write(top.join("go"), "").unwrap();
        }
        build.join().unwrap()
    });
    *super::tmp_cleaner::STAND_IN.lock().unwrap() = None;
    assert!(!marker.lock().unwrap().parent().unwrap().exists() && !top.exists());
    let again: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Log { id, line } if line.contains(" again, because ") => Some(*id),
            _ => None,
        })
        .collect();
    assert_eq!(again.len(), runs.len() - 1, "{events:?}");
    // It is still shown while the second builder runs.
    let parents: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Start { parent, label, .. } if label.starts_with("building ") => Some(*parent),
            _ => None,
        })
        .collect();
    assert!(
        parents.ends_with(&again.iter().copied().map(Some).collect::<Vec<_>>()),
        "{events:?}"
    );
    match result {
        Ok(outputs) => {
            let out = &outputs["out"].object.path;
            assert!(out.join("file").exists());
            Ok(out.join("empty").exists())
        }
        Err(e) => {
            assert_eq!(fs::read_dir(&builds).unwrap().count(), 0);
            Err(e)
        }
    }
}

#[test]
fn a_build_that_the_cleanup_of_tmp_touched_runs_again() {
    let _serial = serial();
    let _placed = Placed::claim();
    use Cleanup::{Both, MarkerLate, None, Stopped};
    for launchd in [true, false] {
        assert!(cleaned(&[None], false, launchd).unwrap());
    }
    // Also if the builder fails because of it.
    for (run, fails, launchd) in [
        (Both, false, true),
        (Both, true, false),
        (MarkerLate, false, false),
        (MarkerLate, true, true),
        (Stopped, false, true),
    ] {
        assert!(cleaned(&[run, None], fails, launchd).unwrap());
    }
}

#[test]
fn a_build_that_the_cleanup_of_tmp_touched_twice_is_not_stored() {
    let _serial = serial();
    let _placed = Placed::claim();
    use Cleanup::{Both, MarkerLate, Stopped};
    for (runs, fails, launchd) in [
        ([Both, Both], true, true),
        ([MarkerLate, MarkerLate], false, false),
        ([Stopped, Stopped], false, true),
    ] {
        let err = cleaned(&runs, fails, launchd).unwrap_err().to_string();
        assert!(err.contains("ran twice"), "{err}");
    }
}
