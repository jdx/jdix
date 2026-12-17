//! Opt-in tests: build the parity fixture's `default` package from its
//! `flake.nix` with dependencies from a local mirror of cache.nixos.org,
//! and once more with its source tarball fetched from the GNU mirrors.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use mise_pkg_nix_build::{BuildCache, ClosurePlan, FetchedSources, Origin};
use mise_pkg_nix_eval::verified::FlakeClosure;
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
    assert!(url.starts_with("https://"), "{url}");
    let name = url.rsplit('/').next().unwrap();
    let fill = std::env::var_os("MISE_PKG_TEST_CACHE_FILL").map(|_| url.to_owned());
    download(&cache.join("upstream").join(name), fill)
}

fn download(path: &Path, fill: Option<String>) -> io::Result<fs::File> {
    let key = path.display();
    if !path.exists()
        && let Some(url) = fill
    {
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir)?;
        // Each download gets its own temporary file, so tests filling the
        // same mirror at once never publish each other's partial files.
        let partial = tempfile::Builder::new()
            .prefix(".partial-")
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
            // The rename is atomic. A concurrent winner wrote the same bytes.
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

/// Evaluate the parity fixture's `default` package from its `flake.nix`.
fn parity_closure() -> FlakeClosure {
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
        .closure(&root, &nar_hash(&root), "x86_64-linux", "default")
        .unwrap();
    assert_eq!(closure.drv_path, DRV);
    assert_eq!(closure.outputs()["out"], OUT);
    closure
}

/// Plan and build the package, then check the relocated output. With
/// `fetch_source`, the mirror hides the source tarball's narinfo, so the
/// source goes through the fixed-output fetcher instead of the cache.
fn build_parity_package(fetch_source: bool) {
    let closure = parity_closure();
    let scratch = Scratch(
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap(),
    );
    let dir = scratch.0.path().canonicalize().unwrap();
    let (store, builds, prefix) = (dir.join("store"), dir.join("builds"), dir.join("p"));
    for path in [&store, &builds, &prefix] {
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let cache = setting("MISE_PKG_TEST_CACHE");
    let hidden = format!("{}.narinfo", &SOURCE["/nix/store/".len()..][..32]);
    let plan = ClosurePlan::new(
        &closure,
        "out",
        &Client::default(),
        &store,
        &builds,
        |key| match fetch_source && key == hidden {
            true => Err(io::ErrorKind::NotFound.into()),
            false => mirror(&cache, key),
        },
    )
    .unwrap();
    // Decided before anything runs: only the package is built locally.
    assert_eq!(plan.builds(), [DRV]);
    let cached: Vec<_> = plan
        .cached()
        .iter()
        .map(|c| c.store_path.as_str())
        .collect();
    assert!(
        cached.contains(&STDENV),
        "stdenv should come from the cache"
    );
    if fetch_source {
        assert_eq!(plan.fetches(), [SOURCE_DRV]);
        assert!(!cached.contains(&SOURCE));
    } else {
        assert!(plan.fetches().is_empty());
        assert!(cached.contains(&SOURCE), "the source should be cached");
    }
    eprintln!(
        "{} cached outputs, {} objects installed",
        cached.len(),
        plan.objects().count()
    );

    let mut downloads = Vec::new();
    let report = plan
        .execute_trusted(
            &mut BuildCache::default(),
            |url| {
                downloads.push(url.to_owned());
                upstream(&cache, url)
            },
            &prefix,
            &prefix,
        )
        .unwrap();
    if fetch_source {
        eprintln!("downloaded {SOURCE} from {downloads:?}");
        assert!(!downloads.is_empty());
        assert_eq!(report.fetched.len(), 1);
        let fetched = &report.fetched[0];
        assert_eq!(
            (fetched.drv.as_str(), fetched.store_path.as_str()),
            (SOURCE_DRV, SOURCE)
        );
        // The same object the cache would have installed.
        assert_eq!(fetched.nar_hash, SOURCE_NAR_HASH);
    } else {
        assert!(downloads.is_empty(), "{downloads:?}");
        assert!(report.fetched.is_empty());
    }
    assert_eq!(report.built.len(), 1);
    let built = &report.built[0];
    assert_eq!((built.drv.as_str(), built.store_path.as_str()), (DRV, OUT));
    assert_eq!(
        report.origins[OUT],
        Origin::Built {
            recipe_id: built.recipe_id.clone()
        }
    );
    let output = &report.relocation.objects[0];
    assert_eq!(output.source.store_path, OUT);
    assert!(output.path.starts_with(&prefix));
    let share = output.path.join("share/hello-parity");
    assert_eq!(
        fs::read_to_string(share.join("greeting")).unwrap(),
        "hello from hello-parity\n"
    );
    // The README comes from the fixed-output source tarball.
    let readme = fs::read_to_string(share.join("README")).unwrap();
    assert!(readme.contains("GNU Hello"), "{readme}");
    eprintln!(
        "built {} as recipe {} into {}",
        built.store_path,
        built.recipe_id,
        output.path.display()
    );
}

#[test]
#[ignore = "requires Bubblewrap, the pinned nixpkgs tarball and a cache.nixos.org mirror (see README)"]
fn builds_the_parity_package_with_cached_dependencies() {
    build_parity_package(false);
}

#[test]
#[ignore = "requires Bubblewrap, the pinned nixpkgs tarball, a cache.nixos.org mirror and hello's source (see README)"]
fn builds_the_parity_package_with_a_fetched_source() {
    build_parity_package(true);
}
