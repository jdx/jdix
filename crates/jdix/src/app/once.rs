//! For a command that opens one flake for each of its outputs: decide on
//! each flake's settings once. Forward every other method, as a default could differ
//! from what the policy inside does.
use jdix_flake::TrustPolicy;
use jdix_flake::nix_config::Applied;
use jdix_flake::source::Flake;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// What a decision was about: the flake, and exactly the settings it asked for.
type Subject = (String, PathBuf, String, BTreeMap<String, String>);

/// Reuses a decision while the same flake asks for the same settings.
pub struct Trust<T> {
    inner: T,
    decided: RefCell<BTreeMap<Subject, Applied>>,
}

impl<T> Trust<T> {
    pub fn new(inner: T) -> Self {
        Self {
            inner,
            decided: RefCell::default(),
        }
    }
}

impl<T: TrustPolicy> TrustPolicy for Trust<T> {
    fn decide(
        &self,
        flake: &Flake,
        settings: &BTreeMap<String, String>,
    ) -> jdix_flake::Result<Applied> {
        let subject = (
            flake.url(),
            flake.root.clone(),
            flake.flake_dir.clone(),
            settings.clone(),
        );
        if let Some(applied) = self.decided.borrow().get(&subject) {
            return Ok(applied.clone());
        }
        let applied = self.inner.decide(flake, settings)?;
        self.decided.borrow_mut().insert(subject, applied.clone());
        Ok(applied)
    }

    fn network_builds(&self, flake: &Flake, derivations: &[String]) -> jdix_flake::Result<()> {
        self.inner.network_builds(flake, derivations)
    }

    fn network_builds_in_evaluation(
        &self,
        flake: &Flake,
        derivations: &[String],
    ) -> jdix_flake::Result<()> {
        self.inner.network_builds_in_evaluation(flake, derivations)
    }

    fn go_modules(
        &self,
        flake: &Flake,
        requests: &[jdix_nix_build::GoProxyRequest],
    ) -> jdix_flake::Result<bool> {
        self.inner.go_modules(flake, requests)
    }

    fn go_proxy(
        &self,
        flake: &Flake,
        requests: &[jdix_nix_build::GoProxyRequest],
    ) -> jdix_flake::Result<Option<jdix_nix_build::PublicGoProxy>> {
        self.inner.go_proxy(flake, requests)
    }

    fn go_settings(&self) -> jdix_flake::Result<jdix_nix_build::GoSettings> {
        self.inner.go_settings()
    }
}
