use super::FlakeSources;
use crate::{BuildError, LockedFlakeBundle};
use BuildError::Invalid;
use mise_pkg_nix_eval::verified;
use mise_pkg_store::source::VerifiedSource;
use std::collections::BTreeMap;

type Files = BTreeMap<String, String>;

impl FlakeSources<'_> {
    /// Authenticate the root source bundle and check every flake's declared
    /// inputs against the original, unresolved lock edges. Supply an independently
    /// trusted [LockedFlakeBundle::digest] of the full root map.
    ///
    /// The root and selected input directories together must fit 128 files and
    /// 1 MiB of UTF-8 text, with canonical paths up to 512 bytes. Source-only
    /// inputs share these limits and skip flake parsing. Symlinks are unsupported.
    /// This does not evaluate outputs, follow imports or authorize a build.
    pub fn check_declarations(
        &self,
        root: &BTreeMap<String, String>,
        root_sha256: [u8; 32],
    ) -> Result<(), BuildError> {
        let archives = self.archives(root, root_sha256)?;
        verified::check_declarations(root, self.lock(), &archives)
            .map_err(|err| Invalid(format!("flake declarations: {err}")))
    }

    /// Plan a package from the authenticated root and locked input archives.
    /// Supply the same independently trusted bundle digest as for
    /// [Self::check_declarations]. All declaration checks run before evaluation.
    ///
    /// Non-root inputs expose the verified full archive's `narHash`, even
    /// when a subdirectory was selected. Root metadata remains unavailable.
    /// Returns untrusted attributes only. This never runs a builder, fetches
    /// a source or grants permission to execute the returned plan.
    pub fn plan_package(
        &self,
        root: &BTreeMap<String, String>,
        root_sha256: [u8; 32],
        system: &str,
        package: &str,
    ) -> Result<mise_pkg_nix_eval::PackagePlan, BuildError> {
        let archives = self.archives(root, root_sha256)?;
        verified::plan_package(root, self.lock(), &archives, system, package)
            .map_err(|err| Invalid(format!("flake package: {err}")))
    }

    fn archives(
        &self,
        root: &Files,
        root_sha256: [u8; 32],
    ) -> Result<BTreeMap<String, &VerifiedSource<'_>>, BuildError> {
        if LockedFlakeBundle::digest(root)? != root_sha256 {
            return Err(Invalid("root source bundle digest mismatch".into()));
        }
        Ok(self
            .sources
            .iter()
            .map(|(label, source)| (label.clone(), &source.tree))
            .collect())
    }
}
