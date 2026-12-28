use super::super::network::{NetworkHelper, ip};
use super::super::tests::{FORCED as VIEW, FORCED_SHELL, bubblewrap_arguments, store_plan};
use super::super::{MAX_ARGUMENTS, launcher_path, probe_by, run_probe, sandbox_command};
use super::*;
use crate::{LocalObject, SandboxCheck, SandboxError, StorePlan};
use command_fds::CommandFdExt;
use std::cell::{Cell, RefCell};
use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Output, Stdio};

thread_local! {
    /// What [chosen] says in this thread, in place of a probe.
    pub(in super::super) static FORCED: Cell<Option<bool>> = const { Cell::new(None) };
}

/// A build that runs `calls.c`, or None on a host without a sandbox or a C
/// compiler.
fn build(root: &Path) -> Option<StorePlan> {
    crate::check_sandbox().ok()?;
    let source = root.join("calls.c");
    fs::write(&source, include_str!("calls.c")).unwrap();
    for dir in ["store", "build", "etc", "tool"] {
        fs::create_dir(root.join(dir)).unwrap();
    }
    let compiled = Command::new("cc")
        .args(["-O1", "-o"])
        .arg(root.join("tool/calls"))
        .arg(&source)
        .status();
    if !compiled.is_ok_and(|status| status.success()) {
        return None;
    }
    StorePlan::write_etc(&root.join("etc")).unwrap();
    let name = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool";
    let mut plan = store_plan(name);
    plan.closure = [(
        name.to_owned(),
        LocalObject {
            store_path: format!("/nix/store/{name}"),
            nar_hash: String::new(),
            path: root.join("tool"),
            references: Default::default(),
        },
    )]
    .into();
    plan.sandbox_paths = ["/usr", "/bin", "/lib", "/lib64"]
        .into_iter()
        .filter(|path| Path::new(path).exists())
        .map(|path| (path.into(), path.into()))
        .collect();
    plan.builder = format!("/nix/store/{name}/calls");
    plan.args = Vec::new();
    plan.env = Default::default();
    Some(plan)
}

fn run(plan: &StorePlan, root: &Path) -> String {
    let output = plan
        .isolate(&root.join("store"), &root.join("build"), &root.join("etc"))
        .unwrap()
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// What Nix 2.36.0 answers to a call of `calls.c`.
fn nix(call: &str, mode: u32) -> String {
    let name = call
        .trim_start_matches("i386 ")
        .trim_start_matches("x32 ")
        .trim_end_matches(" dir");
    if name == "removexattr" {
        return "ENODATA".into();
    }
    if name.ends_with("xattr") {
        return "EOPNOTSUPP".into();
    }
    // No kernel makes a directory with those bits, filter or not.
    if name.starts_with("mkdir") {
        return format!("ok, {:o}", mode & 0o1777);
    }
    let (makes, dir) = (!name.contains("chmod"), call.ends_with(" dir"));
    match (makes, mode & 0o6000 != 0) {
        (false, true) if dir => "EPERM, 755".into(),
        (false, true) => "EPERM, 644".into(),
        _ => format!("ok, {:o}", mode & 0o7777),
    }
}

#[test]
fn builders_get_the_answers_that_nix_gives() {
    let host = tempfile::tempdir().unwrap();
    let root = host.path();
    let Some(plan) = build(root) else { return };
    if !chosen() {
        return;
    }
    // Bubblewrap started by jdix, and inside a view.
    for view in [false, true] {
        VIEW.set(Some(view));
        let text = run(&plan, root);
        let (files, calls): (Vec<_>, Vec<_>) =
            text.lines().partition(|line| line.starts_with("fd "));
        // The filter's own descriptor isn't passed on.
        assert_eq!(files, ["fd 0", "fd 1", "fd 2"]);
        let mut seen = 0;
        for line in calls {
            if line == "no i386" {
                continue;
            }
            let (call, answer) = line.split_once(": ").unwrap();
            let (call, mode) = call.rsplit_once(' ').unwrap();
            let mode = u32::from_str_radix(mode, 8).unwrap();
            // Linux before 6.6 has no fchmodat2 to allow.
            if call.ends_with("fchmodat2") && mode & 0o6000 == 0 && answer.starts_with("ENOSYS") {
                continue;
            }
            assert_eq!(answer, nix(call, mode), "{line}");
            seen += 1;
        }
        assert!(seen > 50, "{seen}");
    }
}

/// Nix filters the calls of fixed-output builders too.
#[test]
fn builders_with_a_network_get_the_same_answers() {
    let host = tempfile::tempdir().unwrap();
    let root = host.path();
    let Some(plan) = build(root) else { return };
    if !chosen() || ip().is_none() {
        return;
    }
    for file in ["resolv.conf", "nsswitch.conf", "services"] {
        fs::write(root.join("etc").join(file), "").unwrap();
    }
    // A pasta that connects nothing: its dynamic loader ignores it.
    for dir in ["passt/bin", "libc/lib"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(root.join("passt/bin/pasta"), "").unwrap();
    for loader in ["ld-linux-x86-64.so.2", "ld-linux-aarch64.so.1"] {
        std::os::unix::fs::symlink("/usr/bin/true", root.join("libc/lib").join(loader)).unwrap();
    }
    let helper = NetworkHelper::from_store(&root.join("passt"), &root.join("libc")).unwrap();
    for (filter, answer) in [(true, "EPERM, 644"), (false, "ok, 4755")] {
        FORCED.set(Some(filter));
        // Each view needs an empty one.
        let store = root.join(format!("store-{filter}"));
        fs::create_dir(&store).unwrap();
        let (mut command, _network) = plan
            .isolate_networked(&store, &root.join("build"), &root.join("etc"), &helper, &[])
            .unwrap();
        let output = command.stdin(Stdio::null()).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(
            text.contains(&format!("\nfchmodat 4755: {answer}\n")),
            "{text}"
        );
        let files = text.lines().filter(|line| line.starts_with("fd "));
        assert!(files.eq(["fd 0", "fd 1", "fd 2"]), "{text}");
    }
    // Its namespaces need a shell of the host.
    FORCED_SHELL.set(Some(None));
    let store = root.join("store");
    let (build, etc) = (root.join("build"), root.join("etc"));
    let refused = plan.isolate_networked(&store, &build, &etc, &helper, &[]);
    let error = refused.err().unwrap().to_string();
    assert!(error.contains("no shell"), "{error}");
}

#[test]
fn a_host_without_filters_builds_as_before() {
    let host = tempfile::tempdir().unwrap();
    let root = host.path();
    let Some(plan) = build(root) else { return };
    FORCED.set(Some(false));
    let command = plan
        .isolate(&root.join("store"), &root.join("build"), &root.join("etc"))
        .unwrap();
    assert!(!bubblewrap_arguments(&command).contains(&"--seccomp"));
    let text = run(&plan, root);
    assert!(text.contains("\nfchmodat 4755: ok, 4755\n"), "{text}");
    FORCED.set(Some(true));
    let command = plan
        .isolate(&root.join("store"), &root.join("build"), &root.join("etc"))
        .unwrap();
    let args = bubblewrap_arguments(&command);
    assert_eq!(args.iter().filter(|arg| **arg == "--seccomp").count(), 1);
}

#[test]
fn a_build_that_only_fits_without_the_filter_starts_without_it() {
    let host = tempfile::tempdir().unwrap();
    let root = host.path();
    let Some(mut plan) = build(root) else { return };
    if !chosen() {
        return;
    }
    // No view can show a path with mounts below it, so this build starts
    // directly, as all do on a host without `nsenter`.
    let name = "dddddddddddddddddddddddddddddddd-mounts";
    let mut object = plan.closure.values().next().unwrap().clone();
    object.store_path = format!("/nix/store/{name}");
    object.path = "/dev".into();
    plan.closure.insert(name.to_owned(), object);
    let command = |plan: &StorePlan, filter| {
        FORCED.set(Some(filter));
        plan.isolate(&root.join("store"), &root.join("build"), &root.join("etc"))
    };
    let count = bubblewrap_arguments(&command(&plan, false).unwrap()).len();
    // The filter takes two arguments.
    for (spare, filtered) in [(2, true), (1, false), (0, false)] {
        plan.args = vec!["x".into(); MAX_ARGUMENTS - count - spare];
        let mut command = command(&plan, true).unwrap();
        let args = bubblewrap_arguments(&command);
        assert_eq!(args.contains(&"--seccomp"), filtered, "{spare}");
        assert!(args.len() <= MAX_ARGUMENTS);
        let output = command.stdin(Stdio::null()).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        let answer = if filtered { "EPERM, 644" } else { "ok, 4755" };
        let line = format!("\nfchmodat 4755: {answer}\n");
        assert!(text.contains(&line), "{spare}: {text}");
    }
    // One more fits neither way, and the error is the usual one.
    plan.args.push("x".into());
    let error = command(&plan, true).unwrap_err().to_string();
    assert!(error.contains("could not mount 2 store paths"), "{error}");
}

/// An answer to a probe: whether it gets the system directories and the filter.
type Answer = fn(system: bool, filter: bool, earlier: usize) -> io::Result<Output>;

fn output(code: i32, stderr: &str) -> io::Result<Output> {
    Ok(Output {
        status: ExitStatus::from_raw(code << 8),
        stdout: Vec::new(),
        stderr: stderr.into(),
    })
}

const REACHED: &str = "bwrap: execvp /usr/bin/true: No such file or directory\n";
const REFUSED: &str = "bwrap: prctl(PR_SET_SECCOMP) reported EINVAL\n";
const NO_SANDBOX: &str = "bwrap: No permissions to create new namespace\n";

#[test]
fn a_probe_falls_back_only_if_the_filter_is_what_fails() {
    let probe = |answer: Answer| {
        let runs = RefCell::new(Vec::new());
        let result = probe_by(|system, _, filter| {
            let earlier = runs.borrow().len();
            runs.borrow_mut().push((system, filter));
            answer(system, filter, earlier)
        });
        (result.0, result.1, runs.into_inner())
    };
    // As before: one run on a host where all of it works.
    let (check, filter, runs) = probe(|_, _, _| output(0, ""));
    assert!(matches!(check, Ok(SandboxCheck::Verified)));
    assert_eq!((filter, runs.len()), (Some(true), 1));
    // The filter can't be loaded.
    let (check, filter, runs) = probe(|_, filter, _| match filter {
        true => output(1, REFUSED),
        false => output(0, ""),
    });
    assert!(matches!(check, Ok(SandboxCheck::Verified)));
    assert_eq!(filter, Some(false));
    assert_eq!(runs, [(true, true), (true, false), (true, true)]);
    // It only failed once.
    let (check, filter, _) = probe(|_, _, earlier| match earlier {
        0 => Err(io::ErrorKind::OutOfMemory.into()),
        _ => output(0, ""),
    });
    assert!(matches!(check, Ok(SandboxCheck::Verified)));
    assert_eq!(filter, Some(true));
    // Runs with the filter can't be started, as with too few descriptors: that
    // is no answer, so a later probe can still choose it.
    let (check, filter, _) = probe(|_, filter, _| match filter {
        true => Err(io::Error::from_raw_os_error(24)),
        false => output(0, ""),
    });
    assert!(matches!(check, Ok(SandboxCheck::Verified)));
    assert_eq!(filter, None);
    let (check, filter, _) = probe(|system, filter, _| match (system, filter) {
        (_, true) => Err(io::Error::from_raw_os_error(24)),
        (true, false) => output(127, "true: not found"),
        (false, false) => output(1, REACHED),
    });
    assert!(matches!(check, Ok(SandboxCheck::Unverified)));
    assert_eq!(filter, None);
    // Neither does Bubblewrap when it fails for another reason.
    let (check, filter, _) = probe(|_, filter, _| match filter {
        true => output(1, "bwrap: open: Too many open files\n"),
        false => output(0, ""),
    });
    assert!(matches!(check, Ok(SandboxCheck::Verified)));
    assert_eq!(filter, None);
    // The host's `true` can't run in a sandbox, with and without filters.
    let (check, filter, _) = probe(|system, _, _| match system {
        true => output(127, "true: not found"),
        false => output(1, REACHED),
    });
    assert!(matches!(check, Ok(SandboxCheck::Unverified)));
    assert_eq!(filter, Some(true));
    let (check, filter, _) = probe(|system, filter, _| match (system, filter) {
        (true, _) => output(127, "true: not found"),
        (false, true) => output(1, REFUSED),
        (false, false) => output(1, REACHED),
    });
    assert!(matches!(check, Ok(SandboxCheck::Unverified)));
    assert_eq!(filter, Some(false));
    // No sandbox at all: the message is the one of the run without a filter.
    let (check, filter, _) = probe(|_, filter, _| match filter {
        true => output(1, REFUSED),
        false => output(1, NO_SANDBOX),
    });
    match check {
        Err(SandboxError::Setup { message, .. }) => {
            assert_eq!(message, NO_SANDBOX.trim());
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(filter, None);
    let (check, filter, _) = probe(|_, _, _| Err(io::ErrorKind::NotFound.into()));
    assert!(matches!(check, Err(SandboxError::Launch(_))));
    assert_eq!(filter, None);
    let (check, filter, _) = probe(|_, _, _| Err(io::ErrorKind::OutOfMemory.into()));
    assert!(matches!(check, Ok(SandboxCheck::Unverified)));
    assert_eq!(filter, None);
}

/// Bubblewrap itself on a host whose kernel refuses the filter: an empty
/// program is one that no kernel loads.
#[test]
fn bubblewrap_reports_a_filter_the_kernel_refuses() {
    if crate::check_sandbox().is_err() {
        return;
    }
    let (check, filter) = probe_by(|system, program, filter| {
        if !filter {
            return run_probe(system, program, false);
        }
        let mut command = sandbox_command();
        command
            .args(["--ro-bind", "/", "/", "--seccomp", &FD.to_string()])
            .args(["--", program])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .fd_mappings(vec![dev_file(FD, &[], false)?])
            .unwrap();
        let output = command.output()?;
        assert!(!output.status.success());
        Ok(output)
    });
    assert!(check.is_ok());
    assert_eq!(filter, Some(false));
    assert!(Path::new(launcher_path()).exists());
}

#[test]
fn every_jump_stays_inside_the_program() {
    let program = program();
    let (instructions, rest) = program.as_chunks::<8>();
    assert!(rest.is_empty());
    for (index, [low, high, holds, fails, ..]) in instructions.iter().enumerate() {
        let operation = u16::from_ne_bytes([*low, *high]);
        for skip in [holds, fails] {
            assert!(index + 1 + usize::from(*skip) < instructions.len() || operation == RETURN);
        }
    }
    let last = instructions.last().unwrap();
    assert_eq!(u16::from_ne_bytes([last[0], last[1]]), RETURN);
}

/// Run by the test below with a low limit on descriptors.
#[test]
#[ignore = "a helper process of the test below"]
fn probes_with_few_descriptors() {
    println!("answer {:?}", probe_by(run_probe).1);
}

#[test]
fn too_few_descriptors_never_say_that_the_filter_fails() {
    if !matches!(crate::check_sandbox(), Ok(SandboxCheck::Verified)) || !chosen() {
        return;
    }
    let name = "sandbox::bwrap::filter::tests::probes_with_few_descriptors";
    let mut unsure = 0;
    for limit in 5..=24 {
        let output = Command::new("/bin/sh")
            .args([
                "-c",
                "ulimit -n $1; exec \"$2\" --exact --ignored --nocapture $3",
            ])
            .arg("sh")
            .arg(limit.to_string())
            .arg(std::env::current_exe().unwrap())
            .arg(name)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(!text.contains("answer Some(false)"), "{limit}: {text}");
        unsure += usize::from(text.contains("answer None"));
    }
    assert!(unsure > 0);
}
