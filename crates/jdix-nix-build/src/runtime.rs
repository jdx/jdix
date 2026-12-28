#[cfg(feature = "runtime")]
use crate::BuildPlan;
use crate::{BuildError, StagedInput};
#[cfg(feature = "runtime")]
use jdix_nix_runtime::DerivationPlan;
#[cfg(feature = "runtime")]
use std::path::Path;

/// Nix v4 uses base names inside the derivation and full paths in the
/// evaluator's public result. Require these two views to agree.
#[cfg(feature = "runtime")]
pub(crate) fn document(plan: &DerivationPlan) -> Result<Vec<u8>, BuildError> {
    let name = plan
        .drv_path
        .strip_prefix("/nix/store/")
        .ok_or_else(|| BuildError::Invalid("expected a canonical derivation path".into()))?;
    let outputs = &plan.derivation["outputs"];
    let Some(path) = outputs["out"]["path"].as_str() else {
        return Err(BuildError::Unsupported(
            "expected an input-addressed out path".into(),
        ));
    };
    if plan.outputs.len() != 1
        || plan
            .outputs
            .get("out")
            .and_then(|s| s.strip_prefix("/nix/store/"))
            != Some(path)
    {
        return Err(BuildError::Invalid(
            "runtime output disagrees with the derivation".into(),
        ));
    }
    Ok(serde_json::to_vec(&serde_json::json!({
        "version": 4,
        "derivations": { (name): plan.derivation }
    }))?)
}

#[cfg(feature = "runtime")]
impl BuildPlan {
    /// Plan an isolated Linux or macOS build from a trusted official runtime
    /// evaluation. The caller must authenticate the input graph and bind every
    /// direct edge. No code runs during this step. On execution, Bubblewrap
    /// (Linux) or Seatbelt (macOS) denies network access and provides only the
    /// staged inputs, private work/output area and virtual devices. On macOS
    /// dyld, its shared cache and `SystemVersion.plist`, which holds the macOS
    /// version, also stay readable. The builder must be self-contained (no
    /// host shell, even one a Darwin derivation lists in `__impureHostDeps`).
    /// Unsupported hosts and missing isolation fail without a direct fallback.
    pub fn from_runtime(
        plan: &DerivationPlan,
        store: &Path,
        staged: &[StagedInput],
    ) -> Result<Self, BuildError> {
        if !cfg!(any(target_os = "linux", target_os = "macos")) {
            return Err(BuildError::Unsupported(
                "isolated builds require Linux Bubblewrap or macOS sandbox-exec".into(),
            ));
        }
        Self::prepare(&document(plan)?, store, staged, true)
    }
}

#[cfg(unix)]
impl StagedInput {
    /// Bind one edge to the exact original path in a trusted relocation report.
    /// Supply only the verified closure for this build. Every object listed in
    /// the report is included in the local receipt and visible to the builder.
    /// The caller must keep the published trees immutable after relocation.
    pub fn from_relocation(
        input: crate::Input,
        store_path: &str,
        report: &jdix_relocate::Report,
    ) -> Result<Self, BuildError> {
        use sha2::{Digest, Sha256};
        use std::collections::{BTreeMap, BTreeSet};

        if report.transform_version != jdix_relocate::TRANSFORM_VERSION {
            return Err(BuildError::Unsupported("unknown relocation version".into()));
        }
        let mut objects = BTreeMap::new();
        let mut closure = BTreeSet::new();
        for object in &report.objects {
            let source = &object.source;
            let identity = (&source.nar_hash, &object.path, object.tree_sha256);
            if !closure.insert(object.path.clone())
                || objects
                    .insert(source.store_path.as_str(), identity)
                    .is_some()
            {
                return Err(BuildError::Invalid(
                    "duplicate object or path in relocation report".into(),
                ));
            }
        }
        let (_, path, _) = objects
            .get(store_path)
            .ok_or_else(|| BuildError::Invalid(format!("missing relocated object {store_path}")))?;
        let store_name = store_path
            .strip_prefix("/nix/store/")
            .ok_or_else(|| BuildError::Invalid("expected an absolute store path".into()))?;
        if matches!(&input, crate::Input::Source(name) if name != store_name) {
            return Err(BuildError::Invalid("source path mismatch".into()));
        }
        closure.remove(*path);
        let encoded = serde_json::to_vec(&(
            "mise-pkg-staged-v1",
            report.transform_version,
            store_path,
            &objects,
        ))?;
        Ok(Self {
            input,
            store_name: store_name.into(),
            path: path.to_path_buf(),
            closure,
            receipt_sha256: Sha256::digest(encoded).into(),
        })
    }
}
