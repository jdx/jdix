//! Local-only benchmark probe: evaluate one locked flake installable with the
//! native evaluator and report time, peak memory and the derivation graph.
//! `bench.py` drives it. See README.md.
use mise_pkg_nix_build::{ClosureProfile, Installable, LocalFlake, SourceCache};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Read-only NAR cache keyed by the lock's SRI hash. A miss is an error
/// because the probe never downloads.
struct Cache(BTreeMap<String, PathBuf>);

impl SourceCache for Cache {
    fn open(&self, sri: &str) -> io::Result<Option<Box<dyn Read + '_>>> {
        match self.0.get(sri) {
            Some(path) => Ok(Some(Box::new(io::BufReader::new(File::open(path)?)))),
            None => Ok(None),
        }
    }

    fn store(&self, _: &str, _: &[u8]) -> io::Result<()> {
        Err(io::ErrorKind::PermissionDenied.into())
    }

    // Read large inputs on demand instead of keeping them resident.
    fn open_file(&self, sri: &str) -> io::Result<Option<File>> {
        self.0.get(sri).map(File::open).transpose()
    }
}

/// Peak resident set size of this process in KiB, from the kernel.
fn peak_rss_kib() -> u64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                line.strip_prefix("VmHWM:")
                    .and_then(|rest| rest.trim().trim_end_matches("kB").trim().parse().ok())
            })
        })
        .unwrap_or(0)
}

struct Args {
    project: PathBuf,
    installable: String,
    system: String,
    profile: ClosureProfile,
    git: Option<(String, u64)>,
    nars: BTreeMap<String, PathBuf>,
    expect: Option<PathBuf>,
    dump: Option<PathBuf>,
}

fn args() -> Result<Args, Box<dyn std::error::Error>> {
    let mut args = Args {
        project: PathBuf::new(),
        installable: "package:default".into(),
        system: "x86_64-linux".into(),
        profile: ClosureProfile::Nixpkgs,
        git: None,
        nars: BTreeMap::new(),
        expect: None,
        dump: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--project" => args.project = value()?.into(),
            "--installable" => args.installable = value()?,
            "--system" => args.system = value()?,
            "--profile" => {
                args.profile = match value()?.as_str() {
                    "standard" => ClosureProfile::Standard,
                    "nixpkgs" => ClosureProfile::Nixpkgs,
                    other => return Err(format!("unknown profile {other}").into()),
                }
            }
            "--git" => {
                let rev = value()?;
                let modified = value()?.parse()?;
                args.git = Some((rev, modified));
            }
            // SRI hashes end in `=` padding, so take two separate values.
            "--nar" => {
                let sri = value()?;
                let path = value()?;
                args.nars.insert(sri, path.into());
            }
            "--expect" => args.expect = Some(value()?.into()),
            "--dump" => args.dump = Some(value()?.into()),
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    if args.project.as_os_str().is_empty() {
        return Err("--project is required".into());
    }
    Ok(args)
}

fn installable(spec: &str) -> Result<Installable<'_>, String> {
    match spec.split_once(':') {
        Some(("package", name)) => Ok(Installable::Package(name)),
        Some(("devshell", name)) => Ok(Installable::DevShell(Some(name))),
        None if spec == "devshell" => Ok(Installable::DevShell(None)),
        _ => Err(format!("unknown installable {spec}")),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = args()?;
    let started = Instant::now();
    let mut root = LocalFlake::snapshot(Path::new(&args.project), |p| !p.starts_with(".git"))?;
    if let Some((rev, modified)) = &args.git {
        root = root.with_git_revision(rev, *modified, None)?;
    }
    let root = root.with_closure_profile(args.profile);
    let inputs = root.fetch_cached(&Cache(args.nars.clone()), |url| -> io::Result<io::Empty> {
        Err(io::Error::other(format!(
            "offline probe cannot fetch {url}"
        )))
    })?;
    let fetched = started.elapsed();
    let fetch_rss = peak_rss_kib();
    let resolved = root.resolve_installable(&inputs, &args.system, installable(&args.installable)?);
    let evaluated = started.elapsed();
    let mut report = json!({
        "fetch_secs": fetched.as_secs_f64(),
        "fetch_peak_rss_kib": fetch_rss,
        "eval_secs": (evaluated - fetched).as_secs_f64(),
        "total_secs": evaluated.as_secs_f64(),
    });
    let closure = match resolved {
        Ok(resolved) => resolved.closure,
        Err(error) => {
            report["error"] = error.to_string().into();
            report["peak_rss_kib"] = peak_rss_kib().into();
            println!("{report}");
            std::process::exit(2);
        }
    };
    // Measure before building the comparison document, which is not part
    // of evaluation.
    report["peak_rss_kib"] = peak_rss_kib().into();
    report["drv_path"] = closure.drv_path.clone().into();
    report["derivations"] = closure.derivations.len().into();
    report["sources"] = closure.sources.len().into();
    let graph = closure.to_json();
    if let Some(dump) = &args.dump {
        fs::write(dump, serde_json::to_vec(&graph)?)?;
    }
    if let Some(expect) = &args.expect {
        let expected: Json = serde_json::from_slice(&fs::read(expect)?)?;
        let ours = graph["derivations"].as_object().ok_or("native graph")?;
        let theirs = expected["derivations"]
            .as_object()
            .ok_or("reference lacks derivations")?;
        let missing: Vec<_> = theirs.keys().filter(|k| !ours.contains_key(*k)).collect();
        let extra: Vec<_> = ours.keys().filter(|k| !theirs.contains_key(*k)).collect();
        let differing: Vec<_> = ours
            .iter()
            .filter(|(k, v)| theirs.get(*k).is_some_and(|t| t != *v))
            .map(|(k, _)| k)
            .collect();
        report["match"] = (missing.is_empty() && extra.is_empty() && differing.is_empty()).into();
        report["missing"] = json!(missing.iter().take(5).collect::<Vec<_>>());
        report["extra"] = json!(extra.iter().take(5).collect::<Vec<_>>());
        report["differing"] = json!(differing.iter().take(5).collect::<Vec<_>>());
    }
    println!("{report}");
    Ok(())
}
