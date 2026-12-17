//! Run a package at its original store paths inside a Linux sandbox.

use super::Transport;
use crate::{BuildError, SandboxError, check_sandbox, derivation::store::store_name, sandbox};
use mise_pkg_store::{CacheSource, Client, Installed};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::ExitStatus;

/// A selected executable and its authenticated, verbatim runtime closure.
pub struct CachedProgram {
    executable: PathBuf,
    objects: Vec<Installed>,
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

impl CachedProgram {
    /// Authenticate and stage a complete runtime closure at its original
    /// store paths. `executable` is relative to the selected store object.
    /// Pass `None` when the object itself is the executable file.
    /// The transport receives the position of the independently trusted
    /// client and the relative key. Only a definite root miss on every
    /// cache returns `Ok(None)`.
    ///
    /// Use a dedicated private verbatim store with trusted, stable ancestors.
    /// Keep the objects immutable and alive until the program exits. The
    /// caller authenticates the selected root and executable. Staging runs
    /// no package code.
    pub fn stage_recorded<R: Read>(
        root: &str,
        executable: Option<&Path>,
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
        let Some(objects) = Client::install_verbatim_from_caches(root, store, &mut caches)? else {
            return Ok(None);
        };
        let mut narinfos = BTreeMap::new();
        for (cache, transport) in transports.into_iter().enumerate() {
            for (key, bytes) in transport.narinfos {
                if let Some(bytes) = bytes {
                    let text = String::from_utf8(bytes).map_err(|_| {
                        BuildError::Invalid(format!("missing verified metadata for {key}"))
                    })?;
                    narinfos.insert(key, Narinfo { cache, text });
                }
            }
        }
        let receipt = CachedProgramReceipt {
            root: root.to_owned(),
            narinfos,
        };
        Ok(Some((
            Self {
                executable,
                objects,
            },
            receipt,
        )))
    }

    /// Directly execute the selected program with inherited stdin, stdout
    /// and stderr in a fresh sandbox. The signed closure is read-only, the
    /// working directory is private, and network and host environment
    /// access are disabled. Arguments exclude the executable.
    ///
    /// Only run trusted code. The caller owns the safety of its streams
    /// and sets CPU, memory and runtime limits as needed. The returned status
    /// describes the Bubblewrap invocation, including sandbox setup errors.
    /// Launch requires the Linux close_range syscall with CLOSE_RANGE_CLOEXEC
    /// support, available since Linux 5.11.
    pub fn status_trusted(&self, args: &[impl AsRef<OsStr>]) -> Result<ExitStatus, BuildError> {
        check_sandbox()?;
        sandbox::program_command(&self.executable, &self.objects)?
            .args(args)
            .status()
            .map_err(|err| SandboxError::Launch(err).into())
    }
}

impl CachedProgramReceipt {
    /// Reauthenticate the original cache metadata and verify the installed
    /// closure for offline execution. A missing or damaged object fails
    /// before execution. Use the private store required by
    /// [CachedProgram::stage_recorded].
    pub fn replay(
        &self,
        root: &str,
        executable: Option<&Path>,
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
        let objects = Client::install_verbatim_from_caches(root, store, &mut caches)?
            .ok_or_else(|| BuildError::Invalid("missing offline root".into()))?;
        Ok(CachedProgram {
            executable,
            objects,
        })
    }
}

fn executable_path(root: &str, executable: Option<&Path>) -> Result<PathBuf, BuildError> {
    store_name(root)?;
    let root = Path::new(root);
    let Some(executable) = executable else {
        return Ok(root.to_owned());
    };
    if executable.as_os_str().is_empty()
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
