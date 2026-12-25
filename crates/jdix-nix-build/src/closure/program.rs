//! Run a package at its original store paths inside a Linux sandbox.

use super::{STORE, SharedTransport, Transport, check_imports};
use crate::{
    AppProgram, BuildError, LocalObject, SandboxError, check_sandbox,
    derivation::store::store_name, sandbox,
};
use jdix_store::{CacheSource, Client, DEFAULT_CONCURRENCY, Installed, SharedCacheSource};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus};

mod go_vendor;
mod substitution;
pub(crate) use go_vendor::GoVendorEnv;
pub use go_vendor::{GoVendorLimits, GoVendorOutput};
pub(super) use go_vendor::{MAX_ENTRIES as MAX_VENDOR_ENTRIES, vendor_nar};

/// A selected executable and its authenticated, verbatim runtime closure.
pub struct CachedProgram(SandboxedProgram);

/// An authenticated executable at its original logical store path. Only
/// its verified runtime closure is mounted. A locally built program cannot
/// serve as the signed toolchain required by Go vendoring.
pub struct SandboxedProgram {
    executable: PathBuf,
    objects: Vec<LocalObject>,
}

/// Original narinfos for an offline [CachedProgram] replay. Keep private and
/// bound serialized input before decoding. This records unsigned transport
/// fields and cache positions as well as signed metadata. Supply the same
/// ordered trusted clients and selected root independently during replay.
#[derive(Deserialize, Serialize)]
pub struct CachedProgramReceipt {
    root: String,
    narinfos: BTreeMap<String, Narinfo>,
}

#[derive(Deserialize, Serialize)]
struct Narinfo {
    cache: usize,
    text: String,
}

impl AppProgram<'_> {
    /// Stage an evaluated app as in [CachedProgram::stage_recorded].
    /// Reject a signed closure whose generated imports differ from the NAR
    /// digests read during evaluation before installing any objects.
    pub fn stage_recorded<R: Read>(
        &self,
        store: &Path,
        clients: &[&Client],
        fetch: impl FnMut(usize, &str) -> io::Result<R>,
    ) -> Result<Option<(CachedProgram, CachedProgramReceipt)>, BuildError> {
        CachedProgram::stage_checked(
            self.store_path(),
            self.relative_executable(),
            self.imported_outputs,
            store,
            clients,
            fetch,
        )
    }

    /// Like [Self::stage_recorded], but fetches and verifies reachable
    /// narinfos and downloads archives concurrently with up to
    /// [jdix_store::DEFAULT_CONCURRENCY] in-flight requests.
    pub fn stage_recorded_concurrent<R: Read>(
        &self,
        store: &Path,
        clients: &[&Client],
        fetch: impl Fn(usize, &str) -> io::Result<R> + Sync,
    ) -> Result<Option<(CachedProgram, CachedProgramReceipt)>, BuildError> {
        let executable = executable_path(self.store_path(), self.relative_executable())?;
        let fetch = &fetch;
        let transports: Vec<_> = (0..clients.len())
            .map(|index| SharedTransport::new(move |key: &str| fetch(index, key)))
            .collect();
        let getters: Vec<_> = transports
            .iter()
            .map(|transport| move |key: &str| transport.get(key))
            .collect();
        let caches: Vec<_> = clients
            .iter()
            .zip(&getters)
            .map(|(client, get)| SharedCacheSource::new(client, get))
            .collect();
        let Some(objects) = Client::install_verbatim_from_caches_checked_concurrent(
            self.store_path(),
            store,
            &caches,
            DEFAULT_CONCURRENCY,
            |objects| check_imports(self.imported_outputs, objects),
        )?
        else {
            return Ok(None);
        };
        let program = CachedProgram::verified(executable, objects)?;
        let narinfos = transports
            .into_iter()
            .map(SharedTransport::into_raw_narinfos);
        let receipt = CachedProgramReceipt::new(self.store_path(), narinfos)?;
        Ok(Some((program, receipt)))
    }

    /// Reauthenticate a receipt against the current app selection and its
    /// generated imports. Apply [CachedProgramReceipt::replay]'s requirements.
    pub fn replay(
        &self,
        receipt: &CachedProgramReceipt,
        store: &Path,
        clients: &[&Client],
    ) -> Result<CachedProgram, BuildError> {
        receipt.replay_checked(
            self.store_path(),
            self.relative_executable(),
            self.imported_outputs,
            store,
            clients,
        )
    }
}

impl CachedProgramReceipt {
    /// Record what each cache, in order, answered for the closure of `root`.
    fn new(
        root: &str,
        caches: impl Iterator<Item = HashMap<String, Option<Vec<u8>>>>,
    ) -> Result<Self, BuildError> {
        let mut narinfos = BTreeMap::new();
        for (cache, answers) in caches.enumerate() {
            for (key, bytes) in answers {
                if let Some(bytes) = bytes {
                    let text = String::from_utf8(bytes).map_err(|_| {
                        BuildError::Invalid(format!("missing verified metadata for {key}"))
                    })?;
                    narinfos.insert(key, Narinfo { cache, text });
                }
            }
        }
        Ok(Self {
            root: root.to_owned(),
            narinfos,
        })
    }
}

impl CachedProgram {
    /// Authenticate and stage a complete runtime closure at its original
    /// store paths. `executable` is relative to the selected store object.
    /// Pass `None` when the object itself is the executable file.
    /// Executable links must resolve within the authenticated closure.
    /// The transport receives the position of the independently trusted
    /// client and the relative key. Only a definite root miss on every
    /// cache returns `Ok(None)`.
    ///
    /// Use a dedicated private verbatim store with trusted, stable ancestors.
    /// Keep the objects immutable and alive until the program exits. The
    /// caller authenticates the selected root and executable. Staging runs
    /// no package code.
    /// For evaluated flake apps use [AppProgram::stage_recorded] to preserve generated imports.
    pub fn stage_recorded<R: Read>(
        root: &str,
        executable: Option<&Path>,
        store: &Path,
        clients: &[&Client],
        fetch: impl FnMut(usize, &str) -> io::Result<R>,
    ) -> Result<Option<(Self, CachedProgramReceipt)>, BuildError> {
        Self::stage_checked(root, executable, &BTreeMap::new(), store, clients, fetch)
    }

    pub(super) fn stage_checked<R: Read>(
        root: &str,
        executable: Option<&Path>,
        imported_outputs: &BTreeMap<String, String>,
        store: &Path,
        clients: &[&Client],
        fetch: impl FnMut(usize, &str) -> io::Result<R>,
    ) -> Result<Option<(Self, CachedProgramReceipt)>, BuildError> {
        let executable = executable_path(root, executable)?;
        let fetch = RefCell::new(fetch);
        let mut transports: Vec<_> = clients
            .iter()
            .enumerate()
            .map(|(index, _)| {
                let fetch = &fetch;
                Transport::new(move |key: &str| fetch.borrow_mut()(index, key))
            })
            .collect();
        let mut getters: Vec<_> = transports
            .iter_mut()
            .map(|transport| move |key: &str| transport.get(key))
            .collect();
        let mut caches: Vec<_> = clients
            .iter()
            .zip(&mut getters)
            .map(|(client, get)| CacheSource::new(client, get))
            .collect();
        let Some(objects) =
            Client::install_verbatim_from_caches_checked(root, store, &mut caches, |objects| {
                check_imports(imported_outputs, objects)
            })?
        else {
            return Ok(None);
        };
        let program = Self::verified(executable, objects)?;
        let narinfos = transports.into_iter().map(|transport| transport.narinfos);
        let receipt = CachedProgramReceipt::new(root, narinfos)?;
        Ok(Some((program, receipt)))
    }

    fn verified(executable: PathBuf, objects: Vec<Installed>) -> Result<Self, BuildError> {
        SandboxedProgram::verified(
            executable,
            objects.into_iter().map(super::local_object).collect(),
        )
        .map(Self)
    }

    /// Use this signed program with the same supervisor as local apps.
    pub fn into_program(self) -> SandboxedProgram {
        self.0
    }

    /// Execute with the isolation and trust requirements of [SandboxedProgram::status_trusted].
    pub fn status_trusted(&self, args: &[impl AsRef<OsStr>]) -> Result<ExitStatus, BuildError> {
        self.0.status_trusted(args)
    }

    /// Spawn with the lifetime and supervision requirements of [SandboxedProgram::spawn_trusted].
    pub fn spawn_trusted(&self, args: &[impl AsRef<OsStr>]) -> Result<Child, BuildError> {
        self.0.spawn_trusted(args)
    }
}

impl SandboxedProgram {
    pub(super) fn local(
        app: &AppProgram<'_>,
        objects: Vec<LocalObject>,
    ) -> Result<Self, BuildError> {
        super::validate_imported_outputs(app.imported_outputs)?;
        let executable = executable_path(app.store_path(), app.relative_executable())?;
        if objects
            .first()
            .is_none_or(|root| root.store_path != app.store_path())
            || objects.iter().any(|object| {
                app.imported_outputs
                    .get(&object.store_path)
                    .is_some_and(|expected| expected != &object.nar_hash)
            })
        {
            return Err(BuildError::Invalid(
                "unexpected local app runtime closure".into(),
            ));
        }
        Self::verified(executable, objects)
    }

    /// Directly execute the selected program with inherited stdin, stdout
    /// and stderr in a fresh sandbox. The verified closure is read-only, the
    /// working directory is private, and network and host environment
    /// access are disabled. Arguments exclude the executable.
    ///
    /// Only run trusted code. The caller hands over its own streams, also a
    /// terminal, which the program can use as any other started there. The
    /// caller sets CPU, memory and runtime limits as needed. The returned status
    /// describes the Bubblewrap invocation, including sandbox setup errors.
    /// Launch requires the Linux close_range syscall with CLOSE_RANGE_CLOEXEC
    /// support, available since Linux 5.11.
    pub fn status_trusted(&self, args: &[impl AsRef<OsStr>]) -> Result<ExitStatus, BuildError> {
        self.command(args)?
            .status()
            .map_err(|err| SandboxError::Launch(err).into())
    }

    /// Spawn the verified sandbox for a caller that supervises its lifetime.
    /// The trust, isolation and stream requirements of [Self::status_trusted]
    /// apply. Keep the store immutable and protected until you reap the child.
    ///
    /// The thread calling this method must stay alive until the monitor is
    /// reaped. Bubblewrap uses `--die-with-parent`, so exiting the launching
    /// thread can kill the monitor even if another thread owns the child.
    ///
    /// The returned child is the Bubblewrap monitor in its own process group.
    /// This keeps a terminal interrupt from killing the monitor before the
    /// caller can signal the program in its separate sandbox session.
    ///
    /// Callers that need graceful shutdown must supply their own way to
    /// identify the program, detect readiness and request shutdown. Spawning
    /// only confirms launch of the monitor. Killing it tears down the sandbox
    /// without a cleanup opportunity.
    pub fn spawn_trusted(&self, args: &[impl AsRef<OsStr>]) -> Result<Child, BuildError> {
        self.command(args)?
            .process_group(0)
            .spawn()
            .map_err(|err| SandboxError::Launch(err).into())
    }

    fn command(&self, args: &[impl AsRef<OsStr>]) -> Result<Command, BuildError> {
        check_sandbox()?;
        sandbox::program_command(&self.executable, &self.objects, args)
    }

    fn verified(executable: PathBuf, objects: Vec<LocalObject>) -> Result<Self, BuildError> {
        check_executable(&executable, &objects)?;
        Ok(Self {
            executable,
            objects,
        })
    }
}

impl CachedProgramReceipt {
    /// Reauthenticate the original cache metadata and verify the installed
    /// closure for offline execution. A missing or damaged object fails
    /// before execution. Use the private store required by
    /// [CachedProgram::stage_recorded].
    /// For evaluated flake apps use [AppProgram::replay] to preserve generated imports.
    pub fn replay(
        &self,
        root: &str,
        executable: Option<&Path>,
        store: &Path,
        clients: &[&Client],
    ) -> Result<CachedProgram, BuildError> {
        self.replay_checked(root, executable, &BTreeMap::new(), store, clients)
    }

    fn replay_checked(
        &self,
        root: &str,
        executable: Option<&Path>,
        imported_outputs: &BTreeMap<String, String>,
        store: &Path,
        clients: &[&Client],
    ) -> Result<CachedProgram, BuildError> {
        if root != self.root {
            return Err(BuildError::Invalid(
                "receipt does not match the selected store path".into(),
            ));
        }
        let executable = executable_path(root, executable)?;
        let mut getters: Vec<_> = clients
            .iter()
            .enumerate()
            .map(|(index, _)| {
                move |key: &str| {
                    if !key.ends_with(".narinfo") {
                        return Err(io::Error::other(format!(
                            "missing offline object for {key}"
                        )));
                    }
                    match self.narinfos.get(key) {
                        Some(info) if info.cache == index => Ok(info.text.as_bytes()),
                        Some(info) if info.cache < clients.len() => {
                            Err(io::ErrorKind::NotFound.into())
                        }
                        _ => Err(io::Error::other(format!(
                            "missing offline metadata for {key}"
                        ))),
                    }
                }
            })
            .collect();
        let mut caches: Vec<_> = clients
            .iter()
            .zip(&mut getters)
            .map(|(client, fetch)| CacheSource::new(client, fetch))
            .collect();
        let objects =
            Client::install_verbatim_from_caches_checked(root, store, &mut caches, |objects| {
                check_imports(imported_outputs, objects)
            })?
            .ok_or_else(|| BuildError::Invalid("missing offline root".into()))?;
        CachedProgram::verified(executable, objects)
    }
}

fn executable_path(root: &str, executable: Option<&Path>) -> Result<PathBuf, BuildError> {
    store_name(root)?;
    let root = Path::new(root);
    let Some(executable) = executable else {
        return Ok(root.to_owned());
    };
    if executable.as_os_str().is_empty()
        || ends_with_directory_component(executable)
        || !executable
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(BuildError::Invalid(
            "expected an executable path relative to the selected object".into(),
        ));
    }
    Ok(root.join(executable))
}

// Path::components drops a trailing slash or dot. The kernel requires
// a directory when either follows the last named component.
fn ends_with_directory_component(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    bytes.ends_with(b"/") || bytes.ends_with(b"/.")
}

// Follow each symlink as it would resolve in the sandbox. A host
// canonicalize would let absolute links reach the ambient filesystem.
fn check_executable(path: &Path, objects: &[LocalObject]) -> Result<(), BuildError> {
    let store = Path::new(STORE);
    let outside = || BuildError::Invalid("executable leaves the verified store objects".into());
    let mut candidate = path.to_owned();
    let mut requires_directory = false;
    'links: for _ in 0..=40 {
        let mut current = store.to_owned();
        let mut components = candidate
            .strip_prefix(store)
            .map_err(|_| outside())?
            .components();
        while let Some(part) = components.next() {
            match part {
                Component::Normal(name) => current.push(name),
                Component::CurDir => continue,
                Component::ParentDir if current != store => {
                    current.pop();
                    continue;
                }
                _ => return Err(outside()),
            }
            let (object, suffix) = objects
                .iter()
                .find_map(|entry| {
                    current
                        .strip_prefix(&entry.store_path)
                        .ok()
                        .map(|suffix| (entry, suffix))
                })
                .ok_or_else(outside)?;
            let mut materialized = object.path.clone();
            if !suffix.as_os_str().is_empty() {
                materialized.push(suffix);
            }
            let meta = materialized.symlink_metadata()?;
            if meta.is_symlink() {
                let target = materialized.read_link()?;
                let remainder = components.as_path();
                if remainder.as_os_str().is_empty() {
                    requires_directory |= ends_with_directory_component(&target);
                }
                current.pop();
                current.push(target);
                if !remainder.as_os_str().is_empty() {
                    current.push(remainder);
                }
                candidate = current;
                continue 'links;
            }
            if meta.is_dir() {
                continue;
            }
            if !requires_directory
                && components.as_path().as_os_str().is_empty()
                && meta.is_file()
                && meta.permissions().mode() & 0o100 != 0
            {
                return Ok(());
            }
            break;
        }
        return Err(BuildError::Invalid(
            "expected an executable store file".into(),
        ));
    }
    Err(BuildError::Invalid("too many executable symlinks".into()))
}
