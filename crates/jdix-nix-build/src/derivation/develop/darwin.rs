//! Seatbelt has no bind mounts. Relocate only the validated input closure
//! before launching its shell, keeping the writable directory separate.

mod snapshot;

use self::snapshot::Snapshot;
use super::environment::{self, DevEnvironment, DevShellOutput};
use super::output::{self, Errors};
use super::reuse::environment_value;
use super::{DevShellPlan, ENTER, LEAVE, RUN_SETUP};
use crate::derivation::store::{private_dir, relocation_trees, remove_tree, store_name};
use crate::derivation::{physical, rewrite};
use crate::{BuildError, BuildError::Invalid, SandboxError, check_sandbox, paths, sandbox};
use jdix_relocate::{Report, SharedObjects};
use jdix_store::source::LargeSource;
use jdix_store::system;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Before a command, end `PATH` with the directory of the shell's own Bash
/// when it holds an `sh` program, as nixpkgs' Bash does, so `sh` is found in
/// a shell without a stdenv. The directory is an input the sandbox already
/// allows. The host's `/bin/sh` stays out of reach. A `PATH` that setup made
/// readonly stays as it is. The directory cannot contain a colon, which
/// `PATH` would split, because relocation refuses such a prefix.
const OWN_SH: &str = r#"
if [[ -f $mise_dev_shell/sh && -x $mise_dev_shell/sh ]] && (PATH=${PATH-}) 2>/dev/null; then
    export PATH="${PATH:+$PATH:}$mise_dev_shell" || exit 125
fi
"#;

/// The directory for [OWN_SH], kept before setup runs. Setup can unset or
/// change `BASH`, but not a readonly variable.
const KEEP_SHELL: &str = r#"
readonly mise_dev_shell="${BASH%/*}"
"#;

impl DevShellPlan {
    /// Relocate the verified inputs into a fresh short directory under
    /// `scratch` and run an explicit command under macOS Seatbelt. Pass a
    /// program name on the setup PATH and literal arguments. Stdin is null
    /// and stdout and stderr are captured. No checkout is exposed.
    ///
    /// Supply an exclusive canonical private scratch directory outside the
    /// immutable inputs. The generated prefix must fit the shortest store
    /// path (see [jdix_relocate::relocate]). Trust setup, inputs and the
    /// command, impose resource limits, and ensure they wait for children.
    /// The status describes the whole sandbox, including setup. No host
    /// shell, original store mount or unsandboxed fallback is provided.
    /// [BuildError::DevShellCleanup] preserves the outcome and scratch
    /// directory if removal fails after attempting the command.
    pub fn run_relocated_trusted(
        &self,
        scratch: &Path,
        argv: &[impl AsRef<OsStr>],
    ) -> Result<Output, BuildError> {
        Ok(self.invoke_relocated(scratch, Some(argv), None, None)?.0)
    }

    /// Run stdenv setup once over the reused inputs in `inputs`, as
    /// [Self::run_reused_trusted] would before a command, and capture the
    /// environment it leaves as data instead. The variables name the inputs
    /// in `inputs`, which stay in place for later use on the host. See
    /// [Self::run_reused_trusted] for the requirements on both directories
    /// and [super::DevShellEnv] for what is kept.
    pub fn capture_env_reused(
        &self,
        inputs: &Path,
        scratch: &Path,
    ) -> Result<super::DevShellEnv, BuildError> {
        self.capture_env_with(scratch, Inputs::Reused(inputs))
    }

    /// Like [Self::capture_env_reused], for an `inputs` that no later run can verify, which
    /// that method refuses as `Unsupported`, such as where macOS labels every new file.
    /// It must be empty and receives a read-only relocation, which this doesn't check for
    /// labels. Use the environment as long as `inputs` stays in place and unchanged, but
    /// don't take the directory for another capture: empty it first.
    pub fn capture_env_relocated(
        &self,
        inputs: &Path,
        scratch: &Path,
    ) -> Result<super::DevShellEnv, BuildError> {
        self.capture_env_with(scratch, Inputs::Relocated(inputs))
    }

    /// Like [Self::capture_env_reused], for inputs of which some are in `shared`, from
    /// [Self::shared_objects_by_closure], and only the others in `inputs`, which can stay
    /// empty. The caller has just checked that the shared ones are in their
    /// directory with [SharedObjects::check], and keeps them there unchanged for as
    /// long as the environment is used. `store` is a canonical directory that holds
    /// both. The environment has it as `NIX_STORE`. Setup can't read anything else there.
    pub fn capture_env_beside(
        &self,
        shared: &SharedObjects,
        inputs: &Path,
        store: &Path,
        scratch: &Path,
    ) -> Result<super::DevShellEnv, BuildError> {
        private_dir(inputs)?;
        private_dir(scratch)?;
        // Before anything is written, as launch_relocated does for one directory.
        self.check_outside_inputs(inputs)?;
        for dir in self.shared_dir(shared)?.into_iter().chain([inputs]) {
            if dir.starts_with(scratch) || scratch.starts_with(dir) {
                return Err(Invalid("scratch overlaps the relocated inputs".into()));
            }
        }
        check_sandbox()?;
        let own = super::reuse::reused_inputs_beside(self, shared, inputs)?;
        let placed = self.placed(shared, &own, store)?;
        self.capture_env_with(scratch, Inputs::Placed(&placed, store))
    }

    fn capture_env_with(
        &self,
        scratch: &Path,
        source: Inputs<'_>,
    ) -> Result<super::DevShellEnv, BuildError> {
        let (output, relocated) = self.launch_relocated(
            ("", super::capture::CAPTURE),
            Run::Capture,
            scratch,
            &[] as &[&OsStr],
            None,
            source,
        )?;
        let private = physical(scratch)?;
        super::DevShellEnv::parse(
            output,
            relocated.hook.as_deref(),
            private,
            self.plan.outputs.keys().map(String::as_str),
        )
    }

    /// Like [Self::run_relocated_trusted], with a disposable writable copy
    /// of the selected project. Supply the exact [LargeSource] safe to
    /// expose to setup and the command, for example [crate::LocalFlake::source].
    /// All selected files are exposed, including any selected Git metadata.
    /// No live checkout is opened. The shell hook stays disabled.
    ///
    /// Use a relative directory in the archive for `cwd`, or `.` for its
    /// root. Setup starts in the separate build directory. The command runs
    /// in the requested directory. Links must resolve within the archive,
    /// and the working directory cannot traverse a link. Limited to
    /// [Self::MAX_SNAPSHOT_ENTRIES] and names representable on this volume.
    /// Leave room for the copy on disk. An interrupted run may leave data
    /// under the caller's private scratch directory.
    pub fn run_relocated_trusted_in_snapshot(
        &self,
        scratch: &Path,
        argv: &[impl AsRef<OsStr>],
        snapshot: &LargeSource<'_>,
        cwd: &Path,
    ) -> Result<Output, BuildError> {
        let snapshot = Some(Snapshot::new(snapshot, cwd)?);
        Ok(self
            .invoke_relocated(scratch, Some(argv), snapshot, None)?
            .0)
    }

    /// Like [Self::run_relocated_trusted], keeping the relocated inputs in
    /// `inputs` for later runs instead of copying them for each command.
    /// An empty `inputs` receives a durable, read-only relocation. A
    /// populated one is verified against the inputs as
    /// [jdix_relocate::verify_relocated_trees] does, and is never
    /// changed. It skips reading every byte only when a usable fingerprint
    /// kept beside it, as `.mise-pkg-fingerprint-<name>` in the same private
    /// parent (see [jdix_relocate::Check]), shows the directory unchanged
    /// since its relocation or last full check. Without one, as when that
    /// file is missing or the parent is not private, every byte is read.
    /// Remove that file with the directory. An empty `inputs` that no later
    /// run could verify, such as one carrying a provenance label, is refused
    /// as `Unsupported` before anything is written, and one whose relocated
    /// files the host labels is refused the same way and emptied again,
    /// before setup runs. Only the
    /// command's build directory is created under `scratch` and removed.
    ///
    /// Supply a canonical, private (0700), user-owned directory dedicated
    /// to this exact input closure, outside `scratch` and the inputs, and
    /// short enough to relocate into, as for `scratch`. Hold exclusive
    /// access while it may be empty, and keep it unchanged while any run
    /// uses it; runs that verify it only read it and can share it. A failed
    /// relocation empties it again, or its error says that it could not. A
    /// mismatch, such as an interrupted
    /// relocation or another closure, is an error, and the directory is
    /// left as found: remove it (for example with
    /// [jdix_relocate::remove_tree]) under exclusive access to start
    /// over.
    pub fn run_reused_trusted(
        &self,
        inputs: &Path,
        scratch: &Path,
        argv: &[impl AsRef<OsStr>],
    ) -> Result<Output, BuildError> {
        Ok(self
            .invoke_relocated(scratch, Some(argv), None, Some(inputs))?
            .0)
    }

    /// Like [Self::run_reused_trusted], with a disposable writable copy of
    /// the selected project as in [Self::run_relocated_trusted_in_snapshot].
    pub fn run_reused_trusted_in_snapshot(
        &self,
        inputs: &Path,
        scratch: &Path,
        argv: &[impl AsRef<OsStr>],
        snapshot: &LargeSource<'_>,
        cwd: &Path,
    ) -> Result<Output, BuildError> {
        let snapshot = Some(Snapshot::new(snapshot, cwd)?);
        Ok(self
            .invoke_relocated(scratch, Some(argv), snapshot, Some(inputs))?
            .0)
    }

    /// Like [Self::run_reused_trusted], recording the environment setup
    /// left instead of running a command, as `environment_trusted` does on
    /// Linux. What setup prints is copied to stderr. Values
    /// already name the relocated objects in `inputs`, ready for a host
    /// shell for as long as `inputs` stays in place and unchanged: do not
    /// apply [DevEnvironment::relocate]. The shell's output is a path in the
    /// removed build directory, as [DevEnvironment::outputs] reports, and so
    /// are `HOME`, `TMPDIR` and the like. Setup sees the hook, with the
    /// same paths, as `shellHook`, which is recorded as setup left it. The
    /// hook never runs.
    pub fn environment_reused_trusted(
        &self,
        inputs: &Path,
        scratch: &Path,
    ) -> Result<DevEnvironment, BuildError> {
        self.environment(scratch, Inputs::Reused(inputs))
    }

    /// Like [Self::environment_reused_trusted], for inputs that are in place
    /// already: some in the directory of `shared`, from [Self::shared_objects], and
    /// the others in the prefix that `own` reports, from
    /// [Self::relocate_inputs_beside]. Setup reads both and writes neither. Every one of
    /// them is below `store`, a canonical directory, which setup gets as
    /// `NIX_STORE`. It can't read anything else there.
    pub fn environment_beside_trusted(
        &self,
        shared: &SharedObjects,
        own: &Report,
        store: &Path,
        scratch: &Path,
    ) -> Result<DevEnvironment, BuildError> {
        let own = (own.objects.iter()).map(|object| (&object.source, &*object.path));
        let placed: BTreeMap<_, _> = (shared.objects().chain(own))
            .map(|(source, path)| (&*source.store_path, path))
            .collect();
        self.environment(scratch, Inputs::Placed(&placed, store))
    }

    /// Like [Self::environment_reused_trusted], for inputs that
    /// [Self::relocate_inputs] has just put into `prefix`, with its report as `own`.
    /// This doesn't ask whether a later run could verify them, so it also works where
    /// macOS labels every new file. Before using them for another capture, ask
    /// [jdix_relocate::check_reusable_tree].
    pub fn environment_relocated_trusted(
        &self,
        own: &Report,
        prefix: &Path,
        scratch: &Path,
    ) -> Result<DevEnvironment, BuildError> {
        let placed: BTreeMap<_, _> = (own.objects.iter())
            .map(|object| (&*object.source.store_path, &*object.path))
            .collect();
        self.environment(scratch, Inputs::Placed(&placed, prefix))
    }

    fn environment(
        &self,
        scratch: &Path,
        source: Inputs<'_>,
    ) -> Result<DevEnvironment, BuildError> {
        let none: Option<&[&str]> = None;
        let (output, relocated) = self.invoke(scratch, none, None, source)?;
        if !output.status.success() {
            return Err(BuildError::Failed(output.status));
        }
        let mut environment = environment::parse(&output.stdout)?;
        for (name, path) in &self.plan.outputs {
            environment.outputs.insert(
                name.clone(),
                DevShellOutput {
                    store_path: format!("{}{}", crate::derivation::STORE, path),
                    path: relocated.outputs[name].clone(),
                },
            );
        }
        Ok(environment)
    }

    /// Like [Self::run_relocated_trusted] for inputs in the user's system
    /// store ([jdix_store::system]), which the command uses in place, at
    /// their original paths: nothing is copied, rewritten or signed again.
    /// Every input must be at its store path. Only the command's build
    /// directory is created under `scratch` and removed.
    pub fn run_in_system_store_trusted(
        &self,
        scratch: &Path,
        argv: &[impl AsRef<OsStr>],
    ) -> Result<Output, BuildError> {
        Ok(self.invoke(scratch, Some(argv), None, Inputs::System)?.0)
    }

    /// Like [Self::run_in_system_store_trusted], with a disposable writable
    /// copy of the selected project as in
    /// [Self::run_relocated_trusted_in_snapshot].
    pub fn run_in_system_store_trusted_in_snapshot(
        &self,
        scratch: &Path,
        argv: &[impl AsRef<OsStr>],
        snapshot: &LargeSource<'_>,
        cwd: &Path,
    ) -> Result<Output, BuildError> {
        let snapshot = Some(Snapshot::new(snapshot, cwd)?);
        Ok(self
            .invoke(scratch, Some(argv), snapshot, Inputs::System)?
            .0)
    }

    fn invoke_relocated(
        &self,
        scratch: &Path,
        argv: Option<&[impl AsRef<OsStr>]>,
        snapshot: Option<Snapshot<'_>>,
        reuse: Option<&Path>,
    ) -> Result<(Output, Relocated), BuildError> {
        let inputs = match reuse {
            Some(inputs) => Inputs::Reused(inputs),
            None => Inputs::Scratch,
        };
        self.invoke(scratch, argv, snapshot, inputs)
    }

    /// Run `argv` after setup, or capture the environment without one.
    fn invoke(
        &self,
        scratch: &Path,
        argv: Option<&[impl AsRef<OsStr>]>,
        snapshot: Option<Snapshot<'_>>,
        source: Inputs<'_>,
    ) -> Result<(Output, Relocated), BuildError> {
        if argv.is_some_and(|argv| {
            argv.first().is_none_or(|arg| {
                let program = arg.as_ref().as_encoded_bytes();
                program.is_empty() || program.starts_with(b"-") || program.contains(&b'/')
            })
        }) {
            return Err(Invalid("expected a development command name".into()));
        }
        match argv {
            Some(argv) => {
                let tail = format!("{OWN_SH}{}", super::EXEC);
                self.launch_relocated(
                    (KEEP_SHELL, &tail),
                    Run::Command,
                    scratch,
                    argv,
                    snapshot,
                    source,
                )
            }
            None => self.launch_relocated(
                (environment::KEEP_STDOUT, environment::CAPTURE),
                Run::Environment,
                scratch,
                &[] as &[&OsStr],
                snapshot,
                source,
            ),
        }
    }

    /// Only the setup of a capture, for a Bash that is too old to record the
    /// result.
    #[cfg(test)]
    pub(crate) fn capture_setup(&self, scratch: &Path) -> Result<Output, BuildError> {
        let fragments = ("", "trap - EXIT\n");
        let argv = &[] as &[&OsStr];
        self.launch_relocated(
            fragments,
            Run::Environment,
            scratch,
            argv,
            None,
            Inputs::Scratch,
        )
        .map(|(output, _)| output)
    }

    /// Run the fixed `head` fragment, setup and then the fixed `tail`
    /// fragment, which receives `argv`, over relocated inputs.
    fn launch_relocated(
        &self,
        (head, tail): (&str, &str),
        run: Run,
        scratch: &Path,
        argv: &[impl AsRef<OsStr>],
        snapshot: Option<Snapshot<'_>>,
        source: Inputs<'_>,
    ) -> Result<(Output, Relocated), BuildError> {
        let reuse = match source {
            Inputs::Reused(inputs) | Inputs::Relocated(inputs) => Some(inputs),
            Inputs::Scratch | Inputs::Placed(..) | Inputs::System => None,
        };
        private_dir(scratch)?;
        if let Some(inputs) = reuse {
            private_dir(inputs)?;
            if inputs.starts_with(scratch) || scratch.starts_with(inputs) {
                return Err(Invalid("scratch overlaps the reused inputs".into()));
            }
        }
        let plan = &self.plan;
        if plan.closure.values().any(|object| {
            scratch.starts_with(&object.path)
                || reuse.is_some_and(|inputs| inputs.starts_with(&object.path))
        }) {
            return Err(Invalid("scratch overlaps a shell input".into()));
        }
        // Reject a prefix that cannot fit the closure or dangling references
        // before creating scratch directories, staging snapshots, or copying.
        match source {
            Inputs::Reused(inputs) | Inputs::Relocated(inputs) => {
                jdix_relocate::check_prefix_len(
                    inputs,
                    plan.closure
                        .values()
                        .map(|object| object.store_path.as_str()),
                )?;
            }
            Inputs::Scratch => {
                let projected = scratch.join("dXXXXXX/s");
                jdix_relocate::check_prefix_len(
                    &projected,
                    plan.closure
                        .values()
                        .map(|object| object.store_path.as_str()),
                )?;
            }
            Inputs::Placed(..) | Inputs::System => {}
        }
        check_sandbox()?;
        let temp = tempfile::Builder::new()
            .prefix("d")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(scratch)?;
        let temp = Scratch(Some(temp.keep()));
        let prefix = match source {
            Inputs::Reused(inputs) | Inputs::Relocated(inputs) => inputs.to_owned(),
            Inputs::Scratch => temp.path().join("s"),
            Inputs::Placed(_, store) => store.to_owned(),
            Inputs::System => PathBuf::from(system::STORE),
        };
        let build = temp.path().join("b");
        let work = build.join("work");
        if let Inputs::Scratch = source {
            fs::DirBuilder::new().mode(0o700).create(&prefix)?;
        }
        fs::create_dir(&build)?;
        fs::create_dir(&work)?;

        let workspace = build.join("workspace");
        let cwd = match snapshot {
            Some(snapshot) => snapshot.stage(&workspace)?,
            None => work.clone(),
        };

        let mut names = BTreeMap::new();
        let mut inputs = Vec::new();
        if let Inputs::System = source {
            // Each input is already where the shell names it.
            system::SystemStore::open().map_err(std::io::Error::from)?;
            for object in plan.closure.values() {
                if object.path.as_os_str() != object.store_path.as_str() {
                    return Err(Invalid(format!(
                        "{} is not in the system store",
                        object.store_path
                    )));
                }
                let name = store_name(&object.store_path)?;
                names.insert(name, &object.store_path[..]);
                inputs.push(object.path.clone());
            }
        }
        if let Inputs::Placed(placed, store) = source {
            for object in plan.closure.values() {
                let path = &*object.store_path;
                let place = (placed.get(path)).filter(|place| place.starts_with(store));
                let place = place.ok_or_else(|| Invalid(format!("{path} is not in its place")))?;
                names.insert(store_name(path)?, physical(place)?);
                inputs.push(place.to_path_buf());
            }
        }
        let objects = match source {
            Inputs::Reused(inputs) => super::reuse::reused_inputs(&self.plan, inputs)?,
            Inputs::Relocated(inputs) => super::reuse::relocated_inputs(&self.plan, inputs)?,
            Inputs::Scratch => {
                let trees = relocation_trees(plan.closure.values());
                jdix_relocate::relocate_scratch(&trees, &prefix)?
            }
            Inputs::Placed(..) | Inputs::System => Vec::new(),
        };
        for object in &objects {
            names.insert(
                store_name(&object.source.store_path)?,
                physical(&object.path)?,
            );
            inputs.push(object.path.clone());
        }
        let shell = rewrite(&plan.builder, &names)?;
        if !paths::resolve(Path::new(&shell), &inputs)?.is_file() {
            return Err(Invalid("expected a relocated stdenv shell".into()));
        }
        let slots = super::output_slots(plan.outputs.keys().cloned());
        let mut outputs = BTreeMap::new();
        for (name, slot) in &slots {
            let path = work.join(slot);
            outputs.insert(name.clone(), physical(&path)?.to_owned());
        }
        let relocated = Relocated {
            outputs,
            hook: self.host_hook(&names),
        };
        for (name, store_name) in &plan.outputs {
            names.insert(store_name.as_str(), relocated.outputs[name].as_str());
        }
        // A capture records what setup left, like `nix print-dev-env`.
        let capture = run == Run::Environment;
        let leave = if capture {
            LEAVE.to_owned()
        } else {
            self.leave()
        };
        let mut command = Command::new(shell);
        command
            .env_clear()
            .args(&plan.args)
            .arg(format!("{head}{ENTER}{RUN_SETUP}{leave}{tail}"))
            .arg("mise-develop")
            .arg(cwd)
            .arg(workspace)
            .args(argv);
        for (key, value) in &plan.env {
            command.env(key, environment_value(value, &names)?);
        }
        // A capture shows setup the hook, as `nix print-dev-env` does. Only
        // a capture rewrites it, so a hook that cannot be relocated never
        // stops a command.
        if capture && let Some(hook) = &self.command_hook {
            command.env("shellHook", environment_value(hook, &names)?);
        }
        command.env("NIX_STORE", &prefix);
        for name in ["PWD", "NIX_BUILD_TOP", "TMP", "TEMP", "TMPDIR", "TEMPDIR"] {
            command.env(name, &work);
        }
        let mut sandboxed = sandbox::isolate_command(&inputs, &build, &command)?;
        sandboxed.stdin(Stdio::null());
        let output = match run {
            Run::Command => sandboxed.output(),
            Run::Capture => output::collect(&mut sandboxed, Errors::Kept),
            Run::Environment => output::collect(&mut sandboxed, Errors::Shown),
        };
        // Setup and the command can leave populated read-only directories.
        // Use the build cleaner even when collecting the output failed.
        Ok((temp.finish(output)?, relocated))
    }
}

/// What a relocated invocation substituted for the shell's own paths.
struct Relocated {
    /// The shell's outputs in the build directory.
    outputs: BTreeMap<String, String>,
    /// [DevShellPlan::host_hook] with the inputs of this invocation.
    hook: Option<String>,
}

/// What runs after setup.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Run {
    /// A command. It runs in the same shell as setup, so that leaves nothing for jdix to
    /// read. What both print is returned whole.
    Command,
    /// The capture for [super::DevShellEnv]. Processes that setup leaves behind can still
    /// read the inputs, so it waits for them as long as they have its output open.
    Capture,
    /// The capture for [DevEnvironment]. Setup sees the hook, and its stderr is copied to
    /// ours. This doesn't wait for such processes.
    Environment,
}

/// Where a command's inputs come from.
#[derive(Clone, Copy)]
enum Inputs<'a> {
    /// A fresh relocation under the scratch directory.
    Scratch,
    /// A durable relocation in this directory.
    Reused(&'a Path),
    /// The same in this empty directory, not to be used again.
    Relocated(&'a Path),
    /// Each input's place, by its store path, all of them below the directory.
    Placed(&'a BTreeMap<&'a str, &'a Path>, &'a Path),
    /// The system store, in place.
    System,
}

/// A scratch directory that the build cleaner removes on every path.
/// Relocation seals its trees read-only, which `TempDir` cannot remove.
struct Scratch(Option<PathBuf>);

impl Scratch {
    fn path(&self) -> &Path {
        self.0.as_deref().unwrap()
    }

    fn finish(mut self, outcome: std::io::Result<Output>) -> Result<Output, BuildError> {
        finish(self.0.take().unwrap(), outcome)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(directory) = self.0.take() {
            let _ = remove_tree(&directory);
        }
    }
}

#[test]
fn an_abandoned_scratch_removes_its_sealed_trees() {
    let tmp = tempfile::tempdir().unwrap();
    let directory = tmp.path().join("d");
    let object = directory.join("s/object");
    fs::create_dir_all(&object).unwrap();
    fs::write(object.join("file"), b"sealed").unwrap();
    for path in [object.join("file"), object.clone()] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
    }
    drop(Scratch(Some(directory.clone())));
    assert!(!directory.exists());
}

/// Remove the scratch directory of a command that has ended. What the shell
/// left running may still add files, such as the telemetry process that `go`
/// starts in its own session: macOS has no PID namespace to end it with the
/// command. Give it a moment to finish.
fn remove_after_command(directory: &Path) -> std::io::Result<()> {
    remove_until_gone(directory, || remove_tree(directory))
}

/// Call `remove` until `directory` is gone. A process that deletes its own
/// file at the same time can end a removal early without an error, so success
/// alone does not show that.
fn remove_until_gone(
    directory: &Path,
    mut remove: impl FnMut() -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::io::ErrorKind::{DirectoryNotEmpty, NotFound};
    for attempt in 0..=20 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        match remove() {
            Err(e) if e.kind() == DirectoryNotEmpty => continue,
            result => result?,
        }
        match fs::symlink_metadata(directory) {
            Ok(_) => {}
            Err(e) if e.kind() == NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    Err(DirectoryNotEmpty.into())
}

#[test]
fn cleanup_that_leaves_the_directory_is_repeated_or_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let directory = tmp.path().join("d");
    fs::create_dir(&directory).unwrap();
    let mut calls = 0;
    remove_until_gone(&directory, || {
        calls += 1;
        match calls {
            1 => Ok(()),
            _ => remove_tree(&directory),
        }
    })
    .unwrap();
    assert_eq!(calls, 2);

    fs::create_dir(&directory).unwrap();
    let error = remove_until_gone(&directory, || Ok(())).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::DirectoryNotEmpty);
}

#[test]
fn cleanup_waits_for_a_process_that_still_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let directory = tmp.path().join("d");
    fs::create_dir(&directory).unwrap();
    let end = std::time::Instant::now() + std::time::Duration::from_millis(500);
    let writers: Vec<_> = (0..4)
        .map(|writer| {
            let directory = directory.clone();
            std::thread::spawn(move || {
                let mut files = 0;
                while std::time::Instant::now() < end
                    && fs::write(directory.join(format!("{writer}-{files}")), "").is_ok()
                {
                    files += 1;
                }
            })
        })
        .collect();
    let removed = remove_after_command(&directory);
    for writer in writers {
        writer.join().unwrap();
    }
    removed.unwrap();
    assert!(!directory.exists());
}

fn finish(directory: PathBuf, outcome: std::io::Result<Output>) -> Result<Output, BuildError> {
    if let Err(source) = remove_after_command(&directory) {
        return Err(BuildError::DevShellCleanup(Box::new(
            crate::DevShellCleanup {
                directory,
                outcome,
                source,
            },
        )));
    }
    outcome.map_err(|error| output::failed(error, SandboxError::Command))
}

#[test]
fn cleanup_failure_preserves_the_command_result_without_logging_it() {
    use std::os::unix::process::ExitStatusExt;

    // A path below an ordinary file makes removal fail deterministically.
    let file = tempfile::NamedTempFile::new().unwrap();
    let directory = file.path().join("scratch");
    let output = Output {
        status: std::process::ExitStatus::from_raw(7 << 8),
        stdout: b"private stdout".to_vec(),
        stderr: b"private stderr".to_vec(),
    };
    let error = finish(directory.clone(), Ok(output.clone())).unwrap_err();
    let message = format!("{error} {error:?}");
    assert!(!message.contains("private stdout") && !message.contains("private stderr"));
    let BuildError::DevShellCleanup(cleanup) = error else {
        panic!("{error}");
    };
    assert_eq!(cleanup.directory, directory);
    assert_eq!(cleanup.outcome.unwrap(), output);
}
