//! Mounts kernel settings read-only in the sandbox.
//!
//! A new `/proc` holds more than processes: `/proc/sys` and some other entries
//! are settings of the kernel. Who may change most of them depends on the user
//! alone, not on capabilities, and that user is still the same one inside a
//! user namespace. Where it matters, this adds the host's own entries
//! read-only on top. The entries of processes stay as they are, since programs
//! write there to name a thread or to make a user namespace. A namespace that
//! a program makes itself inherits the mounts and can't change them, and the
//! kernel then refuses it another `/proc` too.

use super::{ISOLATION, SandboxError, SandboxHint, diagnostic, launcher_path, shell};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// The options for every sandbox, after those that mount `/proc`. None for a
/// user who may not change the kernel's settings anyway.
pub(super) fn options() -> &'static [OsString] {
    static OPTIONS: OnceLock<Vec<OsString>> = OnceLock::new();
    OPTIONS.get_or_init(|| {
        if owns_settings() {
            // Without these, [check] refuses the sandbox.
            mounts().unwrap_or_default()
        } else {
            Vec::new()
        }
    })
}

/// Before the first program starts in a sandbox with [options], make sure that
/// they work here. A good result holds for the whole process.
pub(super) fn check() -> Result<(), SandboxError> {
    static CHECKED: OnceLock<()> = OnceLock::new();
    if CHECKED.get().is_some() || !owns_settings() {
        return Ok(());
    }
    // Unit tests also assemble commands on a host where none can start.
    #[cfg(test)]
    if !Path::new(launcher_path()).exists() {
        return Ok(());
    }
    check_with(options())?;
    let _ = CHECKED.set(());
    Ok(())
}

/// Whether this process has the user that owns the kernel's settings: root,
/// but not one that a user namespace maps to another user. If this can't tell,
/// the answer is yes.
fn owns_settings() -> bool {
    fs::metadata("/proc/sys/kernel").map_or(true, |meta| {
        meta.uid() == rustix::process::geteuid().as_raw()
    })
}

/// A mount for each entry of `/proc` that is not about a process, also for
/// those that nobody may write to: the owner can change that.
fn mounts() -> io::Result<Vec<OsString>> {
    let mut options = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        if is_process(&entry.file_name().to_string_lossy()) {
            continue;
        }
        // The links lead to entries of processes.
        if !entry.file_type()?.is_symlink() {
            let path = entry.path().into_os_string();
            options.extend(["--ro-bind".into(), path.clone(), path]);
        }
    }
    Ok(options)
}

fn is_process(name: &str) -> bool {
    name.starts_with(|first: char| first.is_ascii_digit())
}

/// Ask a sandbox with `options` what it has mounted.
fn check_with(options: &[OsString]) -> Result<(), SandboxError> {
    const SCRIPT: &str = r#"for entry in /proc/*; do
  [ -L "$entry" ] || echo "$entry"
done
echo
while read -r line; do echo "$line"; done < /proc/self/mountinfo"#;
    let fail = |reason: &str| {
        let message = format!("could not mount kernel settings read-only: {reason}");
        SandboxError::Setup {
            hint: SandboxHint::for_failure(&message),
            message,
        }
    };
    let shell = shell().ok_or_else(|| fail("this host has no shell"))?;
    let mut command = Command::new(launcher_path());
    command
        .env_clear()
        // Before the options that mount /proc on top.
        .args(["--ro-bind", "/", "/"])
        .args(ISOLATION)
        .args(options)
        .arg("--")
        .args(shell)
        .args(["-c", SCRIPT])
        .stdin(Stdio::null());
    agent_bridle_fdguard::deny_inherited_fds(&mut command);
    let output = command.output().map_err(SandboxError::Launch)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(fail(&diagnostic(&stderr, "bwrap failed")));
    }
    match writable(&String::from_utf8_lossy(&output.stdout)) {
        None => Ok(()),
        Some(entry) => Err(fail(&format!("{entry} is not read-only"))),
    }
}

/// The first of the listed entries that no read-only mount covers, or a
/// writable mount below one. `text` has the entries, an empty line, and the
/// mounts in the format of proc_pid_mountinfo(5).
fn writable(text: &str) -> Option<String> {
    let Some((entries, mounts)) = text.split_once("\n\n") else {
        return Some("/proc".into());
    };
    let mut read_only = BTreeSet::new();
    let mut last = Vec::new();
    for mount in mounts.lines() {
        let mut fields = mount.split(' ').skip(4);
        let (Some(path), Some(options)) = (fields.next(), fields.next()) else {
            continue;
        };
        last.push((path, options.split(',').any(|option| option == "ro")));
    }
    // A later mount hides an earlier one at the same path.
    for (path, ro) in &last {
        if *ro {
            read_only.insert(*path);
        } else {
            read_only.remove(path);
        }
    }
    let entries: Vec<&str> = entries
        .lines()
        .filter(|entry| !is_process(entry.trim_start_matches("/proc/")))
        .collect();
    // It always has this one.
    if !entries.contains(&"/proc/sys") {
        return Some("/proc".into());
    }
    let open = entries.iter().find(|entry| !read_only.contains(**entry));
    let below = |path: &str| {
        entries
            .iter()
            .any(|entry| Path::new(path).starts_with(entry))
    };
    open.copied()
        .or_else(|| {
            last.iter()
                .map(|(path, _)| *path)
                .find(|path| below(path) && !read_only.contains(path))
        })
        .map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_read_only_with_these_mounts() {
        if crate::check_sandbox().is_err() {
            return;
        }
        let mounts = mounts().unwrap();
        for path in ["/proc/sys", "/proc/sysrq-trigger", "/proc/cpuinfo"] {
            let exists = Path::new(path).exists();
            assert_eq!(mounts.iter().any(|option| option == path), exists, "{path}");
        }
        check_with(&mounts).unwrap();
        // The check notices what is missing.
        let error = check_with(&[]).unwrap_err().to_string();
        assert!(error.contains("is not read-only"), "{error}");
        for missing in ["/proc/sys", "/proc/cpuinfo"] {
            let rest: Vec<OsString> = mounts
                .chunks(3)
                .filter(|mount| mount[1] != missing)
                .flatten()
                .cloned()
                .collect();
            let error = check_with(&rest).unwrap_err().to_string();
            let expected = format!("{missing} is not read-only");
            assert!(error.contains(&expected), "{error}");
        }
    }

    #[test]
    fn processes_keep_their_writable_entries() {
        if crate::check_sandbox().is_err() {
            return;
        }
        let output = Command::new(launcher_path())
            .args(["--ro-bind", "/", "/"])
            .args(ISOLATION)
            .args(mounts().unwrap())
            .args(["--", "/bin/sh", "-c", "echo name > /proc/self/comm"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    #[test]
    fn only_the_owner_of_the_settings_gets_the_mounts() {
        assert_eq!(options().is_empty(), !owns_settings());
    }

    #[test]
    fn every_listed_entry_needs_a_read_only_mount() {
        let mount = |path: &str, options: &str| {
            format!("90 80 0:50 / {path} {options},nosuid,relatime - proc proc rw\n")
        };
        let text = |mounts: &[String]| {
            format!(
                "/proc/1\n/proc/sys\n/proc/mtrr\n\n{}{}",
                mount("/proc", "rw"),
                mounts.concat()
            )
        };
        let sys = mount("/proc/sys", "ro");
        let mtrr = mount("/proc/mtrr", "ro");
        let both = [sys.clone(), mtrr.clone()];
        assert_eq!(writable(&text(&both)), None);
        for (mounts, expected) in [
            (vec![sys.clone()], "/proc/mtrr"),
            (vec![mount("/proc/sys", "rw"), mtrr.clone()], "/proc/sys"),
            (
                vec![sys.clone(), mtrr.clone(), mount("/proc/sys", "rw")],
                "/proc/sys",
            ),
            (
                vec![sys, mtrr, mount("/proc/sys/fs/binfmt_misc", "rw")],
                "/proc/sys/fs/binfmt_misc",
            ),
        ] {
            assert_eq!(writable(&text(&mounts)).as_deref(), Some(expected));
        }
        for text in ["", "/proc/sys\n", "\n\n", "/proc/mtrr\n\n"] {
            assert_eq!(writable(text).as_deref(), Some("/proc"), "{text:?}");
        }
    }
}
