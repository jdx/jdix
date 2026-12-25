//! A development shell whose signed inputs are in a directory that other
//! prefixes use too.
use super::{BuildError, DevShellPlan, LocalObject};
use crate::derivation::store::{relocation_trees, shared_objects};
use jdix_relocate::SharedObjects;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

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

    /// As [Self::relocate_inputs], but only the inputs that are not in `shared`, from
    /// [Self::shared_objects]. The `prefix` can stay empty. The shared ones must be
    /// in their directory before anything runs. Pass the report and `shared` to
    /// [crate::DevEnvironment::relocate_beside].
    pub fn relocate_inputs_beside(
        &self,
        shared: &SharedObjects,
        prefix: &Path,
    ) -> Result<jdix_relocate::Report, BuildError> {
        let shared_paths: BTreeSet<_> = shared.objects().map(|(o, _)| &o.store_path).collect();
        let own = (self.inputs()).filter(|object| !shared_paths.contains(&object.store_path));
        Ok(shared.relocate_trees(&relocation_trees(own), prefix)?)
    }
}
