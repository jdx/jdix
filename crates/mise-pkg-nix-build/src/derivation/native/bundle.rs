use super::{NativeIdentity, StagedBuilder, host_system};
use crate::{BuildError, BuildPlan};
use BuildError::{Invalid, Unsupported};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

/// In-memory sources rooted at `flake.nix` and a separately pinned root-only
/// lock. Authenticate both expected digests independently of this input.
pub struct LockedFlakeBundle<'a> {
    pub sources: &'a BTreeMap<String, String>,
    pub sources_sha256: [u8; 32],
    pub lock: &'a str,
    pub lock_sha256: [u8; 32],
    pub package: &'a str,
}

impl LockedFlakeBundle<'_> {
    /// Compute the source pin over every member, including unused files.
    /// Use this on trusted sources to produce a pin. Computing a digest alone
    /// does not authenticate a bundle or validate its imports.
    pub fn digest(sources: &BTreeMap<String, String>) -> Result<[u8; 32], BuildError> {
        // Bound hashing before the evaluator validates virtual paths and syntax.
        if sources.len() > 128 || !sources.contains_key("flake.nix") {
            return Err(Invalid(
                "expected up to 128 sources including flake.nix".into(),
            ));
        }
        let mut remaining = 1024 * 1024;
        let mut hash = Sha256::new();
        hash.update(b"mise-pkg-nix-source-bundle-v1\0");
        hash.update((sources.len() as u64).to_be_bytes());
        for (path, text) in sources {
            if path.len() > 512 || text.len() > remaining {
                return Err(Invalid("source bundle exceeds the evaluator limits".into()));
            }
            remaining -= text.len();
            for field in [path, text] {
                hash.update((field.len() as u64).to_be_bytes());
                hash.update(field.as_bytes());
            }
        }
        Ok(hash.finalize().into())
    }
}

impl BuildPlan {
    /// Plan a pinned Linux or macOS package with [mise_pkg_nix_eval::plan_locked_package_bundle].
    /// Imports read only the authenticated source map. No source is mounted.
    /// The trust, isolation and immutability requirements of
    /// [Self::from_locked_flake] apply through [Self::execute_trusted].
    pub fn from_locked_flake_bundle(
        flake: &LockedFlakeBundle<'_>,
        store: &Path,
        builder: &StagedBuilder<'_>,
    ) -> Result<Self, BuildError> {
        if !cfg!(any(target_os = "linux", target_os = "macos")) {
            return Err(Unsupported(
                "native builds require Linux Bubblewrap or macOS sandbox-exec".into(),
            ));
        }
        if flake.lock.len() > 16 * 1024 {
            return Err(Invalid("flake lock exceeds 16 KiB".into()));
        }
        if Sha256::digest(flake.lock)[..] != flake.lock_sha256
            || LockedFlakeBundle::digest(flake.sources)? != flake.sources_sha256
        {
            return Err(Invalid("flake bundle or lock digest mismatch".into()));
        }
        let identity = NativeIdentity {
            policy: if cfg!(target_os = "macos") {
                "mise-pkg-native-bundle-seatbelt-v1"
            } else {
                "mise-pkg-native-bundle-bwrap-v1"
            },
            source_sha256: flake.sources_sha256,
            lock_sha256: flake.lock_sha256,
            package: flake.package,
        };
        let package = mise_pkg_nix_eval::plan_locked_package_bundle(
            flake.sources,
            flake.lock,
            &host_system(),
            flake.package,
        );
        Self::prepare_native(identity, package, store, builder)
    }
}
