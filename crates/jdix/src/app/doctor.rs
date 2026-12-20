//! `jdix doctor`: what jdix needs from this machine, one line per check.
//! Fails when a check that every build depends on fails.
use super::{Context, Error, Result, dirs};
use jdix_nix_build::{SandboxCheck, check_sandbox};
use std::path::{Path, PathBuf};

/// The bytes before a store object's name in `/nix/store/<hash>-<name>`.
/// A relocated path replaces them with `<root>/<id>/r/<alias>`, so the
/// prefix has to leave room for an alias.
const STORE_PREFIX_BYTES: usize = "/nix/store/".len() + 32 + 1;

/// The `<id>/r/` jdix adds below the root.
const PREFIX_SUFFIX_BYTES: usize = "/xx/r/".len();

enum Status {
    Ok,
    Warn,
    Fail,
}

fn line(status: Status, check: &str, detail: &str) -> bool {
    let mark = match status {
        Status::Ok => "ok",
        Status::Warn => "warn",
        Status::Fail => "FAIL",
    };
    println!("{mark:>4}  {check}: {detail}");
    !matches!(status, Status::Fail)
}

pub fn doctor(ctx: &Context) -> Result<()> {
    let mut healthy = true;

    healthy &= match check_sandbox() {
        Ok(SandboxCheck::Verified) => line(Status::Ok, "build sandbox", "verified"),
        Ok(SandboxCheck::Unverified) => line(
            Status::Warn,
            "build sandbox",
            "started, but the probe did not run; builds may fail",
        ),
        Err(err) => line(Status::Fail, "build sandbox", &err.to_string()),
    };

    healthy &= match dirs::root_from(ctx.config.root.as_deref()) {
        Ok(root) => {
            let used = root.as_os_str().len() + PREFIX_SUFFIX_BYTES;
            if used >= STORE_PREFIX_BYTES {
                line(
                    Status::Fail,
                    "store root",
                    &format!(
                        "{} is too long: relocated paths need {used} of {STORE_PREFIX_BYTES} bytes before the alias; set JDIX_ROOT to a shorter directory",
                        root.display()
                    ),
                )
            } else {
                line(
                    Status::Ok,
                    "store root",
                    &format!(
                        "{} ({used} of {STORE_PREFIX_BYTES} prefix bytes)",
                        root.display()
                    ),
                )
            }
        }
        Err(err) => line(Status::Fail, "store root", &err.to_string()),
    };

    healthy &= match dirs::cache_from(ctx.config.cache_dir.as_deref()) {
        Ok(cache) => line(Status::Ok, "source cache", &cache.display().to_string()),
        Err(err) => line(Status::Fail, "source cache", &err.to_string()),
    };

    let caches = ctx.config.substituters.join(" ");
    if ctx.config.substituters.is_empty() {
        line(
            Status::Warn,
            "substituters",
            "none; every package builds locally",
        );
    } else {
        line(
            Status::Ok,
            "substituters",
            &format!(
                "{caches} ({} trusted keys)",
                ctx.config.trusted_public_keys.len()
            ),
        );
    }

    match nix_on_path() {
        Some((path, Some(target))) if is_jdix(&target) => line(
            Status::Ok,
            "nix symlink",
            &format!("{} -> {}", path.display(), target.display()),
        ),
        Some((path, _)) => line(
            Status::Warn,
            "nix symlink",
            &format!(
                "{} is another nix, not jdix; the shim is still available as 'jdix nix'",
                path.display()
            ),
        ),
        None => line(
            Status::Ok,
            "nix symlink",
            "none; use 'jdix nix', or link nix to jdix for direnv and scripts",
        ),
    };

    if healthy { Ok(()) } else { Err(Error::Exit(1)) }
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
