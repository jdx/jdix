use super::offline;
use crate::closure::SharedTransport;
use crate::closure::develop::{stage, stage_with_transport};
use crate::sources::SourceNar;
use crate::{BuildError, DevShellPlan, LocalFlake, LocalObject};
use jdix_nix_eval::verified::FlakeClosure;
use jdix_store::Client;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::Path;

/// Metadata for replaying one [LocalFlake::dev_shell_recorded] selection.
/// Persist privately and limit the size before deserializing. Narinfos include
/// unsigned transport fields. A receipt grants no trust or permission to run
/// code, and holds neither source archives nor a lease on installed objects.
#[derive(Serialize, Deserialize)]
pub struct DevShellReceipt {
    drv_path: String,
    narinfos: BTreeMap<String, String>,
}

/// The plan over `objects`, of which no cache signed those in `local`.
fn shell(
    closure: &FlakeClosure,
    objects: BTreeMap<String, LocalObject>,
    local: &BTreeSet<String>,
) -> Result<DevShellPlan, BuildError> {
    let objects: Vec<_> = objects.into_values().collect();
    let signed = (objects.iter()).filter(|object| !local.contains(&object.store_path));
    Ok(DevShellPlan::new(closure, &objects)?.with_signed(signed))
}

impl LocalFlake {
    /// Stage a development shell on Linux or macOS and record its signed cache metadata.
    /// Supply an authenticated snapshot and its unchanged evaluated closure.
    /// The directory and transport requirements of [crate::dev_shell_inputs]
    /// apply. Keep staged objects immutable while using the plan. Neither the
    /// command nor setup runs until explicitly requested.
    pub fn dev_shell_recorded<R: Read>(
        &self,
        closure: &FlakeClosure,
        client: &Client,
        store: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<(DevShellPlan, DevShellReceipt), BuildError> {
        let sources = SourceNar::all(&self.plan_sources(closure)?);
        let (cache, local) = stage(closure, client, store, &sources, fetch)?;
        let plan = shell(closure, cache.objects, &local)?;
        let receipt = DevShellReceipt {
            drv_path: closure.drv_path.clone(),
            narinfos: cache.transport.into_narinfos()?,
        };
        Ok((plan, receipt))
    }

    /// Like [Self::dev_shell_recorded], but fetches and verifies reachable
    /// narinfos concurrently level by level with up to
    /// [jdix_store::DEFAULT_CONCURRENCY] in-flight requests.
    pub fn dev_shell_recorded_concurrent<R: Read>(
        &self,
        closure: &FlakeClosure,
        client: &Client,
        store: &Path,
        fetch: impl Fn(&str) -> io::Result<R> + Sync,
    ) -> Result<(DevShellPlan, DevShellReceipt), BuildError> {
        let sources = SourceNar::all(&self.plan_sources(closure)?);
        let (cache, local) = stage_with_transport(
            closure,
            client,
            store,
            &sources,
            SharedTransport::new(fetch),
        )?;
        let plan = shell(closure, cache.objects, &local)?;
        let receipt = DevShellReceipt {
            drv_path: closure.drv_path.clone(),
            narinfos: cache.transport.into_narinfos()?,
        };
        Ok((plan, receipt))
    }
}

impl DevShellReceipt {
    /// The narinfos that this holds, by key (`<hash>.narinfo`), as the caches
    /// sent them. Only a successful replay has checked them.
    pub fn narinfos(&self) -> impl Iterator<Item = (&str, &str)> {
        let narinfos = self.narinfos.iter();
        narinfos.map(|(key, text)| (key.as_str(), text.as_str()))
    }

    /// Reconstruct the plan offline from the same authenticated snapshot and
    /// closure. Reverify signed metadata, installed trees and source identities.
    /// The snapshot and evaluator supply local sources. Missing cache objects
    /// or metadata are errors. No archive downloads or local builds are tried.
    pub fn replay(
        &self,
        root: &LocalFlake,
        closure: &FlakeClosure,
        client: &Client,
        store: &Path,
    ) -> Result<DevShellPlan, BuildError> {
        if self.drv_path != closure.drv_path {
            return Err(BuildError::Invalid(
                "receipt does not match the selected development shell".into(),
            ));
        }
        let sources = SourceNar::all(&root.plan_sources(closure)?);
        let (cache, local) = stage(closure, client, store, &sources, |key| {
            offline(&self.narinfos, key)
        })?;
        if cache.transport.narinfos.len() != self.narinfos.len() {
            return Err(BuildError::Invalid(
                "unused development shell metadata".into(),
            ));
        }
        shell(closure, cache.objects, &local)
    }
}
