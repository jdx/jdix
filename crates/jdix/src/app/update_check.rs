//! Passive update notifier for the native `jdix` CLI.
//!
//! Checks the latest GitHub release for `jdx/jdix` at most once every 24 hours,
//! caching the timestamp and latest tag in `<cache_dir>/update-check.json`.
//! Strictly disabled in CI, AI agents (`mise-agent-env`), non-TTY stderr,
//! `nix` shim mode, `--offline`, `-q`/`--quiet`, unit tests, or when
//! `JDIX_NO_UPDATE_CHECK` is set.
//!
//! All network and I/O errors are swallowed silently so an unreachable endpoint
//! never disrupts CLI output.

use super::dirs;
use jdix_flake::http::{self, Http};
use jdix_ui::Situation;
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const LATEST_RELEASE_URL: &str = "https://api.github.com/repos/jdx/jdix/releases/latest";
const CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;
const CONNECT_TIMEOUT_SECS: u64 = 2;
const MAX_RELEASE_BYTES: u64 = 256 * 1024;
pub const OPT_OUT_VAR: &str = "JDIX_NO_UPDATE_CHECK";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CacheEntry {
    checked_at: u64,
    latest: String,
}

#[derive(Deserialize)]
struct LatestRelease {
    tag_name: String,
}

/// Check for a newer `jdix` release and print a short notice on stderr if one is available.
pub fn check_and_notify(cache_dir_override: Option<&Path>, offline: bool, quiet: bool) {
    if cfg!(test) {
        return;
    }
    let situation = Situation::detect();
    if !should_check(&situation, offline, quiet, |name| std::env::var_os(name)) {
        return;
    }
    let Ok(cache_dir) = dirs::cache_from(cache_dir_override) else {
        return;
    };
    let current = env!("CARGO_PKG_VERSION");
    let Some(latest) = latest_version(&cache_dir.join("update-check.json")) else {
        return;
    };
    if !is_newer(&latest, current) {
        return;
    }
    eprintln!();
    eprintln!("  jdix {latest} is available (current: {current})");
    eprintln!("  upgrade: jdix self-update");
}

pub(crate) fn should_check(
    situation: &Situation,
    offline: bool,
    quiet: bool,
    env: impl Fn(&str) -> Option<OsString>,
) -> bool {
    if offline || quiet || !situation.stderr_tty || situation.ci || situation.agent {
        return false;
    }
    if let Some(val) = env(OPT_OUT_VAR) {
        let s = val.to_string_lossy();
        let trimmed = s.trim();
        if !(trimmed.is_empty() || trimmed == "0" || trimmed.eq_ignore_ascii_case("false")) {
            return false;
        }
    }
    true
}

fn latest_version(cache_path: &Path) -> Option<String> {
    let now = unix_now();
    if let Some(entry) = read_cache(cache_path)
        && now.saturating_sub(entry.checked_at) < CHECK_INTERVAL_SECS
    {
        return Some(entry.latest);
    }
    let latest = fetch_latest()?;
    let _ = write_cache(
        cache_path,
        &CacheEntry {
            checked_at: now,
            latest: latest.clone(),
        },
    );
    Some(latest)
}

fn fetch_latest() -> Option<String> {
    let client = Http {
        offline: false,
        connect_timeout: CONNECT_TIMEOUT_SECS,
        proxy: super::proxy(|name| std::env::var(name).ok()),
    };
    let body = client
        .send(
            LATEST_RELEASE_URL,
            &[("Accept", "application/vnd.github+json")],
            None,
        )
        .ok()?;
    let bytes = http::read_limited(body, MAX_RELEASE_BYTES).ok()?;
    let release: LatestRelease = serde_json::from_slice(&bytes).ok()?;
    let version = release.tag_name.trim().trim_start_matches('v');
    if version.is_empty() {
        return None;
    }
    Some(version.to_owned())
}

fn read_cache(path: &Path) -> Option<CacheEntry> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_cache(path: &Path, entry: &CacheEntry) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec(entry).map_err(std::io::Error::other)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    std::io::Write::write_all(&mut temp, &bytes)?;
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Compare two semver strings (`major.minor.patch`, with optional leading `v`
/// and optional `-prerelease`/`+build` suffix). Returns `true` iff `latest` is
/// strictly newer than `current`.
pub(crate) fn is_newer(latest: &str, current: &str) -> bool {
    let (Some(l), Some(c)) = (parse_semver(latest), parse_semver(current)) else {
        return false;
    };
    match l.core.cmp(&c.core) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        // Stable release is newer than a prerelease of the same version.
        std::cmp::Ordering::Equal => l.prerelease.is_none() && c.prerelease.is_some(),
    }
}

struct Semver<'a> {
    core: (u64, u64, u64),
    prerelease: Option<&'a str>,
}

fn parse_semver(input: &str) -> Option<Semver<'_>> {
    let s = input.trim().trim_start_matches('v');
    let without_build = s.split('+').next()?;
    let (core_str, prerelease) = match without_build.split_once('-') {
        Some((core, pre)) if !pre.is_empty() => (core, Some(pre)),
        Some(_) => return None,
        None => (without_build, None),
    };
    let mut parts = core_str.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Semver {
        core: (major, minor, patch),
        prerelease,
    })
}

/// Helper for tests and cache inspection.
#[cfg(test)]
fn cache_is_fresh(entry: &CacheEntry, now: u64) -> bool {
    now.saturating_sub(entry.checked_at) < CHECK_INTERVAL_SECS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attended() -> Situation {
        Situation {
            stdin_tty: true,
            stderr_tty: true,
            ci: false,
            prompts_disabled: false,
            agent: false,
            progress_disabled: false,
        }
    }

    fn no_env(_: &str) -> Option<OsString> {
        None
    }

    #[test]
    fn should_check_disables_in_all_non_interactive_or_opted_out_cases() {
        assert!(should_check(&attended(), false, false, no_env));
        assert!(!should_check(&attended(), true, false, no_env));
        assert!(!should_check(&attended(), false, true, no_env));
        assert!(!should_check(
            &Situation {
                stderr_tty: false,
                ..attended()
            },
            false,
            false,
            no_env
        ));
        assert!(!should_check(
            &Situation {
                ci: true,
                ..attended()
            },
            false,
            false,
            no_env
        ));
        assert!(!should_check(
            &Situation {
                agent: true,
                ..attended()
            },
            false,
            false,
            no_env
        ));
        assert!(!should_check(&attended(), false, false, |name| {
            (name == OPT_OUT_VAR).then(|| OsString::from("1"))
        }));
        assert!(should_check(&attended(), false, false, |name| {
            (name == OPT_OUT_VAR).then(|| OsString::from("0"))
        }));
        assert!(should_check(&attended(), false, false, |name| {
            (name == OPT_OUT_VAR).then(|| OsString::from("false"))
        }));
    }

    #[test]
    fn semver_comparison_handles_versions_and_prereleases() {
        assert!(is_newer("0.1.0", "0.0.4"));
        assert!(is_newer("v1.2.3", "1.2.2"));
        assert!(is_newer("1.0.0", "1.0.0-rc.1"));
        assert!(!is_newer("1.0.0-rc.1", "1.0.0"));
        assert!(!is_newer("0.0.4", "0.0.4"));
        assert!(!is_newer("0.0.3", "0.0.4"));
        assert!(!is_newer("not-a-version", "0.0.4"));
        assert!(!is_newer("0.1.0", ""));
    }

    #[test]
    fn cache_round_trips_and_respects_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jdix").join("update-check.json");
        let entry = CacheEntry {
            checked_at: 1_700_000_000,
            latest: "0.2.0".to_owned(),
        };
        write_cache(&path, &entry).unwrap();
        let loaded = read_cache(&path).unwrap();
        assert_eq!(loaded, entry);
        assert!(cache_is_fresh(&loaded, 1_700_000_000 + 3600));
        assert!(!cache_is_fresh(
            &loaded,
            1_700_000_000 + CHECK_INTERVAL_SECS
        ));
    }
}
