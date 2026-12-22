use super::store::StoreOutput;
use crate::BuildError;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// The checks one output of a derivation must pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OutputChecks {}

impl OutputChecks {
    /// The checks of a derivation with structured attributes, by output name.
    /// `outputs` maps every output of the derivation to its store base name.
    pub(super) fn parse(
        _attrs: &Map<String, Value>,
        _outputs: &BTreeMap<&str, &str>,
    ) -> Result<BTreeMap<String, Self>, BuildError> {
        todo!()
    }

    /// The checks of an ordinary derivation, by output name. `env` holds its
    /// attributes as environment variables.
    pub(super) fn parse_legacy(
        _env: &BTreeMap<String, String>,
        _outputs: &BTreeMap<&str, &str>,
    ) -> Result<BTreeMap<String, Self>, BuildError> {
        todo!()
    }

    /// Check a built output, given the size of its NAR.
    pub(crate) fn check(&self, _output: &StoreOutput, _nar_size: u64) -> Result<(), BuildError> {
        todo!()
    }

    /// Like [Self::check], for an object known only by its store path, its
    /// direct references and its closure, which includes the object itself.
    pub(crate) fn check_paths(
        &self,
        _store_path: &str,
        _nar_size: u64,
        _references: &BTreeSet<String>,
        _requisites: &BTreeSet<String>,
    ) -> Result<(), BuildError> {
        todo!()
    }
}
