//! Realize one package through `ClosurePlan`: cache hits from a local mirror
//! of cache.nixos.org, local builds for the rest, then relocation into a
//! private prefix. `online` fills the mirror; `offline` fails closed on any
//! key the mirror lacks.
use super::{DirCache, git_snapshot, hex, installable, offline};
use mise_pkg_nix_build::{
    BuildCache, BuildError, ClosurePlan, DevShellPlan, LocalFlake, LockedFetchPolicy,
    LockedFetches, Request,
};
use mise_pkg_store::Client;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Cursor};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

const CACHE: &str = "https://cache.nixos.org/";

struct Mirror {
    dir: PathBuf,
    online: bool,
    requests: usize,
    downloads: usize,
}

impl Mirror {
    fn file(&self, namespace: &str, key: &str) -> PathBuf {
        self.dir
            .join(namespace)
            .join(hex(&Sha256::digest(key.as_bytes())))
    }

    /// NotFound only for a definite 404, as the planner requires.
    fn get(&mut self, namespace: &str, key: &str, url: &str) -> io::Result<Cursor<Vec<u8>>> {
        self.requests += 1;
        let file = self.file(namespace, key);
        let missing = file.with_extension("404");
        if let Ok(bytes) = fs::read(&file) {
            return Ok(Cursor::new(bytes));
        }
        if missing.exists() {
            return Err(io::ErrorKind::NotFound.into());
        }
        if !self.online {
            return Err(io::Error::other(format!("offline mirror lacks {url}")));
        }
        fs::create_dir_all(file.parent().unwrap())?;
        let tmp = file.with_extension(format!("part{}", std::process::id()));
        // Retry transport failures (curl's 000) and server errors only.
        let mut tries = 0;
        let (status, code) = loop {
            tries += 1;
            let status = Command::new("curl")
                .args([
                    // First, so no .curlrc is read.
                    "--disable",
                    "-sSL",
                    "--proto",
                    "=https",
                    "--proto-redir",
                    "=https",
                    "--max-redirs",
                    "3",
                    "--max-time",
                    "1800",
                    "--netrc-file",
                    "/dev/null",
                    "-w",
                    "%{http_code}",
                    "-o",
                ])
                .arg(&tmp)
                .arg("--")
                .arg(url)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .output()?;
            let code = String::from_utf8_lossy(&status.stdout).to_string();
            let transient = code == "000" || code.starts_with('5') || !status.status.success();
            if !transient || code == "404" || tries == 3 {
                break (status, code);
            }
            std::thread::sleep(std::time::Duration::from_secs(5 * tries));
        };
        // curl still reports 200 for a body cut short (exit 18), so only a
        // successful exit counts as a complete download.
        match code.as_str() {
            "200" if !status.status.success() => {
                let _ = fs::remove_file(&tmp);
                Err(io::Error::other(format!(
                    "GET {url}: curl {}: {}",
                    status.status,
                    String::from_utf8_lossy(&status.stderr).trim()
                )))
            }
            "200" => {
                fs::rename(&tmp, &file)?;
                self.downloads += 1;
                Ok(Cursor::new(fs::read(&file)?))
            }
            "404" => {
                let _ = fs::remove_file(&tmp);
                fs::write(missing, b"")?;
                Err(io::ErrorKind::NotFound.into())
            }
            _ => {
                let _ = fs::remove_file(&tmp);
                Err(io::Error::other(format!("GET {url}: HTTP {code}")))
            }
        }
    }
}

fn private_dir(path: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    path.canonicalize()
}

fn plan_json(plan: &ClosurePlan) -> Value {
    json!({
        "output": plan.output(),
        "store_path": plan.store_path(),
        "cached": plan.cached().len(),
        "fetches": plan.fetches().len(),
        "builds": plan.builds().len(),
        "build_drvs": plan.builds(),
        "fetch_drvs": plan.fetches(),
    })
}

fn attempt(
    root: &LocalFlake,
    closure: &mise_pkg_nix_eval::verified::FlakeClosure,
    fetches: &LockedFetches<'_, impl FnMut(&Request<'_>) -> io::Result<super::Response> + Send>,
    mirror: &mut Mirror,
    cache: &mut BuildCache,
    work: &Path,
    prefix: &Path,
) -> Result<Value, (Value, BuildError)> {
    let client = Client::default();
    let store = private_dir(&work.join("s")).map_err(|e| (json!({}), e.into()))?;
    let builds = private_dir(&work.join("b")).map_err(|e| (json!({}), e.into()))?;
    // Relocation needs an existing, empty, private prefix.
    let prefix = private_dir(prefix).map_err(|e| (json!({}), e.into()))?;
    let prefix = prefix.as_path();
    let start = Instant::now();
    let plan = root
        .plan_with_fetches(closure, None, (&client, &store, &builds), fetches, |key| {
            mirror.get("cache", key, &format!("{CACHE}{key}"))
        })
        .map_err(|e| (json!({"plan_seconds": start.elapsed().as_secs_f64()}), e))?;
    let plan_seconds = start.elapsed().as_secs_f64();
    let summary = plan_json(&plan);
    let report = plan
        .execute_trusted(
            cache,
            |url| mirror.get("upstream", url, url),
            prefix,
            prefix,
        )
        .map_err(|e| {
            (
                json!({"plan": summary.clone(), "plan_seconds": plan_seconds}),
                e,
            )
        })?;
    let package = &report.relocation.objects[0];
    Ok(json!({
        "plan": summary,
        "plan_seconds": plan_seconds,
        "seconds": start.elapsed().as_secs_f64(),
        "cached": report.cached.len(),
        "fetched": report.fetched.len(),
        "built": report.built.len(),
        "objects": report.relocation.objects.len(),
        "package_path": package.path,
        "package_store_path": package.source.store_path,
    }))
}

/// `realize <nars> <mirror> <online|offline> <work> <kind> <name> <project> <tracked> <rev> <lastModified>`
pub fn realize(args: &[String]) -> Value {
    let [nars, mirror, mode, work, kind, name, git @ ..] = args else {
        panic!(
            "realize <nars> <mirror> <online|offline> <work> <kind> <name> <project> <tracked> <rev> <lastModified>"
        )
    };
    let nars = DirCache(nars.into());
    let root = match git_snapshot(git) {
        Ok(root) => root,
        Err(err) => return super::error_json("snapshot", &err),
    };
    let inputs = match root.fetch_with(&nars, offline) {
        Ok(inputs) => inputs,
        Err(err) => return super::error_json("inputs", &err),
    };
    // Sources the evaluation locks itself come from the cache `eval` filled.
    let fetches = LockedFetches::new(&nars, LockedFetchPolicy::default(), offline);
    let resolved = match root.resolve_installable_with_fetches(
        &inputs,
        "x86_64-linux",
        installable(kind, name),
        &fetches,
    ) {
        Ok(resolved) => resolved,
        Err(err) => return super::error_json("eval", &err),
    };
    let closure = resolved.closure;
    let mut mirror = Mirror {
        dir: mirror.into(),
        online: mode == "online",
        requests: 0,
        downloads: 0,
    };
    let work = Path::new(work);
    let mut cache = BuildCache::default();
    let mut runs = Vec::new();
    // Cold: empty private store and build directories. Warm: the same
    // directories and in-process build receipts, into a second prefix.
    // Relocation needs prefixes shorter than every store path in the
    // closure, so these names stay short.
    for (label, prefix) in [("cold", "c"), ("warm", "w")] {
        let result = attempt(
            &root,
            &closure,
            &fetches,
            &mut mirror,
            &mut cache,
            work,
            &work.join(prefix),
        );
        match result {
            Ok(mut value) => {
                value["run"] = json!(label);
                runs.push(value);
            }
            Err((mut value, err)) => {
                value["run"] = json!(label);
                value["error"] = json!(err.to_string());
                runs.push(value);
                break;
            }
        }
    }
    let ok = runs.iter().all(|r| r.get("error").is_none());
    json!({
        "status": if ok { "ok" } else { "error" },
        "stage": "realize",
        "drv_path": closure.drv_path,
        "program": resolved.program,
        "runs": runs,
        "mirror_requests": mirror.requests,
        "mirror_downloads": mirror.downloads,
        "generated_sources": closure.generated_sources.keys().collect::<Vec<_>>(),
    })
}

/// Run a fixed command in the development shell: stdenv setup, no hook,
/// no project files, no network.
fn smoke_shell(plan: &DevShellPlan) -> Value {
    match plan.run_trusted(&["bash", "-c", "echo dev-shell-ok"]) {
        Ok(output) if output.status.success() && output.stdout.starts_with(b"dev-shell-ok") => {
            json!({"status": "ok"})
        }
        Ok(output) => {
            let stderr = &output.stderr[output.stderr.len().saturating_sub(600)..];
            let tail = String::from_utf8_lossy(stderr);
            json!({"status": "error", "error": format!("{}: {tail}", output.status)})
        }
        Err(err) => json!({"status": "error", "error": err.to_string()}),
    }
}

/// `develop` takes the arguments of `realize`, for a shell selection.
/// `before` stages the inputs from the cache alone, as `mise flake develop`
/// did. `cold` plans and realizes them with local builds into empty
/// directories and runs a command in the shell. `warm` restores the same
/// inputs from the receipt, offline, and runs the command again.
pub fn develop(args: &[String]) -> Value {
    let [nars, mirror, mode, work, kind, name, git @ ..] = args else {
        panic!(
            "develop <nars> <mirror> <online|offline> <work> <kind> <name> <project> <tracked> <rev> <lastModified>"
        )
    };
    let nars = DirCache(nars.into());
    let root = match git_snapshot(git) {
        Ok(root) => root,
        Err(err) => return super::error_json("snapshot", &err),
    };
    let inputs = match root.fetch_with(&nars, offline) {
        Ok(inputs) => inputs,
        Err(err) => return super::error_json("inputs", &err),
    };
    let fetches = LockedFetches::new(&nars, LockedFetchPolicy::default(), offline);
    let resolved = match root.resolve_installable_with_fetches(
        &inputs,
        "x86_64-linux",
        installable(kind, name),
        &fetches,
    ) {
        Ok(resolved) => resolved,
        Err(err) => return super::error_json("eval", &err),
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
    let before = match dir("s0").map_err(BuildError::from).and_then(|store| {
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
    };

    let (store, builds) = match (dir("s"), dir("b")) {
        (Ok(store), Ok(builds)) => (store, builds),
        (Err(err), _) | (_, Err(err)) => return super::error_json("directories", &err),
    };
    let start = Instant::now();
    let planned = match root.plan_dev_shell_recorded(&closure, &client, (&store, &builds), |key| {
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
        planned.realize_dev_shell_trusted_with_downloads(&closure, |url| {
            mirror.get("upstream", url, url)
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
    let cold_smoke = smoke_shell(&shell);
    let start = Instant::now();
    let warm = receipt
        .restore_dev_shell(&root, &closure, &client, (&store, &builds))
        .map(|shell| (start.elapsed().as_secs_f64(), smoke_shell(&shell)));
    let warm = match warm {
        Ok((seconds, smoke)) => json!({"status": "ok", "seconds": seconds, "smoke": smoke}),
        Err(err) => json!({"status": "error", "error": err.to_string()}),
    };
    let ok = cold_smoke["status"] == "ok" && warm["status"] == "ok" && warm["smoke"]["status"] == "ok";
    json!({
        "status": if ok { "ok" } else { "error" },
        "stage": "develop",
        "before": before,
        "drv_path": closure.drv_path,
        "plan": summary,
        "plan_seconds": plan_seconds,
        "seconds": realize_seconds,
        "smoke": cold_smoke,
        "warm": warm,
        "mirror_requests": mirror.requests,
        "mirror_downloads": mirror.downloads,
    })
}
