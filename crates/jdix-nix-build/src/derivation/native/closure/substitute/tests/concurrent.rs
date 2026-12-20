use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

fn dep_path(index: usize) -> String {
    let hash = nix32(&Sha256::digest(format!("concurrent-dep-{index}").as_bytes()).into());
    format!("{STORE}{}-dep-{index}", &hash[7..39])
}

fn add_with_refs(fixture: &mut Fixture, path: &str, references: &[String], data: &[u8]) {
    let nar = nar_from_files([("file", data, false)]).unwrap();
    let hash = nix32(&Sha256::digest(&nar).into());
    let url = format!("nar/{}.nar", &hash[7..]);
    let size = nar.len();
    let mut references = references.to_vec();
    references.sort();
    let refs_joined = references.join(",");
    let fingerprint = format!("1;{path};{hash};{size};{refs_joined}");
    let sig = SigningKey::from_bytes(&[7; 32]).sign(fingerprint.as_bytes());
    let mut info = format!(
        "StorePath: {path}\nURL: {url}\nCompression: none\nFileHash: {hash}\n\
         FileSize: {size}\nNarHash: {hash}\nNarSize: {size}\n"
    );
    if !references.is_empty() {
        let refs_base: Vec<&str> = references
            .iter()
            .map(|r| r.trim_start_matches(STORE))
            .collect();
        info.push_str(&format!("References: {}\n", refs_base.join(" ")));
    }
    info.push_str(&format!(
        "Sig: test:{}\n",
        BASE64_STANDARD.encode(sig.to_bytes())
    ));
    let key = format!("{}.narinfo", &path[STORE.len()..][..32]);
    fixture.files.insert(key, info.into_bytes());
    fixture.files.insert(url, nar);
}

fn build_40_path_fixture() -> (Fixture, Vec<String>) {
    let mut fixture = Fixture::new();
    let deps: Vec<String> = (0..39).map(dep_path).collect();
    for (i, dep) in deps.iter().enumerate() {
        add_with_refs(&mut fixture, dep, &[], format!("dep-{i}").as_bytes());
    }
    let root = fixture.closure.outputs()["bin"].clone();
    add_with_refs(&mut fixture, &root, &deps, b"root");
    (fixture, deps)
}

fn fresh_dirs(base: &Path, label: &str) -> (PathBuf, PathBuf) {
    let store = base.join(format!("{label}-store"));
    let prefix = base.join(format!("{label}-prefix"));
    for path in [&store, &prefix] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    (store, prefix)
}

#[test]
fn substitute_recorded_concurrent_matches_sequential() {
    let (fixture, _deps) = build_40_path_fixture();
    let base = fixture.tmp.path().canonicalize().unwrap();
    let (seq_store, seq_prefix) = fresh_dirs(&base, "seq");
    let (con_store, con_prefix) = fresh_dirs(&base, "con");

    let (seq_report, seq_receipt) = ClosurePlan::substitute_recorded(
        &fixture.closure,
        "bin",
        &fixture.client,
        &seq_store,
        &seq_prefix,
        &seq_prefix,
        |key| fixture.fetch(key),
    )
    .unwrap()
    .unwrap();

    let in_flight = AtomicUsize::new(0);
    let max_seen = AtomicUsize::new(0);
    let (con_report, con_receipt) = ClosurePlan::substitute_recorded_concurrent(
        &fixture.closure,
        "bin",
        &fixture.client,
        &con_store,
        &con_prefix,
        &con_prefix,
        |key| {
            if key.ends_with(".narinfo") {
                let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen.fetch_max(cur, Ordering::SeqCst);
                let out = fixture.fetch(key);
                thread::sleep(Duration::from_millis(5));
                in_flight.fetch_sub(1, Ordering::SeqCst);
                return out;
            }
            fixture.fetch(key)
        },
    )
    .unwrap()
    .unwrap();

    assert_eq!(seq_report.objects.len(), 40);
    assert_eq!(con_report.objects.len(), 40);
    let seq_paths: Vec<&str> = seq_report
        .objects
        .iter()
        .map(|o| o.source.store_path.as_str())
        .collect();
    let con_paths: Vec<&str> = con_report
        .objects
        .iter()
        .map(|o| o.source.store_path.as_str())
        .collect();
    assert_eq!(seq_paths, con_paths);
    assert_eq!(
        serde_json::to_value(&seq_receipt).unwrap(),
        serde_json::to_value(&con_receipt).unwrap(),
    );
    assert!(
        max_seen.load(Ordering::SeqCst) > 1,
        "expected concurrent narinfo requests, max observed was {}",
        max_seen.load(Ordering::SeqCst)
    );
    assert!(
        max_seen.load(Ordering::SeqCst) <= jdix_store::DEFAULT_CONCURRENCY,
        "exceeded DEFAULT_CONCURRENCY: {}",
        max_seen.load(Ordering::SeqCst)
    );
}

#[test]
fn substitute_recorded_concurrent_fails_closed_on_missing_dep() {
    let (mut fixture, deps) = build_40_path_fixture();
    let missing_key = format!("{}.narinfo", &deps[17][STORE.len()..][..32]);
    fixture.files.remove(&missing_key);

    let seq_err = ClosurePlan::substitute_recorded(
        &fixture.closure,
        "bin",
        &fixture.client,
        &fixture.store,
        &fixture.prefix,
        &fixture.prefix,
        |key| fixture.fetch(key),
    )
    .err()
    .expect("missing dependency must fail closed");

    let con_err = ClosurePlan::substitute_recorded_concurrent(
        &fixture.closure,
        "bin",
        &fixture.client,
        &fixture.store,
        &fixture.prefix,
        &fixture.prefix,
        |key| fixture.fetch(key),
    )
    .err()
    .expect("missing dependency must fail closed");

    assert_eq!(seq_err.to_string(), con_err.to_string());
}

#[test]
#[ignore]
fn bench_caller_substitute_recorded_rtt() {
    let (fixture, _deps) = build_40_path_fixture();
    let base = fixture.tmp.path().canonicalize().unwrap();
    let rtt = Duration::from_millis(20);

    let (seq_store, seq_prefix) = fresh_dirs(&base, "bseq");
    let t0 = Instant::now();
    let seq = ClosurePlan::substitute_recorded(
        &fixture.closure,
        "bin",
        &fixture.client,
        &seq_store,
        &seq_prefix,
        &seq_prefix,
        |key| {
            if key.ends_with(".narinfo") {
                thread::sleep(rtt);
            }
            fixture.fetch(key)
        },
    )
    .unwrap()
    .unwrap();
    let seq_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let (con_store, con_prefix) = fresh_dirs(&base, "bcon");
    let t1 = Instant::now();
    let con = ClosurePlan::substitute_recorded_concurrent(
        &fixture.closure,
        "bin",
        &fixture.client,
        &con_store,
        &con_prefix,
        &con_prefix,
        |key| {
            if key.ends_with(".narinfo") {
                thread::sleep(rtt);
            }
            fixture.fetch(key)
        },
    )
    .unwrap()
    .unwrap();
    let con_ms = t1.elapsed().as_secs_f64() * 1000.0;

    assert_eq!(seq.0.objects.len(), 40);
    assert_eq!(con.0.objects.len(), 40);
    println!(
        "caller=ClosurePlan::substitute_recorded paths=40 rtt=20ms concurrency={} seq={seq_ms:.1}ms con={con_ms:.1}ms speedup={:.2}x",
        jdix_store::DEFAULT_CONCURRENCY,
        seq_ms / con_ms
    );
}

fn build_dev_shell_fixture(dep_count: usize) -> (Fixture, LocalFlake, Vec<String>) {
    let mut fixture = Fixture::new();
    let root = fixture.tmp.path().canonicalize().unwrap();
    let system = crate::derivation::host_system();
    let flake = format!(
        r#"{{
  outputs = {{ self }}: let
    system = "{system}";
    boot = derivation {{ name = "boot"; inherit system; builder = "/never"; }};
    shell = "${{boot}}/bash";
    stdenv = derivation {{ name = "stdenv"; inherit system shell; builder = shell; }};
    tool = derivation {{ name = "tool"; inherit system; builder = shell; }};
  in {{
    devShells.{system}.default = derivation {{
      name = "dev"; inherit system stdenv;
      builder = shell;
      args = [ "-c" "exit 99" ];
      nativeBuildInputs = [ tool ];
    }};
  }};
}}"#
    );
    fs::write(root.join("flake.nix"), flake).unwrap();
    let local = LocalFlake::snapshot(&root, |p| p == Path::new("flake.nix")).unwrap();
    let inputs = local.fetch::<io::Empty>(|_| panic!("no inputs")).unwrap();
    let shell = local
        .resolve_installable(&inputs, &system, crate::Installable::DevShell(None))
        .unwrap()
        .closure;
    let output = |name: &str| {
        shell
            .derivations
            .values()
            .find(|drv| drv.json["name"].as_str().unwrap() == name)
            .unwrap()
            .outputs["out"]
            .clone()
    };
    let deps: Vec<String> = (0..dep_count).map(dep_path).collect();
    for (i, dep) in deps.iter().enumerate() {
        add_with_refs(&mut fixture, dep, &[], format!("dep-{i}").as_bytes());
    }
    let boot = output("boot");
    fixture.add_nar(
        &boot,
        "",
        nar_from_files([("bash", b"#!/bin/sh\n".as_slice(), true)]).unwrap(),
    );
    let stdenv = output("stdenv");
    add_with_refs(&mut fixture, &stdenv, &[], b"stdenv");
    let tool = output("tool");
    add_with_refs(&mut fixture, &tool, &deps, b"tool");
    fixture.closure = shell;
    (fixture, local, deps)
}

#[test]
fn dev_shell_recorded_concurrent_matches_sequential() {
    let (fixture, local, _deps) = build_dev_shell_fixture(37);
    let base = fixture.tmp.path().canonicalize().unwrap();
    let (seq_store, _) = fresh_dirs(&base, "ds-seq");
    let (con_store, _) = fresh_dirs(&base, "ds-con");

    let (_seq_plan, seq_receipt) = local
        .dev_shell_recorded(&fixture.closure, &fixture.client, &seq_store, |key| {
            fixture.fetch(key)
        })
        .unwrap();

    let in_flight = AtomicUsize::new(0);
    let max_seen = AtomicUsize::new(0);
    let (_con_plan, con_receipt) = local
        .dev_shell_recorded_concurrent(&fixture.closure, &fixture.client, &con_store, |key| {
            if key.ends_with(".narinfo") {
                let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen.fetch_max(cur, Ordering::SeqCst);
                let out = fixture.fetch(key);
                thread::sleep(Duration::from_millis(5));
                in_flight.fetch_sub(1, Ordering::SeqCst);
                return out;
            }
            fixture.fetch(key)
        })
        .unwrap();

    assert_eq!(
        serde_json::to_value(&seq_receipt).unwrap(),
        serde_json::to_value(&con_receipt).unwrap(),
    );
    assert!(
        max_seen.load(Ordering::SeqCst) > 1,
        "expected concurrent narinfo requests, max observed was {}",
        max_seen.load(Ordering::SeqCst)
    );
    assert!(
        max_seen.load(Ordering::SeqCst) <= jdix_store::DEFAULT_CONCURRENCY,
        "exceeded DEFAULT_CONCURRENCY: {}",
        max_seen.load(Ordering::SeqCst)
    );
}

#[test]
fn dev_shell_recorded_concurrent_fails_closed_on_missing_dep() {
    let (mut fixture, local, deps) = build_dev_shell_fixture(37);
    let missing_key = format!("{}.narinfo", &deps[15][STORE.len()..][..32]);
    fixture.files.remove(&missing_key);

    let seq_err = local
        .dev_shell_recorded(&fixture.closure, &fixture.client, &fixture.store, |key| {
            fixture.fetch(key)
        })
        .err()
        .expect("missing dependency must fail closed");

    let con_err = local
        .dev_shell_recorded_concurrent(&fixture.closure, &fixture.client, &fixture.store, |key| {
            fixture.fetch(key)
        })
        .err()
        .expect("missing dependency must fail closed");

    assert_eq!(seq_err.to_string(), con_err.to_string());
}

#[test]
fn plan_dev_shell_recorded_concurrent_matches_sequential() {
    let (fixture, local, _deps) = build_dev_shell_fixture(37);
    let base = fixture.tmp.path().canonicalize().unwrap();
    let (seq_store, seq_builds) = fresh_dirs(&base, "pds-seq");
    let (con_store, con_builds) = fresh_dirs(&base, "pds-con");

    let seq = local
        .plan_dev_shell_recorded(
            &fixture.closure,
            &fixture.client,
            crate::BuildDirs::new(&seq_store, &seq_builds),
            crate::PlanOptions::new(),
            |key| fixture.fetch(key),
        )
        .unwrap();

    let in_flight = AtomicUsize::new(0);
    let max_seen = AtomicUsize::new(0);
    let con = local
        .plan_dev_shell_recorded_concurrent(
            &fixture.closure,
            &fixture.client,
            crate::BuildDirs::new(&con_store, &con_builds),
            crate::PlanOptions::new(),
            |key| {
                if key.ends_with(".narinfo") {
                    let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_seen.fetch_max(cur, Ordering::SeqCst);
                    let out = fixture.fetch(key);
                    thread::sleep(Duration::from_millis(5));
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    return out;
                }
                fixture.fetch(key)
            },
        )
        .unwrap();

    assert_eq!(seq.plan().builds(), con.plan().builds());
    assert_eq!(seq.plan().fetches(), con.plan().fetches());
    assert_eq!(seq.plan().cached(), con.plan().cached());
    assert!(
        max_seen.load(Ordering::SeqCst) > 1,
        "expected concurrent narinfo requests, max observed was {}",
        max_seen.load(Ordering::SeqCst)
    );
    assert!(
        max_seen.load(Ordering::SeqCst) <= jdix_store::DEFAULT_CONCURRENCY,
        "exceeded DEFAULT_CONCURRENCY: {}",
        max_seen.load(Ordering::SeqCst)
    );
}

#[test]
#[ignore]
fn bench_caller_dev_shell_recorded_rtt() {
    let (fixture, local, _deps) = build_dev_shell_fixture(37);
    let base = fixture.tmp.path().canonicalize().unwrap();
    let rtt = Duration::from_millis(20);

    let (seq_store, _) = fresh_dirs(&base, "bds-seq");
    let t0 = Instant::now();
    let _ = local
        .dev_shell_recorded(&fixture.closure, &fixture.client, &seq_store, |key| {
            if key.ends_with(".narinfo") {
                thread::sleep(rtt);
            }
            fixture.fetch(key)
        })
        .unwrap();
    let seq_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let (con_store, _) = fresh_dirs(&base, "bds-con");
    let t1 = Instant::now();
    let _ = local
        .dev_shell_recorded_concurrent(&fixture.closure, &fixture.client, &con_store, |key| {
            if key.ends_with(".narinfo") {
                thread::sleep(rtt);
            }
            fixture.fetch(key)
        })
        .unwrap();
    let con_ms = t1.elapsed().as_secs_f64() * 1000.0;

    println!(
        "caller=LocalFlake::dev_shell_recorded paths=40 rtt=20ms concurrency={} seq={seq_ms:.1}ms con={con_ms:.1}ms speedup={:.2}x",
        jdix_store::DEFAULT_CONCURRENCY,
        seq_ms / con_ms
    );
}

#[test]
#[ignore]
fn bench_caller_plan_dev_shell_recorded_rtt() {
    let (fixture, local, _deps) = build_dev_shell_fixture(37);
    let base = fixture.tmp.path().canonicalize().unwrap();
    let rtt = Duration::from_millis(20);

    let (seq_store, seq_builds) = fresh_dirs(&base, "bpds-seq");
    let t0 = Instant::now();
    let _ = local
        .plan_dev_shell_recorded(
            &fixture.closure,
            &fixture.client,
            crate::BuildDirs::new(&seq_store, &seq_builds),
            crate::PlanOptions::new(),
            |key| {
                if key.ends_with(".narinfo") {
                    thread::sleep(rtt);
                }
                fixture.fetch(key)
            },
        )
        .unwrap();
    let seq_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let (con_store, con_builds) = fresh_dirs(&base, "bpds-con");
    let t1 = Instant::now();
    let _ = local
        .plan_dev_shell_recorded_concurrent(
            &fixture.closure,
            &fixture.client,
            crate::BuildDirs::new(&con_store, &con_builds),
            crate::PlanOptions::new(),
            |key| {
                if key.ends_with(".narinfo") {
                    thread::sleep(rtt);
                }
                fixture.fetch(key)
            },
        )
        .unwrap();
    let con_ms = t1.elapsed().as_secs_f64() * 1000.0;

    println!(
        "caller=LocalFlake::plan_dev_shell_recorded paths=40 rtt=20ms concurrency={} seq={seq_ms:.1}ms con={con_ms:.1}ms speedup={:.2}x",
        jdix_store::DEFAULT_CONCURRENCY,
        seq_ms / con_ms
    );
}
