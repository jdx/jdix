//! A build that sees its inputs at their original `/nix/store` paths, with a
//! store shebang, a reference to another input and relocation afterwards.
#![cfg(target_os = "linux")]

#[cfg(feature = "runtime")]
use jdix_nix_build::StorePlan;
use jdix_nix_build::{
    BuildCache, BuildError, BuildGraph, Input, LocalObject, StoreInputs, StoreOutput,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use temp::TempDir;

#[path = "store/modes.rs"]
mod modes;
#[path = "store/multi.rs"]
mod multi;
#[path = "support/temp.rs"]
mod temp;
#[path = "support/terminal.rs"]
mod terminal;
#[path = "support/trace.rs"]
mod trace;

const BUSYBOX: &str = "/nix/store/11111111111111111111111111111111-busybox";
const BUILDER: &str = "/nix/store/22222222222222222222222222222222-builder.sh";
const DATA: &str = "/nix/store/33333333333333333333333333333333-data";
/// `builtins.placeholder "out"` in official Nix 2.36.
const OUT_PLACEHOLDER: &str = "/1rz4g4znpzjwh1xymhjpm42vipw92pr73vdgl6xs1hycac8kf2n9";
const DRV: &str = "44444444444444444444444444444444-answer.drv";
const OUT: &str = "/nix/store/55555555555555555555555555555555-answer";
const BUSYBOX_DRV: &str = "66666666666666666666666666666666-busybox.drv";
/// Assembled at build time so planning cannot see it.
const FOREIGN: &str = "77777777777777777777777777777777-elsewhere";
// Synthetic NAR hashes. Only their format and identity matter here.
const HASH: &str = "sha256:0000000000000000000000000000000000000000000000000000";

const SCRIPT: &str = r#"#!/nix/store/11111111111111111111111111111111-busybox/bin/sh
set -eu
test ! -e /proc/self/fd/9
test ! -e /proc/self/fd/117
echo builder-progress
echo builder-diagnostic >&2
bin=/nix/store/11111111111111111111111111111111-busybox/bin
$bin/mkdir -p "$out/bin" "$out/share"
printf '%s\n' "$data/value" > "$out/share/ref"
IFS= read -r value < "$data/value"
printf '%s\n' "$value" > "$out/share/value"
$bin/ln -s "$data" "$out/share/data"
printf '#!%s/sh\necho hello\n' "$bin" > "$out/bin/hello"
$bin/chmod +x "$out/bin/hello"
printf '%s\n' "$out" > "$out/share/self"
printf '%s\n' "$flags" > "$out/share/flags"
printf '%s\n' "$NIX_STORE/${suffix-}" > "$out/share/extra"
{
  printf '%s\n' "$HOME" "$NIX_BUILD_TOP" "$TMPDIR" "$NIX_STORE" "$PWD" "$PATH"
  $bin/id -un
  $bin/id -u
  $bin/id -g
  $bin/hostname
  /bin/sh -c 'echo sandbox-sh'
  if test -e "$HOME"; then echo home; else echo no-home; fi
} > "$out/share/env"
"#;

fn object(store_path: &str, path: PathBuf, references: &[&str]) -> LocalObject {
    LocalObject {
        store_path: store_path.into(),
        nar_hash: HASH.into(),
        path,
        references: references.iter().map(|r| (*r).to_owned()).collect(),
    }
}

/// Unrelocated objects laid out like jdix-store, file objects included.
fn inputs(objects: &Path, shell: &[u8]) -> StoreInputs {
    let name = |path: &str| objects.join(&path["/nix/store/".len()..]);
    let busybox = name(BUSYBOX);
    fs::create_dir_all(busybox.join("bin")).unwrap();
    fs::write(busybox.join("bin/sh"), shell).unwrap();
    fs::set_permissions(busybox.join("bin/sh"), fs::Permissions::from_mode(0o555)).unwrap();
    for applet in ["mkdir", "ln", "chmod", "id", "hostname", "uname"] {
        symlink("sh", busybox.join("bin").join(applet)).unwrap();
    }
    let builder = name(BUILDER).join("file");
    fs::create_dir(name(BUILDER)).unwrap();
    fs::write(&builder, SCRIPT).unwrap();
    fs::set_permissions(&builder, fs::Permissions::from_mode(0o555)).unwrap();
    let data = name(DATA);
    fs::create_dir(&data).unwrap();
    fs::write(data.join("value"), "42\n").unwrap();
    StoreInputs {
        objects: vec![
            object(BUSYBOX, busybox, &[]),
            object(BUILDER, builder, &[BUSYBOX]),
            object(DATA, data, &[]),
        ],
        bindings: BTreeMap::from([
            (Input::Source(BUILDER[11..].into()), BUILDER.into()),
            (Input::Source(DATA[11..].into()), DATA.into()),
            (
                Input::Output {
                    drv: BUSYBOX_DRV.into(),
                    output: "out".into(),
                },
                BUSYBOX.into(),
            ),
        ]),
        sandbox_paths: BTreeMap::from([("/bin/sh".into(), format!("{BUSYBOX}/bin/sh"))]),
        cores: None,
    }
}

fn document(extra: Option<&str>) -> Value {
    let system = format!("{}-linux", std::env::consts::ARCH);
    let mut env = json!({
        "builder": BUILDER,
        "name": "answer",
        "system": system,
        "outputs": "out",
        "out": OUT,
        "data": DATA,
        "flags": format!("-L{OUT_PLACEHOLDER}/lib:{OUT_PLACEHOLDER}"),
    });
    if let Some(suffix) = extra {
        env["suffix"] = json!(suffix);
    }
    json!({
        "version": 4,
        "derivations": {
            DRV: {
                "version": 4,
                "name": "answer",
                "system": system,
                "builder": BUILDER,
                "args": [],
                "env": env,
                "inputs": {
                    "srcs": [&BUILDER[11..], &DATA[11..]],
                    "drvs": { BUSYBOX_DRV: { "outputs": ["out"], "dynamicOutputs": {} } }
                },
                "outputs": { "out": { "path": &OUT[11..] } }
            }
        }
    })
}

fn build(
    builds: &Path,
    inputs: &StoreInputs,
    extra: Option<&str>,
) -> Result<StoreOutput, BuildError> {
    let json = serde_json::to_vec(&document(extra)).unwrap();
    let mut outputs = BuildGraph::from_json(&json, DRV, builds, inputs)?
        .execute_trusted(&mut BuildCache::default())?;
    Ok(outputs.remove("out").unwrap())
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn builder_logs_go_to_stderr() {
    // Capture the host streams separately, as a script reading the result path would.
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "builds_at_store_paths_detects_references_and_relocates",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&child.stderr);
    let stdout = String::from_utf8_lossy(&child.stdout);
    assert!(child.status.success(), "{stdout}\n{stderr}");
    for marker in ["builder-progress", "builder-diagnostic"] {
        assert!(!stdout.contains(marker), "{stdout}");
        assert!(stderr.contains(marker), "{stderr}");
    }
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn builds_at_store_paths_detects_references_and_relocates() {
    let tmp = TempDir::from(
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap(),
    );
    let root = tmp.path().canonicalize().unwrap();
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let inputs = inputs(&root.join("objects"), &shell);
    let builds = root.join("builds");
    fs::create_dir(&builds).unwrap();

    let output = build(&builds, &inputs, None).unwrap();
    let tree = &output.object.path;
    assert_eq!(output.object.store_path, OUT);
    assert_eq!(tree.file_name().unwrap(), &OUT[11..]);
    // Only the output remains in its build directory.
    let entries: Vec<_> = tree.parent().unwrap().read_dir().unwrap().collect();
    assert_eq!(entries.len(), 1);
    let read = |relative: &str| fs::read_to_string(tree.join(relative)).unwrap();
    assert_eq!(read("share/ref"), format!("{DATA}/value\n"));
    assert_eq!(read("share/value"), "42\n");
    assert_eq!(read("share/self"), format!("{OUT}\n"));
    assert_eq!(read("share/flags"), format!("-L{OUT}/lib:{OUT}\n"));
    assert_eq!(
        read("share/env"),
        "/homeless-shelter\n/build\n/build\n/nix/store\n/build\n/path-not-set\n\
         nixbld\n1000\n100\nlocalhost\nsandbox-sh\nno-home\n"
    );
    assert_eq!(
        fs::read_link(tree.join("share/data")).unwrap(),
        Path::new(DATA)
    );
    // The builder script is an input, not a reference of the output.
    let expected: BTreeSet<_> = [BUSYBOX, DATA, OUT].map(String::from).into();
    assert_eq!(output.object.references, expected);
    let closure: BTreeSet<_> = output
        .runtime_closure
        .iter()
        .map(|o| o.store_path.clone())
        .collect();
    assert_eq!(closure, expected);
    assert_eq!(output.runtime_closure[0], output.object);
    assert!(output.object.nar_hash.starts_with("sha256:"));

    let prefix = root.join("p");
    fs::create_dir(&prefix).unwrap();
    fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700)).unwrap();
    let report = output.relocate(&prefix, &prefix).unwrap();
    assert_eq!(report.objects.len(), 3);
    assert_eq!(report.objects[0].source.store_path, OUT);
    let local = |store_path: &str| {
        report
            .objects
            .iter()
            .find(|o| o.source.store_path == store_path)
            .unwrap()
            .path
            .clone()
    };
    let (answer, data, busybox) = (local(OUT), local(DATA), local(BUSYBOX));
    assert!(answer.starts_with(&prefix));
    let read = |relative: &str| fs::read_to_string(answer.join(relative)).unwrap();
    assert_eq!(read("share/ref"), format!("{}/value\n", data.display()));
    assert_eq!(read("share/self"), format!("{}\n", answer.display()));
    assert_eq!(
        read("bin/hello"),
        format!("#!{}/bin/sh\necho hello\n", busybox.display())
    );
    assert_eq!(fs::read_link(answer.join("share/data")).unwrap(), data);
    // Canonical modes before relocation, the relocator's modes after.
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode(&tree.join("bin/hello")), 0o555);
    assert_eq!(mode(&tree.join("share/ref")), 0o444);
    assert_eq!(mode(&answer.join("bin/hello")), 0o555);
    assert_eq!(fs::read_to_string(data.join("value")).unwrap(), "42\n");
    for file in ["share/ref", "share/self", "share/env", "bin/hello"] {
        assert!(!read(file).contains("/nix/store/1"), "{file}");
    }

    // Like Nix, a path that names no input or output is text. The audit
    // lists it without adding it to the closure, and relocation points it
    // at a path in the prefix that never exists.
    let foreign = format!("/nix/store/{FOREIGN}");
    let output = build(&builds, &inputs, Some(FOREIGN)).unwrap();
    assert_eq!(output.dangling, BTreeSet::from([foreign.clone()]));
    assert_eq!(output.object.references, expected);
    assert!(
        output
            .runtime_closure
            .iter()
            .all(|o| o.store_path != foreign)
    );
    let prefix = root.join("q");
    fs::create_dir(&prefix).unwrap();
    fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700)).unwrap();
    let report = output.relocate(&prefix, &prefix).unwrap();
    assert_eq!(report.dangling, BTreeSet::from([foreign.clone()]));
    let extra = fs::read_to_string(report.objects[0].path.join("share/extra")).unwrap();
    let dangling = Path::new(extra.trim_end());
    assert_eq!(dangling.as_os_str().len(), foreign.len());
    assert!(dangling.starts_with(&prefix) && dangling.symlink_metadata().is_err());

    // An input's hash with another name references that input, as in Nix.
    // The path itself names no object, so it is listed as dangling too.
    // The output references that input anyway, so only the graph test
    // `an_input_hash_under_another_name_references_the_input` proves the first.
    let renamed = format!("{}-other", &DATA[11..43]);
    let output = build(&builds, &inputs, Some(&renamed)).unwrap();
    assert_eq!(
        output.dangling,
        BTreeSet::from([format!("/nix/store/{renamed}")])
    );
    assert_eq!(output.object.references, expected);
}

fn for_system(system: &str) -> Vec<u8> {
    let mut job = document(None);
    let drv = &mut job["derivations"][DRV];
    drv["system"] = json!(system);
    drv["env"]["system"] = json!(system);
    drv["builder"] = json!(format!("{BUSYBOX}/bin/sh"));
    drv["env"]["builder"] = drv["builder"].clone();
    drv["args"] = json!([
        "-c",
        format!(
            "{BUSYBOX}/bin/uname -m > $out; while read -r x; do echo $x; done \
             < /proc/self/personality >> $out"
        )
    ]);
    serde_json::to_vec(&job).unwrap()
}

#[cfg(feature = "runtime")]
#[test]
fn only_x86_64_linux_also_builds_for_i686_linux() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let inputs = inputs(&root.join("objects"), b"not executed");
    let plan = |system: &str| {
        let doc: Value = serde_json::from_slice(&for_system(system)).unwrap();
        let runtime = jdix_nix_runtime::DerivationPlan {
            drv_path: format!("/nix/store/{DRV}"),
            outputs: BTreeMap::from([("out".into(), OUT.into())]),
            derivation: doc["derivations"][DRV].clone(),
        };
        StorePlan::from_runtime(&runtime, &root, &inputs).map(|plan| plan.recipe_id().to_owned())
    };
    let host = format!("{}-linux", std::env::consts::ARCH);
    let native = plan(&host).unwrap();
    if cfg!(target_arch = "x86_64") {
        // The same recipe for the other system is another build.
        assert_ne!(plan("i686-linux").unwrap(), native);
    }
    for system in [
        "i486-linux",
        "i586-linux",
        "armv7l-linux",
        "x86_64-darwin",
        "i686-darwin",
        "aarch64-linux",
        "x86_64-linux",
        "i686-linux",
    ] {
        if system == host || (host == "x86_64-linux" && system == "i686-linux") {
            continue;
        }
        let error = plan(system).unwrap_err().to_string();
        assert!(error.ends_with(&format!("system {system}")), "{error}");
    }
}

/// Recorded from Nix 2.36.0 on x86_64-linux: a builder for i686-linux sees an
/// i686 machine and the 32-bit personality, one for x86_64-linux neither.
#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "requires Linux Bubblewrap, util-linux and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn builders_see_the_machine_of_their_system() {
    let tmp = TempDir::from(
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap(),
    );
    let root = tmp.path().canonicalize().unwrap();
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let inputs = inputs(&root.join("objects"), &shell);
    let builds = root.join("builds");
    fs::create_dir(&builds).unwrap();
    for (system, expected) in [
        ("x86_64-linux", "x86_64\n00000000\n"),
        ("i686-linux", "i686\n00000008\n"),
    ] {
        let outputs = BuildGraph::from_json(&for_system(system), DRV, &builds, &inputs)
            .unwrap()
            .execute_trusted(&mut BuildCache::default())
            .unwrap();
        let text = fs::read_to_string(&outputs["out"].object.path).unwrap();
        assert_eq!(text, expected, "{system}");
    }
}

/// `cp -r` of a store path leaves an output its owner can't write to, and
/// moving a directory needs write access to it. Nix accepts any mode.
#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn outputs_may_be_unwritable_or_unreadable() {
    let tmp = TempDir::from(
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap(),
    );
    let root = tmp.path().canonicalize().unwrap();
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let inputs = inputs(&root.join("objects"), &shell);
    let builds = root.join("builds");
    fs::create_dir(&builds).unwrap();
    let build = |script: &str| {
        let mut job = document(None);
        let drv = &mut job["derivations"][DRV];
        drv["builder"] = json!(format!("{BUSYBOX}/bin/sh"));
        drv["env"]["builder"] = drv["builder"].clone();
        drv["args"] = json!(["-euc", format!("PATH={BUSYBOX}/bin\n{script}")]);
        BuildGraph::from_json(&serde_json::to_vec(&job).unwrap(), DRV, &builds, &inputs)
            .unwrap()
            .execute_trusted(&mut BuildCache::default())
    };
    let outputs = build(
        "mkdir -p $out/closed; echo data > $out/closed/data\n\
         chmod 000 $out/closed/data; chmod 000 $out/closed; chmod 555 $out",
    )
    .unwrap();
    let data = outputs["out"].object.path.join("closed/data");
    assert_eq!(fs::read_to_string(data).unwrap(), "data\n");

    // A missing output is still reported as one.
    let error = build("exit 0").unwrap_err();
    assert!(matches!(error, BuildError::Output(_)), "{error:?}");
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn a_derivation_home_reaches_the_builder_without_access_to_it() {
    let tmp = TempDir::from(
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap(),
    );
    let root = tmp.path().canonicalize().unwrap();
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let inputs = inputs(&root.join("objects"), &shell);
    let (builds, home) = (root.join("builds"), root.join("home"));
    fs::create_dir(&builds).unwrap();
    // It exists on the host, but not in the sandbox.
    fs::create_dir(&home).unwrap();
    let mut job = document(None);
    job["derivations"][DRV]["env"]["HOME"] = json!(home);
    let json = serde_json::to_vec(&job).unwrap();
    let outputs = BuildGraph::from_json(&json, DRV, &builds, &inputs)
        .unwrap()
        .execute_trusted(&mut BuildCache::default())
        .unwrap();
    let env = fs::read_to_string(outputs["out"].object.path.join("share/env")).unwrap();
    assert_eq!(env.lines().next(), home.to_str());
    assert_eq!(env.lines().last(), Some("no-home"));
}

#[test]
#[ignore = "requires Linux Bubblewrap and MISE_PKG_TEST_STATIC_SH pointing to a trusted static BusyBox"]
fn reference_lists_of_ordinary_derivations_are_enforced() {
    let tmp = TempDir::from(
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap(),
    );
    let root = tmp.path().canonicalize().unwrap();
    let shell = fs::read(std::env::var_os("MISE_PKG_TEST_STATIC_SH").unwrap()).unwrap();
    let inputs = inputs(&root.join("objects"), &shell);
    let builds = root.join("builds");
    fs::create_dir(&builds).unwrap();
    let plan = |lists: &[(&str, &str)]| {
        let mut doc = document(None);
        for (list, items) in lists {
            doc["derivations"][DRV]["env"][*list] = json!(items);
        }
        BuildGraph::from_json(&serde_json::to_vec(&doc).unwrap(), DRV, &builds, &inputs)
    };
    let build = |lists: &[(&str, &str)]| {
        plan(lists)
            .unwrap()
            .execute_trusted(&mut BuildCache::default())
    };

    // The output refers to itself, which counts as a reference but not as a
    // requisite.
    let inputs_only = format!("{BUSYBOX} {DATA}");
    build(&[
        ("allowedReferences", &format!("{inputs_only}\n out ")),
        ("allowedRequisites", &inputs_only),
        ("disallowedReferences", BUILDER),
        ("disallowedRequisites", "out"),
    ])
    .unwrap();
    for (list, items, expected) in [
        ("allowedReferences", "", &[BUSYBOX, DATA, OUT][..]),
        ("allowedReferences", &inputs_only, &[OUT]),
        ("allowedRequisites", BUSYBOX, &[DATA]),
        ("disallowedReferences", "out", &[OUT]),
        ("disallowedRequisites", DATA, &[DATA]),
    ] {
        match build(&[(list, items)]) {
            Err(BuildError::Disallowed { output, paths }) => {
                assert_eq!(output, OUT);
                assert_eq!(paths, expected, "{list}");
            }
            other => panic!("{list}: {other:?}"),
        }
    }
    // A name that can never match fails before anything is built.
    assert!(matches!(
        plan(&[("disallowedReferences", "dev")]),
        Err(BuildError::Invalid(message)) if message.contains("disallowedReferences")
    ));
}

#[cfg(feature = "runtime")]
#[test]
fn runtime_plans_do_not_depend_on_private_locations() {
    let plan = |shell: &[u8], extra: Option<&str>| {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let inputs = inputs(&root.join("objects"), shell);
        let doc = document(extra);
        let derivation = doc["derivations"][DRV].clone();
        let runtime = jdix_nix_runtime::DerivationPlan {
            drv_path: format!("/nix/store/{DRV}"),
            outputs: BTreeMap::from([("out".into(), OUT.into())]),
            derivation,
        };
        let plan = StorePlan::from_runtime(&runtime, &root, &inputs).unwrap();
        assert_eq!(
            plan.store_paths(),
            BTreeMap::from([("out".into(), OUT.into())])
        );
        let output = plan.output_paths().remove("out").unwrap();
        assert!(output.starts_with(&root) && output.ends_with(&OUT[11..]));
        // Planning reserves nothing.
        assert_eq!(root.read_dir().unwrap().count(), 1);
        let mut unbound = inputs.clone();
        unbound.bindings.pop_first();
        assert!(StorePlan::from_runtime(&runtime, &root, &unbound).is_err());
        plan.recipe_id().to_owned()
    };
    let id = plan(b"not executed", None);
    assert_eq!(plan(b"not executed", None), id);
    assert_ne!(plan(b"not executed", Some(FOREIGN)), id);
}

#[test]
fn builds_and_stages_symlink_root_outputs_in_bubblewrap() {
    if jdix_nix_build::check_sandbox().is_err() {
        return;
    }
    let tmp = TempDir::from(
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap(),
    );
    let root = tmp.path().canonicalize().unwrap();
    // Build a tiny static helper so this test runs on any Linux CI runner with
    // Bubblewrap and a static libc, without needing an external BusyBox binary.
    let helper_c = root.join("helper.c");
    fs::write(
        &helper_c,
        r#"
        #include <fcntl.h>
        #include <string.h>
        #include <unistd.h>
        int main(int argc, char **argv) {
            if (argc == 4 && !strcmp(argv[1], "ln")) {
                return symlink(argv[2], argv[3]) != 0;
            }
            if (argc == 5 && !strcmp(argv[1], "check-and-ln")) {
                char buf[16] = {0};
                int fd = open(argv[2], O_RDONLY);
                if (fd < 0 || read(fd, buf, 3) != 3 || memcmp(buf, "42\n", 3) != 0) return 2;
                close(fd);
                return symlink(argv[3], argv[4]) != 0;
            }
            return 1;
        }
        "#,
    )
    .unwrap();
    let tool_dir = root.join("objects").join(&BUSYBOX[11..]);
    fs::create_dir_all(tool_dir.join("bin")).unwrap();
    let helper_bin = tool_dir.join("bin/helper");
    let status = std::process::Command::new("cc")
        .args(["-static", "-O2"])
        .arg(&helper_c)
        .arg("-o")
        .arg(&helper_bin)
        .status();
    if !status.is_ok_and(|s| s.success()) {
        return;
    }
    fs::set_permissions(&helper_bin, fs::Permissions::from_mode(0o555)).unwrap();

    let data_dir = root.join("objects").join(&DATA[11..]);
    fs::create_dir_all(&data_dir).unwrap();
    fs::write(data_dir.join("value"), "42\n").unwrap();

    let inputs = StoreInputs {
        objects: vec![object(BUSYBOX, tool_dir, &[]), object(DATA, data_dir, &[])],
        bindings: BTreeMap::from([
            (Input::Source(DATA[11..].into()), DATA.into()),
            (
                Input::Output {
                    drv: BUSYBOX_DRV.into(),
                    output: "out".into(),
                },
                BUSYBOX.into(),
            ),
        ]),
        sandbox_paths: BTreeMap::new(),
        cores: None,
    };

    const WRAP_DRV: &str = "88888888888888888888888888888888-wrap.drv";
    const WRAP_OUT: &str = "/nix/store/99999999999999999999999999999999-wrap";
    const USE_DRV: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-use.drv";
    const USE_OUT: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-use";
    let system = format!("{}-linux", std::env::consts::ARCH);
    let helper = format!("{BUSYBOX}/bin/helper");
    let job = json!({
        "version": 4,
        "derivations": {
            WRAP_DRV: {
                "version": 4,
                "name": "wrap",
                "system": system,
                "builder": helper,
                "args": ["ln", format!("{DATA}/value"), WRAP_OUT],
                "env": {
                    "builder": helper,
                    "name": "wrap",
                    "system": system,
                    "outputs": "out",
                    "out": WRAP_OUT,
                },
                "inputs": {
                    "srcs": [&DATA[11..]],
                    "drvs": { BUSYBOX_DRV: { "outputs": ["out"], "dynamicOutputs": {} } }
                },
                "outputs": { "out": { "path": &WRAP_OUT[11..] } }
            },
            USE_DRV: {
                "version": 4,
                "name": "use",
                "system": system,
                "builder": helper,
                "args": ["check-and-ln", WRAP_OUT, WRAP_OUT, USE_OUT],
                "env": {
                    "builder": helper,
                    "name": "use",
                    "system": system,
                    "outputs": "out",
                    "out": USE_OUT,
                },
                "inputs": {
                    "srcs": [],
                    "drvs": {
                        BUSYBOX_DRV: { "outputs": ["out"], "dynamicOutputs": {} },
                        WRAP_DRV: { "outputs": ["out"], "dynamicOutputs": {} },
                    }
                },
                "outputs": { "out": { "path": &USE_OUT[11..] } }
            }
        }
    });

    let builds = root.join("builds");
    fs::create_dir(&builds).unwrap();
    let used = BuildGraph::from_json(
        &serde_json::to_vec(&job).unwrap(),
        USE_DRV,
        &builds,
        &inputs,
    )
    .unwrap()
    .execute_trusted(&mut BuildCache::default())
    .unwrap();
    let out = &used["out"];
    assert_eq!(
        fs::read_link(&out.object.path).unwrap(),
        Path::new(WRAP_OUT)
    );
    let wrap_obj = out
        .runtime_closure
        .iter()
        .find(|o| o.store_path == WRAP_OUT)
        .unwrap();
    assert_eq!(
        fs::read_link(&wrap_obj.path).unwrap(),
        Path::new(&format!("{DATA}/value"))
    );
    let prefix = root.join("prefix");
    fs::create_dir(&prefix).unwrap();
    fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700)).unwrap();
    let relocated = out.relocate(&prefix, &prefix).unwrap();
    assert_eq!(
        fs::read_to_string(&relocated.objects[0].path).unwrap(),
        "42\n"
    );

    // External and relative root links fail closed.
    for bad_target in ["/etc/passwd", "33333333333333333333333333333333-data/value"] {
        let bad_builds = root.join(format!("bad-{}", bad_target.len()));
        fs::create_dir(&bad_builds).unwrap();
        let mut bad_job = job.clone();
        bad_job["derivations"]
            .as_object_mut()
            .unwrap()
            .remove(USE_DRV);
        bad_job["derivations"][WRAP_DRV]["args"] = json!(["ln", bad_target, WRAP_OUT]);
        let plan = BuildGraph::from_json(
            &serde_json::to_vec(&bad_job).unwrap(),
            WRAP_DRV,
            &bad_builds,
            &inputs,
        )
        .unwrap();
        assert!(
            plan.execute_trusted(&mut BuildCache::default()).is_err(),
            "{bad_target}"
        );
    }
}

/// The links to files of the system in a NixOS system, by name, and three that
/// nixpkgs' `buildFHSEnv` makes. No other program of the traced test uses their names.
const SYSTEM_LINKS: [(&str, &str); 16] = [
    ("getty.service", "/dev/null"),
    ("sbin", "/usr/sbin"),
    ("lib32", "/usr/lib32"),
    ("libexec", "/usr/libexec"),
    ("mtab", "/proc/mounts"),
    ("localtime", "/etc/zoneinfo/Europe/Berlin"),
    ("fonts.conf", "/etc/fonts/fonts.conf"),
    ("cups", "/var/lib/cups"),
    ("resolv.conf", "/run/systemd/resolve/stub-resolv.conf"),
    ("dnsmasq-resolv.conf", "/run/systemd/resolve/resolv.conf"),
    (
        "egl_external_platform.d",
        "/run/opengl-driver/share/egl/egl_external_platform.d/",
    ),
    ("environment", "/etc/environment"),
    ("input.conf", "/etc/bluetooth/input.conf"),
    ("main.conf", "/etc/bluetooth/main.conf"),
    ("network.conf", "/etc/bluetooth/network.conf"),
    ("99-environment.conf", CLIMBING),
];

/// As systemd has it, but directly below the output.
const CLIMBING: &str = "../../../etc/environment";

/// jdix must never read or change a file of the system through a link in a
/// package. Trace the test below, which builds, audits, relocates and
/// verifies one, and look at every call that names such a link.
#[test]
fn no_link_to_a_system_file_is_followed() {
    if jdix_nix_build::check_sandbox().is_err() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let traced = trace::file_calls(&tmp.path().join("trace"))
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "links_to_system_files_build_and_relocate_in_bubblewrap",
        ])
        .output();
    let Ok(output) = traced else {
        eprintln!("skipping: no strace");
        return;
    };
    let trace: String = fs::read_dir(tmp.path())
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    if trace.is_empty() {
        eprintln!("skipping: strace may not trace here");
        return;
    }
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let mut read = 0;
    // The builder gets the names as arguments.
    for line in trace.lines().filter(|line| !line.contains("execve(")) {
        // The system file itself, by its own path.
        let opened = line.starts_with("open")
            && SYSTEM_LINKS[1..]
                .iter()
                .any(|(_, target)| line.contains(&format!("\"{target}\"")));
        assert!(!opened, "{line}");
        if !SYSTEM_LINKS.iter().any(|(name, _)| {
            line.contains(&format!("/{name}\"")) || line.contains(&format!("\"{name}\""))
        }) {
            continue;
        }
        read += usize::from(line.contains("readlink"));
        assert!(
            [
                "readlink",
                "symlink",
                "unlink",
                "NOFOLLOW",
                "lstat(",
                "llistxattr",
                "lgetxattr"
            ]
            .iter()
            .any(|call| line.contains(call)),
            "{line}"
        );
    }
    // The audit, the copy and the check read each link of both outputs, if
    // the traced test found a compiler for its builder.
    assert!(read == 0 || read >= 2 * SYSTEM_LINKS.len(), "{read}");
}

#[test]
fn a_builder_in_bubblewrap_gets_no_terminal() {
    if jdix_nix_build::check_sandbox().is_err() {
        return;
    }
    let tmp = TempDir::from(tempfile::tempdir().unwrap());
    let root = tmp.path().canonicalize().unwrap();
    let tool = root.join("objects").join(&BUSYBOX[11..]);
    fs::create_dir_all(tool.join("bin")).unwrap();
    if !terminal::compile_probe(&tool.join("bin/probe")) {
        return;
    }
    let Some(shown) = terminal::rerun() else {
        let mut inputs = StoreInputs {
            objects: vec![object(BUSYBOX, tool, &[])],
            bindings: BTreeMap::new(),
            sandbox_paths: BTreeMap::new(),
            cores: None,
        };
        let input = Input::Output {
            drv: BUSYBOX_DRV.into(),
            output: "out".into(),
        };
        inputs.bindings.insert(input, BUSYBOX.into());
        let mut job = document(None);
        let drv = &mut job["derivations"][DRV];
        drv["builder"] = json!(format!("{BUSYBOX}/bin/probe"));
        drv["env"]["builder"] = drv["builder"].clone();
        drv["env"].as_object_mut().unwrap().remove("data");
        drv["inputs"]["srcs"] = json!([]);
        drv["args"] = json!([OUT]);
        let builds = root.join("builds");
        fs::create_dir(&builds).unwrap();
        let job = serde_json::to_vec(&job).unwrap();
        BuildGraph::from_json(&job, DRV, &builds, &inputs)
            .unwrap()
            .execute_trusted(&mut BuildCache::default())
            .unwrap();
        return;
    };
    terminal::check(&shown, 1);
}

/// Two outputs with the links of a NixOS system each, in the sandbox and then
/// relocated.
#[test]
fn links_to_system_files_build_and_relocate_in_bubblewrap() {
    if jdix_nix_build::check_sandbox().is_err() {
        return;
    }
    const MASK_DRV: &str = "88888888888888888888888888888888-units.drv";
    const MASK_OUT: &str = "/nix/store/99999999999999999999999999999999-units";
    const MASK_DEV: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-units-dev";
    let tmp = TempDir::from(
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap(),
    );
    let root = tmp.path().canonicalize().unwrap();
    let source = root.join("mask.c");
    // mask OUT DEV (NAME TARGET)...: a directory with the links in each
    // output, or the output as the link if NAME is empty.
    fs::write(
        &source,
        r#"
        #include <string.h>
        #include <sys/stat.h>
        #include <unistd.h>
        int main(int argc, char **argv) {
            for (int i = 1; i < 3; i++) {
                if (!*argv[3]) {
                    if (symlink(argv[4], argv[i])) return 1;
                    continue;
                }
                if (mkdir(argv[i], 0755) || chdir(argv[i])) return 1;
                for (int j = 3; j + 1 < argc; j += 2)
                    if (symlink(argv[j + 1], argv[j])) return 1;
            }
            return 0;
        }
        "#,
    )
    .unwrap();
    let tool = root.join("objects").join(&BUSYBOX[11..]);
    fs::create_dir_all(tool.join("bin")).unwrap();
    let status = std::process::Command::new("cc")
        .args(["-static", "-O2", "-o"])
        .arg(tool.join("bin/mask"))
        .arg(&source)
        .status();
    if !status.is_ok_and(|s| s.success()) {
        return;
    }
    fs::set_permissions(tool.join("bin/mask"), fs::Permissions::from_mode(0o555)).unwrap();
    let inputs = StoreInputs {
        objects: vec![object(BUSYBOX, tool, &[])],
        bindings: BTreeMap::from([(
            Input::Output {
                drv: BUSYBOX_DRV.into(),
                output: "out".into(),
            },
            BUSYBOX.into(),
        )]),
        sandbox_paths: BTreeMap::new(),
        cores: None,
    };
    let system = format!("{}-linux", std::env::consts::ARCH);
    let builder = format!("{BUSYBOX}/bin/mask");
    let build = |directory: &str, links: &[(&str, &str)]| {
        let mut args = vec![MASK_OUT, MASK_DEV];
        args.extend(links.iter().flat_map(|&(name, target)| [name, target]));
        let job = json!({
            "version": 4,
            "derivations": { MASK_DRV: {
                "version": 4,
                "name": "units",
                "system": system,
                "builder": builder,
                "args": args,
                "env": {
                    "builder": builder,
                    "name": "units",
                    "system": system,
                    "outputs": "out dev",
                    "out": MASK_OUT,
                    "dev": MASK_DEV,
                },
                "inputs": {
                    "srcs": [],
                    "drvs": { BUSYBOX_DRV: { "outputs": ["out"], "dynamicOutputs": {} } }
                },
                "outputs": {
                    "out": { "path": &MASK_OUT[11..] },
                    "dev": { "path": &MASK_DEV[11..] },
                }
            } }
        });
        let builds = root.join(directory);
        fs::create_dir(&builds).unwrap();
        BuildGraph::from_json(
            &serde_json::to_vec(&job).unwrap(),
            MASK_DRV,
            &builds,
            &inputs,
        )
        .unwrap()
        .execute_trusted(&mut BuildCache::default())
    };

    let outputs = build("builds", &SYSTEM_LINKS).unwrap();
    for name in ["out", "dev"] {
        let output = &outputs[name];
        assert!(output.object.references.is_empty(), "{name}");
        assert_eq!(output.runtime_closure.len(), 1, "{name}");
        let prefix = root.join(format!("prefix-{name}"));
        fs::create_dir(&prefix).unwrap();
        fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700)).unwrap();
        let relocated = output.relocate(&prefix, &prefix).unwrap();
        relocated.verify_at(&prefix).unwrap();
        for (name, target) in SYSTEM_LINKS {
            let kept = fs::read_link(output.object.path.join(name)).unwrap();
            assert_eq!(kept.as_os_str(), target);
            // From the prefix, the relative link would lead to another file.
            let expected = match target {
                CLIMBING => "/etc/environment",
                _ => target,
            };
            let kept = fs::read_link(relocated.objects[0].path.join(name)).unwrap();
            assert_eq!(kept.as_os_str(), expected);
        }
    }
    for (at, link) in [
        ("x", "/dev/null/"),
        ("x", "../../../dev/null"),
        ("x", "/proc/self/mounts"),
        ("x", "/etc/zoneinfo/../passwd"),
        ("", "/dev/null"),
        ("", "/proc/mounts"),
        ("x", "/var/lib/cups/"),
        ("x", "../../../var/lib/cups"),
        ("x", "/run/systemd/resolve"),
        ("x", "/run/opengl-driver/share/egl/egl_external_platform.d"),
        ("", "/var/lib/cups"),
        ("", "/run/systemd/resolve/resolv.conf"),
        ("x", "../../etc/environment"),
        ("x", "../../../../etc/environment"),
        ("x", "../../../etc//environment"),
        ("", "/etc/environment"),
        ("x", "/etc/bluetooth"),
        ("x", "/etc/bluetooth/mesh.conf"),
        ("x", "../../../etc/bluetooth/main.conf"),
        ("", "/etc/bluetooth/main.conf"),
        ("bin", "/usr/sbin"),
        ("bin", "/usr/bin/"),
        ("lib", "/usr/lib64"),
        ("x", "/usr/bin"),
        ("", "/usr/bin"),
        ("", "../../etc/environment"),
    ]
    .iter()
    .enumerate()
    {
        let error = build(&format!("bad-{at}"), &[*link]).unwrap_err();
        assert!(matches!(error, BuildError::Output(_)), "{link:?}: {error}");
    }
}

#[test]
fn discards_stray_builder_entries_in_store_without_promoting_them() {
    if jdix_nix_build::check_sandbox().is_err() {
        return;
    }
    let tmp = TempDir::from(
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap(),
    );
    let root = tmp.path().canonicalize().unwrap();
    let helper_c = root.join("helper.c");
    fs::write(
        &helper_c,
        r#"
        #include <fcntl.h>
        #include <string.h>
        #include <sys/stat.h>
        #include <unistd.h>
        int main(int argc, char **argv) {
            if (argc != 3) return 1;
            if (mkdir("/nix/store/.links", 0755) != 0) return 2;
            if (mkdir("/nix/store/.links/sub", 0755) != 0) return 3;
            int fd = open("/nix/store/.links/sub/item", O_WRONLY | O_CREAT | O_TRUNC, 0444);
            if (fd < 0 || write(fd, "stray\n", 6) != 6 || close(fd) != 0) return 4;
            if (chmod("/nix/store/.links/sub", 0555) != 0) return 5;
            if (chmod("/nix/store/.links", 0555) != 0) return 6;
            fd = open("/nix/store/stray-file", O_WRONLY | O_CREAT | O_TRUNC, 0444);
            if (fd < 0 || write(fd, "tmp\n", 4) != 4 || close(fd) != 0) return 7;
            if (symlink("/etc/passwd", "/nix/store/stray-link") != 0) return 8;
            if (!strcmp(argv[1], "ok")) {
                fd = open(argv[2], O_WRONLY | O_CREAT | O_TRUNC, 0644);
                if (fd < 0 || write(fd, "ok\n", 3) != 3 || close(fd) != 0) return 9;
                return 0;
            }
            if (!strcmp(argv[1], "link-to-stray")) {
                return symlink("/nix/store/.links", argv[2]) != 0;
            }
            return 10;
        }
        "#,
    )
    .unwrap();
    let tool_dir = root.join("objects").join(&BUSYBOX[11..]);
    fs::create_dir_all(tool_dir.join("bin")).unwrap();
    let helper_bin = tool_dir.join("bin/helper");
    let status = std::process::Command::new("cc")
        .args(["-static", "-O2"])
        .arg(&helper_c)
        .arg("-o")
        .arg(&helper_bin)
        .status();
    if !status.is_ok_and(|s| s.success()) {
        return;
    }
    fs::set_permissions(&helper_bin, fs::Permissions::from_mode(0o555)).unwrap();

    let inputs = StoreInputs {
        objects: vec![object(BUSYBOX, tool_dir, &[])],
        bindings: BTreeMap::from([(
            Input::Output {
                drv: BUSYBOX_DRV.into(),
                output: "out".into(),
            },
            BUSYBOX.into(),
        )]),
        sandbox_paths: BTreeMap::new(),
        cores: None,
    };

    const STRAY_DRV: &str = "cccccccccccccccccccccccccccccccc-stray.drv";
    const STRAY_OUT: &str = "/nix/store/dddddddddddddddddddddddddddddddd-stray";
    let system = format!("{}-linux", std::env::consts::ARCH);
    let helper = format!("{BUSYBOX}/bin/helper");
    let make_job = |mode: &str| {
        json!({
            "version": 4,
            "derivations": {
                STRAY_DRV: {
                    "version": 4,
                    "name": "stray",
                    "system": system,
                    "builder": helper,
                    "args": [mode, STRAY_OUT],
                    "env": {
                        "builder": helper,
                        "name": "stray",
                        "system": system,
                        "outputs": "out",
                        "out": STRAY_OUT,
                    },
                    "inputs": {
                        "srcs": [],
                        "drvs": { BUSYBOX_DRV: { "outputs": ["out"], "dynamicOutputs": {} } }
                    },
                    "outputs": { "out": { "path": &STRAY_OUT[11..] } }
                }
            }
        })
    };

    let builds = root.join("builds");
    fs::create_dir(&builds).unwrap();
    let outputs = BuildGraph::from_json(
        &serde_json::to_vec(&make_job("ok")).unwrap(),
        STRAY_DRV,
        &builds,
        &inputs,
    )
    .unwrap()
    .execute_trusted(&mut BuildCache::default())
    .unwrap();
    let out = &outputs["out"];
    assert_eq!(fs::read_to_string(&out.object.path).unwrap(), "ok\n");
    let build_dir = out.object.path.parent().unwrap();
    for stray in [".links", "stray-file", "stray-link", "store"] {
        assert!(
            !build_dir.join(stray).exists(),
            "{stray} leaked into build dir"
        );
    }
    assert_eq!(out.runtime_closure.len(), 1);
    assert_eq!(out.runtime_closure[0].store_path, STRAY_OUT);

    // An output linking to a stray entry in /nix/store still fails closed.
    let bad_builds = root.join("bad-builds");
    fs::create_dir(&bad_builds).unwrap();
    let err = BuildGraph::from_json(
        &serde_json::to_vec(&make_job("link-to-stray")).unwrap(),
        STRAY_DRV,
        &bad_builds,
        &inputs,
    )
    .unwrap()
    .execute_trusted(&mut BuildCache::default())
    .unwrap_err();
    assert!(matches!(err, BuildError::Output(_)), "{err:?}");
}
