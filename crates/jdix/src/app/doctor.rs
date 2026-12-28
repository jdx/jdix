//! `jdix doctor`: what jdix needs from this machine, one line per check.
//! Fails when a check that every build depends on fails.
use super::{Context, Error, Result, dirs, gpu, update_check};
use console::Style;
use jdix_core::host_program::{TRUE, refusals};
use jdix_nix_build::{SandboxCheck, check_sandbox};
use jdix_ui::Situation;
use serde::Serialize;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

/// The bytes before a store object's name in `/nix/store/<hash>-<name>`.
/// A relocated path replaces them with `<root>/<id>/r/<alias>`, so the
/// prefix has to leave room for an alias.
const STORE_PREFIX_BYTES: usize = "/nix/store/".len() + 32 + 1;

/// The `<id>/r/` jdix adds below the root.
const PREFIX_SUFFIX_BYTES: usize = "/xx/r/".len();

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub check: String,
    pub status: Status,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub healthy: bool,
    pub checks: Vec<Check>,
}

/// Collect all doctor checks without printing.
pub fn collect(ctx: &Context) -> DoctorReport {
    let mut checks = Vec::new();
    let mut push = |status: Status, check: &str, detail: String| {
        checks.push(Check {
            check: check.to_owned(),
            status,
            detail,
        });
    };

    match check_sandbox() {
        Ok(SandboxCheck::Verified) => push(Status::Ok, "build sandbox", "verified".into()),
        Ok(SandboxCheck::Unverified) => push(
            Status::Warn,
            "build sandbox",
            format!(
                "started, but the probe did not run; builds may fail{}",
                refusals(&[TRUE])
            ),
        ),
        Err(err) => push(Status::Fail, "build sandbox", err.to_string()),
    }

    match dirs::root_from(ctx.config.root.as_deref()) {
        Ok(root) => {
            let used = root.as_os_str().len() + PREFIX_SUFFIX_BYTES;
            if used >= STORE_PREFIX_BYTES {
                push(
                    Status::Fail,
                    "store root",
                    format!(
                        "{} is too long: relocated paths need {used} of {STORE_PREFIX_BYTES} bytes before the alias; set JDIX_ROOT to a shorter directory",
                        root.display()
                    ),
                );
            } else {
                push(
                    Status::Ok,
                    "store root",
                    format!(
                        "{} ({used} of {STORE_PREFIX_BYTES} prefix bytes)",
                        root.display()
                    ),
                );
            }
        }
        Err(err) => push(Status::Fail, "store root", err.to_string()),
    }

    match dirs::cache_from(ctx.config.cache_dir.as_deref()) {
        Ok(cache) => push(Status::Ok, "source cache", cache.display().to_string()),
        Err(err) => push(Status::Fail, "source cache", err.to_string()),
    }

    let caches = ctx.config.substituters.iter();
    let caches: Vec<_> = caches
        .map(|url| jdix_flake::http::redact_url(url))
        .collect();
    let caches = caches.join(" ");
    if ctx.config.substituters.is_empty() {
        push(
            Status::Warn,
            "substituters",
            "none; every package builds locally".into(),
        );
    } else {
        push(
            Status::Ok,
            "substituters",
            format!(
                "{caches} ({} trusted keys)",
                ctx.config.trusted_public_keys.len()
            ),
        );
    }

    match nix_on_path() {
        Some((path, Some(target))) if is_jdix(&target) => push(
            Status::Ok,
            "nix symlink",
            format!("{} -> {}", path.display(), target.display()),
        ),
        Some((path, _)) => push(
            Status::Warn,
            "nix symlink",
            format!(
                "{} is another nix, not jdix; the shim is still available as 'jdix nix'",
                path.display()
            ),
        ),
        None => push(
            Status::Ok,
            "nix symlink",
            "none; use 'jdix nix', or run 'jdix shim install' for direnv and scripts".into(),
        ),
    }

    let host = Path::new("/");
    if cfg!(target_os = "linux") {
        let detail = if !gpu::present(host) {
            "no GPU found"
        } else if gpu::provided(host) {
            "nixpkgs programs use /run/opengl-driver"
        } else if gpu::nvidia(host) {
            "nixpkgs programs cannot use NVIDIA's own driver; 'jdix run --gpu' supplies Mesa for other GPUs"
        } else {
            "nixpkgs programs need Mesa for OpenGL and Vulkan; supply it with 'jdix run --gpu'"
        };
        push(Status::Ok, "gpu drivers", detail.into());
    }

    let healthy = checks.iter().all(|c| c.status != Status::Fail);
    DoctorReport { healthy, checks }
}

pub fn doctor(ctx: &Context, json: bool) -> Result<()> {
    let report = collect(ctx);
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let color = use_color();
        for item in &report.checks {
            println!("{}", format_line(item, color));
        }
        update_check::check_and_notify(
            ctx.config.cache_dir.as_deref(),
            ctx.globals.offline,
            ctx.globals.verbosity < 0,
        );
    }
    if report.healthy {
        Ok(())
    } else {
        Err(Error::Exit(1))
    }
}

fn use_color() -> bool {
    std::io::stdout().is_terminal()
        && !Situation::detect().ci
        && std::env::var_os("NO_COLOR").is_none()
}

fn format_line(item: &Check, color: bool) -> String {
    let (raw, style) = match item.status {
        Status::Ok => ("  ok", Style::new().green().force_styling(color)),
        Status::Warn => ("warn", Style::new().yellow().force_styling(color)),
        Status::Fail => ("FAIL", Style::new().red().bold().force_styling(color)),
    };
    format!("{}  {}: {}", style.apply_to(raw), item.check, item.detail)
}

/// The first `nix` on PATH and what it resolves to.
fn nix_on_path() -> Option<(PathBuf, Option<PathBuf>)> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("nix"))
        .find(|candidate| candidate.is_file())
        .map(|found| {
            let target = std::fs::canonicalize(&found).ok();
            (found, target)
        })
}

fn is_jdix(target: &Path) -> bool {
    let current = std::env::current_exe().and_then(std::fs::canonicalize).ok();
    current.as_deref() == Some(target)
        || target.file_name().and_then(|n| n.to_str()) == Some("jdix")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::args::Globals;
    use crate::app::config::Config;

    #[test]
    fn format_line_plain_matches_column_layout() {
        let ok = Check {
            check: "source cache".into(),
            status: Status::Ok,
            detail: "/tmp/cache".into(),
        };
        assert_eq!(format_line(&ok, false), "  ok  source cache: /tmp/cache");
        let warn = Check {
            check: "substituters".into(),
            status: Status::Warn,
            detail: "none".into(),
        };
        assert_eq!(format_line(&warn, false), "warn  substituters: none");
        let fail = Check {
            check: "store root".into(),
            status: Status::Fail,
            detail: "too long".into(),
        };
        assert_eq!(format_line(&fail, false), "FAIL  store root: too long");
        // Colored output includes ANSI escapes.
        assert!(format_line(&fail, true).contains("\x1b["));
    }

    #[test]
    fn collect_produces_structured_json_report() {
        let ctx = Context {
            globals: Globals::default(),
            config: Config::default(),
            typed: None,
            builders: Default::default(),
            said: Default::default(),
        };
        let report = collect(&ctx);
        // Linux has one more, for GPU drivers.
        let count = 5 + usize::from(cfg!(target_os = "linux"));
        assert_eq!(report.checks.len(), count);
        let value = serde_json::to_value(&report).unwrap();
        assert!(value["healthy"].is_boolean());
        assert_eq!(value["checks"].as_array().unwrap().len(), count);
    }
}
