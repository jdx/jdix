//! Stage one dev shell's inputs from the local mirror of cache.nixos.org
//! and run a trivial command in it, as `nix develop --command` would. The
//! shell hook never runs and no project files are exposed. Inputs that are
//! not in the cache are not built: staging fails instead.
use super::realize::{Mirror, private_dir};
use super::{DirCache, git_snapshot, installable, offline, smoke_command};
use jdix_nix_build::{BuildError, DevShellPlan, LockedFetchPolicy, LockedFetches};
use jdix_store::Client;
use serde_json::{Value, json};
use std::path::Path;
use std::process::Output;
use std::time::Instant;

/// The command run in the shell, unless `REAL_FLAKES_SMOKE` names a `sh -c`
/// script. `uname` comes from stdenv's coreutils.
const COMMAND: [&str; 2] = ["uname", "-m"];
/// The shell for a `REAL_FLAKES_SMOKE` script: staging runs a command by
/// name, found on the shell's PATH.
const SHELL: &str = "sh";

#[cfg(target_os = "macos")]
fn run(plan: &DevShellPlan, work: &Path, script: Option<&str>) -> Result<Output, BuildError> {
    // Seatbelt has no mounts: the inputs are relocated under a scratch
    // directory, whose prefix must be shorter than every store path.
    let scratch = private_dir(&work.join("x"))?;
    plan.run_relocated_trusted(&scratch, &smoke_command(SHELL, &COMMAND, script))
}

#[cfg(target_os = "linux")]
fn run(plan: &DevShellPlan, _work: &Path, script: Option<&str>) -> Result<Output, BuildError> {
    plan.run_trusted(&smoke_command(SHELL, &COMMAND, script))
}

/// `develop <nars> <mirror> <online|offline> <work> <system> <name> <project> <tracked> <rev> <lastModified>`
///
/// Stages into an empty private store (cold) and runs the command twice:
/// once right after staging and once more with the inputs in place (warm).
pub fn develop(args: &[String]) -> Value {
    let [nars, mirror, mode, work, system, name, git @ ..] = args else {
        panic!(
            "develop <nars> <mirror> <online|offline> <work> <system> <name> <project> <tracked> <rev> <lastModified>"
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
    let inputs = match root.fetch_available(&nars, offline) {
        Ok(inputs) => inputs,
        Err(err) => return super::error_json("inputs", &err),
    };
    // Sources the evaluation locks itself come from the cache `eval` filled,
    // as for realization.
    let fetches = LockedFetches::new(&nars, LockedFetchPolicy::default(), offline);
    let closure = match root.resolve_installable_with_fetches(
        &inputs,
        system,
        installable("shell", name),
        &fetches,
    ) {
        Ok(resolved) => resolved.closure,
        Err(err) => return super::error_json("eval", &err),
    };
    // Staging supplies only the snapshot's and generated sources, so a
    // fetched tree the shell uses would end as a cache miss. Name it.
    match fetches.plan_sources(&closure) {
        Ok(fetched) if fetched.is_empty() => {}
        Ok(fetched) => {
            let paths: Vec<_> = fetched.into_keys().collect();
            let err = format!(
                "dev-shell staging takes no sources fetched during evaluation: {}",
                paths.join(", ")
            );
            let mut value = super::error_json("stage", &err);
            value["drv_path"] = json!(closure.drv_path);
            return value;
        }
        Err(err) => return super::error_json("stage", &err),
    }
    let mut mirror = Mirror {
        dir: mirror.into(),
        online: mode == "online",
        requests: 0,
        downloads: 0,
    };
    let work = Path::new(work);
    let store = match private_dir(&work.join("s")) {
        Ok(store) => store,
        Err(err) => return super::error_json("store", &err),
    };
    let client = Client::default();
    let start = Instant::now();
    let staged = root.dev_shell_recorded(&closure, &client, &store, |key| mirror.cache(key));
    let stage_seconds = start.elapsed().as_secs_f64();
    let plan = match staged {
        Ok((plan, _)) => plan,
        Err(err) => {
            let mut value = super::error_json("stage", &err);
            value["drv_path"] = json!(closure.drv_path);
            value["stage_seconds"] = json!(stage_seconds);
            return value;
        }
    };
    let mut runs = Vec::new();
    for label in ["cold", "warm"] {
        let start = Instant::now();
        let mut value = match run(&plan, work, smoke_script.as_deref()) {
            Ok(output) => json!({
                "exit": output.status.code(),
                "stdout": String::from_utf8_lossy(&output.stdout).trim(),
                "stderr": String::from_utf8_lossy(&output.stderr)
                    .chars()
                    .rev()
                    .take(1500)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect::<String>(),
            }),
            Err(err) => json!({"error": err.to_string()}),
        };
        value["run"] = json!(label);
        value["seconds"] = json!(start.elapsed().as_secs_f64());
        let ok = value["exit"] == json!(0);
        runs.push(value);
        if !ok {
            break;
        }
    }
    let ok = runs.len() == 2 && runs.iter().all(|r| r["exit"] == json!(0));
    json!({
        "status": if ok { "ok" } else { "error" },
        "stage": "develop",
        "drv_path": closure.drv_path,
        "command": smoke_command(SHELL, &COMMAND, smoke_script.as_deref()),
        "stage_seconds": stage_seconds,
        "hook": plan.shell_hook().is_some(),
        "runs": runs,
        "mirror_requests": mirror.requests,
        "mirror_downloads": mirror.downloads,
    })
}
