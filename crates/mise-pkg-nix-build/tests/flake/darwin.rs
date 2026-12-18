//! Apple Silicon builds of a flake on the parity fixture's lock, with
//! everything but the package from the cache.nixos.org mirror. The builds
//! run under Seatbelt in a relocated copy of their closure, and their
//! outputs return to their original store paths before relocation.
//!
//! The same environment variables apply as on Linux (see README). Each test
//! prints how long evaluation, planning (installing from the mirror) and
//! execution (building and relocating) took, and each built output's NAR
//! hash, so two machines can compare their builds.

use super::*;
use std::time::Instant;

/// A C program with two outputs, built and linked by nixpkgs' clang and
/// signed by stdenv; a structured-attributes script; and the Linux
/// fixture's `default`, whose source can be fetched instead.
const FLAKE: &str = r#"{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/dd3cfcafd3168dacca0c76edcb40f60247041ade";
  outputs = { self, nixpkgs }:
    let
      pkgs = nixpkgs.legacyPackages.aarch64-darwin;
    in
    {
      packages.aarch64-darwin = {
        default = pkgs.stdenv.mkDerivation {
          pname = "darwin-parity";
          version = "1";
          outputs = [ "out" "dev" ];
          dontUnpack = true;
          buildPhase = ''
            runHook preBuild
            printf '%s\n' '#include <stdio.h>' \
              'int main(void) { puts("hello from " NAME " in " SHARE); return 0; }' > main.c
            $CC -DNAME='"darwin-parity"' -DSHARE="\"$out/share/darwin-parity\"" main.c -o darwin-parity
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            install -Dm755 darwin-parity "$out/bin/darwin-parity"
            install -Dm644 main.c "$out/share/darwin-parity/main.c"
            mkdir -p "$out/include"
            printf '#define DARWIN_PARITY "%s/bin/darwin-parity"\n' "$out" > "$out/include/darwin-parity.h"
            runHook postInstall
          '';
        };

        script = pkgs.writeShellScriptBin "darwin-parity-script" ''
          echo "hello from ${self.packages.aarch64-darwin.default.pname}"
        '';

        fetched = pkgs.stdenv.mkDerivation {
          pname = "hello-parity";
          version = "1";
          src = pkgs.fetchurl {
            url = "mirror://gnu/hello/hello-2.12.3.tar.gz";
            hash = "sha256-DV9gFUOC/uELEUocNOeF2LH0kgc64tOm97FHaHs2aqA=";
          };
          dontConfigure = true;
          buildPhase = ''
            runHook preBuild
            printf 'hello from %s\n' "$pname" > greeting
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            install -Dm644 greeting "$out/share/hello-parity/greeting"
            install -Dm644 README "$out/share/hello-parity/README"
            runHook postInstall
          '';
        };
      };
    };
}
"#;

// The native evaluator's paths for this flake.
const DRV: &str = "/nix/store/af1h5fg375y4znr2j8wpgl8qk0pdkk5m-darwin-parity-1.drv";
const OUT: &str = "/nix/store/y01mycrjc700cn1r1h8krhs0wf62vm11-darwin-parity-1";
const DEV: &str = "/nix/store/ph8xb3yzx80jgvxymm6clq96gnfh7yyv-darwin-parity-1-dev";
const SCRIPT_DRV: &str = "/nix/store/6x83f43i0qjdcbysnnc3zhls05qxg7hd-darwin-parity-script.drv";
const SCRIPT_OUT: &str = "/nix/store/nv4bb8isix3i86q09zx7jp6f3b3m72js-darwin-parity-script";
const FETCHED_DRV: &str = "/nix/store/zpfndkcdlzgm0nhbgy1yk1vlzda4inn1-hello-parity-1.drv";
const FETCHED_OUT: &str = "/nix/store/prxf8xgb3x43rcs9ix9k5ypj815vbshv-hello-parity-1";

/// Plan, execute and relocate one package of [FLAKE] into a fresh store,
/// then again with that store, into new build and prefix directories. Time
/// each step, and check that both builds produced the same NAR hashes.
fn realize(
    package: &str,
    drv: &str,
    out: &str,
    hidden: Option<&str>,
) -> (Scratch, PathBuf, ClosureReport, Vec<String>) {
    let started = Instant::now();
    let closure = evaluate(FLAKE.as_bytes(), package, drv, out);
    let evaluated = started.elapsed();
    let scratch = Scratch(
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap(),
    );
    let dir = scratch.0.path().canonicalize().unwrap();
    private(&dir.join("store"));
    let cache = setting("MISE_PKG_TEST_CACHE");
    let mut downloads = Vec::new();
    let mut reports = Vec::new();
    for (round, label) in ["first", "again"].into_iter().enumerate() {
        let (builds, prefix) = (format!("builds{round}"), dir.join(format!("p{round}")));
        private(&dir.join(&builds));
        private(&prefix);
        let planning = Instant::now();
        let plan = plan_in(&closure, &dir, &builds, None, hidden);
        let planned = planning.elapsed();
        let executing = Instant::now();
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
        eprintln!(
            "{package} {label}: evaluate {:.2}s, plan {:.2}s ({} objects), build and relocate {:.2}s",
            evaluated.as_secs_f64(),
            planned.as_secs_f64(),
            plan.objects().count(),
            executing.elapsed().as_secs_f64(),
        );
        for built in &report.built {
            eprintln!(
                "{package} {label}: built {} {} {} recipe {}",
                built.output, built.store_path, built.nar_hash, built.recipe_id
            );
            assert_eq!(built.drv, drv);
        }
        reports.push(report);
    }
    // Both builds used the derivation's private store directory, but
    // different build and prefix directories.
    let again = reports.pop().unwrap();
    let first = reports.pop().unwrap();
    assert_eq!(first.built, again.built);
    (scratch, dir, first, downloads)
}

fn relocated(report: &ClosureReport, store_path: &str) -> PathBuf {
    let objects = report.relocation.objects.iter();
    let mut found = objects.filter(|o| o.source.store_path == store_path);
    found.next().unwrap().path.clone()
}

#[test]
#[ignore = "requires macOS Seatbelt, the pinned nixpkgs tarball and a cache.nixos.org mirror (see README)"]
fn compiles_links_and_runs_a_c_program() {
    let (_scratch, dir, report, downloads) = realize("default", DRV, OUT, None);
    assert!(downloads.is_empty(), "{downloads:?}");
    let built: Vec<_> = report
        .built
        .iter()
        .map(|b| (b.output.as_str(), b.store_path.as_str()))
        .collect();
    assert_eq!(built, [("dev", DEV), ("out", OUT)]);
    let out = relocated(&report, OUT);
    assert!(out.starts_with(dir.join("p0")));
    assert_eq!(
        report.origins[OUT],
        Origin::Built {
            recipe_id: report.built[1].recipe_id.clone()
        }
    );
    // The compiled path now names the relocated output, and the image runs
    // with a cleared environment.
    let run = Command::new(out.join("bin/darwin-parity"))
        .env_clear()
        .current_dir("/")
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    assert_eq!(
        String::from_utf8(run.stdout).unwrap(),
        format!(
            "hello from darwin-parity in {}/share/darwin-parity\n",
            out.display()
        )
    );
    // stdenv moved the header to `dev`, which `out` never refers to.
    assert!(!out.join("include").exists());
    assert!(
        !report
            .relocation
            .objects
            .iter()
            .any(|o| o.source.store_path == DEV)
    );
}

#[test]
#[ignore = "requires macOS Seatbelt, the pinned nixpkgs tarball and a cache.nixos.org mirror (see README)"]
fn builds_and_runs_a_structured_attributes_script() {
    let (_scratch, dir, report, _) = realize("script", SCRIPT_DRV, SCRIPT_OUT, None);
    let script = relocated(&report, SCRIPT_OUT).join("bin/darwin-parity-script");
    let run = Command::new(&script).env_clear().output().unwrap();
    assert!(run.status.success(), "{run:?}");
    assert_eq!(
        String::from_utf8(run.stdout).unwrap(),
        "hello from darwin-parity\n"
    );
    // Its shebang names the relocated bash from the cache.
    let text = fs::read_to_string(&script).unwrap();
    let bash = text.lines().next().unwrap().strip_prefix("#!").unwrap();
    assert!(Path::new(bash).starts_with(dir.join("p0")), "{text}");
}

#[test]
#[ignore = "requires macOS Seatbelt, the pinned nixpkgs tarball, a cache.nixos.org mirror and hello's source (see README)"]
fn fetches_an_uncached_source_natively_then_builds() {
    let (_scratch, _dir, report, downloads) =
        realize("fetched", FETCHED_DRV, FETCHED_OUT, Some(SOURCE));
    eprintln!("downloaded {SOURCE} from {downloads:?}");
    assert!(!downloads.is_empty());
    let fetched: Vec<_> = report
        .fetched
        .iter()
        .map(|f| (f.store_path.as_str(), f.nar_hash.as_str()))
        .collect();
    // The same object the cache would have installed.
    assert_eq!(fetched, [(SOURCE, SOURCE_NAR_HASH)]);
    check_parity_share(&report);
}
