use super::FlakeSources;
use super::fetch::evaluation_text;
use crate::{BuildError, LockedFlakeBundle};
use BuildError::Invalid;
use jdix_nix_eval::verified;
use jdix_store::source::VerifiedSource;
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
            .map_err(|err| Invalid(format!("flake declarations: {}", evaluation_text(&err))))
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
