//! A development shell whose signed inputs are in a directory that other
//! prefixes use too.
use super::{BuildError, DevShellPlan, LocalObject};
use crate::derivation::store::{relocation_trees, shared_objects, with_signed_closure};
use jdix_relocate::{SharedObjects, StoreObject};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

impl DevShellPlan {
    /// Say which of the inputs a binary cache signed. An input with other contents
    /// than the signed one is not.
    pub(crate) fn with_signed<'a>(
        mut self,
        signed: impl IntoIterator<Item = &'a LocalObject>,
    ) -> Self {
        let signed: BTreeMap<_, _> = (signed.into_iter())
            .map(|object| (&object.store_path, object))
            .collect();
        self.signed = (self.inputs())
            .filter(|object| signed.get(&object.store_path) == Some(object))
            .map(|object| object.store_path.clone())
            .collect();
        self
    }

    /// Those of [Self::inputs] that a binary cache signed and whose whole closure is
    /// signed too, for a private directory `dir` where other prefixes use
    /// them as well. `Unsupported` as for [SharedObjects::new], or if nothing can be
    /// shared.
    pub fn shared_objects(&self, dir: &Path) -> Result<SharedObjects, BuildError> {
        let signed = |object: &&LocalObject| self.signed.contains(&object.store_path);
        shared_objects(dir, self.inputs().filter(signed))
    }

    /// As [Self::shared_objects], for a `dir` that projects with different binary caches use:
    /// see [SharedObjects::by_closure]. For [Self::capture_env_beside], and `Unsupported`
    /// also for a shell with more inputs than that can show to setup, nearly 3,000 on Linux.
    pub fn shared_objects_by_closure(&self, dir: &Path) -> Result<SharedObjects, BuildError> {
        #[cfg(target_os = "linux")]
        self.check_mounts()?;
        let signed = |object: &&LocalObject| self.signed.contains(&object.store_path);
        let objects = with_signed_closure(self.inputs().filter(signed))?;
        Ok(SharedObjects::by_closure(dir, objects)?)
    }

    /// Whether every input can be a mount of its own.
    #[cfg(target_os = "linux")]
    pub(super) fn check_mounts(&self) -> std::io::Result<()> {
        // NIX_STORE is one more variable.
        let others = self.plan.env.len() + 1 + self.plan.build_files.len();
        crate::sandbox::check_dev_options(self.inputs().count() + others)
    }

    /// Refuse `dir` for relocated inputs if it is in an original one or holds one.
    pub(super) fn check_outside_inputs(&self, dir: &Path) -> Result<(), BuildError> {
        if (self.inputs())
            .any(|object| dir.starts_with(&object.path) || object.path.starts_with(dir))
        {
            let overlap = format!("{} overlaps a shell input", dir.display());
            return Err(BuildError::Invalid(overlap));
        }
        Ok(())
    }

    /// The directory of `shared`, unless it overlaps an original input.
    pub(super) fn shared_dir<'a>(
        &self,
        shared: &'a SharedObjects,
    ) -> Result<Option<&'a Path>, BuildError> {
        let dir = shared.objects().next().and_then(|(_, path)| path.parent());
        dir.map_or(Ok(()), |dir| self.check_outside_inputs(dir))?;
        Ok(dir)
    }

    /// As [Self::relocate_inputs], but only the inputs that are not in `shared`, from
    /// [Self::shared_objects]. The `prefix` can stay empty. The shared ones must be
    /// in their directory before anything runs. Pass the report and `shared` to
    /// [crate::DevEnvironment::relocate_beside].
    pub fn relocate_inputs_beside(
        &self,
        shared: &SharedObjects,
        prefix: &Path,
    ) -> Result<jdix_relocate::Report, BuildError> {
        Ok(shared.relocate_trees(&self.trees_beside(shared), prefix)?)
    }

    /// The inputs that are not in `shared`, with their trees.
    pub(super) fn trees_beside(&self, shared: &SharedObjects) -> Vec<(StoreObject, PathBuf)> {
        let shared_paths: BTreeSet<_> = shared.objects().map(|(o, _)| &o.store_path).collect();
        let own = (self.inputs()).filter(|object| !shared_paths.contains(&object.store_path));
        relocation_trees(own)
    }

    /// Where each input is: in the directory of `shared`, or in `own`, all of them
    /// below `store`.
    pub(super) fn placed<'a>(
        &self,
        shared: &'a SharedObjects,
        own: &'a [jdix_relocate::RelocatedObject],
        store: &Path,
    ) -> Result<BTreeMap<&'a str, &'a Path>, BuildError> {
        let own = own.iter().map(|object| (&object.source, &*object.path));
        let placed: BTreeMap<_, _> = (shared.objects().chain(own))
            .map(|(source, path)| (&*source.store_path, path))
            .collect();
        for object in self.inputs() {
            let path = &*object.store_path;
            if !placed
                .get(path)
                .is_some_and(|place| place.starts_with(store))
            {
                return Err(BuildError::Invalid(format!("{path} is not in its place")));
            }
        }
        Ok(placed)
    }
}
