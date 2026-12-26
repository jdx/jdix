//! Native side of the real-flake comparison. See README.md.
//!
//! `fetch` downloads and verifies every locked input into a NAR cache.
//! `eval` reads only that cache and fails closed on a miss, unless
//! `REAL_FLAKES_FETCH=1` lets it download the sources evaluation locks
//! itself (`fetchTree`, `fetchTarball`) into the same cache. With
//! `REAL_FLAKES_IFD=<dir>`, `eval` realizes the outputs evaluation reads
//! (import from derivation) in private directories under `<dir>`, from
//! the cache.nixos.org mirror at `REAL_FLAKES_MIRROR` and local builds,
//! then replays the evaluation offline from the receipts. `realize`
//! plans and realizes one package through `ClosurePlan` against a local
//! binary cache mirror, and `develop` stages a dev shell from that mirror
//! and runs one command in it. Each takes the system to evaluate for, such
//! as `aarch64-darwin`.
use jdix_nix_build::{
    BuildError, ClosureProfile, Installable, LocalFlake, LockedFetchPolicy, LockedFetcher,
    LockedFetches, Request, SourceCache,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::Instant;

mod develop;
mod develop_local;
mod go_approvals;
#[cfg(target_os = "linux")]
mod ifd;
mod realize;

/// Verified input NARs, keyed by the SHA-256 of the SRI string.
pub(crate) struct DirCache(PathBuf);

impl DirCache {
    fn path(&self, nar_hash: &str) -> PathBuf {
        self.0
            .join(format!("{}.nar", hex(&Sha256::digest(nar_hash.as_bytes()))))
    }
}

impl SourceCache for DirCache {
    fn open(&self, nar_hash: &str) -> io::Result<Option<Box<dyn Read + '_>>> {
        match fs::File::open(self.path(nar_hash)) {
            Ok(file) => Ok(Some(Box::new(io::BufReader::new(file)))),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn store(&self, nar_hash: &str, nar: &[u8]) -> io::Result<()> {
        write_atomic(&self.path(nar_hash), nar)
    }

    // As the CLI does, keep a large input in files, which allows more than 1 GiB.
    fn spool(&self) -> Option<jdix_store::source::Spool> {
        Some(jdix_store::source::Spool::new(&self.0))
    }

    fn store_file(&self, nar_hash: &str, nar: &fs::File) -> io::Result<()> {
        let path = self.path(nar_hash);
        let tmp = write_temp(&path, b"")?;
        let mut from = nar;
        let copied = io::Seek::rewind(&mut from)
            .and_then(|()| io::copy(&mut from, &mut fs::File::create(&tmp)?))
            .and_then(|_| fs::rename(&tmp, &path));
        if copied.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        copied
    }

    // Entries are replaced only by rename, never written in place.
    fn open_file(&self, nar_hash: &str) -> io::Result<Option<fs::File>> {
        match fs::File::open(self.path(nar_hash)) {
            Ok(file) => Ok(Some(file)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn open_record(&self, key: &str) -> io::Result<Option<String>> {
        match fs::read_to_string(self.record(key)) {
            Ok(record) => Ok(Some(record)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn store_record(&self, key: &str, record: &str) -> io::Result<()> {
        let path = self.record(key);
        fs::create_dir_all(path.parent().expect("records directory"))?;
        // The first record wins: link it into place without replacing one.
        let tmp = write_temp(&path, record.as_bytes())?;
        let linked = match fs::hard_link(&tmp, &path) {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            linked => linked,
        };
        let _ = fs::remove_file(&tmp);
        linked
    }
}

// Parallel jobs share the cache from separate PID namespaces, so a process
// ID alone can collide. Claim each temporary name exclusively.
fn write_temp(path: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    for attempt in 0..64u32 {
        let tmp = path.with_extension(format!("tmp{}-{nanos}-{attempt}", std::process::id()));
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        };
        let written = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        return written
            .map(|()| tmp.clone())
            .inspect_err(|_| drop(fs::remove_file(&tmp)));
    }
    Err(io::Error::other("no free temporary name in the cache"))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = write_temp(path, bytes)?;
    fs::rename(&tmp, path).inspect_err(|_| drop(fs::remove_file(&tmp)))
}

impl DirCache {
    fn record(&self, key: &str) -> PathBuf {
        self.0
            .join("records")
            .join(format!("{}.json", hex(&Sha256::digest(key.as_bytes()))))
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A transport response read from curl as it arrives, so the caller's
/// byte limit stops the transfer instead of applying after it.
pub(crate) type Response = Box<dyn Read + Send>;

struct Curl {
    child: Child,
    stdout: ChildStdout,
    url: String,
}

impl Read for Curl {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.stdout.read(buf)?;
        if read == 0 && !buf.is_empty() {
            let status = self.child.wait()?;
            if !status.success() {
                return Err(io::Error::other(format!(
                    "curl {} failed: {status}",
                    self.url
                )));
            }
        }
        Ok(read)
    }
}

impl Drop for Curl {
    // A reader that stops early abandons the rest of the transfer.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The one part of the caller's environment that curl keeps: an HTTP
/// proxy, which is a sandboxed test box's only way out.
pub(crate) fn proxy_env() -> Vec<(String, String)> {
    ["http_proxy", "https_proxy", "all_proxy", "no_proxy"]
        .into_iter()
        .flat_map(|name| [name.to_owned(), name.to_uppercase()])
        .filter_map(|name| std::env::var(&name).ok().map(|value| (name, value)))
        .collect()
}

fn curl(request: &Request<'_>) -> io::Result<Response> {
    curl_url(
        request.url,
        request.headers,
        request.body,
        request.final_url,
    )
}

/// HTTPS only, no credentials, redirects only to HTTPS.
fn curl_url(
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    final_url: Option<&std::sync::OnceLock<String>>,
) -> io::Result<Response> {
    let mut cmd = Command::new("curl");
    cmd.args([
        // First, so no .curlrc is read.
        "--disable",
        "-fsSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-redirs",
        "3",
        "--max-time",
        "600",
        // Temporary errors such as HTTP 429 and 503, as jdix's own client and
        // Nix do. A retry starts only in the first minute.
        "--retry",
        "4",
        "--retry-max-time",
        "60",
        "--netrc-file",
        "/dev/null",
        // One URL is one request: no `{a,b}` or `[1-9]` expansion.
        "--globoff",
        // Decode any Content-Encoding while streaming, as the contract asks.
        "--compressed",
    ]);
    for (name, value) in headers {
        cmd.arg("-H").arg(format!("{name}: {value}"));
    }
    if body.is_some() {
        cmd.args(["--data-binary", "@-"]);
    }
    if final_url.is_some() {
        cmd.args(["-w", "%{stderr}\\n%{url_effective}"]);
        cmd.stderr(Stdio::piped());
    }
    cmd.arg("--").arg(url);
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .envs(proxy_env());
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = cmd.spawn()?;
    let mut stdin = child.stdin.take().expect("piped");
    if let Some(body) = body {
        stdin.write_all(body)?;
    }
    drop(stdin);
    // Only Git's small capability advertisement asks for the final URL.
    if let Some(final_url) = final_url {
        // Git's fetcher reads at most 1 MiB of it. curl reports the URL only
        // once it is done, so the body has to be buffered here.
        const LIMIT: u64 = 1 << 20;
        let mut body = Vec::new();
        let stdout = child.stdout.take().expect("piped");
        let mut errors = child.stderr.take().expect("piped");
        // curl writes the URL before it closes stdout, so a long one would
        // block it if nobody read stderr meanwhile.
        let stderr = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            errors.read_to_end(&mut bytes).map(|_| bytes)
        });
        let read = stdout.take(LIMIT + 1).read_to_end(&mut body);
        if read.is_err() || body.len() as u64 > LIMIT {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stderr.join();
            read?;
            return Err(io::Error::other(format!(
                "curl {}: response exceeds {LIMIT} bytes",
                url
            )));
        }
        let status = child.wait()?;
        let stderr = stderr
            .join()
            .map_err(|_| io::Error::other("reading curl's messages panicked"))??;
        let stderr = String::from_utf8_lossy(&stderr);
        if !status.success() {
            return Err(io::Error::other(format!(
                "curl {} failed: {status}: {stderr}",
                url
            )));
        }
        // A retry may leave messages before it.
        let _ = final_url.set(stderr.lines().last().unwrap_or_default().to_owned());
        return Ok(Box::new(io::Cursor::new(body)));
    }
    let stdout = child.stdout.take().expect("piped");
    Ok(Box::new(Curl {
        child,
        stdout,
        url: url.to_owned(),
    }))
}

pub(crate) fn offline(request: &Request<'_>) -> io::Result<Response> {
    Err(io::Error::other(format!(
        "offline: input missing from the cache: {}",
        request.url
    )))
}

/// Snapshot a clean shallow Git checkout as Nix's `git+file` fetcher sees it:
/// tracked files only, gitlinks as empty directories, no `.git`. `tracked`
/// is `git ls-files -s -z --recurse-submodules` output. A shallow clone has no
/// `revCount`.
fn snapshot(
    project: &Path,
    tracked: &Path,
    rev: &str,
    last_modified: &str,
) -> Result<LocalFlake, BuildError> {
    let (include, gitlinks) = selection(tracked)?;
    let root =
        LocalFlake::snapshot_at_with_gitlinks(project, "", |p| include.contains(p), &gitlinks)?;
    let last_modified = last_modified.parse().expect("lastModified");
    let root = root.with_closure_profile(ClosureProfile::Nixpkgs);
    if gitlinks.is_empty() && root.requests_submodules().unwrap_or(false) {
        // prepare.sh checked out the pinned commits without conversions, and
        // run.py compares this hash with the one that Nix finds for the same
        // project.
        let hash = root.nar_hash().to_owned();
        return root.with_git_submodules(rev, last_modified, None, &hash);
    }
    root.with_git_revision(rev, last_modified, None)
}

/// Whether prepare.sh has to check out the project's submodules. An option
/// that jdix does not support is reported by the steps that evaluate.
fn requests_submodules(args: &[String]) -> Value {
    json!(git_snapshot(args).is_ok_and(|root| root.requests_submodules().unwrap_or(false)))
}

/// The tracked paths with their parents, and the gitlinks, from
/// `git ls-files -s -z --recurse-submodules` output.
fn selection(tracked: &Path) -> io::Result<(BTreeSet<PathBuf>, BTreeSet<PathBuf>)> {
    let listing = fs::read(tracked)?;
    let mut include = BTreeSet::new();
    let mut gitlinks = BTreeSet::new();
    for entry in listing.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        // Paths are raw bytes; split the record at its first tab.
        let tab = entry.iter().position(|b| *b == b'\t').ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "malformed ls-files -s record")
        })?;
        let (meta, path) = (&entry[..tab], &entry[tab + 1..]);
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(path));
        if meta.starts_with(b"160000 ") {
            gitlinks.insert(path.clone());
        }
        let mut parent = path.as_path();
        while let Some(next) = parent.parent() {
            if next.as_os_str().is_empty() {
                break;
            }
            include.insert(next.to_path_buf());
            parent = next;
        }
        include.insert(path);
    }
    Ok((include, gitlinks))
}

/// Look up an activation entry and, on a miss, evaluate with a read trace
/// as `eval` does without import from derivation, then store the result.
/// Reports whether it hit and how long each step took.
fn activate(args: &[String]) -> Value {
    use jdix_nix_build::LocalGitRevision;
    use jdix_nix_build::activation::{ActivationCache, ActivationKey, ActivationSource, Lookup};
    let [cache, activation, system, kind, name, git @ ..] = args else {
        panic!(
            "activate <cache> <activation-dir> <system> <package|app|shell> <name> <project> <tracked> <rev> <lastModified>"
        )
    };
    let [project, tracked, rev, last_modified, ..] = git else {
        panic!("expected <project> <tracked> <rev> <lastModified>")
    };
    let start = Instant::now();
    let project = Path::new(project);
    let selected = installable(kind, name);
    let key = ActivationKey {
        root: project,
        flake_dir: "",
        system,
        installable: selected,
        profile: ClosureProfile::Nixpkgs,
        salt: b"real-flakes",
    };
    let activations = match ActivationCache::open(Path::new(activation)) {
        Ok(cache) => cache,
        Err(err) => return error_json("activation", &err),
    };
    let (include, gitlinks) = match selection(Path::new(tracked)) {
        Ok(selection) => selection,
        Err(err) => return error_json("snapshot", &err),
    };
    let revision = match last_modified
        .parse()
        .map_err(|err: std::num::ParseIntError| err.to_string())
        .and_then(|time| LocalGitRevision::clean(rev, time, None).map_err(|err| err.to_string()))
    {
        Ok(revision) => revision,
        Err(err) => return error_json("snapshot", &err),
    };
    let mut includes = |p: &Path| include.contains(p);
    let lookup = activations.lookup(
        &key,
        ActivationSource {
            include: &mut includes,
            gitlinks: &gitlinks,
            git: Some(&revision),
            archive: false,
            last_modified: None,
        },
    );
    let check_us = start.elapsed().as_micros();
    let miss = match lookup {
        Lookup::Hit(hit) => {
            // A shell activation needs only the payload. Building or
            // entering the shell also decodes the derivation graph. A
            // damaged result is a miss: evaluate and replace the entry.
            let decode = Instant::now();
            match hit.resolved() {
                Ok(resolved) => {
                    return json!({
                        "status": "ok",
                        "hit": true,
                        "drv_path": hit.drv_path(),
                        "derivations": resolved.closure.derivations.len(),
                        "timing": {
                            "check_us": check_us,
                            "decode_us": decode.elapsed().as_micros(),
                            "total_us": start.elapsed().as_micros(),
                        },
                    });
                }
                Err(err) => format!("Damaged({err})"),
            }
        }
        Lookup::Miss(miss) => format!("{miss:?}"),
    };
    let cache = DirCache(cache.into());
    let root = match git_snapshot(git) {
        Ok(root) => root,
        Err(err) => return error_json("snapshot", &err),
    };
    let snapshot_us = start.elapsed().as_micros() - check_us;
    let inputs = match root.fetch_available(&cache, offline) {
        Ok(inputs) => inputs,
        Err(err) => return error_json("inputs", &err),
    };
    let inputs_us = start.elapsed().as_micros() - check_us - snapshot_us;
    let eval_start = Instant::now();
    let fetches = LockedFetches::new(&cache, LockedFetchPolicy::default(), offline);
    let resolved = match root.resolve_installable_traced(&inputs, system, selected, Some(&fetches))
    {
        Ok(resolved) => resolved,
        Err(err) => return error_json("eval", &err),
    };
    let eval_us = eval_start.elapsed().as_micros();
    let store_start = Instant::now();
    let stored = activations.store(&key, &root, &resolved, b"");
    let reads = resolved.reads();
    json!({
        "status": "ok",
        "hit": false,
        "miss": miss,
        "stored": format!("{stored:?}"),
        "drv_path": resolved.resolved().closure.drv_path,
        "reads": {
            "entries": reads.entries.len(),
            "listings": reads.listings.len(),
            "subtrees": reads.subtrees.len(),
            "identity": reads.identity,
            "metadata": reads.metadata,
        },
        "timing": {
            "check_us": check_us,
            "snapshot_us": snapshot_us,
            "inputs_us": inputs_us,
            "eval_us": eval_us,
            "store_us": store_start.elapsed().as_micros(),
            "total_us": start.elapsed().as_micros(),
        },
    })
}

pub(crate) fn git_snapshot(args: &[String]) -> Result<LocalFlake, BuildError> {
    let [project, tracked, rev, last_modified, ..] = args else {
        panic!("expected <project> <tracked> <rev> <lastModified>")
    };
    snapshot(Path::new(project), Path::new(tracked), rev, last_modified)
}

/// Construct the documented public Go proxy policy when `git`'s frozen commit
/// has a reviewed root `go.sum` SHA-256 in `go-sums.tsv`, adding the reviewed
/// modules `go-modules.tsv` lists for that commit.
pub(crate) fn reviewed_go_proxy(
    root: &LocalFlake,
    git: &[String],
) -> Result<Option<jdix_nix_build::PublicGoProxy>, BuildError> {
    let Some(rev) = git.get(2) else {
        return Ok(None);
    };
    let Some(approval) =
        go_approvals::approval(go_approvals::GO_SUMS, go_approvals::GO_MODULES, rev)
            .map_err(BuildError::Invalid)?
    else {
        return Ok(None);
    };
    let modules = root.reviewed_go_modules(approval.go_sum)?;
    let pairs = modules.iter().map(|entry| {
        entry
            .split_once('@')
            .expect("reviewed_go_modules returns module@version")
    });
    jdix_nix_build::PublicGoProxy::new(pairs.chain(approval.modules)).map(Some)
}

pub(crate) fn installable<'a>(kind: &str, name: &'a str) -> Installable<'a> {
    let name = (!name.is_empty()).then_some(name);
    match kind {
        "package" => Installable::Package(name.unwrap_or("")),
        "app" => Installable::App(name),
        "shell" => Installable::DevShell(name),
        _ => panic!("unknown kind {kind}"),
    }
}

/// Evaluate `selected` as `eval` does: with `REAL_FLAKES_IFD=<dir>`, import
/// from derivations, realizing what evaluation reads from `mirror` (fetching
/// into it when `online`) and local builds, then replaying offline; without
/// it, plainly. `realize` and `develop-local` use this too, so a selection
/// that matched with import from derivation is realized the same way.
/// `report` receives the imports. The outer error is a setup failure,
/// before evaluation started.
pub(crate) fn resolve_selection<F, R>(
    root: &LocalFlake,
    inputs: &jdix_nix_build::FetchedSources,
    system: &str,
    selected: Installable<'_>,
    fetches: &LockedFetches<'_, F>,
    (mirror, online): (Option<&Path>, bool),
    report: &mut Value,
) -> io::Result<Result<jdix_nix_build::ResolvedInstallable, BuildError>>
where
    F: FnMut(&Request<'_>) -> io::Result<R> + Send,
    R: Read,
{
    let Some(work) = std::env::var_os("REAL_FLAKES_IFD") else {
        let _ = (mirror, online, &report);
        return Ok(root.resolve_installable_with_fetches(inputs, system, selected, fetches));
    };
    #[cfg(target_os = "linux")]
    {
        let (store, builds) = ifd::prepare(Path::new(&work))?;
        let mirror = mirror.ok_or_else(|| io::Error::other("REAL_FLAKES_IFD needs a mirror"))?;
        Ok(ifd::resolve(
            root,
            inputs,
            system,
            selected,
            fetches,
            (&store, &builds),
            (mirror, online),
            report,
        ))
    }
    // `DerivationImports` builds in Bubblewrap, on Linux only.
    #[cfg(not(target_os = "linux"))]
    {
        let _ = work;
        Ok(Err(BuildError::Unsupported(
            "import from derivation needs Linux".into(),
        )))
    }
}

/// Parse `REAL_FLAKES_SMOKE` once: `Ok(Some(script))` for a non-empty valid
/// UTF-8 override, `Ok(None)` when unset or empty, and `Err` otherwise.
pub(crate) fn smoke_override() -> Result<Option<String>, String> {
    match std::env::var_os("REAL_FLAKES_SMOKE") {
        None => Ok(None),
        Some(script) if script.is_empty() => Ok(None),
        Some(script) => script
            .into_string()
            .map(Some)
            .map_err(|_| "REAL_FLAKES_SMOKE is not valid UTF-8".to_owned()),
    }
}

/// The command a dev shell smoke test runs: the parsed `REAL_FLAKES_SMOKE`
/// script under `shell -c`, or `default`.
pub(crate) fn smoke_command(shell: &str, default: &[&str], script: Option<&str>) -> Vec<String> {
    match script {
        Some(script) => vec![shell.into(), "-c".into(), script.to_owned()],
        None => default.iter().map(|s| (*s).to_owned()).collect(),
    }
}

/// The last `limit` bytes of command output, lossily decoded.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn tail(bytes: &[u8], limit: usize) -> String {
    String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(limit)..]).into_owned()
}

pub(crate) fn error_json(stage: &str, err: &dyn std::fmt::Display) -> Value {
    json!({"status": "error", "stage": stage, "error": err.to_string()})
}

fn eval(args: &[String]) -> Value {
    let [cache, system, kind, name, out, git @ ..] = args else {
        panic!(
            "eval <cache> <system> <package|app|shell> <name> <out.json> <project> <tracked> <rev> <lastModified>"
        )
    };
    let cache = DirCache(cache.into());
    let start = Instant::now();
    let root = match git_snapshot(git) {
        Ok(root) => root,
        Err(err) => return error_json("snapshot", &err),
    };
    let snapshot_ms = start.elapsed().as_millis();
    let inputs = match root.fetch_available(&cache, offline) {
        Ok(inputs) => inputs,
        Err(err) => return error_json("inputs", &err),
    };
    let inputs_ms = start.elapsed().as_millis() - snapshot_ms;
    let eval_start = Instant::now();
    let online = std::env::var("REAL_FLAKES_FETCH").as_deref() == Ok("1");
    let transport = move |request: &Request<'_>| {
        if online {
            curl(request)
        } else {
            offline(request)
        }
    };
    let fetches = LockedFetches::new(&cache, LockedFetchPolicy::default(), transport);
    let mut imports = Value::Null;
    let mirror = std::env::var_os("REAL_FLAKES_MIRROR").map(PathBuf::from);
    let resolved = match resolve_selection(
        &root,
        &inputs,
        system,
        installable(kind, name),
        &fetches,
        (mirror.as_deref(), online),
        &mut imports,
    ) {
        Ok(resolved) => resolved,
        Err(err) => {
            let mut value = error_json("setup", &err);
            value["setup_error"] = json!(format!("preparing the IFD directories: {err}"));
            return value;
        }
    };
    let eval_ms = eval_start.elapsed().as_millis();
    let timing = json!({
        "imports": imports,
        "snapshot_ms": snapshot_ms,
        "inputs_ms": inputs_ms,
        "eval_ms": eval_ms,
        "locked_fetches": fetches.fetched().count(),
        // For `run.py --ifd`, which adds these trees to Nix's store.
        "fetched_nar_hashes": fetches
            .fetched()
            .filter_map(|(request, _)| Some(fetches.fetch(request).ok()?.nar_hash.to_owned()))
            .collect::<Vec<_>>(),
        "locked_downloads": fetches.downloads(),
    });
    match resolved {
        Ok(resolved) => {
            let closure = &resolved.closure;
            fs::write(out, serde_json::to_vec(&closure.to_json()).unwrap()).unwrap();
            json!({
                "status": "ok",
                "root_nar_hash": root.nar_hash(),
                "attribute": closure.attribute,
                "drv_path": closure.drv_path,
                "output_name": closure.output_name,
                "outputs": closure.outputs(),
                "derivations": closure.derivations.len(),
                "sources": closure.sources.len(),
                "program": resolved.program,
                "ignored_nix_config": resolved.ignored_nix_config,
                "timing": timing,
            })
        }
        Err(err) => {
            let mut value = error_json("eval", &err);
            value["timing"] = timing;
            value
        }
    }
}

/// Resolve with import from derivation, as Nix does by default, then
/// resolve again offline from the receipts in the same directories.
fn fetch(args: &[String]) -> Value {
    let [cache, git @ ..] = args else {
        panic!("fetch <cache> <project> <tracked> <rev> <lastModified>")
    };
    let cache = DirCache(cache.into());
    let root = match git_snapshot(git) {
        Ok(root) => root,
        Err(err) => return error_json("snapshot", &err),
    };
    // As the CLI does with its default substituter and key.
    let substituted = root.substitute_available(&cache, &jdix_store::Client::default(), |key| {
        curl_url(&format!("{}{key}", realize::CACHE), &[], None, None)
    });
    let missing = match substituted {
        Ok(missing) => missing,
        Err(err) => return error_json("fetch", &err),
    };
    match root.fetch_available(&cache, curl) {
        Ok(mut inputs) => {
            inputs.explain(missing);
            json!({
                "status": "ok",
                "root_nar_hash": root.nar_hash(),
                "downloads": inputs.downloads(),
                "inputs": inputs.labels().collect::<Vec<_>>(),
                "unavailable": inputs.unavailable(),
            })
        }
        Err(err) => error_json("fetch", &err),
    }
}

/// Write the root snapshot's NAR so official Nix can verify it sees the
/// same bytes as the native side.
fn root_nar(args: &[String]) -> Value {
    let [out, git @ ..] = args else {
        panic!("root-nar <out.nar> <project> <tracked> <rev> <lastModified>")
    };
    match git_snapshot(git) {
        Ok(root) => {
            fs::write(out, root.try_nar().unwrap()).unwrap();
            json!({"status": "ok", "root_nar_hash": root.nar_hash()})
        }
        Err(err) => error_json("snapshot", &err),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (command, rest) = args.split_first().expect("expected a subcommand");
    let value = match command.as_str() {
        "fetch" => fetch(rest),
        "eval" => eval(rest),
        "activate" => activate(rest),
        "root-nar" => root_nar(rest),
        "requests-submodules" => requests_submodules(rest),
        "realize" => realize::realize(rest),
        "develop" => develop::develop(rest),
        "develop-local" => develop_local::develop(rest),
        _ => panic!("unknown subcommand {command}"),
    };
    println!("{value}");
}
