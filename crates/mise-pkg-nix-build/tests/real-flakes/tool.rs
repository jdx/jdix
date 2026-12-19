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
use mise_pkg_nix_build::{
    BuildError, ClosureProfile, DerivationImports, FetchedSources, Installable, LocalFlake,
    LockedFetchPolicy, LockedFetcher, LockedFetches, Request, ResolvedInstallable, SourceCache,
};
use mise_pkg_store::Client;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::Instant;

mod develop;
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

/// HTTPS only, no credentials, redirects only to HTTPS.
fn curl(request: &Request<'_>) -> io::Result<Response> {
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
        "--netrc-file",
        "/dev/null",
        // One URL is one request: no `{a,b}` or `[1-9]` expansion.
        "--globoff",
        // Decode any Content-Encoding while streaming, as the contract asks.
        "--compressed",
    ]);
    for (name, value) in request.headers {
        cmd.arg("-H").arg(format!("{name}: {value}"));
    }
    if request.body.is_some() {
        cmd.args(["--data-binary", "@-"]);
    }
    cmd.arg("--").arg(request.url);
    cmd.env_clear().env("PATH", "/usr/bin:/bin");
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = cmd.spawn()?;
    let mut stdin = child.stdin.take().expect("piped");
    if let Some(body) = request.body {
        stdin.write_all(body)?;
    }
    drop(stdin);
    let stdout = child.stdout.take().expect("piped");
    Ok(Box::new(Curl {
        child,
        stdout,
        url: request.url.to_owned(),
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
/// is `git ls-files -s -z` output. A shallow clone has no `revCount`.
fn snapshot(
    project: &Path,
    tracked: &Path,
    rev: &str,
    last_modified: &str,
) -> Result<LocalFlake, BuildError> {
    let listing = fs::read(tracked)?;
    let mut include = BTreeSet::new();
    let mut gitlinks = BTreeSet::new();
    for entry in listing.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let entry = std::str::from_utf8(entry).expect("UTF-8 path");
        let (meta, path) = entry.split_once('\t').expect("ls-files -s");
        let path = PathBuf::from(path);
        if meta.starts_with("160000 ") {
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
    let root =
        LocalFlake::snapshot_at_with_gitlinks(project, "", |p| include.contains(p), &gitlinks)?;
    let last_modified = last_modified.parse().expect("lastModified");
    Ok(root
        .with_git_revision(rev, last_modified, None)?
        .with_closure_profile(ClosureProfile::Nixpkgs))
}

pub(crate) fn git_snapshot(args: &[String]) -> Result<LocalFlake, BuildError> {
    let [project, tracked, rev, last_modified, ..] = args else {
        panic!("expected <project> <tracked> <rev> <lastModified>")
    };
    snapshot(Path::new(project), Path::new(tracked), rev, last_modified)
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
    let inputs = match root.fetch_with(&cache, offline) {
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
    let resolved = match std::env::var_os("REAL_FLAKES_IFD") {
        Some(work) => resolve_with_imports(
            &root,
            &inputs,
            system,
            installable(kind, name),
            &fetches,
            (Path::new(&work), online),
            &mut imports,
        ),
        None => root.resolve_installable_with_fetches(
            &inputs,
            system,
            installable(kind, name),
            &fetches,
        ),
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
fn resolve_with_imports<F, R>(
    root: &LocalFlake,
    inputs: &FetchedSources,
    system: &str,
    selected: Installable<'_>,
    fetches: &LockedFetches<'_, F>,
    (work, online): (&Path, bool),
    report: &mut Value,
) -> Result<ResolvedInstallable, BuildError>
where
    F: FnMut(&Request<'_>) -> io::Result<R> + Send,
    R: Read,
{
    let mirror = std::env::var_os("REAL_FLAKES_MIRROR").expect("REAL_FLAKES_MIRROR");
    let mirror = RefCell::new(realize::Mirror::new(mirror.into(), online));
    let client = Client::default();
    let store = realize::private_dir(&work.join("s"))?;
    let builds = realize::private_dir(&work.join("b"))?;
    let directories = (store.as_path(), builds.as_path());
    let start = Instant::now();
    let mut imports = DerivationImports::realize(
        &client,
        directories,
        |key| {
            let url = format!("{}{key}", realize::CACHE);
            mirror.borrow_mut().get("cache", key, &url)
        },
        |url| mirror.borrow_mut().get("upstream", url, url),
    )
    .with_fetches(fetches);
    let resolved =
        root.resolve_with_derivation_imports(inputs, system, selected, &mut imports);
    let receipts = imports.into_receipts();
    *report = json!({
        "realize_ms": start.elapsed().as_millis(),
        "outputs": receipts.iter().map(|r| json!({
            "drv": r.drv_path(),
            "output": r.output(),
            "store_path": r.store_path(),
            "built": r.built().iter().map(|b| &b.drv).collect::<BTreeSet<_>>(),
            "fetched": r.fetched().len(),
        })).collect::<Vec<_>>(),
    });
    let resolved = resolved?;
    if receipts.is_empty() {
        return Ok(resolved);
    }
    // Offline: no cache request, download or builder, only the receipts.
    let start = Instant::now();
    let mut replay =
        DerivationImports::replay(&client, directories, &receipts).with_fetches(fetches);
    report["replay"] =
        match root.resolve_with_derivation_imports(inputs, system, selected, &mut replay) {
            Ok(again) if again.closure.to_json() == resolved.closure.to_json() => json!("ok"),
            Ok(again) => json!(format!("replay selected {}", again.closure.drv_path)),
            Err(err) => json!(err.to_string()),
        };
    report["replay_ms"] = json!(start.elapsed().as_millis());
    Ok(resolved)
}

fn fetch(args: &[String]) -> Value {
    let [cache, git @ ..] = args else {
        panic!("fetch <cache> <project> <tracked> <rev> <lastModified>")
    };
    let cache = DirCache(cache.into());
    let root = match git_snapshot(git) {
        Ok(root) => root,
        Err(err) => return error_json("snapshot", &err),
    };
    match root.fetch_with(&cache, curl) {
        Ok(inputs) => json!({
            "status": "ok",
            "root_nar_hash": root.nar_hash(),
            "downloads": inputs.downloads(),
            "inputs": inputs.labels().collect::<Vec<_>>(),
        }),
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
            fs::write(out, root.nar()).unwrap();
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
        "root-nar" => root_nar(rest),
        "realize" => realize::realize(rest),
        "develop" => develop::develop(rest),
        _ => panic!("unknown subcommand {command}"),
    };
    println!("{value}");
}
