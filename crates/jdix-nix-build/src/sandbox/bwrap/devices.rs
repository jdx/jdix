//! Keeps the host's device files as they are.
//!
//! A sandbox gets the host's own `/dev/null` and similar files. Who may change
//! their mode, owner or times depends on the user alone, not on capabilities.
//! So if jdix runs as the user that owns them, usually root, a read-only mount
//! covers each one. That refuses such changes and still lets programs read and
//! write the device. Bubblewrap has no option for it: its read-only mounts
//! also refuse to open devices. It keeps the ones it finds, though, so this
//! prepares them in a private copy of the host's mounts, and the sandbox starts
//! in there. The host's own mounts never change. Without the programs for that,
//! [nodes] is the other way.

use super::view::{Holder, View};
use super::{ISOLATION, SandboxError, SandboxHint, diagnostic, launcher_path, nodes, shell, view};
use command_fds::{CommandFdExt, FdMapping};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// The host's devices in a sandbox. [check] refuses any other.
pub(super) const DEVICES: [&str; 6] = [
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/random",
    "/dev/urandom",
    "/dev/tty",
];

/// Shell commands that open `null` again for each standard stream that is the
/// host's `/dev/null`: a descriptor leads to the mount it was opened on.
pub(super) fn reopen(null: &str) -> String {
    [0, 1, 2]
        .map(|fd| format!("[ /proc/self/fd/{fd} -ef /dev/null ] && exec {fd}<>{null}\n"))
        .concat()
}

/// The value in `cell`, or what `make` returns, which is then kept there. If
/// that fails while another thread succeeds, its value counts.
pub(super) fn keep<T, E>(cell: &OnceLock<T>, make: impl FnOnce() -> Result<T, E>) -> Result<&T, E> {
    if let Some(value) = cell.get() {
        return Ok(value);
    }
    match make() {
        Ok(value) => Ok(cell.get_or_init(|| value)),
        Err(error) => cell.get().ok_or(error),
    }
}

fn is_missing(file: &str) -> bool {
    fs::metadata(file).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

/// Whether one of `files` belongs to `user`. If this can't tell, the answer is
/// yes. `known` keeps it, but not while a file is missing: whose that will be
/// is open.
fn owns_one(files: &[&str], user: u32, known: &OnceLock<bool>) -> bool {
    if let Some(&known) = known.get() {
        return known;
    }
    let mut missing = false;
    for file in files {
        match fs::metadata(file) {
            Ok(meta) if meta.uid() != user => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => missing = true,
            _ => return *known.get_or_init(|| true),
        }
    }
    missing || *known.get_or_init(|| false)
}

/// Whether this process has the user that owns one of the devices.
fn owned() -> bool {
    static OWNED: OnceLock<bool> = OnceLock::new();
    owns_one(&DEVICES, rustix::process::geteuid().as_raw(), &OWNED)
}

/// Refuse a host without one of the devices. Bubblewrap needs them all.
pub(super) fn check_present() -> Result<(), SandboxError> {
    // Without Bubblewrap the sandbox can't start, and that error is clearer.
    if !Path::new(launcher_path()).exists() {
        return Ok(());
    }
    present(&DEVICES)
}

fn present(files: &[&str]) -> Result<(), SandboxError> {
    match files.iter().find(|file| is_missing(file)) {
        None => Ok(()),
        Some(file) => Err(SandboxError::Setup {
            hint: SandboxHint::Unknown,
            message: format!("the build sandbox needs {file}, which does not exist"),
        }),
    }
}

/// Whether sandboxes need the mounts. Unit tests choose, so that they compare
/// the same commands whoever runs them.
pub(super) fn wanted() -> bool {
    #[cfg(test)]
    if let Some(wanted) = tests::WANTED.get() {
        return wanted;
    }
    owned()
}

/// `sandbox`, started so that it can't change the devices. `mappings` gets the
/// descriptors for that. A view for a closure or a network has the mounts
/// already.
pub(super) fn protect(
    sandbox: Command,
    mappings: &mut Vec<FdMapping>,
) -> Result<Command, SandboxError> {
    check_present()?;
    if View::is_in(mappings) {
        return Ok(sandbox);
    }
    if nodes::needed() {
        nodes::check()?;
        return Ok(nodes::inside(&sandbox));
    }
    let Some(view) = view()? else {
        return Ok(sandbox);
    };
    let program: Vec<&OsStr> = std::iter::once(sandbox.get_program())
        .chain(sandbox.get_args())
        .collect();
    let mut inside = View::command(&program, false);
    inside.env_clear();
    agent_bridle_fdguard::deny_inherited_fds(&mut inside);
    mappings.extend(view.mappings());
    Ok(inside)
}

/// Whether [protect] works here.
pub(super) fn check_host() -> Result<(), SandboxError> {
    if nodes::needed() {
        return nodes::check();
    }
    view().map(|_| ())
}

/// The namespaces to start a sandbox in that has no [View] of its own, or
/// none if the devices belong to somebody else.
fn view() -> Result<Option<View>, SandboxError> {
    // Without Bubblewrap the sandbox can't start, and that error is clearer.
    if !wanted() || !Path::new(launcher_path()).exists() {
        return Ok(None);
    }
    static PREPARED: OnceLock<View> = OnceLock::new();
    let view = keep(&PREPARED, || {
        let view = prepare()?;
        check(&view)?;
        Ok(view)
    })?;
    let view = view.try_clone();
    view.map(Some).map_err(|error| fail(&error.to_string()))
}

fn prepare() -> Result<View, SandboxError> {
    view::check_programs().map_err(|error| fail(&error))?;
    let holder = Holder::start(false, false).map_err(|error| refused(&error))?;
    mount(&holder)?;
    let nested = holder.check_nesting();
    nested
        .map_err(|error| fail(&error.to_string()))?
        .map_err(|error| refused(&error))?;
    View::of(&holder, false).map_err(|error| fail(&error.to_string()))
}

/// Mount the devices read-only in the namespace of `holder`.
pub(super) fn mount(holder: &Holder) -> Result<(), SandboxError> {
    check_present()?;
    let run = |options: &str, paths: &[&str]| {
        let output = holder
            .enter(view::MOUNT.path())
            .args(["-n", "-o", options])
            .args(paths)
            .output()
            .map_err(|error| fail(&error.to_string()))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(fail(&diagnostic(&stderr, "mount failed")))
    };
    let mounts = || {
        fs::read_to_string(holder.proc("mountinfo"))
            .map(|text| options(&text))
            .map_err(|error| fail(&error.to_string()))
    };
    for device in DEVICES {
        run("bind", &[device, device])?;
    }
    // The kernel refuses to drop options that the host has set.
    let before = mounts()?;
    for device in DEVICES {
        let kept = before.get(device).map_or("", String::as_str);
        let mut options = vec!["remount", "bind", "ro"];
        options.extend(
            kept.split(',')
                .filter(|option| !["", "rw"].contains(option)),
        );
        run(&options.join(","), &[device])?;
    }
    let after = mounts()?;
    match DEVICES.iter().find(|device| !is_read_only(&after, device)) {
        None => Ok(()),
        Some(device) => Err(fail(&format!("{device} is not read-only"))),
    }
}

/// The options of the last mount at each path, from text in the format of
/// proc_pid_mountinfo(5).
fn options(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split(' ').skip(4);
            Some((fields.next()?.to_owned(), fields.next()?.to_owned()))
        })
        .collect()
}

fn is_read_only(mounts: &BTreeMap<String, String>, path: &str) -> bool {
    mounts
        .get(path)
        .is_some_and(|options| options.split(',').any(|option| option == "ro"))
}

/// Ask a process in `view` for the mount of its standard input, and then a
/// sandbox there for its devices. Both print their mounts.
fn check(view: &View) -> Result<(), SandboxError> {
    const OUTSIDE: &str = r#"exec 3<&0
while read -r name value; do
  [ "$name" != mnt_id: ] || echo "$value"
done < /proc/self/fdinfo/3
exec 3<&-
echo
while read -r line; do echo "$line"; done < /proc/self/mountinfo
echo
exec "$@""#;
    const INSIDE: &str = r#"for file in /dev/*; do
  [ -L "$file" ] || [ -d "$file" ] || echo "$file"
done
echo
while read -r line; do echo "$line"; done < /proc/self/mountinfo"#;
    let shell = shell().ok_or_else(|| fail("this host has no shell"))?;
    let mut program = shell.to_vec();
    program.extend(["-c", OUTSIDE, "sh", super::launcher_path(), "--clearenv"]);
    let mut command = View::command(&program, false);
    command
        .env_clear()
        .args(["--ro-bind", "/", "/"])
        .args(ISOLATION)
        .arg("--")
        .args(shell)
        .args(["-c", INSIDE])
        .stdin(Stdio::null());
    let output = run(command, view)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(refused(&diagnostic(&stderr, "bwrap failed")));
    }
    match writable(&String::from_utf8_lossy(&output.stdout)) {
        None => Ok(()),
        Some(device) => Err(fail(&format!("{device} is not read-only"))),
    }
}

/// Run `command`, from [View::command], in `view`.
fn run(mut command: Command, view: &View) -> Result<std::process::Output, SandboxError> {
    agent_bridle_fdguard::deny_inherited_fds(&mut command);
    let view = view.try_clone().map_err(|error| fail(&error.to_string()))?;
    command
        .fd_mappings(view.mappings().collect())
        .map_err(|error| fail(&error.to_string()))?;
    command.output().map_err(SandboxError::Launch)
}

/// The first device in what [check] prints that has no read-only mount.
fn writable(text: &str) -> Option<String> {
    let parts: Vec<&str> = text.splitn(4, "\n\n").collect();
    let &[input, outside, devices, inside] = parts.as_slice() else {
        return Some("/dev".into());
    };
    let own = outside
        .lines()
        .find(|line| line.split(' ').next() == Some(input));
    if !own.is_some_and(|line| {
        options(line)
            .keys()
            .any(|path| is_read_only(&options(line), path))
    }) {
        return Some("the standard input".into());
    }
    // It always has this one.
    if !devices.lines().any(|device| device == DEVICES[0]) {
        return Some(DEVICES[0].into());
    }
    let mounts = options(inside);
    let open = devices
        .lines()
        .find(|device| !is_read_only(&mounts, device));
    open.map(String::from)
}

/// The hints are about hosts that refuse namespaces, so only a failure of
/// Bubblewrap gets one, see [refused].
pub(super) fn fail(reason: &str) -> SandboxError {
    SandboxError::Setup {
        hint: SandboxHint::Unknown,
        message: message(reason),
    }
}

pub(super) fn refused(reason: &str) -> SandboxError {
    let message = message(reason);
    SandboxError::Setup {
        hint: SandboxHint::for_failure(&message),
        message,
    }
}

fn message(reason: &str) -> String {
    format!("could not protect the device files: {reason}")
}

#[cfg(test)]
mod tests {
    use super::super::tests::{FORCED, shell_runs_in_fixtures, store_plan};
    use super::*;
    use std::cell::Cell;

    std::thread_local! {
        /// Whether sandboxes get the mounts, or None for what users get.
        pub(in super::super) static WANTED: Cell<Option<bool>> =
            const { Cell::new(Some(false)) };
    }

    /// Asks for the mode, owner and time that a file already has.
    const CHANGES: &str = r#"for file in /dev/null /dev/zero /dev/full /dev/random /dev/urandom /dev/tty /proc/self/fd/0; do
  chmod "$(stat -Lc %a "$file")" "$file"
  chown "$(stat -Lc %u "$file")" "$file"
  touch -cr "$file" "$file"
done 2>&1"#;

    fn sandbox(view: &View, script: &str) -> String {
        let mut command = View::command(&[launcher_path(), "--clearenv"], false);
        command
            .args(["--ro-bind", "/", "/"])
            .args(ISOLATION)
            .args(["--setenv", "LC_ALL", "C"])
            .args(["--", "/bin/sh", "-c", script])
            .stdin(Stdio::null());
        let output = run(command, view).unwrap();
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn the_owner_stays_open_while_a_device_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let user = rustix::process::geteuid().as_raw();
        let other = user + 1;
        let paths = ["a", "b"].map(|name| dir.path().join(name).to_str().unwrap().to_owned());
        let own = paths.each_ref().map(String::as_str);
        let create = |path: &str| fs::write(path, "").unwrap();

        // All are missing at first. Then they belong to this user, or don't.
        let [ours, not_ours] = [(); 2].map(|()| OnceLock::new());
        assert!(owns_one(&own, user, &ours) && owns_one(&own, other, &not_ours));
        assert_eq!((ours.get(), not_ours.get()), (None, None));
        let error = present(&own).unwrap_err().to_string();
        assert!(error.contains(own[0]), "{error}");
        create(own[0]);
        assert!(owns_one(&own, other, &not_ours));
        assert_eq!(not_ours.get(), None);
        let error = present(&own).unwrap_err().to_string();
        assert!(error.contains(own[1]), "{error}");
        create(own[1]);
        present(&own).unwrap();
        assert!(owns_one(&own, user, &ours) && !owns_one(&own, other, &not_ours));
        assert_eq!((ours.get(), not_ours.get()), (Some(&true), Some(&false)));

        // Only the one that will be ours is missing. If root runs this, the
        // first one is, too.
        fs::remove_file(own[0]).unwrap();
        let (files, late) = ([DEVICES[0], own[0]], OnceLock::new());
        assert!(owns_one(&files, user, &late));
        assert!(user == 0 || late.get().is_none());
        create(own[0]);
        assert!(owns_one(&files, user, &late));
        assert_eq!(late.get(), Some(&true));
    }

    #[test]
    fn a_device_that_cannot_be_read_counts_as_owned() {
        let dir = tempfile::tempdir().unwrap();
        let other = rustix::process::geteuid().as_raw() + 1;
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
        fs::write(path("file"), "").unwrap();
        std::os::unix::fs::symlink("loop", path("loop")).unwrap();
        for file in [path("loop"), path("file/below")] {
            assert!(owns_one(&[&file], other, &OnceLock::new()), "{file}");
            present(&[&file]).unwrap();
        }
    }

    #[test]
    fn a_failure_does_not_hide_the_success_of_another_thread() {
        let cell = OnceLock::new();
        assert_eq!(keep(&cell, || Err::<i32, _>("no")), Err("no"));
        let other = || {
            cell.set(1).unwrap();
            Err("no")
        };
        assert_eq!(keep(&cell, other), Ok(&1));
        assert_eq!(keep(&cell, || Err("not called")), Ok(&1));
    }

    #[test]
    fn devices_work_and_cannot_be_changed() {
        if crate::check_sandbox().is_err()
            || view::check_programs().is_err()
            || !shell_runs_in_fixtures()
        {
            return;
        }
        let view = prepare().unwrap();
        check(&view).unwrap();
        let text = sandbox(&view, CHANGES);
        let refused = text.matches("Read-only file system").count();
        assert_eq!((refused, text.lines().count()), (21, 21), "{text}");
        // Also for a program that makes a namespace of its own, if it can.
        let nested = "unshare -Ur true 2>/dev/null || { echo none; exit; }
            unshare -Urm sh -c 'mount -o remount,bind,rw /dev/null; umount /dev/null
            chmod 666 /dev/null' 2>&1";
        let text = sandbox(&view, nested);
        assert!(
            text == "none\n" || text.contains("Read-only file system"),
            "{text}"
        );
        let used = "echo x > /dev/null && echo x > /dev/zero && : <> /dev/null
            echo x 2>/dev/null > /dev/full || echo full
            for file in zero full random urandom; do head -c 3 /dev/$file | wc -c; done
            cat /dev/null; cat; ls -l /dev/null | cut -c 1-10";
        assert_eq!(sandbox(&view, used), "full\n3\n3\n3\n3\ncrw-rw-rw-\n");
    }

    #[test]
    fn builds_of_every_size_get_the_mounts() {
        if crate::check_sandbox().is_err()
            || view::check_programs().is_err()
            || !shell_runs_in_fixtures()
        {
            return;
        }
        WANTED.set(None);
        assert_eq!(view().unwrap().is_some(), owned());
        for wanted in [false, true] {
            WANTED.set(Some(wanted));
            for large in [false, true] {
                FORCED.set(Some(large));
                let root = tempfile::tempdir().unwrap();
                let mut plan = store_plan("unused");
                plan.closure.clear();
                plan.sandbox_paths = ["/usr", "/bin", "/lib", "/lib64"]
                    .into_iter()
                    .filter(|path| Path::new(path).exists())
                    .map(|path| (path.into(), path.into()))
                    .collect();
                plan.builder = "/bin/sh".into();
                plan.args = vec!["-c".into(), CHANGES.into()];
                plan.env = [("PATH", "/usr/bin:/bin"), ("LC_ALL", "C")]
                    .map(|(name, value)| (name.to_owned(), value.to_owned()))
                    .into();
                let [store, build, etc] = ["store", "build", "etc"].map(|dir| {
                    let dir = root.path().join(dir);
                    fs::create_dir(&dir).unwrap();
                    dir
                });
                crate::StorePlan::write_etc(&etc).unwrap();
                let mut command = plan.isolate(&store, &build, &etc).unwrap();
                let output = command.stdin(Stdio::null()).output().unwrap();
                let text = String::from_utf8(output.stdout).unwrap();
                let refused = text.matches("Read-only file system").count();
                assert_eq!(refused, if wanted { 21 } else { 0 }, "{large}: {text}");
            }
        }
    }

    #[test]
    fn every_device_needs_a_read_only_mount() {
        let mount = |id: u32, path: &str, options: &str| {
            format!("{id} 80 0:5 /x {path} {options},nosuid - tmpfs tmpfs rw\n")
        };
        let text = |input: &str, null: &str, tty: &str| {
            format!(
                "90\n\n{}{}\n/dev/null\n/dev/tty\n\n{}{}",
                mount(89, "/", "rw"),
                mount(90, "/dev/null", input),
                mount(91, "/dev/null", null),
                mount(92, "/dev/tty", tty),
            )
        };
        assert_eq!(writable(&text("ro", "ro", "ro")), None);
        for (text, expected) in [
            (text("rw", "ro", "ro"), "the standard input"),
            (text("ro", "rw", "ro"), "/dev/null"),
            (text("ro", "ro", "rw"), "/dev/tty"),
            (String::new(), "/dev"),
        ] {
            assert_eq!(writable(&text).as_deref(), Some(expected));
        }
    }
}
