use crate::NixRuntime;
use std::io;
use std::path::Path;
#[cfg(unix)]
use std::process::Command;

#[cfg(target_os = "linux")]
pub(super) fn evaluate(
    runtime: &NixRuntime,
    source: &Path,
    system: &str,
    package: &str,
    recursive: bool,
) -> io::Result<Vec<u8>> {
    let mut command = Command::new(jdix_core::host_program::BUBBLEWRAP.path());
    command.args(["--die-with-parent", "--unshare-all", "--new-session"]);
    for dir in ["/usr", "/bin", "/lib", "/lib64"] {
        command.args(["--ro-bind-try", dir, dir]);
    }
    if let Some(store) = &runtime.runtime_store {
        command.arg("--ro-bind").arg(store).arg("/nix/store");
    } else {
        command.args(["--ro-bind-try", "/nix/store", "/nix/store"]);
    }
    command
        .args(["--dev", "/dev", "--proc", "/proc", "--tmpfs", "/work"])
        .arg("--ro-bind")
        .arg(source)
        .arg("/source")
        .arg("--ro-bind")
        .arg(&runtime.executable)
        .arg("/runtime/nix")
        .args(["--chdir", "/source", "--", "/runtime/nix"]);
    crate::run_nix(command, Path::new("/work"), system, package, recursive)
}

#[cfg(target_os = "macos")]
pub(super) fn evaluate(
    runtime: &NixRuntime,
    source: &Path,
    system: &str,
    package: &str,
    recursive: bool,
) -> io::Result<Vec<u8>> {
    use std::os::unix::fs::PermissionsExt;

    let scratch = tempfile::Builder::new()
        .prefix("mise-pkg-nix-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/private/tmp")?;
    let work = scratch.path();
    if work.starts_with(source) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "source contains the temporary store",
        ));
    }
    // Capture ownership before Nix can populate the store. No filesystem
    // lookup is needed to hand the job to cleanup after a timeout.
    let job = cleanup::Job::new(scratch)?;
    let work = job.path.as_path();
    let mut command = Command::new("/usr/bin/sandbox-exec");
    command
        .current_dir(source)
        .arg("-D")
        .arg(format!("WORK={}", work.display()))
        .arg("-p")
        .arg(
            r##"
            (version 1)
            (allow default)
            (deny network*)
            (deny file-write*)
            (allow file-write* (subpath (param "WORK")) (literal "/dev/null"))
            ; The rules of builds about other processes.
            (deny process-info* signal mach-priv-task-port system-sched)
            (allow process-info* signal mach-priv-task-port system-sched
                (target same-sandbox))
            (deny mach-lookup (global-name "com.apple.sysmond"))
            (deny sysctl-read (sysctl-name-prefix "kern.proc"))
            (deny sysctl-read (sysctl-name-regex #"^net\..*pcb"))
            (deny iokit-get-properties (iokit-property "IOUserClientCreator"))
        "##,
        )
        .arg(&runtime.executable);
    let result = crate::run_nix(command, work, system, package, recursive);
    if matches!(&result, Err(error) if error.kind() == io::ErrorKind::TimedOut) {
        runtime.cleanup.schedule(job)?;
    } else {
        runtime.cleanup.remove(job)?;
    }
    result
}

#[cfg(any(target_os = "macos", all(test, unix)))]
mod cleanup {
    use super::remove_scratch;
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::thread::{Builder, JoinHandle};

    pub(super) struct Job {
        pub(super) path: PathBuf,
        identity: (u64, u64),
        worker: Option<JoinHandle<io::Result<()>>>,
    }

    impl Job {
        pub(super) fn new(scratch: tempfile::TempDir) -> io::Result<Self> {
            let metadata = scratch.path().symlink_metadata()?;
            Ok(Self {
                path: scratch.keep(),
                identity: (metadata.dev(), metadata.ino()),
                worker: None,
            })
        }

        fn worker_succeeded(&mut self) -> bool {
            self.worker
                .take()
                .is_some_and(|task| matches!(task.join(), Ok(Ok(()))))
        }

        fn finish(&mut self) -> io::Result<()> {
            if self.worker_succeeded() {
                return Ok(());
            }
            // Synchronous cleanup, a worker failure, or an explicit retry.
            remove_scratch(&self.path, self.identity).map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("cannot clean {}: {err}", self.path.display()),
                )
            })
        }
    }

    #[derive(Default)]
    pub(crate) struct Cleanup(Mutex<Vec<Job>>);

    impl Cleanup {
        pub(super) fn schedule(&self, mut job: Job) -> io::Result<()> {
            // Keep the path in the job even if the OS cannot create a worker.
            let path = job.path.clone();
            let identity = job.identity;
            match Builder::new().spawn(move || remove_scratch(&path, identity)) {
                Ok(worker) => {
                    job.worker = Some(worker);
                    let mut jobs = self.0.lock().unwrap();
                    jobs.retain_mut(|pending| {
                        !pending.worker.as_ref().is_some_and(JoinHandle::is_finished)
                            || !pending.worker_succeeded()
                    });
                    jobs.push(job);
                    Ok(())
                }
                Err(_) => self.remove(job),
            }
        }

        pub(super) fn remove(&self, mut job: Job) -> io::Result<()> {
            if let Err(error) = job.finish() {
                self.0.lock().unwrap().push(job);
                return Err(error);
            }
            Ok(())
        }

        pub(crate) fn finish(&mut self) -> io::Result<()> {
            let mut failures = Vec::new();
            self.0
                .get_mut()
                .unwrap()
                .retain_mut(|job| match job.finish() {
                    Ok(()) => false,
                    Err(error) => {
                        failures.push(error);
                        true
                    }
                });
            match failures.len() {
                0 => Ok(()),
                1 => Err(failures.remove(0)),
                _ => {
                    let messages = failures.iter().map(ToString::to_string).collect::<Vec<_>>();
                    Err(io::Error::other(messages.join("\n")))
                }
            }
        }
    }

    #[test]
    fn retains_failed_cleanup_without_removing_a_replacement_directory() {
        use std::fs;

        let parent = tempfile::tempdir().unwrap();
        let mut cleanup = Cleanup::default();
        let mut replacements = Vec::new();
        for name in ["first", "second"] {
            let scratch = tempfile::tempdir_in(parent.path()).unwrap();
            let job = Job::new(scratch).unwrap();
            let path = job.path.clone();
            let original = parent.path().join(name);
            fs::rename(&path, &original).unwrap();
            fs::create_dir(&path).unwrap();
            cleanup.remove(job).unwrap_err();
            replacements.push((path, original));
        }
        let report = cleanup.finish().unwrap_err().to_string();
        for (path, original) in &replacements {
            assert!(report.contains(path.to_str().unwrap()));
            fs::remove_dir(path).unwrap();
            fs::rename(original, path).unwrap();
        }
        cleanup.finish().unwrap();
        assert!(replacements.iter().all(|(path, _)| !path.exists()));
    }

    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = self.finish();
        }
    }
}

#[cfg(any(target_os = "macos", all(test, unix)))]
pub(super) use cleanup::Cleanup;

// Nix makes store directories read-only, so TempDir's default cleanup can
// silently leave source files behind. Never follow symlinks in the snapshot.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn remove_scratch(scratch: &Path, identity: (u64, u64)) -> io::Result<()> {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    match scratch.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
        Ok(meta) if !meta.is_dir() || (meta.dev(), meta.ino()) != identity => {
            return Err(io::Error::other("invalid scratch directory"));
        }
        Ok(_) => {}
    }
    let mut directories = vec![scratch.to_owned()];
    while let Some(dir) = directories.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o700))?;
                directories.push(entry.path());
            }
        }
    }
    fs::remove_dir_all(scratch)
}

#[cfg(all(test, unix))]
#[test]
fn removes_read_only_store_without_changing_symlink_targets() {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    let scratch = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let permissions = external.path().metadata().unwrap().permissions();
    let store = scratch.path().join("store");
    fs::create_dir(&store).unwrap();
    fs::write(store.join("source"), "private").unwrap();
    symlink(external.path(), store.join("link")).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o555)).unwrap();
    let mut cleanup = Cleanup::default();
    cleanup
        .schedule(cleanup::Job::new(scratch).unwrap())
        .unwrap();
    cleanup
        .remove(cleanup::Job::new(tempfile::tempdir().unwrap()).unwrap())
        .unwrap();
    cleanup.finish().unwrap();
    drop(cleanup);
    assert!(!store.exists());
    assert_eq!(
        external.path().metadata().unwrap().permissions(),
        permissions
    );
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn evaluate(_: &NixRuntime, _: &Path, _: &str, _: &str, _: bool) -> io::Result<Vec<u8>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Nix evaluation requires a network sandbox",
    ))
}
