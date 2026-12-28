//! Shared contracts for native packages. Providers own version matching and solving.

pub mod checks;
mod env_code;
mod env_steering;
mod file_lock;
// Shared by the crates of jdix, no public API.
#[doc(hidden)]
pub mod git_error;
// Shared by the crates of jdix, no public API.
#[cfg(unix)]
#[doc(hidden)]
pub mod host_program;
mod links;
// Shared by the crates of jdix, no public API.
#[doc(hidden)]
pub mod ordered;
mod policy;
pub mod printable;
pub mod progress;
pub mod redact;
#[cfg(unix)]
pub mod sealed;
// Shared by the crates of jdix, no public API.
#[cfg(unix)]
#[doc(hidden)]
pub mod tree;
// Shared by the crates of jdix, no public API.
#[doc(hidden)]
pub mod unavailable;

pub use env_code::{
    CODE_BEARING, CODE_BEARING_PREFIXES, CodeClass, DATA_EXCEPTIONS, EnvPolicy, NUMERIC,
    RUNTIME_PATH_PREFIXES, RUNTIME_PATHS, carries_code, code_class, is_code_bearing,
};
pub use env_steering::{AGENT_SIGNS, STEERING, STEERING_PREFIXES, is_steering, steers};
pub use file_lock::FileLock;
pub use links::{
    is_fhs_directory_link, is_fhs_link, is_fhs_link_at, is_null_device_link, is_system_link,
    is_system_link_at,
};
pub use policy::{GroupPolicy, SelectionReason};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Nix,
    Brew,
    Conda,
}

/// Names a package in the source's own namespace. Requests are opaque to the selector.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PackageRequest {
    pub name: String,
    pub version: String,
    pub outputs: Vec<String>,
}

/// Paths computed after installation. Never serialize local paths into a portable lock.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PackageEnvironment {
    pub include_dirs: Vec<PathBuf>,
    pub library_dirs: Vec<PathBuf>,
    pub pkg_config_dirs: Vec<PathBuf>,
    pub cmake_prefixes: Vec<PathBuf>,
    pub runtime_dirs: Vec<PathBuf>,
}

/// Only a positive incompatibility finding permits trying another provider.
/// Network, authentication, verification and internal errors propagate through Result.
#[derive(Debug, Eq, PartialEq)]
pub enum Availability<T> {
    Available(T),
    Unsupported(String),
}

#[derive(Debug, Eq, PartialEq)]
pub struct Selection<T> {
    /// None if no eligible provider can satisfy the group.
    pub selected: Option<(Provider, T)>,
    pub skipped: Vec<(Provider, String)>,
}

/// Select a single provider for the entire group, in preference order. Pass a
/// singleton for an explicit source. Replay compatible locks before calling this.
/// [GroupPolicy::select] handles both steps for callers with provider locks.
pub fn select_group<T, E>(
    preference: &[Provider],
    mut solve: impl FnMut(Provider) -> Result<Availability<T>, E>,
) -> Result<Selection<T>, E> {
    let mut skipped = Vec::new();
    for (index, &provider) in preference.iter().enumerate() {
        if preference[..index].contains(&provider) {
            continue;
        }
        match solve(provider)? {
            Availability::Available(plan) => {
                return Ok(Selection {
                    selected: Some((provider, plan)),
                    skipped,
                });
            }
            Availability::Unsupported(reason) => skipped.push((provider, reason)),
        }
    }
    Ok(Selection {
        selected: None,
        skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::{Availability::*, Provider::*, *};

    #[test]
    fn skip_only_incompatible_providers() {
        let result = select_group(&[Brew, Brew, Conda, Nix], |provider| match provider {
            Brew => Ok(Unsupported("ncurses requires a fixed prefix".into())),
            Conda => Ok(Available(["sqlite", "readline"])),
            Nix => Err("must stop after the first solution"),
        })
        .unwrap();
        assert_eq!(result.selected, Some((Conda, ["sqlite", "readline"])));
        assert_eq!(
            result.skipped,
            [(Brew, "ncurses requires a fixed prefix".into())]
        );
    }

    #[test]
    fn failed_verification_stops_selection() {
        let result = select_group(&[Nix, Conda], |provider| match provider {
            Nix => Err("signature mismatch"),
            _ => Ok(Available(())),
        });
        assert_eq!(result, Err("signature mismatch"));
    }

    #[test]
    fn explicit_request_cannot_switch_sources() {
        let result = select_group(&[Brew], |_| {
            Ok::<_, ()>(Unsupported::<()>("no bottle".into()))
        })
        .unwrap();
        assert_eq!(result.selected, None);
        assert_eq!(result.skipped, [(Brew, "no bottle".into())]);
    }
}
