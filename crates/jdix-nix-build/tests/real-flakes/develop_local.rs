//! Realize one dev shell's inputs with local builds: what the mirror of
//! cache.nixos.org lacks is fetched or built in the host sandbox (Bubblewrap
//! on Linux, Seatbelt on macOS), then a command runs in the shell, and the
//! receipt restores it offline. Unlike
//! `develop`, which only stages from the cache, this measures what local
//! builds add.
use super::realize::{CACHE, Mirror, plan_json, private_dir};
use super::{DirCache, git_snapshot, installable, offline, smoke_command, tail};
use jdix_nix_build::{
    BuildDirs, BuildError, DevShellPlan, LockedFetchPolicy, LockedFetches, MaxJobs, PlanOptions,
};
use jdix_store::Client;
use serde_json::{Value, json};
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Instant;

/// Run a command in the development shell with the sandbox /bin/sh, which
/// every shell has: stdenv setup, no hook, no project files, no network.
/// `REAL_FLAKES_SMOKE` replaces the fixed command with a script that must
/// exit successfully.
#[cfg(target_os = "linux")]
fn run(
    plan: &DevShellPlan,
    _work: &Path,
    script: Option<&str>,
) -> Result<std::process::Output, BuildError> {
    plan.run_trusted(&smoke_command(
        "/bin/sh",
        &["/bin/sh", "-c", "echo dev-shell-ok"],
        script,
    ))
}

/// macOS runs a command name from the shell's PATH in a relocated copy of
/// the inputs, or in place in the system store. `sh` is stdenv's Bash, on
/// PATH in every stdenv shell.
#[cfg(target_os = "macos")]
fn run(
    plan: &DevShellPlan,
    work: &Path,
    script: Option<&str>,
) -> Result<std::process::Output, BuildError> {
    let scratch = private_dir(&work.join("x"))?;
    let argv = smoke_command("sh", &["sh", "-c", "echo dev-shell-ok"], script);
    if system_store() {
        plan.run_in_system_store_trusted(&scratch, &argv)
    } else {
        plan.run_relocated_trusted(&scratch, &argv)
    }
}

/// With `REAL_FLAKES_SYSTEM_STORE` set, the store is the user's
/// `/nix/store` (`mise-pkg store system setup`) instead of a private
/// directory under the work directory, and nothing is relocated. Empty it
/// before a cold run.
fn system_store() -> bool {
    std::env::var_os("REAL_FLAKES_SYSTEM_STORE").is_some_and(|s| !s.is_empty())
}

/// The smoke result, with its `seconds`: `nix develop --command` times the
/// command too, so the scoreboard adds them to a shell's times.
fn smoke_shell(plan: &DevShellPlan, work: &Path, script: Option<&str>) -> Value {
    let start = Instant::now();
    let mut result = smoke_result(run(plan, work, script), script.is_some());
    result["seconds"] = json!(start.elapsed().as_secs_f64());
    result
}

fn smoke_result(ran: Result<std::process::Output, BuildError>, custom: bool) -> Value {
    match ran {
        Ok(output)
            if output.status.success()
                && (custom || output.stdout.starts_with(b"dev-shell-ok")) =>
        {
            json!({"status": "ok", "stdout": tail(&output.stdout, 300)})
        }
        Ok(output) => {
            let stderr = tail(&output.stderr, 600);
            json!({"status": "error", "error": format!("{}: {stderr}", output.status)})
        }
        Err(err) => json!({"status": "error", "error": err.to_string()}),
    }
}

/// `develop-local` takes the arguments of `realize`, for a shell selection.
/// `before` stages the inputs from the cache alone, as `mise flake develop`
/// did. `cold` plans and realizes them with local builds into empty
/// directories and runs a command in the shell. `warm` restores the same
/// inputs from the receipt, offline, and runs the command again.
pub fn develop(args: &[String]) -> Value {
    let [nars, mirror, mode, work, system, kind, name, git @ ..] = args else {
        panic!(
            "develop-local <nars> <mirror> <online|offline> <work> <system> <kind> <name> <project> <tracked> <rev> <lastModified>"
        )
    };
    let nars = DirCache(nars.into());
    let smoke_script = match super::smoke_override() {
        Ok(script) => script,
        Err(err) => return super::error_json("setup", &err),
    };
    let root = match git_snapshot(git) {
        Ok(root) => root,
        Err(err) => return super::error_json("snapshot", &err),
    };
    let go_proxy = match super::reviewed_go_proxy(&root, git) {
        Ok(proxy) => proxy,
        Err(err) => return super::error_json("go-proxy", &err),
    };
    let inputs = match root.fetch_available(&nars, offline) {
        Ok(inputs) => inputs,
        Err(err) => return super::error_json("inputs", &err),
    };
    let fetches = LockedFetches::new(&nars, LockedFetchPolicy::default(), offline);
    // With `REAL_FLAKES_IFD`, import from derivation as `eval` did, so a
    // selection that matched that way is realized from the same closure.
    let mut imports = Value::Null;
    let resolved = match super::resolve_selection(
        &root,
        &inputs,
        system,
        installable(kind, name),
        &fetches,
        (Some(Path::new(mirror)), mode == "online"),
        &mut imports,
    ) {
        Ok(Ok(resolved)) => resolved,
        Ok(Err(err)) => return super::error_json("eval", &err),
        Err(err) => return super::error_json("setup", &err),
    };
    let closure = resolved.closure;
    let mut mirror = Mirror {
        dir: mirror.into(),
        online: mode == "online",
        requests: 0,
        downloads: 0,
    };
    let work = Path::new(work);
    let client = Client::default();
    let dir = |name: &str| private_dir(&work.join(name));

    let start = Instant::now();
    let before = if system_store() {
        json!({"status": "skipped"})
    } else { match dir("s0").map_err(BuildError::from).and_then(|store| {
        root.dev_shell_recorded(&closure, &client, &store, |key| {
            mirror.get("cache", key, &format!("{CACHE}{key}"))
        })
    }) {
        Ok(_) => json!({"status": "ok", "seconds": start.elapsed().as_secs_f64()}),
        Err(err) => json!({
            "status": "error",
            "error": err.to_string(),
            "seconds": start.elapsed().as_secs_f64(),
        }),
    } };

    let store = if system_store() {
        Ok(std::path::PathBuf::from("/nix/store"))
    } else {
        dir("s")
    };
    let (store, builds) = match (store, dir("b")) {
        (Ok(store), Ok(builds)) => (store, builds),
        (Err(err), _) | (_, Err(err)) => return super::error_json("directories", &err),
    };
    let dirs = BuildDirs::new(&store, &builds);
    // As much parallelism as scoreboard.py gives Nix.
    let mut options = PlanOptions::new()
        .with_inputs(&inputs)
        .with_fetches(&fetches)
        .with_cores(1)
        .with_max_jobs(MaxJobs::Limit(NonZeroU32::MIN));
    if let Some(proxy) = &go_proxy {
        options = options.with_public_go_proxy(proxy);
    }
    let start = Instant::now();
    let planned = match root.plan_dev_shell_recorded(&closure, &client, dirs, options, |key| {
        mirror.get("cache", key, &format!("{CACHE}{key}"))
    }) {
        Ok(planned) => planned,
        Err(err) => {
            let mut value = super::error_json("plan", &err);
            value["before"] = before;
            value["drv_path"] = json!(closure.drv_path);
            return value;
        }
    };
    let plan_seconds = start.elapsed().as_secs_f64();
    let summary = plan_json(planned.plan());
    let realized =
        planned.realize_dev_shell_trusted_with_requests(&closure, |request| {
            mirror.upstream(request)
        });
    let realize_seconds = start.elapsed().as_secs_f64();
    let (shell, receipt) = match realized {
        Ok(result) => result,
        Err(err) => {
            return json!({
                "status": "error",
                "stage": "realize",
                "error": err.to_string(),
                "before": before,
                "drv_path": closure.drv_path,
                "plan": summary,
                "plan_seconds": plan_seconds,
                "seconds": realize_seconds,
            });
        }
    };
    let cold_smoke = smoke_shell(&shell, work, smoke_script.as_deref());
    let start = Instant::now();
    let warm = receipt
        .restore_dev_shell(&root, &closure, &client, dirs, options)
        .map(|shell| {
            (
                start.elapsed().as_secs_f64(),
                smoke_shell(&shell, work, smoke_script.as_deref()),
            )
        });
    let warm = match warm {
        Ok((seconds, smoke)) => json!({"status": "ok", "seconds": seconds, "smoke": smoke}),
        Err(err) => json!({"status": "error", "error": err.to_string()}),
    };
    let ok = cold_smoke["status"] == "ok" && warm["status"] == "ok" && warm["smoke"]["status"] == "ok";
    json!({
        "status": if ok { "ok" } else { "error" },
        "stage": "develop-local",
        "before": before,
        "drv_path": closure.drv_path,
        "plan": summary,
        "plan_seconds": plan_seconds,
        "seconds": realize_seconds,
        "smoke": cold_smoke,
        // The shell hook never runs here; this only records that one exists.
        "hook": shell.shell_hook().is_some(),
        "warm": warm,
        "system_store": system_store(),
        "mirror_requests": mirror.requests,
        "mirror_downloads": mirror.downloads,
    })
}
