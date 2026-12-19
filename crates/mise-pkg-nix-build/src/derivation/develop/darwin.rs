//! Seatbelt has no bind mounts. Relocate only the validated input closure
//! before launching its shell, keeping the writable directory separate.

mod snapshot;

use self::snapshot::Snapshot;
use super::environment::{self, DevEnvironment, DevShellOutput};
use super::{DevShellPlan, SETUP, environment_value};
use crate::derivation::store::{private_dir, relocation_trees, remove_tree, store_name};
use crate::derivation::{physical, rewrite};
use crate::{BuildError, BuildError::Invalid, SandboxError, check_sandbox, paths, sandbox};
use mise_pkg_relocate::RelocatedObject;
use mise_pkg_store::source::LargeSource;
use mise_pkg_store::system;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

impl DevShellPlan {
    /// Relocate the verified inputs into a fresh short directory under
    /// `scratch` and run an explicit command under macOS Seatbelt. Pass a
    /// program name on the setup PATH and literal arguments. Stdin is null
    /// and stdout and stderr are captured. No checkout is exposed.
    ///
    /// Supply an exclusive canonical private scratch directory outside the
    /// immutable inputs. The generated prefix must fit the shortest store
    /// path (see [mise_pkg_relocate::relocate]). Trust setup, inputs and the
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
        let (output, _) = self.launch_relocated(
            ("", super::capture::CAPTURE),
            false,
            scratch,
            &[] as &[&OsStr],
            None,
            Inputs::Reused(inputs),
        )?;
        let private = physical(scratch)?;
        super::DevShellEnv::parse(output, self.hook.as_deref(), private)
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
    /// [mise_pkg_relocate::verify_relocated_trees] does, and is never
    /// changed. It skips reading every byte only when a usable fingerprint
    /// kept beside it, as `.mise-pkg-fingerprint-<name>` in the same private
    /// parent (see [mise_pkg_relocate::Check]), shows the directory unchanged
    /// since its relocation or last full check. Without one, as when that
    /// file is missing or the parent is not private, every byte is read.
    /// Remove that file with the directory. Only the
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
    /// [mise_pkg_relocate::remove_tree]) under exclusive access to start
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
    /// Linux. Setup's stderr is inherited. Values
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
        let none: Option<&[&str]> = None;
        let (output, relocated) = self.invoke_relocated(scratch, none, None, Some(inputs))?;
        if !output.status.success() {
            return Err(BuildError::Failed(output.status));
        }
        let mut environment = environment::parse(&output.stdout)?;
        environment.outputs.insert(
            "out".into(),
            DevShellOutput {
                store_path: format!("{}{}", crate::derivation::STORE, self.plan.outputs["out"]),
                path: relocated.out,
            },
        );
        Ok(environment)
    }

    /// Like [Self::run_relocated_trusted] for inputs in the user's system
    /// store ([mise_pkg_store::system]), which the command uses in place, at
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

    // Relocate the inputs durably into an empty directory, or verify an
    // earlier relocation there.
    fn reused_inputs(&self, inputs: &Path) -> Result<Vec<RelocatedObject>, BuildError> {
        let trees = relocation_trees(self.plan.closure.values());
        if inputs.read_dir()?.next().is_some() {
            let manifest = fingerprint(inputs);
            let check = manifest.as_deref().map_or(
                mise_pkg_relocate::Check::Full,
                mise_pkg_relocate::Check::Fingerprint,
            );
            let report = mise_pkg_relocate::verify_relocated_trees_with(&trees, inputs, check)?;
            return Ok(report.objects);
        }
        // Tidiness only: a fingerprint of an earlier relocation can never
        // vouch for this one, whose entries all have new inodes or change
        // times. So a manifest that cannot be removed, as in a parent
        // another user can write to, does not stop the relocation.
        forget_fingerprint(inputs);
        match mise_pkg_relocate::relocate_trees(&trees, inputs, inputs) {
            Ok(report) => {
                record_fingerprint(inputs, &report);
                Ok(report.objects)
            }
            Err(err) => Err(rolled_back(inputs, err)),
        }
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
                self.launch_relocated(("", super::EXEC), false, scratch, argv, snapshot, source)
            }
            None => self.launch_relocated(
                (environment::KEEP_STDOUT, environment::CAPTURE),
                true,
                scratch,
                &[] as &[&OsStr],
                snapshot,
                source,
            ),
        }
    }

    /// Run the fixed `head` fragment, setup and then the fixed `tail`
    /// fragment, which receives `argv`, over relocated inputs. Inherit
    /// stderr if asked, as an environment capture does.
    fn launch_relocated(
        &self,
        (head, tail): (&str, &str),
        inherit_stderr: bool,
        scratch: &Path,
        argv: &[impl AsRef<OsStr>],
        snapshot: Option<Snapshot<'_>>,
        source: Inputs<'_>,
    ) -> Result<(Output, Relocated), BuildError> {
        let reuse = match source {
            Inputs::Reused(inputs) => Some(inputs),
            Inputs::Scratch | Inputs::System => None,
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
        check_sandbox()?;
        let temp = tempfile::Builder::new()
            .prefix("d")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(scratch)?;
        let temp = Scratch(Some(temp.keep()));
        let prefix = match source {
            Inputs::Reused(inputs) => inputs.to_owned(),
            Inputs::Scratch => temp.path().join("s"),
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
        let objects = match source {
            Inputs::Reused(inputs) => self.reused_inputs(inputs)?,
            Inputs::Scratch => {
                let trees = relocation_trees(plan.closure.values());
                mise_pkg_relocate::relocate_scratch(&trees, &prefix)?
            }
            Inputs::System => Vec::new(),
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
        let out = work.join("out");
        // A development shell has only `out`.
        names.insert(plan.outputs["out"].as_str(), physical(&out)?);
        let relocated = Relocated {
            out: physical(&out)?.to_owned(),
            hook: match &self.command_hook {
                Some(hook) => Some(environment_value(hook, &names)?),
                None => None,
            },
        };
        let mut command = Command::new(shell);
        command
            .env_clear()
            .args(&plan.args)
            .arg(format!("{head}{SETUP}{tail}"))
            .arg("mise-develop")
            .arg(cwd)
            .arg(workspace)
            .args(argv);
        for (key, value) in &plan.env {
            command.env(key, environment_value(value, &names)?);
        }
        // A capture shows setup the hook, as `nix print-dev-env` does.
        if inherit_stderr && let Some(hook) = &relocated.hook {
            command.env("shellHook", hook);
        }
        command.env("NIX_STORE", &prefix);
        for name in ["PWD", "NIX_BUILD_TOP", "TMP", "TEMP", "TMPDIR", "TEMPDIR"] {
            command.env(name, &work);
        }
        let mut sandboxed = sandbox::isolate_command(&inputs, &build, &command)?;
        sandboxed.stdin(Stdio::null());
        if inherit_stderr {
            sandboxed.stderr(Stdio::inherit());
        }
        let output = sandboxed.output();
        // Setup and the command can leave populated read-only directories.
        // Use the build cleaner even when collecting the output failed.
        Ok((temp.finish(output)?, relocated))
    }
}

/// What a relocated invocation substituted for the shell's own paths.
struct Relocated {
    /// The shell's output in the build directory.
    out: String,
    /// The shell hook with relocated paths.
    hook: Option<String>,
}

/// Where a command's inputs come from.
#[derive(Clone, Copy)]
enum Inputs<'a> {
    /// A fresh relocation under the scratch directory.
    Scratch,
    /// A durable relocation in this directory.
    Reused(&'a Path),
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

/// Empty `inputs` after a failed relocation into it. Report the relocation
/// error, and also any failure to empty the directory: what remains fails
/// the next run's verification until it is removed.
/// The reserved name of the fingerprint kept beside a prefix, which
/// [mise_pkg_relocate::Check::Fingerprint] compares before reading every
/// byte. Never a staging name (`@`, `.mise-pkg-install-`), and reserved
/// against prefix names in the same way.
const FINGERPRINT: &str = ".mise-pkg-fingerprint-";

/// Where reuse keeps the fingerprint of `prefix`: beside it, as
/// `.mise-pkg-fingerprint-<name>`, in the caller's directory. A parent that
/// is not private to its owner leaves it unused, and every reuse reads every
/// byte. A prefix removed and made again at the same path has new inodes
/// and ctimes, so a manifest left behind never matches it, and could only
/// ever vouch for the same relocation of the same closure at that path.
fn fingerprint(prefix: &Path) -> Option<PathBuf> {
    let mut name = std::ffi::OsString::from(FINGERPRINT);
    name.push(prefix.file_name()?);
    Some(prefix.with_file_name(name))
}

/// Record the fingerprint of a relocation that has just finished directly
/// into `prefix` and sealed it. Failing to costs only the next reuse a full
/// check.
fn record_fingerprint(prefix: &Path, report: &mise_pkg_relocate::Report) {
    if let Some(manifest) = fingerprint(prefix) {
        let _ = mise_pkg_relocate::record_fingerprint(prefix, report, &manifest);
    }
}

/// Remove the fingerprint of `prefix`, which is being emptied or replaced,
/// if it can. A file at that name that is not a fingerprint is left alone.
fn forget_fingerprint(prefix: &Path) {
    if let Some(manifest) = fingerprint(prefix) {
        mise_pkg_relocate::forget_fingerprint(&manifest);
    }
}

fn rolled_back(inputs: &Path, err: std::io::Error) -> BuildError {
    let empty = || -> std::io::Result<()> {
        for entry in inputs.read_dir()? {
            remove_tree(&entry?.path())?;
        }
        Ok(())
    };
    match empty() {
        Ok(()) => err.into(),
        Err(cleanup) => BuildError::Io(std::io::Error::new(
            cleanup.kind(),
            format!(
                "relocating development inputs failed ({err}), and {} could not be \
                 emptied again: {cleanup}",
                inputs.display()
            ),
        )),
    }
}

#[test]
fn a_failed_relocation_empties_the_inputs_or_says_it_could_not() {
    let tmp = tempfile::tempdir().unwrap();
    let inputs = tmp.path().join("inputs");
    let object = inputs.join("object");
    fs::create_dir_all(&object).unwrap();
    fs::write(object.join("file"), b"sealed").unwrap();
    for path in [object.join("file"), object.clone()] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
    }
    let failed = || std::io::Error::other("relocation failed");
    let error = rolled_back(&inputs, failed());
    assert_eq!(error.to_string(), BuildError::from(failed()).to_string());
    assert_eq!(inputs.read_dir().unwrap().count(), 0);
    // A directory that cannot be listed keeps both errors.
    let file = tmp.path().join("file");
    fs::write(&file, b"").unwrap();
    let message = rolled_back(&file, failed()).to_string();
    assert!(message.contains("relocation failed"), "{message}");
    assert!(message.contains("could not be emptied again"), "{message}");
}

fn finish(directory: PathBuf, outcome: std::io::Result<Output>) -> Result<Output, BuildError> {
    if let Err(source) = remove_tree(&directory) {
        return Err(BuildError::DevShellCleanup(Box::new(
            crate::DevShellCleanup {
                directory,
                outcome,
                source,
            },
        )));
    }
    Ok(outcome.map_err(SandboxError::Launch)?)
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
