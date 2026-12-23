//! Realize one package through a recorded `ClosurePlan`: cache hits from a
//! local mirror of cache.nixos.org, local builds for the rest, then
//! relocation into a private prefix (cold). Then restore the receipt against
//! the same directories and reuse that prefix, as a second build of an
//! installed package would (warm). `online` fills the mirror; `offline`
//! fails closed on any key the mirror lacks.
use super::{DirCache, git_snapshot, hex, installable, offline};
#[cfg(target_os = "linux")]
use jdix_nix_build::GoVendorPackage;
use jdix_nix_build::{
    BuildDirs, BuildError, ClosurePlan, LocalBuildReceipt, LocalFlake, LockedFetchPolicy,
    LockedFetches, MaxJobs, PlanOptions, PublicGoProxy, SubstitutionReceipt,
};
use jdix_nix_eval::verified::FlakeClosure;
use jdix_store::Client;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::num::NonZeroU32;
use std::fs;
use std::io::{self, Cursor};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

pub(crate) const CACHE: &str = "https://cache.nixos.org/";

pub(crate) struct Mirror {
    pub(crate) dir: PathBuf,
    pub(crate) online: bool,
    pub(crate) requests: usize,
    pub(crate) downloads: usize,
}

impl Mirror {
    /// A narinfo or NAR from the mirror of cache.nixos.org.
    pub(crate) fn cache(&mut self, key: &str) -> io::Result<Cursor<Vec<u8>>> {
        self.get("cache", key, &format!("{CACHE}{key}"))
    }

    fn file(&self, namespace: &str, key: &str) -> PathBuf {
        self.dir
            .join(namespace)
            .join(hex(&Sha256::digest(key.as_bytes())))
    }

    /// NotFound only for a definite 404, as the planner requires.
    pub(crate) fn get(
        &mut self,
        namespace: &str,
        key: &str,
        url: &str,
    ) -> io::Result<Cursor<Vec<u8>>> {
        self.send(namespace, key, url, &[], None, false)
            .map(|(body, _)| body)
    }

    pub(crate) fn upstream(
        &mut self,
        request: &jdix_nix_build::Request<'_>,
    ) -> io::Result<Cursor<Vec<u8>>> {
        if request.headers.is_empty() && request.body.is_none() {
            return self.get("upstream", request.url, request.url);
        }
        let mut hasher = Sha256::new();
        hasher.update(request.url.as_bytes());
        hasher.update([0]);
        for (name, value) in request.headers {
            hasher.update(name.as_bytes());
            hasher.update(b": ");
            hasher.update(value.as_bytes());
            hasher.update(b"\r\n");
        }
        hasher.update([0]);
        if let Some(body) = request.body {
            hasher.update(body);
        }
        let key = format!("request:{}", hex(&hasher.finalize()));
        let (response, answered_by) = self.send(
            "upstream",
            &key,
            request.url,
            request.headers,
            request.body,
            request.final_url.is_some(),
        )?;
        if let (Some(final_url), Some(url)) = (request.final_url, answered_by) {
            let _ = final_url.set(url);
        }
        Ok(response)
    }

    fn send(
        &mut self,
        namespace: &str,
        key: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        // Whether the caller needs the URL that answered. Entries from before
        // the mirror kept it are fetched again online.
        wants_final_url: bool,
    ) -> io::Result<(Cursor<Vec<u8>>, Option<String>)> {
        use std::io::Write;
        use std::process::Stdio;
        self.requests += 1;
        let file = self.file(namespace, key);
        let missing = file.with_extension("404");
        // Runs share a mirror without a lock, so the URL that answered and its
        // body are one record, published by one rename.
        let answer = file.with_extension("answer");
        if wants_final_url && let Ok(record) = fs::read(&answer) {
            return read_answer(record);
        }
        let body_only = fs::read(&file).ok();
        // An entry that has a body was not missing before, so ask again.
        if body_only.is_none() && missing.exists() {
            return Err(io::ErrorKind::NotFound.into());
        }
        if let Some(bytes) = body_only
            && !(wants_final_url && self.online)
        {
            return Ok((Cursor::new(bytes), None));
        }
        if !self.online {
            return Err(io::Error::other(format!("offline mirror lacks {url}")));
        }
        fs::create_dir_all(file.parent().unwrap())?;
        let tmp = file.with_extension(format!("part{}", std::process::id()));
        // Retry transport failures (curl's 000), 429 and server errors only.
        let mut tries = 0;
        let (status, code, final_url) = loop {
            tries += 1;
            let mut cmd = Command::new("curl");
            cmd.args([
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
                "--globoff",
                "-w",
                "%{http_code} %{url_effective}",
                "-o",
            ])
            .arg(&tmp);
            if !headers.is_empty() || body.is_some() {
                cmd.arg("--compressed");
            }
            for (name, value) in headers {
                cmd.arg("-H").arg(format!("{name}: {value}"));
            }
            if body.is_some() {
                cmd.args(["--data-binary", "@-"]);
            }
            cmd.arg("--")
                .arg(url)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .envs(super::proxy_env())
                .stdin(if body.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = cmd.spawn()?;
            if let Some(body) = body
                && let Some(mut stdin) = child.stdin.take()
            {
                let _ = stdin.write_all(body);
            }
            let status = child.wait_with_output()?;
            let written = String::from_utf8_lossy(&status.stdout).to_string();
            let (code, final_url) = written.split_once(' ').unwrap_or((&written, url));
            let (code, final_url) = (code.to_owned(), final_url.to_owned());
            let transient = code == "000"
                || code == "408"
                || code == "429"
                || code.starts_with('5')
                || !status.status.success();
            if !transient || code == "404" || tries == 5 {
                break (status, code, final_url);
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
                self.downloads += 1;
                if !wants_final_url {
                    fs::rename(&tmp, &file)?;
                    return Ok((Cursor::new(fs::read(&file)?), None));
                }
                let mut record = format!("{final_url}\n").into_bytes();
                record.extend(fs::read(&tmp)?);
                fs::write(&tmp, &record)?;
                fs::rename(&tmp, &answer)?;
                read_answer(record)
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

/// Split a mirror record into its body and the URL that answered, which is the
/// first line.
fn read_answer(mut record: Vec<u8>) -> io::Result<(Cursor<Vec<u8>>, Option<String>)> {
    let end = record
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or_else(|| io::Error::other("mirror record lacks its URL"))?;
    let body = record.split_off(end + 1);
    record.pop();
    let url = String::from_utf8(record).map_err(io::Error::other)?;
    Ok((Cursor::new(body), Some(url)))
}

pub(crate) fn private_dir(path: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    path.canonicalize()
}

pub(crate) fn plan_json(plan: &ClosurePlan) -> Value {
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

#[cfg(target_os = "linux")]
struct VendorCandidate {
    drv: String,
    toolchain: String,
}

#[cfg(target_os = "linux")]
fn vendor_candidate(closure: &FlakeClosure) -> Option<VendorCandidate> {
    let pkg = closure.derivations.get(&closure.drv_path)?;
    let vendor_out = pkg.json["env"]["goModules"].as_str()?;
    let drv_base = pkg.json["inputs"]["drvs"].as_object()?.keys().find(|drv| {
        drv.ends_with("-go-modules.drv")
            && closure
                .derivations
                .get(&format!("/nix/store/{drv}"))
                .and_then(|node| node.outputs.get("out"))
                .map(String::as_str)
                == Some(vendor_out)
    })?;
    let drv = format!("/nix/store/{drv_base}");
    let vendor_node = closure.derivations.get(&drv)?;
    let toolchain = vendor_node.json["env"]["nativeBuildInputs"]
        .as_str()?
        .split_ascii_whitespace()
        .find(|path| {
            path.strip_prefix("/nix/store/")
                .filter(|base| base.len() > 33 && base.as_bytes()[32] == b'-')
                .and_then(|base| base[33..].strip_prefix("go-"))
                .is_some_and(|ver| ver.as_bytes().first().is_some_and(u8::is_ascii_digit))
        })?
        .to_owned();
    Some(VendorCandidate { drv, toolchain })
}

enum Receipt {
    Local(LocalBuildReceipt),
    Substitution(SubstitutionReceipt),
}

/// The cold run: substitute a cached input-addressed package directly with a
/// substitution receipt; otherwise plan with a local-build receipt, fetch and
/// build into empty private store and build directories, then relocate into
/// the empty prefix.
fn cold(
    root: &LocalFlake,
    package: (&FlakeClosure, &str),
    options: PlanOptions<'_>,
    #[cfg(target_os = "linux")] go_vendor: Option<&GoVendorPackage<'_>>,
    mirror: &mut Mirror,
    work: &Path,
) -> Result<(Value, Receipt), (Value, BuildError)> {
    let client = Client::default();
    let store = private_dir(&work.join("s")).map_err(|e| (json!({}), e.into()))?;
    let builds = private_dir(&work.join("b")).map_err(|e| (json!({}), e.into()))?;
    // Relocation needs an existing, empty, private prefix, shorter than
    // every store path in the closure, so the name stays short.
    let prefix = private_dir(&work.join("c")).map_err(|e| (json!({}), e.into()))?;
    let start = Instant::now();
    // Fixed outputs are fetched by their pinned hash via the local planner.
    let fixed = package
        .0
        .derivations
        .get(&package.0.drv_path)
        .is_some_and(|drv| drv.json["outputs"][package.1].get("hash").is_some());
    if !fixed {
        match ClosurePlan::substitute_recorded(
            package.0,
            package.1,
            &client,
            &store,
            &prefix,
            &prefix,
            |key| mirror.cache(key),
        ) {
            Ok(Some((report, receipt))) => {
                let elapsed = start.elapsed().as_secs_f64();
                let object = &report.objects[0];
                let summary = json!({
                    "output": package.1,
                    "store_path": object.source.store_path,
                    "cached": report.objects.len(),
                    "fetches": 0,
                    "builds": 0,
                    "build_drvs": [],
                    "fetch_drvs": [],
                });
                return Ok((
                    json!({
                        "plan": summary,
                        "plan_seconds": elapsed,
                        "seconds": elapsed,
                        "cached": report.objects.len(),
                        "fetched": 0,
                        "built": 0,
                        "objects": report.objects.len(),
                        "package_path": object.path,
                        "package_store_path": object.source.store_path,
                        "substituted": true,
                    }),
                    Receipt::Substitution(receipt),
                ));
            }
            Ok(None) => {}
            Err(err) => {
                return Err((json!({"plan_seconds": start.elapsed().as_secs_f64()}), err));
            }
        }
    }
    #[cfg(target_os = "linux")]
    let planned = if let Some(vendor) = go_vendor {
        let shared = std::cell::RefCell::new(&mut *mirror);
        vendor.plan_trusted(
            &client,
            (&store, &builds),
            Default::default(),
            |key| shared.borrow_mut().cache(key),
            |url| shared.borrow_mut().get("upstream", url, url),
        )
    } else {
        root.plan_recorded(
            package.0,
            package.1,
            &client,
            BuildDirs::new(&store, &builds),
            options,
            |key| mirror.cache(key),
        )
    };
    #[cfg(not(target_os = "linux"))]
    let planned = root.plan_recorded(
        package.0,
        package.1,
        &client,
        BuildDirs::new(&store, &builds),
        options,
        |key| mirror.cache(key),
    );
    let plan = planned.map_err(|e| (json!({"plan_seconds": start.elapsed().as_secs_f64()}), e))?;
    let plan_seconds = start.elapsed().as_secs_f64();
    let summary = plan_json(plan.plan());
    let failed = |e| {
        (
            json!({"plan": summary.clone(), "plan_seconds": plan_seconds}),
            e,
        )
    };
    let (local, receipt) = plan
        .realize_trusted_with_requests(|request| mirror.upstream(request))
        .map_err(failed)?;
    let report = local.relocate(&prefix, &prefix).map_err(failed)?;
    let object = &report.relocation.objects[0];
    Ok((
        json!({
            "plan": summary,
            "plan_seconds": plan_seconds,
            "seconds": start.elapsed().as_secs_f64(),
            "cached": report.cached.len(),
            "fetched": report.fetched.len(),
            "built": report.built.len(),
            "objects": report.relocation.objects.len(),
            "package_path": object.path,
            "package_store_path": object.source.store_path,
        }),
        Receipt::Local(receipt),
    ))
}

/// The warm run, as a second build of an installed package: restore or verify
/// the receipt offline against the same directories, which checks that every
/// input is still in place and builds or fetches nothing, and reuse the
/// prefix the cold run relocated into, as a host keeps its install. Nothing
/// is relocated again.
fn warm(
    root: &LocalFlake,
    package: (&FlakeClosure, &str),
    options: PlanOptions<'_>,
    #[cfg(target_os = "linux")] go_vendor: Option<&GoVendorPackage<'_>>,
    receipt: &Receipt,
    work: &Path,
    cold: &Value,
) -> Result<Value, (Value, BuildError)> {
    let client = Client::default();
    let store = work
        .join("s")
        .canonicalize()
        .map_err(|e| (json!({}), e.into()))?;
    let start = Instant::now();
    match receipt {
        Receipt::Local(receipt) => {
            let builds = work
                .join("b")
                .canonicalize()
                .map_err(|e| (json!({}), e.into()))?;
            #[cfg(target_os = "linux")]
            let restored = if let Some(vendor) = go_vendor {
                vendor.restore_package(receipt, &client, (&store, &builds))
            } else {
                receipt.restore_package(
                    root,
                    package.0,
                    package.1,
                    &client,
                    BuildDirs::new(&store, &builds),
                    options,
                )
            };
            #[cfg(not(target_os = "linux"))]
            let restored = receipt.restore_package(
                root,
                package.0,
                package.1,
                &client,
                BuildDirs::new(&store, &builds),
                options,
            );
            restored.map_err(|e| (json!({"seconds": start.elapsed().as_secs_f64()}), e))?;
        }
        Receipt::Substitution(receipt) => {
            let prefix = work
                .join("c")
                .canonicalize()
                .map_err(|e| (json!({}), e.into()))?;
            receipt
                .verify_relocated(package.0, package.1, &client, &store, &prefix)
                .map_err(|e| (json!({"seconds": start.elapsed().as_secs_f64()}), e))?;
        }
    }
    let installed = cold["package_path"].as_str().map(Path::new);
    if !installed.is_some_and(Path::exists) {
        return Err((
            json!({"seconds": start.elapsed().as_secs_f64()}),
            BuildError::Invalid("the cold run's prefix no longer holds the package".into()),
        ));
    }
    Ok(json!({
        "seconds": start.elapsed().as_secs_f64(),
        "reused_prefix": true,
        "objects": cold["objects"],
        "package_path": cold["package_path"],
        "package_store_path": cold["package_store_path"],
    }))
}

/// `realize <nars> <mirror> <online|offline> <work> <system> <kind> <name> <project> <tracked> <rev> <lastModified>`
pub fn realize(args: &[String]) -> Value {
    let [nars, mirror, mode, work, system, kind, name, git @ ..] = args else {
        panic!(
            "realize <nars> <mirror> <online|offline> <work> <system> <kind> <name> <project> <tracked> <rev> <lastModified>"
        )
    };
    let nars = DirCache(nars.into());
    let root = match git_snapshot(git) {
        Ok(root) => root,
        Err(err) => return super::error_json("snapshot", &err),
    };
    let go_proxy: Option<PublicGoProxy> = match super::reviewed_go_proxy(&root, git) {
        Ok(proxy) => proxy,
        Err(err) => return super::error_json("go-proxy", &err),
    };
    let inputs = match root.fetch_available(&nars, offline) {
        Ok(inputs) => inputs,
        Err(err) => return super::error_json("inputs", &err),
    };
    // Sources the evaluation locks itself come from the cache `eval` filled.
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
    let Some(output) = closure.output_name.clone() else {
        let mut value = super::error_json(
            "realize",
            &"the package names no output to build (`outputName` is not a string)",
        );
        value["drv_path"] = json!(closure.drv_path);
        return value;
    };
    let package = (&closure, output.as_str());
    // As much parallelism as scoreboard.py gives Nix.
    let mut options = PlanOptions::new()
        .with_inputs(&inputs)
        .with_fetches(&fetches)
        .with_cores(1)
        .with_max_jobs(MaxJobs::Limit(NonZeroU32::MIN));
    if let Some(proxy) = &go_proxy {
        options = options.with_public_go_proxy(proxy);
    }
    #[cfg(target_os = "linux")]
    let candidate = (fetches.fetched().next().is_none() && go_proxy.is_some())
        .then(|| vendor_candidate(&closure))
        .flatten();
    #[cfg(target_os = "linux")]
    let go_vendor = match (&go_proxy, &candidate) {
        (Some(proxy), Some(cand)) => {
            GoVendorPackage::new(&root, package, &cand.drv, &cand.toolchain, proxy)
                .ok()
                .map(|vendor| {
                    vendor
                        .with_inputs(&inputs)
                        .with_cores(1)
                        .with_max_jobs(MaxJobs::Limit(NonZeroU32::MIN))
                })
        }
        _ => None,
    };
    let mut runs = Vec::new();
    let cold_result = cold(
        &root,
        package,
        options,
        #[cfg(target_os = "linux")]
        go_vendor.as_ref(),
        &mut mirror,
        work,
    );
    match cold_result {
        Ok((mut value, receipt)) => {
            value["run"] = json!("cold");
            let warm = warm(
                &root,
                package,
                options,
                #[cfg(target_os = "linux")]
                go_vendor.as_ref(),
                &receipt,
                work,
                &value,
            );
            runs.push(value);
            runs.push(match warm {
                Ok(mut value) => {
                    value["run"] = json!("warm");
                    value
                }
                Err((mut value, err)) => {
                    value["run"] = json!("warm");
                    value["error"] = json!(err.to_string());
                    value
                }
            });
        }
        Err((mut value, err)) => {
            value["run"] = json!("cold");
            value["error"] = json!(err.to_string());
            runs.push(value);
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
