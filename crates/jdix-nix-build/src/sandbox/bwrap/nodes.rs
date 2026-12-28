//! Device files of jdix's own, for a host without the programs that
//! [devices] needs.
//!
//! Some small container images have neither `nsenter` nor `mount`. If jdix may
//! make device files there, as root usually can in a container, it makes the
//! same devices once more and every sandbox gets those instead of the host's.
//! They belong to another user, so a program can use them and not change them,
//! as with the host's own files where jdix doesn't run as root.

use super::view::{INSTALL, MOUNT, NSENTER, check_programs};
use super::watch::become_program;
use super::{ISOLATION, SandboxError, SandboxHint, devices, diagnostic, launcher_path, shell};
use rustix::fs::{CWD, FileType, Mode, RenameFlags, mknodat, renameat_with};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// Only root can write to `/dev`, and it always allows devices. Every process
/// of jdix there uses the same directory. It stays, usually as long as the
/// container: Bubblewrap needs the paths for each sandbox.
const DIRECTORY: &str = "/dev/jdix-devices";

/// The user `nobody`. No sandbox maps it.
const OWNER: u32 = 65534;

/// Whether sandboxes get these files, since the host's need protection and
/// the programs for it are missing. The first look for those counts for the
/// whole process, so that all parts of a sandbox agree.
pub(super) fn needed() -> bool {
    static MISSING: OnceLock<bool> = OnceLock::new();
    devices::wanted() && *MISSING.get_or_init(|| check_programs().is_err())
}

/// The options for every sandbox, after those that mount `/dev`. If the files
/// can't be made, Bubblewrap doesn't start with these, and [check] says why.
pub(super) fn options() -> &'static [OsString] {
    static OPTIONS: OnceLock<Vec<OsString>> = OnceLock::new();
    if !needed() {
        return &[];
    }
    let _ = prepared();
    OPTIONS.get_or_init(|| mounts(Path::new(DIRECTORY)))
}

fn prepared() -> io::Result<()> {
    static PREPARED: OnceLock<()> = OnceLock::new();
    devices::keep(&PREPARED, || prepare(Path::new(DIRECTORY))).copied()
}

/// Make sure that the files are there if sandboxes need them. A sandbox
/// without them doesn't start, and its own error doesn't say why.
pub(super) fn check_files() -> Result<(), SandboxError> {
    // Without Bubblewrap the sandbox can't start, and that error is clearer.
    if !needed() || !Path::new(launcher_path()).exists() {
        return Ok(());
    }
    prepared().map_err(|error| SandboxError::Setup {
        hint: SandboxHint::Unknown,
        message: format!(
            "{INSTALL}. A user who owns the device files, such as root, needs {} and {} to \
             protect them{}, and jdix can't use device files of its own: {error}",
            NSENTER.path(),
            MOUNT.path(),
            jdix_core::host_program::refusals(&[NSENTER, MOUNT])
        ),
    })
}

/// Before the first program starts in a sandbox with [options], make sure that
/// they work here. A good result holds for the whole process.
pub(super) fn check() -> Result<(), SandboxError> {
    static CHECKED: OnceLock<()> = OnceLock::new();
    if !Path::new(launcher_path()).exists() {
        return Ok(());
    }
    devices::keep(&CHECKED, || {
        check_files()?;
        check_with(options(), Path::new(DIRECTORY))
    })
    .copied()
}

/// Make the files in `directory`, unless they are there. Others there are
/// replaced: a container that gets all devices of its host gets copies of
/// these too, in a directory with another mode.
fn prepare(directory: &Path) -> io::Result<()> {
    let exists = directory.symlink_metadata().is_ok();
    if exists && verify(directory).is_ok() {
        return Ok(());
    }
    let parent = directory.parent().unwrap_or(directory);
    let new = tempfile::Builder::new()
        .prefix(".jdix-devices-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
        .map_err(|error| cannot("make a directory in", parent, &error))?;
    for device in devices::DEVICES {
        let path = new.path().join(name(device));
        let kind = FileType::CharacterDevice;
        mknodat(CWD, &path, kind, Mode::empty(), number(device)?)
            .map_err(|error| cannot("make the device", &path, &error))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666))
            .map_err(|error| cannot("set the mode of", &path, &error))?;
        std::os::unix::fs::lchown(&path, Some(OWNER), Some(OWNER))
            .map_err(|error| cannot("change the owner of", &path, &error))?;
    }
    if exists {
        replace(directory, new)?;
    } else if fs::rename(new.path(), directory).is_ok() {
        let _ = new.keep();
    }
    // If another process was faster, its files count.
    verify(directory)
}

/// Put `new` in the place of `old`, which so exists at every moment. Only
/// files with the names of the devices are ever removed.
fn replace(old: &Path, new: tempfile::TempDir) -> io::Result<()> {
    let known = |name: &OsStr| {
        devices::DEVICES
            .iter()
            .any(|device| name == self::name(device))
    };
    let foreign = || cannot("replace", old, &"it isn't from jdix, so remove it");
    if !old.symlink_metadata()?.is_dir() {
        return Err(foreign());
    }
    for entry in fs::read_dir(old).map_err(|error| cannot("read", old, &error))? {
        let entry = entry?;
        if !known(&entry.file_name()) || entry.file_type()?.is_dir() {
            return Err(foreign());
        }
    }
    renameat_with(CWD, new.path(), CWD, old, RenameFlags::EXCHANGE)
        .map_err(|error| cannot("replace", old, &error))?;
    // This now holds the old files. A mount among them can't be removed.
    let rest = new.keep();
    for device in devices::DEVICES {
        let _ = fs::remove_file(rest.join(name(device)));
    }
    let _ = fs::remove_dir(rest);
    Ok(())
}

fn cannot(what: &str, path: &Path, error: &dyn std::fmt::Display) -> io::Error {
    io::Error::other(format!("can't {what} {}: {error}", path.display()))
}

fn name(device: &str) -> &str {
    device.trim_start_matches("/dev/")
}

fn number(device: &str) -> io::Result<u64> {
    let path = Path::new(device);
    let meta = fs::metadata(path).map_err(|error| cannot("read", path, &error))?;
    if meta.file_type().is_char_device() {
        return Ok(meta.rdev());
    }
    Err(io::Error::other(format!("{device} is no device")))
}

/// Whether `directory` holds what [prepare] makes, and only its user can enter.
fn verify(directory: &Path) -> io::Result<()> {
    let user = rustix::process::geteuid().as_raw();
    let read = |path: &Path| {
        path.symlink_metadata()
            .map_err(|error| cannot("read", path, &error))
    };
    let own = read(directory)?;
    let mut good = own.is_dir() && own.uid() == user && own.mode() & 0o777 == 0o700;
    for device in devices::DEVICES {
        let meta = read(&directory.join(name(device)))?;
        good &= meta.file_type().is_char_device()
            && meta.rdev() == number(device)?
            && meta.uid() == OWNER
            && meta.uid() != user
            && meta.mode() & 0o7777 == 0o666;
    }
    if good {
        return Ok(());
    }
    Err(cannot("use", directory, &"it is not as jdix makes it"))
}

fn mounts(directory: &Path) -> Vec<OsString> {
    devices::DEVICES
        .iter()
        .flat_map(|device| {
            let own = directory.join(name(device)).into_os_string();
            ["--dev-bind".into(), own, device.into()]
        })
        .collect()
}

/// `sandbox`, with these files also for standard streams that are the host's
/// `/dev/null`.
pub(super) fn inside(sandbox: &Command) -> Command {
    inside_with(sandbox, Path::new(DIRECTORY))
}

fn inside_with(sandbox: &Command, directory: &Path) -> Command {
    // Without a shell, [check] fails before this is started.
    let shell = shell().unwrap_or(super::SHELLS[0]);
    let mut command = Command::new(shell[0]);
    let null = directory.join("null");
    command
        .env_clear()
        .args(&shell[1..])
        .arg("-c")
        .arg(devices::reopen("\"$0\"") + &become_program(""))
        .arg(null)
        .arg(sandbox.get_program())
        .args(sandbox.get_args());
    agent_bridle_fdguard::deny_inherited_fds(&mut command);
    command
}

/// Ask a sandbox with `options` for its devices, its standard input and its
/// mounts.
fn check_with(options: &[OsString], directory: &Path) -> Result<(), SandboxError> {
    const SCRIPT: &str = r#"[ /proc/self/fd/0 -ef /dev/null ] && echo input
for file in /dev/*; do
  [ -L "$file" ] || [ -d "$file" ] || echo "$file"
done
echo
while read -r line; do echo "$line"; done < /proc/self/mountinfo"#;
    let shell = shell().ok_or_else(|| devices::fail("this host has no shell"))?;
    let mut sandbox = Command::new(launcher_path());
    sandbox
        .args(["--ro-bind", "/", "/"])
        .args(ISOLATION)
        .args(options)
        .arg("--")
        .args(shell)
        .args(["-c", SCRIPT]);
    let output = inside_with(&sandbox, directory)
        .stdin(Stdio::null())
        .output()
        .map_err(SandboxError::Launch)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(devices::refused(&diagnostic(&stderr, "bwrap failed")));
    }
    let directory = directory.file_name().unwrap_or_default();
    match foreign(&String::from_utf8_lossy(&output.stdout), directory) {
        None => Ok(()),
        Some(device) => Err(devices::fail(&format!("{device} is the host's"))),
    }
}

/// The first device in what [check_with] prints that is not from `directory`.
fn foreign(text: &str, directory: &OsStr) -> Option<String> {
    let Some((found, mounts)) = text.split_once("\n\n") else {
        return Some("/dev".into());
    };
    let Some(found) = found.strip_prefix("input\n") else {
        return Some("the standard input".into());
    };
    // It always has this one.
    if !found.lines().any(|device| device == devices::DEVICES[0]) {
        return Some(devices::DEVICES[0].into());
    }
    let own = |device: &&str| {
        // The last mount there, with what it shows, see proc_pid_mountinfo(5).
        let shown = mounts.lines().rev().find_map(|line| {
            let mut fields = line.split(' ').skip(3);
            let shown = fields.next()?;
            (fields.next()? == *device).then_some(shown)
        });
        shown.is_some_and(|shown| {
            Path::new(shown).ends_with(Path::new(directory).join(name(device)))
        })
    };
    found.lines().find(|device| !own(device)).map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_devices_work_and_cannot_be_changed() {
        if crate::check_sandbox().is_err() {
            return;
        }
        let required = std::env::var_os("JDIX_TEST_REQUIRE_SETUP").is_some();
        let parent = match tempfile::tempdir_in("/dev") {
            Ok(parent) => parent,
            Err(err) => {
                // Only root can make files there.
                let root = rustix::process::geteuid().is_root();
                assert!(!(required && root), "root cannot write to /dev: {err}");
                return;
            }
        };
        let directory = parent.path().join("own");
        if prepare(&directory).is_err() {
            // Not every root may make devices, and a failure leaves nothing.
            assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 0);
            assert!(!required, "root may not make devices here");
            return;
        }
        // They are found again.
        prepare(&directory).unwrap();
        let options = mounts(&directory);
        check_with(&options, &directory).unwrap();
        assert!(check_with(&[], &directory).is_err());

        let run = |script: &str| {
            let mut sandbox = Command::new(launcher_path());
            sandbox
                .args(["--clearenv", "--ro-bind", "/", "/"])
                .args(ISOLATION)
                .args(&options)
                .args(["--setenv", "LC_ALL", "C"])
                .args(["--", "/bin/sh", "-c", script]);
            let mut command = inside_with(&sandbox, &directory);
            let output = command.stdin(Stdio::null()).output().unwrap();
            String::from_utf8(output.stdout).unwrap()
        };
        let text = run(
            "for file in /dev/null /dev/zero /dev/full /dev/random /dev/urandom /dev/tty /proc/self/fd/0; do
              chmod 666 $file || echo refused
              chown 1000 $file || echo refused
              touch -d '2020-01-01 00:00' $file || echo refused
            done 2>/dev/null",
        );
        assert_eq!(text, "refused\n".repeat(21));
        let used = "echo x > /dev/null && echo x > /dev/zero && : <> /dev/null
            echo x 2>/dev/null > /dev/full || echo full
            for file in zero full random urandom; do head -c 3 /dev/$file | wc -c; done
            cat /dev/null; cat; ls -l /dev/null | cut -c 1-10";
        assert_eq!(run(used), "full\n3\n3\n3\n3\ncrw-rw-rw-\n");

        // What isn't as it should be is replaced, also in the state that a
        // container gets from its host.
        let mode = |path: &Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        let elsewhere = parent.path().join("elsewhere");
        fs::write(&elsewhere, "kept").unwrap();
        let tty = directory.join("tty");
        let spoil: [&dyn Fn(); 4] = [
            &|| mode(&directory, 0o755),
            &|| mode(&tty, 0o600),
            &|| fs::remove_file(&tty).unwrap(),
            &|| {
                fs::remove_file(&tty).unwrap();
                std::os::unix::fs::symlink(&elsewhere, &tty).unwrap();
            },
        ];
        for spoil in spoil {
            spoil();
            assert!(verify(&directory).is_err());
            prepare(&directory).unwrap();
            verify(&directory).unwrap();
            assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 2);
        }
        assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "kept");

        // But nothing that jdix can't have made.
        fs::write(directory.join("other"), "kept").unwrap();
        mode(&directory, 0o755);
        let error = prepare(&directory).unwrap_err().to_string();
        assert!(error.contains(directory.to_str().unwrap()), "{error}");
        assert!(directory.join("other").exists());
        let link = parent.path().join("link");
        std::os::unix::fs::symlink(&directory, &link).unwrap();
        assert!(prepare(&link).is_err());
        assert!(link.is_symlink());
    }

    #[test]
    fn every_device_needs_a_file_of_its_own() {
        let mount = |shown: &str, path: &str| format!("9 8 0:5 {shown} {path} rw - tmpfs t rw\n");
        let text = |input: &str, null: &str, tty: &str| {
            format!(
                "{input}/dev/null\n/dev/tty\n\n{}{}{}",
                mount("/own/null", "/dev/null"),
                mount(null, "/dev/null"),
                mount(tty, "/dev/tty"),
            )
        };
        let foreign = |text: &str| foreign(text, OsStr::new("own"));
        assert_eq!(foreign(&text("input\n", "/own/null", "/own/tty")), None);
        for (text, expected) in [
            (text("", "/own/null", "/own/tty"), "the standard input"),
            (text("input\n", "/null", "/own/tty"), "/dev/null"),
            (text("input\n", "/own/null", "/tty"), "/dev/tty"),
            (text("input\n", "/own/null", "/own/null"), "/dev/tty"),
            ("input\n/dev/tty\n\n".into(), "/dev/null"),
            (String::new(), "/dev"),
        ] {
            assert_eq!(foreign(&text).as_deref(), Some(expected));
        }
    }
}
