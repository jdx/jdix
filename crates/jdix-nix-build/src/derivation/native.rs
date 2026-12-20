use super::{STORE, host_system, name_byte, validate_staged};
use crate::{BuildError, BuildPlan, Input, StagedInput, paths};
use BuildError::{Invalid, Unsupported};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

mod bundle;
mod closure;
pub use bundle::LockedFlakeBundle;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use closure::AppProgram;

struct NativeIdentity<'a> {
    policy: &'static str,
    source_sha256: [u8; 32],
    lock_sha256: [u8; 32],
    package: &'a str,
}

/// Self-contained root files and a single package selection. Supply SHA-256
/// pins from a trusted source. A v7 lock alone does not pin the root flake.
pub struct LockedFlake<'a> {
    pub source: &'a str,
    pub source_sha256: [u8; 32],
    pub lock: &'a str,
    pub lock_sha256: [u8; 32],
    pub package: &'a str,
}

/// An independently approved original executable and its private binding.
/// The caller authenticates the staged source and its entire closure, including
/// the receipt and mapping. Pin the executable's *relocated* bytes.
pub struct StagedBuilder<'a> {
    pub executable: &'a str,
    pub executable_sha256: [u8; 32],
    pub input: &'a StagedInput,
}

impl BuildPlan {
    /// Evaluate one package for this Linux or macOS host with
    /// [jdix_nix_eval::plan_locked_package].
    /// No package code runs here. Only the approved builder's source object
    /// and verified closure are available as inputs. Literal store references
    /// in arguments lack input context in this subset and are unsupported.
    ///
    /// Keep the private store exclusively held and the staged trees immutable
    /// through [Self::execute_trusted]. Execution always requires the host
    /// sandbox: Bubblewrap on Linux, `sandbox-exec` on macOS.
    pub fn from_locked_flake(
        flake: &LockedFlake<'_>,
        store: &Path,
        builder: &StagedBuilder<'_>,
    ) -> Result<Self, BuildError> {
        if !cfg!(any(target_os = "linux", target_os = "macos")) {
            return Err(Unsupported(
                "native builds require Linux Bubblewrap or macOS sandbox-exec".into(),
            ));
        }
        if Sha256::digest(flake.source)[..] != flake.source_sha256
            || Sha256::digest(flake.lock)[..] != flake.lock_sha256
        {
            return Err(Invalid("flake source or lock digest mismatch".into()));
        }
        let identity = NativeIdentity {
            policy: if cfg!(target_os = "macos") {
                "mise-pkg-native-flake-seatbelt-v1"
            } else {
                "mise-pkg-native-flake-bwrap-v3"
            },
            source_sha256: flake.source_sha256,
            lock_sha256: flake.lock_sha256,
            package: flake.package,
        };
        let package = jdix_nix_eval::plan_locked_package(
            flake.source,
            flake.lock,
            &host_system(),
            flake.package,
        );
        Self::prepare_native(identity, package, store, builder)
    }

    fn prepare_native(
        identity: NativeIdentity<'_>,
        evaluated: Result<jdix_nix_eval::PackagePlan, jdix_nix_eval::Error>,
        store: &Path,
        builder: &StagedBuilder<'_>,
    ) -> Result<Self, BuildError> {
        let package = evaluated.map_err(|err| match err {
            jdix_nix_eval::Error::Unsupported(feature) => Unsupported(feature.into()),
            other => Invalid(format!("native package evaluation: {other}")),
        })?;
        if package.args.iter().any(|arg| arg.contains(STORE)) {
            return Err(Unsupported("store reference in native argument".into()));
        }
        let input = builder.input;
        if package.builder != builder.executable || !matches!(input.input, Input::Source(_)) {
            return Err(Invalid("expected the approved source builder".into()));
        }
        let relative = package
            .builder
            .strip_prefix(STORE)
            .and_then(|path| path.strip_prefix(&input.store_name))
            .and_then(|path| path.strip_prefix('/'))
            .filter(|path| {
                path.split('/')
                    .all(|part| !matches!(part, "" | "." | "..") && part.bytes().all(name_byte))
            })
            .ok_or_else(|| {
                Invalid("expected a canonical executable inside the staged object".into())
            })?;
        let bindings = validate_staged(store, [input])?;
        let executable = input.path.join(relative);
        let id = hex::encode(Sha256::digest(serde_json::to_vec(&(
            identity.policy,
            identity.source_sha256,
            identity.lock_sha256,
            identity.package,
            &package.system,
            &package.name,
            &package.builder,
            &package.args,
            builder.executable_sha256,
            bindings.prefix,
            input,
        ))?));
        let directory = store.join(&id);
        let env = BTreeMap::from([
            ("builder".into(), executable.to_str().unwrap().into()),
            ("name".into(), package.name),
            ("system".into(), package.system),
            ("outputs".into(), "out".into()),
            ("out".into(), directory.join("out").to_str().unwrap().into()),
        ]);
        let plan = Self {
            id,
            isolated: true,
            directory,
            builder: executable,
            builder_sha256: Some(builder.executable_sha256),
            args: package.args,
            env,
            inputs: bindings.inputs,
        };
        plan.verify_builder(builder.executable_sha256)?;
        Ok(plan)
    }

    pub(crate) fn verify_builder(&self, expected: [u8; 32]) -> Result<(), BuildError> {
        let path = paths::resolve(&self.builder, &self.inputs)?;
        let meta = path.metadata()?;
        if !meta.is_file() {
            return Err(Invalid("expected a regular builder".into()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 == 0 {
                return Err(Invalid("builder is not executable".into()));
            }
        }
        let mut hash = Sha256::new();
        std::io::copy(&mut fs::File::open(path)?, &mut HashWriter(&mut hash))?;
        if hash.finalize()[..] != expected {
            return Err(Invalid("private builder digest mismatch".into()));
        }
        Ok(())
    }
}

struct HashWriter<'a>(&'a mut Sha256);

impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
