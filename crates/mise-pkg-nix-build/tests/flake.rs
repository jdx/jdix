//! Opt-in tests: build the parity fixture's packages from its `flake.nix`
//! with dependencies from a local mirror of cache.nixos.org, and once more
//! with the `default` package's source tarball fetched from the GNU mirrors.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use mise_pkg_nix_build::{BuildCache, ClosurePlan, ClosureReport, FetchedSources, Origin};
use mise_pkg_store::Client;
use mise_pkg_store::source::{nar_from_files, nar_hash};
use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../mise-pkg-nix-runtime/tests/differential/parity/fixture"
);
const NIXPKGS: &str =
    "https://github.com/NixOS/nixpkgs/archive/dd3cfcafd3168dacca0c76edcb40f60247041ade.tar.gz";
// Official Nix 2.36 agrees with the native evaluator on these paths.
const DRV: &str = "/nix/store/gfif54n164q3hawavr44skyyqgs7ib8f-hello-parity-1.drv";
const OUT: &str = "/nix/store/61jcw0gsahpvgxbwnhii756siqy261bp-hello-parity-1";
const SCRIPT_DRV: &str = "/nix/store/qsf1lf6rikc0d1nz29hq23zna1h46vi6-hello-parity-script.drv";
const SCRIPT_OUT: &str = "/nix/store/fzcy6pqgx4527493ish2nw8xmbc17326-hello-parity-script";
const STDENV: &str = "/nix/store/b3yx80389pp7i2f7qpl0yiqgxhj8saj3-stdenv-linux";
const SOURCE: &str = "/nix/store/wj7phsmi7ncidl8k00p489krqss7n9sd-hello-2.12.3.tar.gz";
const SOURCE_DRV: &str = "/nix/store/qslzqxg2ylsz9qpv3r65qzw85v1sz7jr-hello-2.12.3.tar.gz.drv";
// NarHash of SOURCE on cache.nixos.org.
const SOURCE_NAR_HASH: &str = "sha256:0fsxp2bgcinx2wmqw6w5x82j2bmsvl87ls3szxvffn4f5za9ipyi";

fn setting(key: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(key).unwrap_or_else(|| panic!("missing {key}")))
}

/// Read a key from the mirror. A missing file is a cache miss. With
/// `MISE_PKG_TEST_CACHE_FILL` set to a cache URL, download missing keys
/// into the mirror first; an HTTP 404 stays a miss.
fn mirror(cache: &Path, key: &str) -> io::Result<fs::File> {
    let fill = std::env::var_os("MISE_PKG_TEST_CACHE_FILL")
        .map(|upstream| format!("{}/{key}", upstream.to_str().unwrap()));
    download(&cache.join(key), fill)
}

/// Read an upstream download kept under `upstream/` in the mirror. With
/// `MISE_PKG_TEST_CACHE_FILL` set, download it with `curl` first.
fn upstream(cache: &Path, url: &str) -> io::Result<fs::File> {
    let fill = std::env::var_os("MISE_PKG_TEST_CACHE_FILL").map(|_| url.to_owned());
    download(&upstream_path(cache, url), fill)
}

fn upstream_path(cache: &Path, url: &str) -> PathBuf {
    assert!(url.starts_with("https://"), "{url}");
    cache.join("upstream").join(url.rsplit('/').next().unwrap())
}

fn download(path: &Path, fill: Option<String>) -> io::Result<fs::File> {
    let key = path.display();
    if !path.exists()
        && let Some(url) = fill
    {
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir)?;
        // Each download gets its own file, so tests filling the same key at
        // once never share one. It is removed unless published.
        let partial = tempfile::Builder::new()
            .suffix(".partial")
            .tempfile_in(dir)?;
        let status = Command::new("curl")
            .args(["-sS", "--proto", "=https", "-o"])
            .arg(partial.path())
            .args(["-w", "%{http_code}"])
            .arg(url)
            .output()?;
        // curl prints the status code even when the transfer fails.
        if !status.status.success() {
            return Err(io::Error::other(format!("{key}: curl {}", status.status)));
        }
        match String::from_utf8_lossy(&status.stdout).as_ref() {
            "200" => {
                partial.persist(path).map_err(|e| e.error)?;
            }
            "404" => {}
            code => return Err(io::Error::other(format!("{key}: HTTP {code}"))),
        }
    }
    fs::File::open(path)
}

/// Private, owner-only directories. The cache installer seals objects
/// read-only, so restore owner access for removal.
struct Scratch(tempfile::TempDir);

impl Drop for Scratch {
    fn drop(&mut self) {
        let mut stack = vec![self.0.path().to_owned()];
        while let Some(dir) = stack.pop() {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    if entry.file_type().is_ok_and(|t| t.is_dir()) {
                        stack.push(entry.path());
                    }
                }
            }
        }
    }
}

/// Evaluate a fixture package, check its paths and plan it in a private
/// scratch directory. The scratch directory holds the store, the builds and
/// the prefix `p`. With `fetch_source`, the mirror hides the source
/// tarball's narinfo, so the source goes through the fixed-output fetcher.
fn plan(
    package: &str,
    drv: &str,
    out: &str,
    fetch_source: bool,
) -> (Scratch, PathBuf, ClosurePlan) {
    let fixture = Path::new(FIXTURE);
    let flake = fs::read(fixture.join("flake.nix")).unwrap();
    let lock = fs::read_to_string(fixture.join("flake.lock")).unwrap();
    let tarball = setting("MISE_PKG_TEST_NIXPKGS_TARBALL");
    let sources = FetchedSources::fetch(&lock, Sha256::digest(&lock).into(), |url| {
        assert_eq!(url, NIXPKGS);
        fs::File::open(&tarball)
    })
    .unwrap();
    let root = nar_from_files([
        ("flake.lock", lock.as_bytes(), false),
        ("flake.nix", &flake[..], false),
    ])
    .unwrap();
    let closure = sources
        .closure(&root, &nar_hash(&root), "x86_64-linux", package)
        .unwrap();
    assert_eq!(closure.drv_path, drv);
    assert_eq!(closure.outputs()["out"], out);

    let scratch = Scratch(
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap(),
    );
    let dir = scratch.0.path().canonicalize().unwrap();
    for name in ["store", "builds", "p"] {
        let path = dir.join(name);
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let cache = setting("MISE_PKG_TEST_CACHE");
    let hidden = format!("{}.narinfo", &SOURCE["/nix/store/".len()..][..32]);
    let plan = ClosurePlan::new(
        &closure,
        "out",
        &Client::default(),
        &dir.join("store"),
        &dir.join("builds"),
        |key| match fetch_source && key == hidden {
            true => Err(io::ErrorKind::NotFound.into()),
            false => mirror(&cache, key),
        },
    )
    .unwrap();
    // Decided before anything runs: only the package is built locally.
    assert_eq!(plan.builds(), [drv]);
    (scratch, dir, plan)
}

/// Build the planned package alone, downloading any planned fetches into
/// the mirror's `upstream/`, and relocate it into `<dir>/p`. Also return
/// every URL requested.
fn build(dir: &Path, plan: &ClosurePlan, drv: &str, out: &str) -> (ClosureReport, Vec<String>) {
    let prefix = dir.join("p");
    let cache = setting("MISE_PKG_TEST_CACHE");
    let mut downloads = Vec::new();
    let mut fresh = Vec::new();
    let result = plan.execute_trusted(
        &mut BuildCache::default(),
        |url| {
            downloads.push(url.to_owned());
            let path = upstream_path(&cache, url);
            if !path.exists() {
                fresh.push(path);
            }
            upstream(&cache, url)
        },
        &prefix,
        &prefix,
    );
    // A download is checked only after it is saved. Never keep one this run
    // added if the build failed, as it may be the bytes that were rejected.
    let report = result.unwrap_or_else(|error| {
        for path in &fresh {
            let _ = fs::remove_file(path);
        }
        panic!("{error}")
    });
    assert_eq!(report.built.len(), 1);
    let built = &report.built[0];
    assert_eq!((built.drv.as_str(), built.store_path.as_str()), (drv, out));
    assert_eq!(
        report.origins[out],
        Origin::Built {
            recipe_id: built.recipe_id.clone()
        }
    );
    let output = &report.relocation.objects[0];
    assert_eq!(output.source.store_path, out);
    assert!(output.path.starts_with(&prefix));
    eprintln!(
        "built {} as recipe {} into {}",
        built.store_path,
        built.recipe_id,
        output.path.display()
    );
    (report, downloads)
}

#[test]
#[ignore = "requires Bubblewrap, the pinned nixpkgs tarball and a cache.nixos.org mirror (see README)"]
fn builds_the_parity_package_with_cached_dependencies() {
    let (_scratch, dir, plan) = plan("default", DRV, OUT, false);
    assert!(plan.fetches().is_empty());
    let cached: Vec<_> = plan
        .cached()
        .iter()
        .map(|c| c.store_path.as_str())
        .collect();
    for path in [STDENV, SOURCE] {
        assert!(cached.contains(&path), "{path} should come from the cache");
    }
    eprintln!(
        "{} cached outputs, {} objects installed",
        cached.len(),
        plan.objects().count()
    );
    let (report, downloads) = build(&dir, &plan, DRV, OUT);
    assert!(downloads.is_empty(), "{downloads:?}");
    assert!(report.fetched.is_empty());
    check_parity_share(&report);
}

/// The relocated files, including the README from the source tarball.
fn check_parity_share(report: &ClosureReport) {
    let share = report.relocation.objects[0].path.join("share/hello-parity");
    assert_eq!(
        fs::read_to_string(share.join("greeting")).unwrap(),
        "hello from hello-parity\n"
    );
    let readme = fs::read_to_string(share.join("README")).unwrap();
    assert!(readme.contains("GNU Hello"), "{readme}");
}

#[test]
#[ignore = "requires Bubblewrap, the pinned nixpkgs tarball, a cache.nixos.org mirror and hello's source (see README)"]
fn builds_the_parity_package_with_a_fetched_source() {
    let (_scratch, dir, plan) = plan("default", DRV, OUT, true);
    assert_eq!(plan.fetches(), [SOURCE_DRV]);
    let cached: Vec<_> = plan
        .cached()
        .iter()
        .map(|c| c.store_path.as_str())
        .collect();
    assert!(
        cached.contains(&STDENV),
        "stdenv should come from the cache"
    );
    assert!(!cached.contains(&SOURCE));
    let (report, downloads) = build(&dir, &plan, DRV, OUT);
    eprintln!("downloaded {SOURCE} from {downloads:?}");
    assert!(!downloads.is_empty());
    let fetched: Vec<_> = report
        .fetched
        .iter()
        .map(|f| (f.drv.as_str(), f.store_path.as_str(), f.nar_hash.as_str()))
        .collect();
    // The same object the cache would have installed.
    assert_eq!(fetched, [(SOURCE_DRV, SOURCE, SOURCE_NAR_HASH)]);
    check_parity_share(&report);
}

/// `writeShellScriptBin` uses structured attributes, so its builder reads
/// `.attrs.sh` through stdenv's setup.
#[test]
#[ignore = "requires Bubblewrap, the pinned nixpkgs tarball and a cache.nixos.org mirror (see README)"]
fn builds_and_runs_the_parity_script() {
    let (_scratch, dir, plan) = plan("script", SCRIPT_DRV, SCRIPT_OUT, false);
    let (report, _) = build(&dir, &plan, SCRIPT_DRV, SCRIPT_OUT);
    let script = report.relocation.objects[0]
        .path
        .join("bin/hello-parity-script");
    let run = Command::new(&script).env_clear().output().unwrap();
    assert!(run.status.success(), "{run:?}");
    assert_eq!(
        String::from_utf8(run.stdout).unwrap(),
        "hello from hello-parity\n"
    );
    // Its shebang names the relocated bash from the cache.
    let text = fs::read_to_string(&script).unwrap();
    let bash = text.lines().next().unwrap().strip_prefix("#!").unwrap();
    assert!(Path::new(bash).starts_with(dir.join("p")), "{text}");
}
