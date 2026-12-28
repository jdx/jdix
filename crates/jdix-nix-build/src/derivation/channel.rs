//! Nix's `builtin:unpack-channel`, which pinning tools use to unpack a tarball
//! from `builtin:fetchurl`. It is part of Nix, not a program. This does the
//! same in this process: no builder runs and nothing uses the network.

use super::fixed::{materialize, max_archive};
use super::store::LocalObject;
use super::{Derivation, STORE, check_name};
use crate::BuildError;
use BuildError::{Invalid, Unsupported};
use jdix_store::source::TarballLimits;
use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

/// The name in a derivation.
pub(super) const BUILDER: &str = "builtin:unpack-channel";

/// Part of the recipe ID of every build here.
pub(super) const POLICY: &str = "jdix-nix-build-unpack-channel-v1";

/// An archive is unpacked in memory, so only one at a time.
static UNPACKING: Mutex<()> = Mutex::new(());

/// What the builder reads from its derivation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Channel {
    /// Store base name of the archive.
    pub(super) src: String,
    /// The new name of the archive's one top-level entry.
    name: String,
}

impl Channel {
    /// The settings of `drv`, if it has this builder. Nix also ignores its
    /// arguments and takes any system and a `src` below a store object. Those
    /// are refused here, as no tool writes them.
    pub(super) fn new(drv: &Derivation) -> Result<Option<Self>, BuildError> {
        if drv.builder != BUILDER {
            return Ok(None);
        }
        let unsupported = |what: &str| Err(Unsupported(format!("{BUILDER} {what}")));
        if drv.pin.is_some() {
            return unsupported("with a fixed output");
        }
        if drv.system != "builtin" {
            return unsupported("for another system than builtin");
        }
        if drv.structured_attrs.is_some() {
            return unsupported("with structured attributes");
        }
        if !drv.args.is_empty() {
            return unsupported("with arguments");
        }
        if !drv.outputs.keys().eq(["out"]) {
            return unsupported("with other outputs than out");
        }
        for key in ["passAsFile", super::references::ATTRIBUTE] {
            if drv.env.get(key).is_some_and(|value| !value.is_empty()) {
                return unsupported(&format!("with {key}"));
            }
        }
        let attribute = |key: &str| {
            let value = drv.env.get(key);
            value.ok_or_else(|| Invalid(format!("{BUILDER} without {key}")))
        };
        let name = attribute("channelName")?;
        if matches!(name.as_str(), "" | "." | "..") || name.contains(['/', '\0']) {
            return Err(Invalid(format!(
                "{BUILDER}: channelName {name:?} is no file name"
            )));
        }
        let src = attribute("src")?;
        let Some(src) = src.strip_prefix(STORE).filter(|s| check_name(s).is_ok()) else {
            return unsupported("with a src that is no store path");
        };
        Ok(Some(Self {
            src: src.to_owned(),
            name: name.clone(),
        }))
    }

    /// Unpack `archive`, the object of [Self::src], to `output`. The archive
    /// has to be a file itself, never a link. Names, links and sizes are
    /// checked like those of a source archive.
    pub(super) fn unpack(&self, archive: &LocalObject, output: &Path) -> Result<(), BuildError> {
        let _one = UNPACKING.lock().unwrap_or_else(PoisonError::into_inner);
        let failed = |err: io::Error| {
            let text = format!("{BUILDER}: {}: {err}", archive.store_path);
            match err.kind() {
                io::ErrorKind::Unsupported => Unsupported(text),
                _ => Invalid(text),
            }
        };
        if !archive.path.symlink_metadata()?.is_file() {
            return Err(failed(io::Error::other("not a regular file")));
        }
        let limits = TarballLimits::default();
        let max = max_archive(limits);
        let mut bytes = Vec::new();
        fs::File::open(&archive.path)?
            .take(max as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > max {
            return Err(failed(io::Error::other("exceeds the archive limit")));
        }
        let unpacked = limits.unpack_renamed(&bytes, &self.name).map_err(failed)?;
        drop(bytes);
        materialize(&unpacked.index().map_err(failed)?, output)?;
        crate::output::canonicalize(output)?;
        Ok(())
    }
}
